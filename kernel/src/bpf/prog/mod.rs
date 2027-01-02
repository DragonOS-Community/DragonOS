pub mod device;
mod info;
mod instructions;
mod log;
mod selftest;
mod tag;
mod util;
mod verifier;

use self::log::VerifierLog;
use super::Result;
use crate::bpf::map::BpfMap;
use crate::bpf::prog::device::{DeviceAccess, DeviceProgram};
use crate::bpf::prog::util::BpfProgMeta;
use crate::bpf::prog::verifier::BpfProgVerifier;
use crate::filesystem::anon_inode::{anon_inode_metadata, anon_inode_path, AnonInodeFs};
use crate::filesystem::vfs::file::{File, FileFlags};
use crate::filesystem::vfs::InodeMode;
use crate::filesystem::vfs::{FilePrivateData, FileSystem, IndexNode, Metadata};
use crate::include::bindings::linux_bpf::{bpf_attr, bpf_prog_type, BPF_F_SLEEPABLE};
use crate::libs::mutex::MutexGuard;
use crate::libs::rbtree::{PreparedNode, RBTree};
use crate::libs::spinlock::SpinLock;
use crate::process::ProcessManager;
use alloc::string::String;
use alloc::sync::{Arc, Weak};
use alloc::vec::Vec;
use core::any::Any;
use core::sync::atomic::{AtomicU32, Ordering};
use system_error::SystemError;

#[derive(Debug)]
pub struct BpfProg {
    id: u32,
    verified_insns: u32,
    max_ctx_offset: u32,
    tag: [u8; 8],
    meta: BpfProgMeta,
    device: Option<DeviceProgram>,
    /// Maps referenced by the program's instructions.
    ///
    /// Relocated instructions hold a map's address, so the program owns one
    /// reference per distinct map (Linux `used_maps`) and removes the need for
    /// manual `Arc::into_raw`/`from_raw` bookkeeping.
    maps: Vec<Arc<BpfMap>>,
}

/// Linux `MAX_USED_MAPS`: maps one program may reference.
const MAX_USED_MAPS: usize = 64;

static NEXT_PROG_ID: AtomicU32 = AtomicU32::new(1);
lazy_static! {
    static ref PROGRAMS_BY_ID: SpinLock<RBTree<u32, Weak<BpfProg>>> = SpinLock::new(RBTree::new());
}

impl BpfProg {
    fn new(meta: BpfProgMeta, id: u32, device: Option<DeviceProgram>) -> Self {
        Self {
            id,
            verified_insns: 0,
            max_ctx_offset: 0,
            tag: [0; 8],
            meta,
            device,
            maps: Vec::new(),
        }
    }

    pub fn id(&self) -> u32 {
        self.id
    }

    pub fn tag(&self) -> [u8; 8] {
        self.tag
    }

    pub fn run_device(&self, access: DeviceAccess) -> bool {
        self.device
            .as_ref()
            .is_some_and(|program| program.run(access))
    }

    pub fn name(&self) -> &str {
        &self.meta.name
    }

    pub fn instruction_count(&self) -> u32 {
        (self.meta.insns.len() / 8) as u32
    }

    pub fn insns(&self) -> &[u8] {
        &self.meta.insns
    }

    fn insns_mut(&mut self) -> &mut [u8] {
        &mut self.meta.insns
    }

    pub(crate) fn max_ctx_offset(&self) -> usize {
        self.max_ctx_offset as usize
    }

    pub fn prog_type(&self) -> bpf_prog_type {
        self.meta.prog_type
    }

    pub fn is_sleepable(&self) -> bool {
        self.meta.prog_flags & BPF_F_SLEEPABLE != 0
    }

    pub(crate) fn uses_hash(&self) -> bool {
        self.maps.iter().any(|map| map.is_hash())
    }

    /// Keep `map` alive for as long as this program exists.
    ///
    /// Repeated references to the same map are folded into a single held
    /// reference, exactly like the `used_maps` scan in Linux
    /// `resolve_pseudo_ldimm64()`.
    fn hold_map(&mut self, map: Arc<BpfMap>) -> Result<usize> {
        if let Some(index) = self.maps.iter().position(|held| Arc::ptr_eq(held, &map)) {
            return Ok(index);
        }
        if self.maps.len() >= MAX_USED_MAPS {
            return Err(SystemError::E2BIG);
        }
        self.maps.try_reserve(1).map_err(|_| SystemError::ENOMEM)?;
        self.maps.push(map);
        Ok(self.maps.len() - 1)
    }
}

impl IndexNode for BpfProg {
    fn rw_hint(&self, set: Option<u8>) -> Option<u8> {
        Some(crate::filesystem::anon_inode::rw_hint(set))
    }

    fn open(
        &self,
        _data: MutexGuard<FilePrivateData>,
        _flags: &FileFlags,
    ) -> core::result::Result<(), crate::mm::allocation::MemoryAllocationError> {
        let result: core::result::Result<_, system_error::SystemError> = Ok(());
        result.map_err(Into::into)
    }
    fn close(&self, _data: MutexGuard<FilePrivateData>) -> Result<()> {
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
        Ok(anon_inode_metadata(InodeMode::S_IRUSR | InodeMode::S_IWUSR))
    }

    fn stat_mode(&self, metadata: &Metadata) -> InodeMode {
        metadata.mode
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
        Ok(anon_inode_path("bpf-prog"))
    }
}

impl Drop for BpfProg {
    fn drop(&mut self) {
        PROGRAMS_BY_ID.lock().remove(&self.id);
    }
}
/// Load a BPF program into the kernel.
///
/// See https://ebpf-docs.dylanreimerink.nl/linux/syscall/BPF_PROG_LOAD/
pub(super) fn bpf_prog_load(attr: &bpf_attr, user_attr: *mut u8, size: usize) -> Result<usize> {
    let args = BpfProgMeta::try_from(attr)?;
    let is_device = args.prog_type == bpf_prog_type::BPF_PROG_TYPE_CGROUP_DEVICE;
    let current = ProcessManager::current_pcb();
    let fd_table = current.fd_table();
    let prog = VerifierLog::verify(attr, user_attr, size, |log| {
        let device = if is_device {
            Some(DeviceProgram::verify_with_log(&args.insns, log)?)
        } else {
            None
        };
        let id = NEXT_PROG_ID
            .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |id| id.checked_add(1))
            .map_err(|_| SystemError::ENOSPC)?;
        // Hash the submitted instructions before resolving map references.
        let mut prog = BpfProg::new(args, id, device);
        prog.tag = tag::tag(prog.insns());
        if is_device {
            Ok(prog)
        } else {
            BpfProgVerifier::new(prog, log).verify(&fd_table)
        }
    })?;
    let id = prog.id();
    let storage = crate::filesystem::vfs::file::PreparedFile::new_recovering()?;
    let prog = Arc::try_new(prog).map_err(|_| SystemError::ENOMEM)?;
    let file = File::new_prepared_recovering(prog.clone(), FileFlags::O_RDWR, storage)?;
    let file = Arc::try_new(file).map_err(|_| SystemError::ENOMEM)?;
    // Prepare both registries before the first externally visible insertion.
    // Unlike a HashMap reserve followed by an unlocked insert, a detached
    // tree node cannot have its capacity consumed by a concurrent loader.
    let node = PreparedNode::try_new(id, Arc::downgrade(&prog)).map_err(|_| SystemError::ENOMEM)?;
    let reservation = File::recover_io(|| {
        fd_table.reserve::<1>(
            current.nofile_soft_limit(),
            0,
            false,
            &crate::cgroup::memory::object_for_task(&current),
        )
    })?;
    Ok(publish_program(node, reservation, file))
}

fn publish_program(
    node: PreparedNode<u32, Weak<BpfProg>>,
    reservation: crate::filesystem::vfs::fdtable::FdReservation<1>,
    file: Arc<File>,
) -> usize {
    // IDs are unique, monotonic, and never wrap. ID visibility before the fd
    // matches Linux bpf_prog_alloc_id(); every fallible step is already done.
    PROGRAMS_BY_ID.lock().insert_prepared(node);
    reservation.commit_arc(file) as usize
}

pub fn program_by_id(id: u32) -> Option<Arc<BpfProg>> {
    PROGRAMS_BY_ID.lock().get(&id).and_then(Weak::upgrade)
}

pub(in crate::bpf) use info::{get_fd_by_id, get_info_by_fd};

pub(crate) use selftest::run_map_lifetime_selftests;

#[cfg(feature = "mm_selftest")]
pub(crate) use selftest::program_birth_selftest;
