use crate::filesystem::kernfs::callback::{KernCallbackData, KernFSCallback, KernFilePrivateData};
use crate::filesystem::kernfs::{KernFSInodeArgs, KernInodeType};
use crate::filesystem::vfs::file::FilePrivateData;
use crate::filesystem::vfs::InodeMode;
use crate::filesystem::vfs::PollStatus;
use crate::libs::wait_queue::WaitQueue;
use crate::tracepoint::{TraceCmdLineCache, TraceEntryParser, TracePipeOps};
use alloc::string::String;
use core::fmt::Debug;
use system_error::SystemError;

fn common_trace_pipe_read(
    trace_buf: &mut dyn TracePipeOps,
    buf: &mut [u8],
) -> Result<usize, SystemError> {
    let manager = super::events::tracing_events_manager();
    let tracepoint_map = manager.tracepoint_map();
    let trace_cmdline_cache = super::TRACE_CMDLINE_CACHE.lock();
    // read real trace data
    let mut copy_len = 0;
    let mut peek_flag = false;
    loop {
        if let Some(record) = trace_buf.peek() {
            let record_str = TraceEntryParser::parse(tracepoint_map, &trace_cmdline_cache, record);
            if copy_len + record_str.len() > buf.len() {
                break; // Buffer is full
            }
            let len = record_str.len();
            buf[copy_len..copy_len + len].copy_from_slice(record_str.as_bytes());
            copy_len += len;
            peek_flag = true;
        }
        if peek_flag {
            trace_buf.pop(); // Remove the record after reading
            peek_flag = false;
        } else {
            break; // No more records to read
        }
    }
    Ok(copy_len)
}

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
        mode: InodeMode::S_IRUGO,
        callback: Some(&TraceCallBack),
        inode_type: KernInodeType::File,
        size: Some(4096),
        private_data: None,
    }
}

static TracePipeCallBackWaitQueue: WaitQueue = WaitQueue::default();

#[derive(Debug)]
pub struct TracePipeCallBack;

impl TracePipeCallBack {
    fn readable(&self) -> bool {
        let trace_raw_pipe = super::TRACE_RAW_PIPE.lock();
        !trace_raw_pipe.is_empty()
    }
}

impl KernFSCallback for TracePipeCallBack {
    fn open(&self, _data: KernCallbackData) -> Result<(), SystemError> {
        Ok(())
    }

    fn read(
        &self,
        data: KernCallbackData,
        buf: &mut [u8],
        _offset: usize,
    ) -> Result<usize, SystemError> {
        drop(data); // We don't need the data here, release the internal lock
        let read_len = loop {
            let mut trace_raw_pipe = super::TRACE_RAW_PIPE.lock();
            let read_len = common_trace_pipe_read(&mut *trace_raw_pipe, buf).unwrap();
            if read_len != 0 {
                break read_len;
            }
            // Release the lock before waiting
            drop(trace_raw_pipe);
            // wait for new data
            wq_wait_event_interruptible!(TracePipeCallBackWaitQueue, self.readable(), {})?;
            // todo!(wq_wait_event_interruptible may has a bug)
        };
        Ok(read_len)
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
        Ok(PollStatus::READ)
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
        let max_record_str = String::from_utf8_lossy(buf);
        let max_record: usize = max_record_str
            .trim()
            .parse()
            .map_err(|_| SystemError::EINVAL)?;
        super::TRACE_CMDLINE_CACHE.lock().set_max_record(max_record);
        Ok(buf.len())
    }

    fn poll(&self, _data: KernCallbackData) -> Result<PollStatus, SystemError> {
        Err(SystemError::ENOSYS)
    }
}

pub fn kernel_inode_provider_saved_cmdlines() -> KernFSInodeArgs {
    KernFSInodeArgs {
        mode: InodeMode::S_IRUGO,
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
        let pri_data = data.file_private_data_mut();
        let snapshot = super::TRACE_CMDLINE_CACHE.lock().snapshot();
        pri_data.replace(KernFilePrivateData::TraceSavedCmdlines(snapshot));
        Ok(())
    }

    fn read(
        &self,
        mut data: KernCallbackData,
        buf: &mut [u8],
        _offset: usize,
    ) -> Result<usize, SystemError> {
        let pri_data = data.file_private_data_mut().as_mut().unwrap();
        let snapshot = pri_data.trace_saved_cmdlines().unwrap();

        let mut copy_len = 0;
        let mut peek_flag = false;
        loop {
            if let Some((pid, cmdline)) = snapshot.peek() {
                let record_str = format!("{} {}\n", pid, String::from_utf8_lossy(cmdline));
                if copy_len + record_str.len() > buf.len() {
                    break;
                }
                let len = record_str.len();
                buf[copy_len..copy_len + len].copy_from_slice(record_str.as_bytes());
                copy_len += len;
                peek_flag = true;
            }
            if peek_flag {
                snapshot.pop(); // Remove the record after reading
                peek_flag = false;
            } else {
                break; // No more records to read
            }
        }
        Ok(copy_len)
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
