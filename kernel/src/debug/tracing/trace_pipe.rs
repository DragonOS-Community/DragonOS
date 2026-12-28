use crate::exception::tasklet::{tasklet_schedule, Tasklet};
use crate::filesystem::epoll::{
    event_poll::{EPollItemList, EventPoll},
    EPollEventType, EPollItem,
};
use crate::filesystem::kernfs::callback::{KernCallbackData, KernFSCallback, KernFilePrivateData};
use crate::filesystem::kernfs::{KernFSInodeArgs, KernInodeType};
use crate::filesystem::vfs::PollStatus;
use crate::filesystem::vfs::{
    file::{FileFlags, FilePrivateData},
    PollableInode,
};
use crate::libs::mutex::Mutex;
use crate::libs::wait_queue::WaitQueue;
use crate::mm::MemoryManagementArch;
use crate::tracepoint::{TraceCmdLineCache, TraceEntryParser};
use alloc::string::String;
use alloc::sync::Arc;
use core::sync::atomic::{AtomicUsize, Ordering};
use system_error::SystemError;

#[derive(Debug)]
pub struct TraceCallBack;

impl KernFSCallback for TraceCallBack {
    fn open(&self, mut data: KernCallbackData) -> Result<(), SystemError> {
        let pri_data = data.file_private_data_mut();
        let snapshot = super::TRACE_RAW_PIPE.lock().snapshot();
        pri_data.replace(KernFilePrivateData::TracePipe(snapshot));
        Ok(())
    }

    fn read(
        &self,
        data: KernCallbackData,
        buf: &mut [u8],
        offset: usize,
    ) -> Result<usize, SystemError> {
        if buf.is_empty() {
            return Ok(0);
        }

        let mut private_data = data.into_file_private_data();
        let FilePrivateData::Kernfs(state) = &mut *private_data else {
            return Err(SystemError::EINVAL);
        };
        if let Some(KernFilePrivateData::TracePipe(snapshot)) = state {
            let tracepoints = super::events::tracing_events_manager().tracepoint_map();
            let cmdlines = TraceCmdLineCache::try_copy(&super::TRACE_CMDLINE_CACHE)?;
            let text = snapshot.format_text(tracepoints, &cmdlines)?;
            *state = Some(KernFilePrivateData::DebugTextSnapshot(text));
        }

        let Some(KernFilePrivateData::DebugTextSnapshot(text)) = state else {
            return Err(SystemError::EINVAL);
        };
        let remaining = text.as_bytes().get(offset..).unwrap_or_default();
        let len = buf.len().min(remaining.len());
        buf[..len].copy_from_slice(&remaining[..len]);
        Ok(len)
    }

    fn write(
        &self,
        _data: KernCallbackData,
        buf: &[u8],
        _offset: usize,
    ) -> Result<usize, SystemError> {
        if buf.len() == 1 {
            let mut trace_raw_pipe = super::TRACE_RAW_PIPE.lock();
            trace_raw_pipe.clear();
        }
        Ok(buf.len())
    }

    fn poll(&self, _data: KernCallbackData) -> Result<PollStatus, SystemError> {
        Ok(PollStatus::READ)
    }
}

pub fn kernel_inode_provider_trace() -> KernFSInodeArgs {
    KernFSInodeArgs {
        mode: super::TRACE_MODE_WRITE,
        callback: Some(&TraceCallBack),
        inode_type: KernInodeType::File,
        size: Some(4096),
        private_data: None,
    }
}

static READERS: WaitQueue = WaitQueue::default();
static WATCHERS: EPollItemList = EPollItemList::new();
static WATCHER_COUNT: AtomicUsize = AtomicUsize::new(0);
static NOTIFY: spin::Once<Arc<Tasklet>> = spin::Once::new();

fn readable_events() -> EPollEventType {
    EPollEventType::EPOLLIN | EPollEventType::EPOLLRDNORM
}

// Tracepoints may fire inside unrelated critical sections. Prepare the
// deferred wakeup on the reader side before checking for a missed event.
fn prepare_notification() -> Result<(), SystemError> {
    NOTIFY
        .try_call_once(|| {
            // The notification is shared by all opens for the kernel lifetime.
            let owner = crate::cgroup::cgroup_root_node().effective_memory_generation();
            Tasklet::try_new_for(
                |_, _| {
                    READERS.wakeup_all(None);
                    let _ = EventPoll::wakeup_epoll(&WATCHERS, readable_events());
                },
                0,
                None,
                &owner.object_account,
            )
        })
        .map_err(|_| SystemError::ENOMEM)?;
    Ok(())
}

pub(super) fn notify_readers() {
    if let Some(tasklet) = NOTIFY.get() {
        // Registration precedes the readiness recheck under TRACE_RAW_PIPE.
        // Either that check sees this record, or our push acquired the
        // same lock after registration and must observe the waiter.
        if !READERS.is_empty() || WATCHER_COUNT.load(Ordering::Acquire) != 0 {
            tasklet_schedule(tasklet);
        }
    }
}

#[derive(Debug, Default)]
struct Cursor {
    line: String,
    offset: usize,
}

#[derive(Debug)]
pub struct TraceReader {
    cursor: Mutex<Cursor>,
}

impl TraceReader {
    fn readable(&self) -> bool {
        let cursor = self.cursor.lock();
        cursor.offset < cursor.line.len() || !super::TRACE_RAW_PIPE.lock().is_empty()
    }

    fn read(&self, buf: &mut [u8], nonblocking: bool) -> Result<usize, SystemError> {
        if buf.is_empty() {
            return Ok(0);
        }
        let limit = buf.len().min(crate::arch::MMArch::PAGE_SIZE - 1);
        let mut copied = 0;
        loop {
            let mut cursor = self.cursor.lock();
            // Like tracing_read_pipe, return an existing tail before
            // consuming any more entries from the shared ring.
            let drain_tail = !cursor.line.is_empty();
            while copied < limit {
                if cursor.line.is_empty() {
                    // Transfer ownership under the queue lock, format after releasing it.
                    let record = super::TRACE_RAW_PIPE.lock().pop();
                    let Some(record) = record else { break };
                    cursor.line = TraceEntryParser::parse(
                        super::events::tracing_events_manager().tracepoint_map(),
                        |pid| super::TRACE_CMDLINE_CACHE.lock().lookup(pid).copied(),
                        &record,
                    );
                    cursor.offset = 0;
                }
                let remaining = &cursor.line.as_bytes()[cursor.offset..];
                let n = remaining.len().min(limit - copied);
                buf[copied..copied + n].copy_from_slice(&remaining[..n]);
                cursor.offset += n;
                copied += n;
                if cursor.offset == cursor.line.len() {
                    *cursor = Cursor::default();
                    if drain_tail {
                        break;
                    }
                }
            }
            if copied != 0 {
                return Ok(copied);
            }
            if nonblocking {
                return Err(SystemError::EAGAIN_OR_EWOULDBLOCK);
            }
            drop(cursor);
            prepare_notification()?;
            READERS.wait_until_interruptible(|| self.readable().then_some(()))?;
        }
    }
}

#[derive(Debug)]
pub struct TracePipeCallBack;

impl KernFSCallback for TracePipeCallBack {
    fn open(&self, mut data: KernCallbackData) -> Result<(), SystemError> {
        let flags = data.open_flags;
        let reader = Arc::try_new(TraceReader {
            cursor: Mutex::new(Cursor::default()),
        })
        .map_err(|_| SystemError::ENOMEM)?;
        data.file_private_data_mut()
            .replace(KernFilePrivateData::TraceStream { reader, flags });
        Ok(())
    }

    fn read(
        &self,
        data: KernCallbackData,
        buf: &mut [u8],
        _offset: usize,
    ) -> Result<usize, SystemError> {
        let Some(KernFilePrivateData::TraceStream { reader, flags }) = data.file_private_data()
        else {
            return Err(SystemError::EINVAL);
        };
        let reader = reader.clone();
        let nonblocking = flags.contains(FileFlags::O_NONBLOCK);
        drop(data);
        reader.read(buf, nonblocking)
    }

    fn write(
        &self,
        _data: KernCallbackData,
        _buf: &[u8],
        _offset: usize,
    ) -> Result<usize, SystemError> {
        Err(SystemError::EPERM)
    }

    fn poll(&self, data: KernCallbackData) -> Result<PollStatus, SystemError> {
        let Some(KernFilePrivateData::TraceStream { reader, .. }) = data.file_private_data() else {
            return Err(SystemError::EINVAL);
        };
        Ok(if reader.readable() {
            PollStatus::READ
        } else {
            PollStatus::empty()
        })
    }

    fn pollable_stream(&self) -> Option<&dyn PollableInode> {
        Some(self)
    }
}

impl PollableInode for TracePipeCallBack {
    fn poll(&self, data: &FilePrivateData) -> Result<usize, SystemError> {
        let FilePrivateData::Kernfs(Some(KernFilePrivateData::TraceStream { reader, .. })) = data
        else {
            return Err(SystemError::EINVAL);
        };
        Ok(if reader.readable() {
            readable_events().bits() as usize
        } else {
            0
        })
    }

    fn add_epitem(&self, item: Arc<EPollItem>, _data: &FilePrivateData) -> Result<(), SystemError> {
        prepare_notification()?;
        WATCHERS.add(item);
        WATCHER_COUNT.fetch_add(1, Ordering::Release);
        Ok(())
    }

    fn remove_epitem(
        &self,
        item: &Arc<EPollItem>,
        _data: &FilePrivateData,
    ) -> Result<(), SystemError> {
        WATCHERS.remove(item)?;
        WATCHER_COUNT.fetch_sub(1, Ordering::Release);
        Ok(())
    }
}

#[derive(Debug)]
pub struct SavedCmdlinesSizeCallBack;

impl KernFSCallback for SavedCmdlinesSizeCallBack {
    fn open(&self, _data: KernCallbackData) -> Result<(), SystemError> {
        Ok(())
    }

    fn read(
        &self,
        _data: KernCallbackData,
        buf: &mut [u8],
        offset: usize,
    ) -> Result<usize, SystemError> {
        let max_record = super::TRACE_CMDLINE_CACHE.lock().max_record();
        let str = format!("{}\n", max_record);
        let str_bytes = str.as_bytes();
        if offset >= str_bytes.len() {
            return Ok(0); // Offset is beyond the length of the string
        }
        let len = buf.len().min(str_bytes.len() - offset);
        buf[..len].copy_from_slice(&str_bytes[offset..offset + len]);
        Ok(len)
    }

    fn write(
        &self,
        _data: KernCallbackData,
        buf: &[u8],
        _offset: usize,
    ) -> Result<usize, SystemError> {
        // Linux bounds saved_cmdlines_size by PID_MAX_DEFAULT.
        const MAX_ENTRIES: usize = 32_768;
        // Match kstrtoul_from_user's bounded input and optional final newline.
        let input = &buf[..buf.len().min(usize::BITS as usize + 2)];
        let input = input.split(|&b| b == 0).next().unwrap_or_default();
        let input = input.strip_suffix(b"\n").unwrap_or(input);
        let max_record = core::str::from_utf8(input)
            .map_err(|_| SystemError::EINVAL)?
            .parse::<usize>()
            .map_err(|err| match err.kind() {
                core::num::IntErrorKind::PosOverflow => SystemError::ERANGE,
                _ => SystemError::EINVAL,
            })?;
        if !(1..=MAX_ENTRIES).contains(&max_record) {
            return Err(SystemError::EINVAL);
        }
        // Swap under the lock and release the previous storage after unlocking.
        let replacement = TraceCmdLineCache::new(max_record);
        let old = core::mem::replace(&mut *super::TRACE_CMDLINE_CACHE.lock(), replacement);
        drop(old);
        Ok(buf.len())
    }

    fn poll(&self, _data: KernCallbackData) -> Result<PollStatus, SystemError> {
        Err(SystemError::ENOSYS)
    }
}

pub fn kernel_inode_provider_saved_cmdlines() -> KernFSInodeArgs {
    KernFSInodeArgs {
        mode: super::TRACE_MODE_READ,
        callback: Some(&SavedCmdlinesSnapshotCallBack),
        inode_type: KernInodeType::File,
        size: Some(4096),
        private_data: None,
    }
}

#[derive(Debug)]
pub struct SavedCmdlinesSnapshotCallBack;

impl KernFSCallback for SavedCmdlinesSnapshotCallBack {
    fn open(&self, mut data: KernCallbackData) -> Result<(), SystemError> {
        let text = TraceCmdLineCache::try_copy(&super::TRACE_CMDLINE_CACHE)?.format_text()?;
        data.file_private_data_mut()
            .replace(KernFilePrivateData::DebugTextSnapshot(text));
        Ok(())
    }

    fn read(
        &self,
        data: KernCallbackData,
        buf: &mut [u8],
        offset: usize,
    ) -> Result<usize, SystemError> {
        let Some(KernFilePrivateData::DebugTextSnapshot(text)) = data.file_private_data() else {
            return Err(SystemError::EINVAL);
        };
        let remaining = text.as_bytes().get(offset..).unwrap_or_default();
        let len = buf.len().min(remaining.len());
        buf[..len].copy_from_slice(&remaining[..len]);
        Ok(len)
    }

    fn write(
        &self,
        _data: KernCallbackData,
        _buf: &[u8],
        _offset: usize,
    ) -> Result<usize, SystemError> {
        Err(SystemError::EPERM)
    }

    fn poll(&self, _data: KernCallbackData) -> Result<PollStatus, SystemError> {
        Err(SystemError::ENOSYS)
    }
}
