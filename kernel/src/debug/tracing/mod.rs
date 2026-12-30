mod events;
pub mod trace_pipe;

use crate::debug::sysfs::debugfs_kobj;
use crate::driver::base::kobject::KObject;
use crate::filesystem::kernfs::callback::{KernCallbackData, KernFSCallback, KernInodePrivateData};
use crate::filesystem::kernfs::KernFSInode;
use crate::filesystem::vfs::InodeMode;
use crate::filesystem::vfs::PollStatus;
use crate::libs::spinlock::SpinLock;
use crate::tracepoint::{TraceCmdLineCache, TracePointInfo, TraceStamp};
use alloc::string::ToString;
use alloc::sync::Arc;
use system_error::SystemError;

pub use events::tracing_events_manager;

// Match tracefs defaults for both eager and lazy kernfs nodes.
const TRACE_MODE_READ: InodeMode = InodeMode::from_bits_truncate(0o440);
const TRACE_MODE_WRITE: InodeMode = InodeMode::from_bits_truncate(0o640);

/// Match decimal kstrtoul_from_user: sign, binary-width digits and newline.
fn parse_trace_ulong(buf: &[u8]) -> Result<usize, SystemError> {
    let input = &buf[..buf.len().min(usize::BITS as usize + 2)];
    let input = input.split(|&b| b == 0).next().unwrap_or_default();
    let input = input.strip_suffix(b"\n").unwrap_or(input);
    let digits = input.strip_prefix(b"+").unwrap_or(input);
    if digits.is_empty() {
        return Err(SystemError::EINVAL);
    }

    let mut value = 0usize;
    for &byte in digits {
        if !byte.is_ascii_digit() {
            return Err(SystemError::EINVAL);
        }
        value = value
            .checked_mul(10)
            .and_then(|n| n.checked_add((byte - b'0') as usize))
            .ok_or(SystemError::ERANGE)?;
    }
    Ok(value)
}

static mut TRACING_ROOT_INODE: Option<Arc<KernFSInode>> = None;

static TRACE_RAW_PIPE: SpinLock<crate::tracepoint::TracePipeRaw> =
    SpinLock::new(crate::tracepoint::TracePipeRaw::new(4096));

static TRACE_CMDLINE_CACHE: SpinLock<TraceCmdLineCache> =
    SpinLock::new(TraceCmdLineCache::new(128));

pub(crate) fn trace_pipe_record(pid: u32, payload: &[u8], stamp: TraceStamp) {
    let process = crate::process::ProcessManager::current_pcb();
    let comm = TraceCmdLineCache::comm(process.basic().name());
    TRACE_CMDLINE_CACHE.lock().insert(pid, comm);

    let payload = payload.to_vec();
    TRACE_RAW_PIPE.lock().push_event(payload, stamp);
    trace_pipe::notify_readers();
}

#[allow(unused)]
fn tracing_root_inode() -> Arc<KernFSInode> {
    unsafe { TRACING_ROOT_INODE.clone().unwrap() }
}

#[derive(Debug)]
pub struct TracingDirCallBack;

impl KernFSCallback for TracingDirCallBack {
    fn open(&self, _data: KernCallbackData) -> Result<(), SystemError> {
        Ok(())
    }

    fn read(
        &self,
        _data: KernCallbackData,
        _buf: &mut [u8],
        _offset: usize,
    ) -> Result<usize, SystemError> {
        Err(SystemError::EISDIR)
    }

    fn write(
        &self,
        _data: KernCallbackData,
        _buf: &[u8],
        _offset: usize,
    ) -> Result<usize, SystemError> {
        Err(SystemError::EISDIR)
    }

    fn poll(&self, _data: KernCallbackData) -> Result<PollStatus, SystemError> {
        Err(SystemError::EISDIR)
    }
}

impl KernInodePrivateData {
    pub fn debugfs_tracepoint(&self) -> Option<&Arc<TracePointInfo>> {
        return match self {
            KernInodePrivateData::DebugFS(tracepoint) => Some(tracepoint),
            _ => None,
        };
    }
}

/// Initialize the debugfs tracing directory
pub fn init_debugfs_tracing() -> Result<(), SystemError> {
    let debugfs = debugfs_kobj();
    let root_dir = debugfs.inode().ok_or(SystemError::ENOENT)?;
    let tracing_root = root_dir.add_dir(
        "tracing".to_string(),
        InodeMode::S_IRWXU,
        None,
        Some(&TracingDirCallBack),
    )?;
    let events_root = tracing_root.add_dir(
        "events".to_string(),
        InodeMode::from_bits_truncate(0o755),
        None,
        Some(&TracingDirCallBack),
    )?;

    tracing_root.add_file_lazy("trace".to_string(), |_, _| {
        Ok(trace_pipe::kernel_inode_provider_trace())
    })?;

    tracing_root.add_file(
        "trace_pipe".to_string(),
        TRACE_MODE_READ,
        Some(4096),
        None,
        Some(&trace_pipe::TracePipeCallBack),
    )?;
    tracing_root.add_file_lazy("saved_cmdlines".to_string(), |_, _| {
        Ok(trace_pipe::kernel_inode_provider_saved_cmdlines())
    })?;
    tracing_root.add_file(
        "saved_cmdlines_size".to_string(),
        TRACE_MODE_WRITE,
        None,
        None,
        Some(&trace_pipe::SavedCmdlinesSizeCallBack),
    )?;

    events::init_events(events_root)?;

    unsafe {
        TRACING_ROOT_INODE = Some(tracing_root);
    }
    Ok(())
}
