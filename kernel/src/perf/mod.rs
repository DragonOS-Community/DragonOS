use crate::filesystem::vfs::file::FileMode;
use crate::filesystem::vfs::OpenFileBehavior;
mod bpf;
mod kprobe;
pub(crate) mod release;
mod sys_perf_event_open;
mod tracepoint;
#[cfg(target_arch = "x86_64")]
mod uprobe;
mod util;

pub(crate) use util::{PERF_TYPE_KPROBE, PERF_TYPE_UPROBE};

#[cfg(target_arch = "x86_64")]
use crate::arch::MMArch;
use crate::bpf::helper::BPF_HELPER_FUN_SET;
use crate::bpf::prog::BpfProg;
use crate::filesystem::anon_inode::{anon_inode_metadata, anon_inode_path, AnonInodeFs};
use crate::filesystem::epoll::event_poll::EPollItemList;
use crate::filesystem::epoll::{event_poll::EventPoll, EPollEventType, EPollItem};
use crate::filesystem::page_cache::PageCache;
use crate::filesystem::vfs::file::{File, FileFlags};
use crate::filesystem::vfs::InodeMode;
use crate::filesystem::vfs::{
    FilePrivateData, FileSystem, FsInfo, IndexNode, Metadata, PollableInode, SuperBlock,
    VmaOpenRollback,
};
use crate::include::bindings::linux_bpf::{
    perf_event_attr, perf_event_sample_format, perf_sw_ids, perf_type_id,
};
use crate::libs::casting::DowncastArc;
use crate::libs::mutex::MutexGuard;
use crate::mm::allocation::MemoryAllocationError;
#[cfg(all(target_arch = "x86_64", not(feature = "pvm")))]
use crate::mm::allocator::page_frame::{
    allocate_page_frames, deallocate_page_frames, PageFrameCount, PhysPageFrame,
};
use crate::mm::fault::{PageFaultHandler, PageFaultMessage};
use crate::mm::VmFaultReason;
#[cfg(target_arch = "x86_64")]
use crate::mm::{MemoryManagementArch, VirtAddr};
use crate::mm::{VirtRegion, VmFlags};
use crate::perf::bpf::BpfPerfEvent;
use crate::perf::util::{PerfEventIoc, PerfEventOpenFlags, PerfProbeArgs, PerfProbeConfig};
use crate::process::ProcessManager;
use alloc::boxed::Box;
use alloc::string::String;
use alloc::sync::Arc;
use alloc::vec::Vec;
use core::any::Any;
use core::ffi::c_void;
use core::fmt::Debug;
use core::ops::Deref;
use intertrait::{CastFrom, CastFromSync};
use log::info;
use num_traits::FromPrimitive;
use rbpf::EbpfVmRaw;
use system_error::SystemError;

type Result<T, E = SystemError> = core::result::Result<T, E>;

pub trait PerfEventOps: Send + Sync + Debug + CastFromSync + CastFrom + IndexNode {
    /// Non-blocking final-close notification.
    ///
    /// `IndexNode::close()` can run in a context where sleeping teardown is
    /// unsafe. Events that can still admit callbacks must close that admission
    /// here. Implementations must be idempotent and allocation-free; resource
    /// destruction remains in the sleepable `release()` hook.
    fn begin_release(&self) {}
    /// Set the bpf program for the perf event
    fn set_bpf_prog(&self, _bpf_prog: Arc<File>) -> Result<(), MemoryAllocationError> {
        Err(SystemError::ENOSYS.into())
    }
    /// Enable the perf event
    fn enable(&self) -> Result<()> {
        Err(SystemError::ENOSYS)
    }
    /// Disable the perf event
    fn disable(&self) -> Result<()> {
        Err(SystemError::ENOSYS)
    }
    /// Reset the event's accumulated count without changing enable state.
    fn reset(&self) -> Result<()> {
        Err(SystemError::ENOSYS)
    }
    /// Read the event-specific perf counter payload.
    fn read_event(&self, _len: usize, _buf: &mut [u8]) -> Result<usize> {
        Err(SystemError::EOPNOTSUPP_OR_ENOTSUP)
    }
    /// Sleepable final release. It is always run by the perf release worker,
    /// never by `File::drop` or an event destructor.
    fn release(&self) -> Result<()> {
        match self.disable() {
            Err(SystemError::ENOSYS) => Ok(()),
            result => result,
        }
    }
    /// Whether the perf event is readable
    fn readable(&self) -> bool;

    // The initial mapping is accounted by mmap. Splits duplicate the mapping.
    fn mapping_opened(&self) {}
    /// True only when this close detached the final mapping.
    fn mapping_closed(&self) -> bool {
        false
    }

    /// Internal size of the currently published mmap backing.
    ///
    /// This bounds generic filemap faults without changing the anonymous perf
    /// inode's user-visible `st_size`.
    fn mmap_size(&self) -> usize {
        0
    }
}

#[cfg(target_arch = "x86_64")]
struct JitMemory {
    address: VirtAddr,
    len: usize,
    #[cfg(feature = "pvm")]
    allocation: crate::mm::vmalloc::VmAllocation,
    #[cfg(not(feature = "pvm"))]
    frame: PhysPageFrame,
}

#[cfg(target_arch = "x86_64")]
impl JitMemory {
    fn new(program_len: usize) -> Result<Self, MemoryAllocationError> {
        const BPF_INSN_SIZE: usize = 8;
        // The pinned emitter expands each slot to less than 128 bytes.
        // Allow separately for the fixed entry and exit sequences.
        const MAX_JIT_BYTES_PER_INSN: usize = 128;
        const MAX_JIT_FIXED_BYTES: usize = 128;

        if program_len == 0 || !program_len.is_multiple_of(BPF_INSN_SIZE) {
            return Err(SystemError::EINVAL.into());
        }
        let len = (program_len / BPF_INSN_SIZE)
            .checked_mul(MAX_JIT_BYTES_PER_INSN)
            .and_then(|bytes| bytes.checked_add(MAX_JIT_FIXED_BYTES))
            .and_then(|bytes| bytes.checked_next_multiple_of(MMArch::PAGE_SIZE))
            .ok_or(SystemError::E2BIG)?;

        #[cfg(feature = "pvm")]
        {
            let layout = core::alloc::Layout::from_size_align(len, MMArch::PAGE_SIZE)
                .map_err(|_| SystemError::E2BIG)?;
            let allocation = crate::mm::vmalloc::VmAllocation::try_new_jit(layout)?;
            Ok(Self {
                address: allocation.address(),
                len,
                allocation,
            })
        }
        #[cfg(not(feature = "pvm"))]
        {
            let requested = PageFrameCount::new(len / MMArch::PAGE_SIZE);
            let (paddr, page_count) = unsafe { allocate_page_frames(requested) }
                .ok_or(MemoryAllocationError::Physical)?;
            let frame = PhysPageFrame::new(paddr);
            let Some(address) = (unsafe { MMArch::phys_2_virt(paddr) }) else {
                unsafe { deallocate_page_frames(frame, page_count) };
                return Err(SystemError::ENOMEM.into());
            };
            Ok(Self {
                address,
                len: page_count.bytes(),
                frame,
            })
        }
    }
}

#[cfg(all(target_arch = "x86_64", not(feature = "pvm")))]
impl Drop for JitMemory {
    fn drop(&mut self) {
        let count = PageFrameCount::new(self.len / MMArch::PAGE_SIZE);
        unsafe { deallocate_page_frames(self.frame, count) };
    }
}

pub struct BasicPerfEbpfCallBack {
    // Field order drops the VM before either storage object it borrows.
    vm: EbpfVmRaw<'static>,
    #[cfg(target_arch = "x86_64")]
    _jit: JitMemory,
    _program: Arc<BpfProg>,
}

unsafe impl Send for BasicPerfEbpfCallBack {}
unsafe impl Sync for BasicPerfEbpfCallBack {}

impl BasicPerfEbpfCallBack {
    fn new(program: Arc<BpfProg>) -> Result<Self, MemoryAllocationError> {
        #[cfg(target_arch = "x86_64")]
        let jit = JitMemory::new(program.insns().len())?;
        // The backing storage stays at a stable address and outlives vm, also
        // when initialization returns early (locals drop in reverse order).
        let insns = program.insns();
        let insns = unsafe { core::slice::from_raw_parts(insns.as_ptr(), insns.len()) };
        let mut vm = EbpfVmRaw::new(Some(insns)).map_err(|error| {
            log::error!("create perf BPF VM failed: {error:?}");
            SystemError::EINVAL
        })?;
        for (id, helper) in BPF_HELPER_FUN_SET.get() {
            vm.register_helper(*id, *helper)
                .map_err(|_| SystemError::EINVAL)?;
        }

        #[cfg(target_arch = "x86_64")]
        {
            let memory = unsafe { core::slice::from_raw_parts_mut(jit.address.as_ptr(), jit.len) };
            vm.set_jit_exec_memory(memory)
                .and_then(|_| vm.jit_compile())
                .map_err(|error| {
                    log::error!("compile perf BPF program failed: {error:?}");
                    SystemError::EINVAL
                })?;
            #[cfg(feature = "pvm")]
            unsafe {
                jit.allocation.seal_jit()?;
            }
        }
        #[cfg(not(target_arch = "x86_64"))]
        vm.register_allowed_memory(0..u64::MAX);

        Ok(Self {
            vm,
            #[cfg(target_arch = "x86_64")]
            _jit: jit,
            _program: program,
        })
    }

    pub fn call_with_result(&self, entry: &mut [u8]) -> Option<u64> {
        let res = if cfg!(target_arch = "x86_64") {
            unsafe { self.vm.execute_program_jit(entry) }
        } else {
            self.vm.execute_program(entry)
        };
        match res {
            Ok(value) => Some(value),
            Err(err) => {
                log::error!("perf BPF callback error: {:?}", err);
                None
            }
        }
    }

    pub fn call(&self, entry: &mut [u8]) {
        let _ = self.call_with_result(entry);
    }
}

#[derive(Debug)]
pub(super) struct PerfEventCore {
    event: Box<dyn PerfEventOps>,
}

#[derive(Debug)]
pub struct PerfEventInode {
    core: Arc<PerfEventCore>,
    release_node: crate::libs::spinlock::SpinLock<Option<Box<release::PerfReleaseNode>>>,
    epitems: EPollItemList,
}

impl PerfEventInode {
    pub fn new(event: Box<dyn PerfEventOps>) -> Self {
        let core = Arc::new(PerfEventCore { event });
        Self {
            release_node: crate::libs::spinlock::SpinLock::new(Some(Box::new(
                release::PerfReleaseNode::new(core.clone()),
            ))),
            core,
            epitems: EPollItemList::default(),
        }
    }
    fn do_poll(&self) -> Result<usize> {
        let mut events = EPollEventType::empty();
        if self.mmap_size() == 0 {
            // As perf_poll() of Linux for an event without a ring buffer.
            events |= EPollEventType::EPOLLHUP;
        } else if self.core.event.readable() {
            events |= EPollEventType::EPOLLIN | EPollEventType::EPOLLRDNORM;
        }
        return Ok(events.bits() as usize);
    }
    fn epoll_callback(&self) -> Result<()> {
        let pollflag = EPollEventType::from_bits_truncate(self.do_poll()? as u32);
        // 唤醒epoll中等待的进程
        EventPoll::wakeup_epoll(&self.epitems, pollflag)
    }

    fn mmap_size(&self) -> usize {
        self.core.event.mmap_size()
    }
}

impl Deref for PerfEventInode {
    type Target = Box<dyn PerfEventOps>;

    fn deref(&self) -> &Self::Target {
        &self.core.event
    }
}

impl IndexNode for PerfEventInode {
    fn configure_open_file(&self, _data: &FilePrivateData, behavior: &mut OpenFileBehavior) {
        behavior.mode.remove(FileMode::FMODE_CAN_WRITE);
    }

    fn supports_pread(&self) -> bool {
        false
    }

    fn supports_pwrite(&self) -> bool {
        false
    }

    fn mmap_vm_flags(&self, _file: &Arc<File>, flags: VmFlags) -> Result<VmFlags> {
        Ok(flags | VmFlags::VM_DONTCOPY | VmFlags::VM_DONTEXPAND | VmFlags::VM_DONTDUMP)
    }

    fn mmap(&self, start: usize, len: usize, offset: usize) -> Result<()> {
        self.core.event.mmap(start, len, offset)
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
        let node = { self.release_node.lock_irqsave().take() };
        if let Some(node) = node {
            self.core.event.begin_release();
            release::enqueue(node);
        }
        Ok(())
    }
    fn read_at(
        &self,
        _offset: usize,
        len: usize,
        buf: &mut [u8],
        _data: MutexGuard<FilePrivateData>,
    ) -> core::result::Result<usize, crate::mm::allocation::MemoryAllocationError> {
        let result: core::result::Result<_, system_error::SystemError> =
            self.core.event.read_event(len, buf);
        result.map_err(Into::into)
    }

    fn write_at(
        &self,
        _offset: usize,
        _len: usize,
        _buf: &[u8],
        _data: MutexGuard<FilePrivateData>,
    ) -> core::result::Result<usize, crate::mm::allocation::MemoryAllocationError> {
        let result: core::result::Result<_, system_error::SystemError> = Err(SystemError::EINVAL);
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

    fn ioctl(
        &self,
        cmd: u32,
        data: usize,
        _private_data: MutexGuard<FilePrivateData>,
    ) -> core::result::Result<usize, crate::mm::allocation::MemoryAllocationError> {
        let req = PerfEventIoc::from_u32(cmd).ok_or(SystemError::EINVAL)?;
        info!("perf_event_ioctl: request: {:?}, arg: {}", req, data);
        match req {
            PerfEventIoc::Enable => {
                self.core.event.enable()?;
                Ok(0)
            }
            PerfEventIoc::Disable => {
                self.core.event.disable()?;
                Ok(0)
            }
            PerfEventIoc::Reset => {
                self.core.event.reset()?;
                Ok(0)
            }
            PerfEventIoc::SetBpf => {
                info!("perf_event_ioctl: PERF_EVENT_IOC_SET_BPF, arg: {}", data);
                let bpf_prog_fd = data;
                let fd_table = ProcessManager::current_pcb().fd_table();
                let file = fd_table
                    .read()
                    .get_file_by_fd(bpf_prog_fd as _)
                    .ok_or(SystemError::EBADF)?;
                self.core.event.set_bpf_prog(file)?;
                Ok(0)
            }
        }
    }

    fn fs(&self) -> Arc<dyn FileSystem> {
        PERF_FS.clone()
    }

    fn as_any_ref(&self) -> &dyn Any {
        self
    }

    fn list(&self) -> Result<Vec<String>> {
        Err(SystemError::ENOSYS)
    }

    fn page_cache(&self) -> Option<Arc<PageCache>> {
        self.core.event.page_cache()
    }

    fn as_pollable_inode(&self) -> Result<&dyn PollableInode> {
        Ok(self)
    }

    fn absolute_path(&self) -> core::result::Result<String, SystemError> {
        Ok(anon_inode_path("[perf_event]"))
    }
}

impl PollableInode for PerfEventInode {
    fn poll(&self, _private_data: &FilePrivateData) -> Result<usize> {
        self.do_poll()
    }

    fn add_epitem(&self, epitem: Arc<EPollItem>, _private_data: &FilePrivateData) -> Result<()> {
        self.epitems.add(epitem);
        Ok(())
    }

    fn remove_epitem(
        &self,
        epitem: &Arc<EPollItem>,
        _private_data: &FilePrivateData,
    ) -> Result<()> {
        self.epitems.remove(epitem)
    }
}

lazy_static! {
    static ref PERF_FS: Arc<PerfFakeFs> = Arc::new(PerfFakeFs);
}

/// Perf keeps a specialised page-fault policy for mmap buffers. It shares
/// anon_inodefs' observable metadata, but not its generic fault operations.
#[derive(Debug)]
struct PerfFakeFs;

impl FileSystem for PerfFakeFs {
    fn vma_open(&self, file: &Arc<File>, _region: VirtRegion, _flags: VmFlags) -> VmaOpenRollback {
        if let Some(inode) = file.inode().as_any_ref().downcast_ref::<PerfEventInode>() {
            inode.core.event.mapping_opened();
            VmaOpenRollback::Close
        } else {
            VmaOpenRollback::NotRequired
        }
    }

    fn vma_close(&self, file: &Arc<File>, _region: VirtRegion, _flags: VmFlags) {
        if let Some(inode) = file.inode().as_any_ref().downcast_ref::<PerfEventInode>() {
            if inode.core.event.mapping_closed() {
                // Recheck readiness outside the data lock in case of a remap.
                let _ = inode.epoll_callback();
            }
        }
    }

    fn page_cache_writeback_domain(
        &self,
    ) -> Option<&Arc<crate::filesystem::page_cache::PageCacheWritebackDomain>> {
        None
    }

    fn root_inode(&self) -> Arc<dyn IndexNode> {
        AnonInodeFs::instance().root_inode()
    }

    fn info(&self) -> FsInfo {
        AnonInodeFs::instance().info()
    }

    fn as_any_ref(&self) -> &dyn Any {
        self
    }

    fn name(&self) -> &str {
        "anon_inode"
    }

    fn super_block(&self) -> SuperBlock {
        AnonInodeFs::instance().super_block()
    }
    unsafe fn fault(&self, pfm: &mut PageFaultMessage) -> VmFaultReason {
        let inode_ref = {
            let vma = pfm.vma();
            let guard = vma.lock();
            let file = guard.vm_file().expect("perf VMA has no file");
            file.inode()
        };
        let Some(inode) = inode_ref.downcast_ref::<PerfEventInode>() else {
            return VmFaultReason::VM_FAULT_SIGBUS;
        };
        let stable_size = inode.mmap_size();
        PageFaultHandler::filemap_fault_with_stable_size(pfm, stable_size)
    }

    unsafe fn page_mkwrite(&self, _pfm: &mut PageFaultMessage) -> VmFaultReason {
        VmFaultReason::empty()
    }

    unsafe fn map_pages(
        &self,
        pfm: &mut PageFaultMessage,
        start_pgoff: usize,
        end_pgoff: usize,
    ) -> VmFaultReason {
        PageFaultHandler::filemap_map_pages(pfm, start_pgoff, end_pgoff)
    }
}

pub fn perf_event_open(
    attr: &perf_event_attr,
    pid: i32,
    cpu: i32,
    group_fd: i32,
    flags: usize,
) -> Result<usize> {
    // Linux validates perfmon capability before dereferencing dynamic probe
    // names. Besides matching errno precedence, this prevents an unauthorized
    // caller from forcing an arbitrary user-memory scan through config1.
    if (attr.type_ == PERF_TYPE_KPROBE || attr.type_ == PERF_TYPE_UPROBE)
        && !crate::process::cred::perfmon_capable()
    {
        return Err(SystemError::EACCES);
    }
    let args = PerfProbeArgs::try_from(attr, pid, cpu, group_fd, flags)?;
    #[cfg(target_arch = "x86_64")]
    if args.type_ == PERF_TYPE_UPROBE {
        uprobe::validate_perf_event_attr(attr)?;
    }
    if args.type_ == PERF_TYPE_KPROBE || args.type_ == PERF_TYPE_UPROBE {
        let unsupported = PerfEventOpenFlags::PERF_FLAG_FD_NO_GROUP
            | PerfEventOpenFlags::PERF_FLAG_FD_OUTPUT
            | PerfEventOpenFlags::PERF_FLAG_PID_CGROUP;
        if args.group_fd != -1 || args.flags.intersects(unsupported) {
            return Err(SystemError::EOPNOTSUPP_OR_ENOTSUP);
        }
    }
    log::info!("perf_event_process: {:#?}", args);
    let file_mode = if args
        .flags
        .contains(PerfEventOpenFlags::PERF_FLAG_FD_CLOEXEC)
    {
        FileFlags::O_RDWR | FileFlags::O_CLOEXEC
    } else {
        FileFlags::O_RDWR
    };
    let cloexec = file_mode.contains(FileFlags::O_CLOEXEC);
    let storage = crate::filesystem::vfs::file::PreparedFile::new_recovering()?;

    let event: Box<dyn PerfEventOps> = match args.type_ {
        // Dynamic software PMUs are routed solely by their sysfs-advertised
        // type. Probe names and paths are data, never dispatch metadata.
        PERF_TYPE_KPROBE => {
            let kprobe_event = kprobe::perf_event_open_kprobe(args)?;
            Box::new(kprobe_event)
        }
        PERF_TYPE_UPROBE => {
            #[cfg(target_arch = "x86_64")]
            {
                let uprobe_event = uprobe::perf_event_open_uprobe(args)?;
                Box::new(uprobe_event)
            }
            #[cfg(not(target_arch = "x86_64"))]
            {
                return Err(SystemError::ENOSYS);
            }
        }
        ty if ty == perf_type_id::PERF_TYPE_SOFTWARE as u32 => {
            // For bpf prog output
            assert_eq!(
                args.config,
                PerfProbeConfig::PerfSwIds(perf_sw_ids::PERF_COUNT_SW_BPF_OUTPUT)
            );
            assert_eq!(
                args.sample_type,
                Some(perf_event_sample_format::PERF_SAMPLE_RAW)
            );
            let bpf_event = bpf::perf_event_open_bpf(args);
            Box::new(bpf_event)
        }
        ty if ty == perf_type_id::PERF_TYPE_TRACEPOINT as u32 => {
            let tracepoint_event = tracepoint::perf_event_open_tracepoint(args)?;
            Box::new(tracepoint_event)
        }
        _ => return Err(SystemError::ENOENT),
    };

    let page_cache = event.page_cache();
    let perf_event = Arc::new(PerfEventInode::new(event));
    if let Some(cache) = page_cache {
        cache.set_inode(Arc::downgrade(&(perf_event.clone() as _)))?;
    }
    let file = File::new_prepared_recovering(perf_event, file_mode, storage)?;
    let current = ProcessManager::current_pcb();
    let fd_table = current.fd_table();
    let file = Arc::try_new(file).map_err(|_| SystemError::ENOMEM)?;
    let fd = File::recover_io(|| {
        fd_table.alloc_fd_arc(
            file.clone(),
            cloexec,
            current.nofile_soft_limit(),
            &crate::cgroup::memory::object_for_task(&current),
        )
    })
    .map(|x| x as usize)?;
    Ok(fd)
}

pub fn perf_event_output(_ctx: *mut c_void, fd: usize, _flags: u32, data: &[u8]) -> Result<()> {
    let file = get_perf_event_file(fd)?;
    let bpf_event_file = file.deref().deref();
    let bpf_event_file = bpf_event_file
        .deref()
        .ref_any()
        .downcast_ref::<BpfPerfEvent>()
        .ok_or(SystemError::EINVAL)?;
    bpf_event_file.write_event(data)?;
    file.epoll_callback()?;
    Ok(())
}

fn get_perf_event_file(fd: usize) -> Result<Arc<PerfEventInode>> {
    let fd_table = ProcessManager::current_pcb().fd_table();
    let file = fd_table
        .read()
        .get_file_by_fd(fd as _)
        .ok_or(SystemError::EBADF)?;
    let event = file
        .inode()
        .downcast_arc::<PerfEventInode>()
        .ok_or(SystemError::EINVAL)?;
    Ok(event)
}
