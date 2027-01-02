pub(super) mod array_map;
pub(super) mod hash_map;
mod lru;
mod queue;
pub(super) mod ringbuf;
pub(super) mod util;

use super::Result;
use crate::arch::MMArch;
use crate::bpf::map::array_map::{ArrayMap, PerCpuArrayMap, PerfEventArrayMap};
use crate::bpf::map::hash_map::PerCpuHashMap;
use crate::bpf::map::util::{
    BpfMapGetNextKeyArg, BpfMapMeta, BpfMapUpdateArg, BpfMapUpdateElemFlags,
};
use crate::filesystem::anon_inode::{anon_inode_metadata, anon_inode_path, AnonInodeFs};
use crate::filesystem::epoll::EPollItem;
use crate::filesystem::vfs::fdtable::FileDescriptorTable;
use crate::filesystem::vfs::file::{File, FileFlags, FileMode};
use crate::filesystem::vfs::InodeMode;
use crate::filesystem::vfs::{FilePrivateData, FileSystem, IndexNode, Metadata, PollableInode};
use crate::include::bindings::linux_bpf::{bpf_attr, bpf_map_type, BPF_F_PRESERVE_ELEMS};
use crate::libs::casting::DowncastArc;
use crate::libs::mutex::MutexGuard;
use crate::libs::spinlock::SpinLock;
use crate::mm::{access_ok, MemoryManagementArch, VirtAddr, VmFlags};

use crate::perf::PerfEventInode;
use crate::process::ProcessManager;
use crate::syscall::user_access::{copy_from_user_protected, copy_to_user_protected};
use alloc::boxed::Box;
use alloc::string::String;
use alloc::sync::Arc;
use alloc::vec::Vec;
use core::any::Any;
use core::fmt::Debug;
use intertrait::CastFromSync;
use log::error;
use system_error::SystemError;

#[derive(Debug)]
pub struct BpfMap {
    inner_map: SpinLock<Box<dyn BpfMapCommonOps>>,
    meta: BpfMapMeta,
}

/// Match bpf_map_mmap: shared mappings only, and a read-only mapping must
/// never acquire write permission later through mprotect.
fn bpf_mmap_flags(mut flags: VmFlags) -> Result<VmFlags> {
    if !flags.contains(VmFlags::VM_SHARED) {
        return Err(SystemError::EINVAL);
    }
    // remap_vmalloc_range sets these on Linux. In particular, expanding a
    // writable consumer VMA must not expose the adjacent producer page.
    // DragonOS driver-owned PFN contract: the VMA's File pins the fixed
    // backing until PTE teardown and its TLB barrier. Such mappings deliberately
    // have no ordinary page rmap/RSS membership, allowing both ring aliases.
    // Linux uses vm_insert_page/MIXEDMAP here; this is our explicit PFN model.
    flags.insert(VmFlags::VM_DONTEXPAND | VmFlags::VM_DONTDUMP | VmFlags::VM_PFNMAP);
    flags.remove(VmFlags::VM_MAYEXEC);
    if !flags.contains(VmFlags::VM_WRITE) {
        flags.remove(VmFlags::VM_MAYWRITE);
    }
    Ok(flags)
}

fn check_ringbuf_mmap(data_size: usize, len: usize, offset: usize, flags: VmFlags) -> Result<()> {
    bpf_mmap_flags(flags)?;
    let page = MMArch::PAGE_SIZE;
    // Only the consumer position belongs to userspace. Neither the
    // producer position nor record headers/payload may be mapped writable.
    if flags.contains(VmFlags::VM_WRITE) && (offset != 0 || len != page) {
        return Err(SystemError::EPERM);
    }
    let valid = (offset == 0 && len == page)
        || (offset == page && (len == page + data_size || len == page + 2 * data_size));
    if !valid {
        return Err(SystemError::EINVAL);
    }
    Ok(())
}

pub type BpfCallBackFn = fn(key: &[u8], value: &[u8], ctx: *const u8) -> i32;

pub trait BpfMapCommonOps: Send + Sync + Debug + CastFromSync {
    /// Lookup an element in the map.
    ///
    /// See https://ebpf-docs.dylanreimerink.nl/linux/helper-function/bpf_map_lookup_elem/
    fn lookup_elem(&mut self, _key: &[u8]) -> Result<Option<&[u8]>> {
        Err(SystemError::ENOSYS)
    }
    /// Helper results can remain live after the map lock is released.
    fn lookup_for_helper(&mut self, key: &[u8]) -> Result<Option<&[u8]>> {
        self.lookup_elem(key)
    }
    /// Update an element in the map.
    ///
    /// See https://ebpf-docs.dylanreimerink.nl/linux/helper-function/bpf_map_update_elem/
    fn update_elem(&mut self, _key: &[u8], _value: &[u8], _flags: u64) -> Result<()> {
        Err(SystemError::ENOSYS)
    }
    /// Delete an element from the map.
    ///
    /// See https://ebpf-docs.dylanreimerink.nl/linux/helper-function/bpf_map_delete_elem/
    fn delete_elem(&mut self, _key: &[u8]) -> Result<()> {
        Err(SystemError::ENOSYS)
    }
    /// For each element in map, call callback_fn function with map,
    /// callback_ctx and other map-specific parameters.
    ///
    /// See https://ebpf-docs.dylanreimerink.nl/linux/helper-function/bpf_for_each_map_elem/
    fn for_each_elem(&mut self, _cb: BpfCallBackFn, _ctx: *const u8, _flags: u64) -> Result<u32> {
        Err(SystemError::ENOSYS)
    }
    /// Look up an element with the given key in the map referred to by the file descriptor fd,
    /// and if found, delete the element.
    fn lookup_and_delete_elem(&mut self, _key: &[u8], _value: &mut [u8]) -> Result<()> {
        Err(SystemError::ENOSYS)
    }

    /// erform a lookup in percpu map for an entry associated to key on cpu.
    fn lookup_percpu_elem(&mut self, _key: &[u8], _cpu: u32) -> Result<Option<&[u8]>> {
        Err(SystemError::ENOSYS)
    }
    /// Get the next key in the map. If key is None, get the first key.
    ///
    /// Called from syscall
    fn get_next_key(&self, _key: Option<&[u8]>, _next_key: &mut [u8]) -> Result<()> {
        Err(SystemError::ENOSYS)
    }

    /// Push an element value in map.
    fn push_elem(&mut self, _value: &[u8], _flags: u64) -> Result<()> {
        Err(SystemError::ENOSYS)
    }

    /// Pop an element value from map.
    fn pop_elem(&mut self, _value: &mut [u8]) -> Result<()> {
        Err(SystemError::ENOSYS)
    }

    /// Peek an element value from map.
    fn peek_elem(&self, _value: &mut [u8]) -> Result<()> {
        Err(SystemError::ENOSYS)
    }

    /// Freeze the map.
    ///
    /// It's useful for .rodata maps.
    fn freeze(&self) -> Result<()> {
        Err(SystemError::ENOSYS)
    }

    /// Address of the map value at `offset`, for map types that expose a
    /// stable direct value address (Linux `map_direct_value_addr`).
    ///
    /// Only single-entry array maps can implement this; every other map type
    /// keeps the default and the loader reports `EINVAL`, matching Linux.
    fn direct_value_ptr(&self, _offset: u32) -> Result<*const u8> {
        Err(SystemError::EINVAL)
    }
}
impl DowncastArc for dyn BpfMapCommonOps {
    fn as_any_arc(self: Arc<Self>) -> Arc<dyn Any> {
        self
    }
}
impl BpfMap {
    pub fn new(map: Box<dyn BpfMapCommonOps>, meta: BpfMapMeta) -> Self {
        // Linux ring buffers are key-less maps; every other map type keys
        // its elements and must state a non-zero key size.
        if meta.map_type != bpf_map_type::BPF_MAP_TYPE_RINGBUF {
            assert_ne!(meta.key_size, 0);
        }
        BpfMap {
            inner_map: SpinLock::new(map),
            meta,
        }
    }

    pub fn inner_map(&self) -> &SpinLock<Box<dyn BpfMapCommonOps>> {
        &self.inner_map
    }

    /// The ring-buffer core, when this map is a RINGBUF map.
    pub fn ringbuf_core(&self) -> Option<alloc::sync::Arc<ringbuf::RingBufCore>> {
        let inner = self.inner_map.lock();
        (**inner)
            .ref_any()
            .downcast_ref::<ringbuf::RingBufMap>()
            .map(|m| m.core().clone())
    }

    /// The ring-buffer page cache, when this map is a RINGBUF map.
    pub fn ringbuf_page_cache(
        &self,
    ) -> Option<alloc::sync::Arc<crate::filesystem::page_cache::PageCache>> {
        let inner = self.inner_map.lock();
        (**inner)
            .ref_any()
            .downcast_ref::<ringbuf::RingBufMap>()
            .map(|m| m.page_cache())
    }

    pub(super) fn verifier_kind(&self) -> Option<(bpf_verifier::MapKind, u32)> {
        use bpf_verifier::MapKind;
        let kind = match self.meta.map_type {
            bpf_map_type::BPF_MAP_TYPE_HASH => MapKind::Hash,
            bpf_map_type::BPF_MAP_TYPE_ARRAY => MapKind::Array,
            bpf_map_type::BPF_MAP_TYPE_PERCPU_ARRAY => MapKind::PerCpuArray,
            bpf_map_type::BPF_MAP_TYPE_PERF_EVENT_ARRAY => MapKind::PerfEventArray,
            bpf_map_type::BPF_MAP_TYPE_RINGBUF => MapKind::RingBuf,
            _ => return None,
        };
        Some((kind, self.meta.key_size))
    }

    pub(super) fn verifier_info(&self) -> bpf_verifier::MapInfo {
        use crate::include::bindings::linux_bpf::{BPF_F_RDONLY_PROG, BPF_F_WRONLY_PROG};
        bpf_verifier::MapInfo {
            value_size: self.meta.value_size,
            readable: self.meta._map_flags & BPF_F_WRONLY_PROG == 0,
            writable: self.meta._map_flags & BPF_F_RDONLY_PROG == 0,
        }
    }

    pub(super) fn is_hash(&self) -> bool {
        self.meta.map_type == bpf_map_type::BPF_MAP_TYPE_HASH
    }

    pub fn key_size(&self) -> usize {
        self.meta.key_size as usize
    }

    pub fn value_size(&self) -> usize {
        self.meta.value_size as usize
    }

    pub(super) fn perf_event(&self, index: u32) -> Result<Arc<PerfEventInode>> {
        // Clone only the inode so that an in-flight output never has to run
        // File::drop. Keep the map lock out of the ring and epoll paths.
        if index >= self.meta.max_entries {
            return Err(SystemError::E2BIG);
        }
        let inode = {
            let inner = self.inner_map.lock();
            let array = (**inner)
                .ref_any()
                .downcast_ref::<PerfEventArrayMap>()
                .ok_or(SystemError::EINVAL)?;
            array
                .events
                .get(index as usize)
                .and_then(Option::as_ref)
                .ok_or(SystemError::ENOENT)?
                .inode()
        };
        inode
            .downcast_arc::<PerfEventInode>()
            .ok_or(SystemError::EINVAL)
    }

    fn replace_perf_event(&self, key: &[u8], value: Option<&[u8]>) -> Result<()> {
        let index = u32::from_ne_bytes(key.try_into().map_err(|_| SystemError::EINVAL)?);
        if index >= self.meta.max_entries {
            return Err(SystemError::E2BIG);
        }
        let event = match value {
            Some(bytes) => {
                let fd = i32::from_ne_bytes(bytes.try_into().map_err(|_| SystemError::EINVAL)?);
                Some(PerfEventInode::output_file(fd)?)
            }
            None => None,
        };
        let old = {
            let mut inner = self.inner_map.lock();
            let array = (**inner)
                .mut_any()
                .downcast_mut::<PerfEventArrayMap>()
                .ok_or(SystemError::EINVAL)?;
            let slot = array
                .events
                .get_mut(index as usize)
                .ok_or(SystemError::ENOENT)?;
            core::mem::replace(slot, event)
        };
        if value.is_none() && old.is_none() {
            return Err(SystemError::ENOENT);
        }
        Ok(())
    }

    /// Validate against immutable creation parameters without locking map data.
    pub(in crate::bpf) fn check_direct_value_offset(&self, offset: u32) -> Result<()> {
        if self.meta.map_type != bpf_map_type::BPF_MAP_TYPE_ARRAY {
            return Err(SystemError::EINVAL);
        }
        ArrayMap::check_direct_value_offset(self.meta.max_entries, self.meta.value_size, offset)
    }

    /// Address of the directly addressable value at `offset`.
    ///
    /// The per-map-type rules (which map types support direct value access,
    /// and how far `offset` may go) live in the map implementations.
    pub fn direct_value_ptr(&self, offset: u32) -> Result<*const u8> {
        self.inner_map.lock().direct_value_ptr(offset)
    }
}

impl IndexNode for BpfMap {
    fn rw_hint(&self, set: Option<u8>) -> Option<u8> {
        Some(crate::filesystem::anon_inode::rw_hint(set))
    }

    fn open(
        &self,
        mut data: MutexGuard<FilePrivateData>,
        _flags: &FileFlags,
    ) -> core::result::Result<(), crate::mm::allocation::MemoryAllocationError> {
        // Like Linux anonymous inodes, a map can be duplicated but not
        // reopened as a new file description through /proc/self/fd.
        match core::mem::take(&mut *data) {
            FilePrivateData::BpfMapCreate => Ok(()),
            _ => Err(SystemError::ENXIO.into()),
        }
    }
    fn close(&self, _data: MutexGuard<FilePrivateData>) -> Result<()> {
        // All descriptors for a perf array currently share one open file.
        // Drop the event references outside the lock on its final close.
        if self.meta.map_type == bpf_map_type::BPF_MAP_TYPE_PERF_EVENT_ARRAY
            && self.meta._map_flags & BPF_F_PRESERVE_ELEMS == 0
        {
            let mut inner = self.inner_map.lock();
            let array = (**inner)
                .mut_any()
                .downcast_mut::<PerfEventArrayMap>()
                .ok_or(SystemError::EINVAL)?;
            let events = core::mem::take(&mut array.events);
            drop(inner);
            drop(events);
        }
        Ok(())
    }
    fn read_at(
        &self,
        _offset: usize,
        _len: usize,
        _buf: &mut [u8],
        _data: MutexGuard<FilePrivateData>,
    ) -> core::result::Result<usize, crate::mm::allocation::MemoryAllocationError> {
        let result: core::result::Result<_, system_error::SystemError> = Err(SystemError::ENOSYS);
        result.map_err(Into::into)
    }

    fn write_at(
        &self,
        _offset: usize,
        _len: usize,
        _buf: &[u8],
        _data: MutexGuard<FilePrivateData>,
    ) -> core::result::Result<usize, crate::mm::allocation::MemoryAllocationError> {
        let result: core::result::Result<_, system_error::SystemError> = Err(SystemError::ENOSYS);
        result.map_err(Into::into)
    }

    fn metadata(&self) -> Result<Metadata> {
        let mut meta = anon_inode_metadata(InodeMode::S_IRUSR | InodeMode::S_IWUSR);
        // The generic filemap fault path bounds-checks a faulting pgoff
        // against the inode size, so a RINGBUF map reports its mappable
        // length: the consumer page, the producer-pos page, and the data
        // ring mapped twice so a record may cross the ring boundary.
        if let Some(ring) = self.ringbuf_core() {
            meta.size = (2 * MMArch::PAGE_SIZE + 2 * ring.data_size()) as i64;
        }
        Ok(meta)
    }

    fn stat_mode(&self, metadata: &Metadata) -> InodeMode {
        metadata.mode
    }

    fn mmap(&self, _start: usize, len: usize, offset: usize) -> Result<()> {
        // Only RINGBUF maps are mappable. Layout (page-cache indices):
        // 0 = consumer page, 1 = producer-pos page, 2.. = data ring.
        let ring = self.ringbuf_core().ok_or(SystemError::ENOSYS)?;
        check_ringbuf_mmap(ring.data_size(), len, offset, VmFlags::VM_SHARED)
    }

    fn mmap_vm_flags(&self, _file: &Arc<File>, vm_flags: VmFlags) -> Result<VmFlags> {
        self.ringbuf_core().ok_or(SystemError::ENOSYS)?;
        bpf_mmap_flags(vm_flags)
    }

    fn check_mmap_file(
        &self,
        _file: &Arc<File>,
        len: usize,
        offset: usize,
        vm_flags: VmFlags,
    ) -> core::result::Result<(), crate::mm::allocation::MemoryAllocationError> {
        let ring = self.ringbuf_core().ok_or(SystemError::ENOSYS)?;
        // This hook runs before MAP_FIXED can remove an existing VMA.
        check_ringbuf_mmap(ring.data_size(), len, offset, vm_flags).map_err(Into::into)
    }

    fn page_cache(&self) -> Option<Arc<crate::filesystem::page_cache::PageCache>> {
        self.ringbuf_page_cache()
    }

    fn as_pollable_inode(&self) -> Result<&dyn PollableInode> {
        self.ringbuf_core().ok_or(SystemError::ENOSYS)?;
        Ok(self)
    }

    fn resize(
        &self,
        _len: usize,
    ) -> core::result::Result<(), crate::mm::allocation::MemoryAllocationError> {
        let result: core::result::Result<_, system_error::SystemError> = Ok(());
        result.map_err(Into::into)
    }

    fn fs(&self) -> Arc<dyn FileSystem> {
        AnonInodeFs::instance()
    }

    fn as_any_ref(&self) -> &dyn Any {
        self
    }

    fn list(&self) -> Result<Vec<String>> {
        Err(SystemError::ENOSYS)
    }

    fn absolute_path(&self) -> core::result::Result<String, SystemError> {
        Ok(anon_inode_path("bpf-map"))
    }
}

impl PollableInode for BpfMap {
    fn poll(&self, _private_data: &FilePrivateData) -> Result<usize> {
        let ring = self.ringbuf_core().ok_or(SystemError::ENOSYS)?;
        Ok(ring.poll_events())
    }

    fn add_epitem(&self, epitem: Arc<EPollItem>, _private_data: &FilePrivateData) -> Result<()> {
        let ring = self.ringbuf_core().ok_or(SystemError::ENOSYS)?;
        ring.add_epitem(epitem);
        Ok(())
    }

    fn remove_epitem(
        &self,
        epitem: &Arc<EPollItem>,
        _private_data: &FilePrivateData,
    ) -> Result<()> {
        let ring = self.ringbuf_core().ok_or(SystemError::ENOSYS)?;
        ring.remove_epitem(epitem)
    }
}

/// Create a map and return a file descriptor that refers to
/// the map.  The close-on-exec file descriptor flag
/// is automatically enabled for the new file descriptor.
///
/// See https://ebpf-docs.dylanreimerink.nl/linux/syscall/BPF_MAP_CREATE/
pub fn bpf_map_create(attr: &bpf_attr) -> Result<usize> {
    let map_meta = BpfMapMeta::try_from(attr)?;
    let map: Box<dyn BpfMapCommonOps> = match map_meta.map_type {
        bpf_map_type::BPF_MAP_TYPE_ARRAY => {
            let array_map = ArrayMap::new(&map_meta)?;
            Box::new(array_map)
        }
        bpf_map_type::BPF_MAP_TYPE_PERCPU_ARRAY => {
            let per_cpu_array_map = PerCpuArrayMap::new(&map_meta)?;
            Box::new(per_cpu_array_map)
        }
        bpf_map_type::BPF_MAP_TYPE_PERF_EVENT_ARRAY => {
            let perf_event_array_map = PerfEventArrayMap::new(&map_meta)?;
            Box::new(perf_event_array_map)
        }

        bpf_map_type::BPF_MAP_TYPE_CPUMAP
        | bpf_map_type::BPF_MAP_TYPE_DEVMAP
        | bpf_map_type::BPF_MAP_TYPE_DEVMAP_HASH => {
            error!("bpf map type {:?} not implemented", map_meta.map_type);
            Err(SystemError::EINVAL)?
        }
        bpf_map_type::BPF_MAP_TYPE_HASH => {
            let hash_map = hash_map::BpfHashMap::new(&map_meta)?;
            Box::new(hash_map)
        }
        bpf_map_type::BPF_MAP_TYPE_PERCPU_HASH => {
            let per_cpu_hash_map = PerCpuHashMap::new(&map_meta)?;
            Box::new(per_cpu_hash_map)
        }
        bpf_map_type::BPF_MAP_TYPE_QUEUE => {
            let queue_map = queue::QueueMap::new(&map_meta)?;
            Box::new(queue_map)
        }
        bpf_map_type::BPF_MAP_TYPE_STACK => {
            let stack_map = queue::StackMap::new(&map_meta)?;
            Box::new(stack_map)
        }
        bpf_map_type::BPF_MAP_TYPE_LRU_HASH => {
            let lru_hash_map = lru::LruMap::new(&map_meta)?;
            Box::new(lru_hash_map)
        }
        bpf_map_type::BPF_MAP_TYPE_LRU_PERCPU_HASH => {
            let lru_per_cpu_hash_map = lru::PerCpuLruMap::new(&map_meta)?;
            Box::new(lru_per_cpu_hash_map)
        }
        bpf_map_type::BPF_MAP_TYPE_RINGBUF => {
            let ringbuf_map = ringbuf::RingBufMap::new(&map_meta)?;
            Box::new(ringbuf_map)
        }
        _ => {
            // Linux map_create rejects map types without available map ops.
            return Err(SystemError::EINVAL);
        }
    };
    let storage = crate::filesystem::vfs::file::PreparedFile::new_recovering()?;
    let bpf_map = BpfMap::new(map, map_meta);
    let current = ProcessManager::current_pcb();
    let fd_table = current.fd_table();
    let file = File::new_with_private_data_prepared_recovering(
        Arc::new(bpf_map),
        FileFlags::O_RDWR | FileFlags::O_CLOEXEC,
        FilePrivateData::BpfMapCreate,
        storage,
    )?;
    let file = Arc::try_new(file).map_err(|_| SystemError::ENOMEM)?;
    let fd = File::recover_io(|| {
        fd_table.alloc_fd_arc(
            file.clone(),
            true,
            current.nofile_soft_limit(),
            &crate::cgroup::memory::object_for_task(&current),
        )
    })
    .map(|x| x as usize)?;
    Ok(fd)
}

fn alloc_map_syscall_buffer(len: usize) -> Result<Vec<u8>> {
    let mut buffer = Vec::new();
    buffer
        .try_reserve_exact(len)
        .map_err(|_| SystemError::ENOMEM)?;
    buffer.resize(len, 0);
    Ok(buffer)
}

fn read_map_syscall_buffer(addr: u64, len: usize) -> Result<Vec<u8>> {
    let user_addr = VirtAddr::new(addr as usize);
    if len == 0 {
        // Keep the address-range check for keyless maps without reading memory.
        access_ok(user_addr, 0).map_err(|_| SystemError::EFAULT)?;
        return Ok(Vec::new());
    }
    if addr == 0 {
        return Err(SystemError::EFAULT);
    }

    let mut buffer = alloc_map_syscall_buffer(len)?;
    // SAFETY: The destination is kernel-owned and the helper checks user access.
    unsafe { copy_from_user_protected(&mut buffer, user_addr)? };
    Ok(buffer)
}

fn write_map_syscall_buffer(addr: u64, buffer: &[u8]) -> Result<()> {
    if addr == 0 && !buffer.is_empty() {
        return Err(SystemError::EFAULT);
    }

    // SAFETY: The source is kernel-owned and the helper checks user access.
    unsafe { copy_to_user_protected(VirtAddr::new(addr as usize), buffer)? };
    Ok(())
}

/// Create or update an element (key/value pair) in a specified map.
///
/// See https://ebpf-docs.dylanreimerink.nl/linux/syscall/BPF_MAP_UPDATE_ELEM/
pub fn bpf_map_update_elem(attr: &bpf_attr) -> Result<usize> {
    let arg = BpfMapUpdateArg::from(attr);
    let (_file, map) =
        map_file_by_fd(&ProcessManager::current_pcb().fd_table(), arg.map_fd as i32)?;
    // No supported map value contains a BTF spin lock.
    if arg.flags & BpfMapUpdateElemFlags::BPF_F_LOCK.bits() != 0 {
        return Err(SystemError::EINVAL);
    }
    let meta = &map.meta;
    let key_size = meta.key_size as usize;
    let value_size = meta.value_size as usize;

    let key = read_map_syscall_buffer(arg.key, key_size)?;
    let value = read_map_syscall_buffer(arg.value, value_size)?;
    if meta.map_type == bpf_map_type::BPF_MAP_TYPE_PERF_EVENT_ARRAY {
        if arg.flags != BpfMapUpdateElemFlags::BPF_ANY.bits() {
            return Err(SystemError::EINVAL);
        }
        map.replace_perf_event(&key, Some(&value))?;
    } else {
        map.inner_map.lock().update_elem(&key, &value, arg.flags)?;
    }
    Ok(0)
}

pub fn bpf_map_freeze(attr: &bpf_attr) -> Result<usize> {
    let arg = BpfMapUpdateArg::from(attr);
    let map_fd = arg.map_fd;
    let map = get_map_file(map_fd as i32)?;
    map.inner_map.lock().freeze()?;
    Ok(0)
}

///  Look up an element by key in a specified map and return its value.
///
/// See https://ebpf-docs.dylanreimerink.nl/linux/syscall/BPF_MAP_LOOKUP_ELEM/
pub fn bpf_lookup_elem(attr: &bpf_attr) -> Result<usize> {
    let arg = BpfMapUpdateArg::from(attr);
    if arg.flags & !BpfMapUpdateElemFlags::BPF_F_LOCK.bits() != 0 {
        return Err(SystemError::EINVAL);
    }
    let map = get_map_file(arg.map_fd as _)?;
    // Linux validates the value lock after resolving the descriptor.
    if arg.flags != 0 {
        return Err(SystemError::EINVAL);
    }
    let meta = &map.meta;
    let key_size = meta.key_size as usize;
    let value_size = meta.value_size as usize;

    let key = read_map_syscall_buffer(arg.key, key_size)?;
    let mut value = alloc_map_syscall_buffer(value_size)?;
    {
        let mut inner = map.inner_map.lock();
        let stored = inner.lookup_elem(&key)?.ok_or(SystemError::ENOENT)?;
        // Array map slots can include alignment padding.
        let logical_value = stored.get(..value_size).ok_or(SystemError::EINVAL)?;
        value.copy_from_slice(logical_value);
    }

    write_map_syscall_buffer(arg.value, &value)?;
    Ok(0)
}
/// Look up an element by key in a specified map and return the key of the next element.
///
/// - If key is `None`, the operation returns zero and sets the next_key pointer to the key of the first element.
/// - If key is `Some(T)`, the operation returns zero and sets the next_key pointer to the key of the next element.
/// - If key is the last element, returns -1 and errno is set to ENOENT.
///
/// See https://ebpf-docs.dylanreimerink.nl/linux/syscall/BPF_MAP_GET_NEXT_KEY/
pub fn bpf_map_get_next_key(attr: &bpf_attr) -> Result<usize> {
    let arg = BpfMapGetNextKeyArg::from(attr);
    // info!("<bpf_map_get_next_key>: {:#x?}", arg);
    let map = get_map_file(arg.map_fd as i32)?;
    let meta = &map.meta;
    let key_size = meta.key_size as usize;

    let key = arg
        .key
        .map(|addr| read_map_syscall_buffer(addr, key_size))
        .transpose()?;
    let mut next_key = alloc_map_syscall_buffer(key_size)?;
    map.inner_map
        .lock()
        .get_next_key(key.as_deref(), &mut next_key)?;

    write_map_syscall_buffer(arg.next_key, &next_key)?;
    Ok(0)
}

/// Look up and delete an element by key in a specified map.
///
/// # WARN
///
/// Not all map types (particularly array maps) support this operation,
/// instead a zero value can be written to the map value. Check the map types page to check for support.
///
/// See https://ebpf-docs.dylanreimerink.nl/linux/syscall/BPF_MAP_DELETE_ELEM/
pub fn bpf_map_delete_elem(attr: &bpf_attr) -> Result<usize> {
    let arg = BpfMapUpdateArg::from(attr);
    // info!("<bpf_map_delete_elem>: {:#x?}", arg);
    let (_file, map) =
        map_file_by_fd(&ProcessManager::current_pcb().fd_table(), arg.map_fd as i32)?;
    let meta = &map.meta;
    let key_size = meta.key_size as usize;

    let key = read_map_syscall_buffer(arg.key, key_size)?;
    if meta.map_type == bpf_map_type::BPF_MAP_TYPE_PERF_EVENT_ARRAY {
        map.replace_perf_event(&key, None)?;
    } else {
        map.inner_map.lock().delete_elem(&key)?;
    }
    Ok(0)
}

/// Look up an element with the given key in the map referred to by the file descriptor fd,
/// and if found, delete the element.
///
/// For BPF_MAP_TYPE_QUEUE and BPF_MAP_TYPE_STACK map types, the flags argument needs to be set to 0,
/// but for other map types, it may be specified as:
/// - BPF_F_LOCK : If this flag is set, the command will acquire the spin-lock of the map value we are looking up.
///
/// If the map contains no spin-lock in its value, -EINVAL will be returned by the command.
///
/// The BPF_MAP_TYPE_QUEUE and BPF_MAP_TYPE_STACK map types implement this command as a “pop” operation,
/// deleting the top element rather than one corresponding to key.
/// The key and key_len parameters should be zeroed when issuing this operation for these map types.
///
/// This command is only valid for the following map types:
/// - BPF_MAP_TYPE_QUEUE
/// - BPF_MAP_TYPE_STACK
/// - BPF_MAP_TYPE_HASH
/// - BPF_MAP_TYPE_PERCPU_HASH
/// - BPF_MAP_TYPE_LRU_HASH
/// - BPF_MAP_TYPE_LRU_PERCPU_HASH
///
///
/// See https://ebpf-docs.dylanreimerink.nl/linux/syscall/BPF_MAP_LOOKUP_AND_DELETE_ELEM/
pub fn bpf_map_lookup_and_delete_elem(attr: &bpf_attr) -> Result<usize> {
    let arg = BpfMapUpdateArg::from(attr);
    // info!("<bpf_map_lookup_and_delete_elem>: {:#x?}", arg);
    let map = get_map_file(arg.map_fd as i32)?;
    let meta = &map.meta;
    let key_size = meta.key_size as usize;
    let value_size = meta.value_size as usize;

    let key = read_map_syscall_buffer(arg.key, key_size)?;
    let mut value = alloc_map_syscall_buffer(value_size)?;
    map.inner_map
        .lock()
        .lookup_and_delete_elem(&key, &mut value)?;

    write_map_syscall_buffer(arg.value, &value)?;
    Ok(0)
}

fn get_map_file(fd: i32) -> Result<Arc<BpfMap>> {
    map_by_fd(&ProcessManager::current_pcb().fd_table(), fd)
}

/// Look up the map referred to by `fd` in `fd_table`.
///
/// Callers that resolve a descriptor on behalf of a `BPF_PROG_LOAD` request
/// pass the loader's table; syscall handlers pass the current process's.
pub(crate) fn map_by_fd(fd_table: &Arc<FileDescriptorTable>, fd: i32) -> Result<Arc<BpfMap>> {
    Ok(map_file_by_fd(fd_table, fd)?.1)
}

// Updates and deletes must pin the open file until the slot exchange
// completes. Closing the last perf array file clears its entries.
fn map_file_by_fd(
    fd_table: &Arc<FileDescriptorTable>,
    fd: i32,
) -> Result<(Arc<File>, Arc<BpfMap>)> {
    let file = fd_table
        .get_file_by_fd(fd)
        .filter(|file| !file.mode().contains(FileMode::FMODE_PATH))
        .ok_or(SystemError::EBADF)?;
    let map = file
        .inode()
        .downcast_arc::<BpfMap>()
        .ok_or(SystemError::EINVAL)?;
    Ok((file, map))
}

#[cfg(test)]
mod mmap_tests {
    use super::{bpf_mmap_flags, check_ringbuf_mmap, MMArch, VmFlags};
    use crate::mm::MemoryManagementArch;
    use system_error::SystemError;

    #[test]
    fn ringbuf_consumer_is_the_only_writable_region() {
        let page = MMArch::PAGE_SIZE;
        let shared_read = VmFlags::VM_SHARED | VmFlags::VM_READ | VmFlags::VM_MAYWRITE;
        let shared_write = shared_read | VmFlags::VM_WRITE;

        assert_eq!(check_ringbuf_mmap(page, page, 0, shared_write), Ok(()));
        for len in [2 * page, 3 * page] {
            assert_eq!(check_ringbuf_mmap(page, len, page, shared_read), Ok(()));
            assert_eq!(
                check_ringbuf_mmap(page, len, page, shared_write),
                Err(SystemError::EPERM)
            );
        }
    }

    #[test]
    fn ringbuf_rejects_private_and_invalid_layout_mappings() {
        let page = MMArch::PAGE_SIZE;
        for flags in [VmFlags::VM_READ, VmFlags::VM_READ | VmFlags::VM_WRITE] {
            assert_eq!(
                check_ringbuf_mmap(page, page, 0, flags),
                Err(SystemError::EINVAL)
            );
        }
        let shared = VmFlags::VM_SHARED | VmFlags::VM_READ;
        assert_eq!(
            check_ringbuf_mmap(page, 2 * page, 0, shared),
            Err(SystemError::EINVAL)
        );
        assert_eq!(
            check_ringbuf_mmap(page, page, 2 * page, shared),
            Err(SystemError::EINVAL)
        );
    }

    #[test]
    fn read_only_bpf_mapping_cannot_gain_write_permission() {
        let flags = VmFlags::VM_SHARED
            | VmFlags::VM_READ
            | VmFlags::VM_MAYREAD
            | VmFlags::VM_MAYWRITE
            | VmFlags::VM_MAYEXEC;
        let read_only = bpf_mmap_flags(flags).unwrap();
        // mprotect requires VM_MAYWRITE before granting PROT_WRITE.
        assert!(!read_only.contains(VmFlags::VM_MAYWRITE));
        assert!(read_only.contains(VmFlags::VM_READ | VmFlags::VM_MAYREAD));
        assert!(!read_only.contains(VmFlags::VM_MAYEXEC));

        let writable = bpf_mmap_flags(flags | VmFlags::VM_WRITE).unwrap();
        assert!(writable.contains(VmFlags::VM_WRITE | VmFlags::VM_MAYWRITE));
        // mremap checks DONTEXPAND before extending a file-backed VMA.
        assert!(writable.contains(VmFlags::VM_DONTEXPAND | VmFlags::VM_PFNMAP));
    }
}
