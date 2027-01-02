use crate::filesystem::vfs::file::FileMode;
use crate::filesystem::vfs::OpenFileBehavior;
#[cfg(feature = "ebpf")]
mod bpf;
#[cfg(feature = "ebpf")]
mod ebpf;
#[cfg(feature = "ebpf")]
use ebpf::{BasicPerfEbpfCallBack, TraceEventKind};
#[cfg(target_arch = "x86_64")]
mod entry_probe;
#[cfg(not(target_arch = "x86_64"))]
mod kprobe;
#[cfg(all(target_arch = "x86_64", feature = "ebpf"))]
pub(crate) use entry_probe::syscall_entry;
pub(crate) mod release;
mod sys_perf_event_open;
mod tracepoint;
pub(crate) use tracepoint::detach_task_tracepoints;
#[cfg(target_arch = "x86_64")]
mod uprobe;
mod util;

pub(crate) use util::{PERF_TYPE_KPROBE, PERF_TYPE_UPROBE};

use crate::filesystem::anon_inode::{anon_inode_metadata, anon_inode_path, AnonInodeFs};
use crate::filesystem::epoll::event_poll::{EPollItemList, EventPoll};
use crate::filesystem::epoll::{EPollEventType, EPollItem};
use crate::filesystem::page_cache::PageCache;
use crate::filesystem::vfs::file::{File, FileFlags};
use crate::filesystem::vfs::InodeMode;
use crate::filesystem::vfs::{
    FilePrivateData, FileSystem, FsInfo, IndexNode, Metadata, PollableInode, SuperBlock,
    VmaOpenRollback,
};
use crate::include::bindings::linux_bpf::{perf_event_attr, perf_type_id};
#[cfg(feature = "ebpf")]
use crate::libs::casting::DowncastArc;
use crate::libs::mutex::MutexGuard;
#[cfg(feature = "ebpf")]
use crate::mm::allocation::MemoryAllocationError;
use crate::mm::fault::{PageFaultHandler, PageFaultMessage};
use crate::mm::VmFaultReason;
use crate::mm::{VirtRegion, VmFlags};
use crate::perf::util::{PerfEventIoc, PerfEventOpenFlags, PerfProbeArgs};
use crate::process::ProcessManager;
#[cfg(feature = "ebpf")]
use crate::{
    include::bindings::linux_bpf::{perf_event_sample_format, perf_sw_ids},
    perf::{bpf::BpfPerfEvent, util::PerfProbeConfig},
};
use alloc::boxed::Box;
use alloc::string::String;
use alloc::sync::Arc;
use alloc::vec::Vec;
use core::any::Any;
use core::fmt::Debug;
use core::ops::Deref;
use core::sync::atomic::AtomicI32;
use intertrait::{CastFrom, CastFromSync};
use num_traits::FromPrimitive;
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
    #[cfg(feature = "ebpf")]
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
    fn rw_hint(&self, set: Option<u8>) -> Option<u8> {
        Some(crate::filesystem::anon_inode::rw_hint(set))
    }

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
        _arg: usize,
        _private_data: MutexGuard<FilePrivateData>,
    ) -> core::result::Result<usize, crate::mm::allocation::MemoryAllocationError> {
        let req = PerfEventIoc::from_u32(cmd).ok_or(SystemError::EINVAL)?;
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
            #[cfg(not(feature = "ebpf"))]
            PerfEventIoc::SetBpf => Err(SystemError::EOPNOTSUPP_OR_ENOTSUP.into()),
            #[cfg(feature = "ebpf")]
            PerfEventIoc::SetBpf => {
                let bpf_prog_fd = _arg;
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

/// Linux kernel/events/core.c uses a global signed int, sampled at open.
pub(crate) static PERF_EVENT_PARANOID: AtomicI32 = AtomicI32::new(2);

pub fn perf_event_open(
    attr: &perf_event_attr,
    pid: i32,
    cpu: i32,
    group_fd: i32,
    flags: usize,
) -> Result<usize> {
    let static_event = attr.type_ == perf_type_id::PERF_TYPE_TRACEPOINT as u32;
    let tracing = static_event || matches!(attr.type_, PERF_TYPE_KPROBE | PERF_TYPE_UPROBE);
    let restricted = tracing && !crate::process::cred::perfmon_capable();
    let access = if restricted {
        // Dynamic probe names and user paths require monitoring privilege.
        if !static_event {
            return Err(SystemError::EACCES);
        }
        tracepoint::check_counter_access(attr, pid)?
    } else {
        tracepoint::CounterAccess::Privileged
    };
    let args = PerfProbeArgs::try_from(attr, pid, cpu, group_fd, flags)?;
    #[cfg(target_arch = "x86_64")]
    if args.type_ == PERF_TYPE_UPROBE {
        uprobe::validate_perf_event_attr(attr)?;
    }
    if tracing {
        let unsupported = PerfEventOpenFlags::PERF_FLAG_FD_NO_GROUP
            | PerfEventOpenFlags::PERF_FLAG_FD_OUTPUT
            | PerfEventOpenFlags::PERF_FLAG_PID_CGROUP;
        if args.group_fd != -1 || args.flags.intersects(unsupported) {
            return Err(SystemError::EOPNOTSUPP_OR_ENOTSUP);
        }
    }
    // Only a plain counter has a supported unprivileged read format.
    if restricted && !args.scalar_tracepoint {
        return Err(SystemError::EOPNOTSUPP_OR_ENOTSUP);
    }
    let target = if static_event {
        args.validate_probe_scope()?;
        tracepoint::resolve_task(pid)?
    } else {
        None
    };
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

    let start_counting = args.scalar_tracepoint && !args.disabled;
    let event: Box<dyn PerfEventOps> = match args.type_ {
        // Dynamic software PMUs are routed solely by their sysfs-advertised
        // type. Probe names and paths are data, never dispatch metadata.
        PERF_TYPE_KPROBE => {
            #[cfg(target_arch = "x86_64")]
            let kprobe_event = entry_probe::open(args)?;
            #[cfg(not(target_arch = "x86_64"))]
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
        #[cfg(feature = "ebpf")]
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
            let tracepoint_event =
                tracepoint::perf_event_open_tracepoint(args, target.as_ref(), access)?;
            Box::new(tracepoint_event)
        }
        _ => return Err(SystemError::ENOENT),
    };

    let page_cache = event.page_cache();
    let perf_event = Arc::new(PerfEventInode::new(event));
    if let Some(cache) = page_cache {
        cache.set_inode(Arc::downgrade(&(perf_event.clone() as _)))?;
    }
    let file = File::new_prepared_recovering(perf_event.clone(), file_mode, storage)?;
    let current = ProcessManager::current_pcb();
    let fd_table = current.fd_table();
    let file = Arc::try_new(file).map_err(|_| SystemError::ENOMEM)?;
    // Prepare the unpublished file before taking the target lock.
    // Serialize a foreign task's credential check and counter installation
    // with exec. Keep the same task identity even if the numeric TID is reused.
    let checked_target = target.as_ref().filter(|_| restricted && pid > 0);
    let exec_guard = target.as_ref().map(|task| task.exec_update_read());
    if let Some(task) = checked_target {
        if !current.has_permission_to_trace(
            task,
            crate::process::ptrace::PtraceAccessCreds::RealCreds,
            &ProcessManager::current_cred(),
        ) {
            return Err(SystemError::EACCES);
        }
    }
    if let Some(task) = &target {
        tracepoint::track(task, &perf_event.core)?;
    }
    if start_counting {
        // File now owns final-close cleanup, including rollback on fd allocation failure.
        perf_event.enable()?;
    }
    drop(exec_guard);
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

#[cfg(feature = "ebpf")]
impl PerfEventInode {
    /// Resolve the fd in the updating task, before taking the map lock.
    pub(crate) fn output_file(fd: i32) -> Result<Arc<File>> {
        let file = ProcessManager::current_pcb()
            .fd_table()
            .get_file_by_fd(fd)
            .filter(|file| !file.mode().contains(FileMode::FMODE_PATH))
            .ok_or(SystemError::EBADF)?;
        let event = file
            .inode()
            .downcast_arc::<Self>()
            .ok_or(SystemError::EBADF)?;
        // Only software BPF output events are supported. Probe events can
        // own the program that references this array and form a cycle.
        let output = event
            .core
            .event
            .as_ref()
            .ref_any()
            .downcast_ref::<BpfPerfEvent>()
            .ok_or(SystemError::EOPNOTSUPP_OR_ENOTSUP)?;
        // Linux perf_event_read_local cannot read inherited events atomically.
        if output.inherit {
            return Err(SystemError::EOPNOTSUPP_OR_ENOTSUP);
        }
        Ok(file)
    }

    pub(crate) fn output(&self, data: &[u8]) -> Result<()> {
        self.core
            .event
            .as_ref()
            .ref_any()
            .downcast_ref::<BpfPerfEvent>()
            .ok_or(SystemError::EINVAL)?
            .write_event(data)?;
        self.epoll_callback()
    }
}
