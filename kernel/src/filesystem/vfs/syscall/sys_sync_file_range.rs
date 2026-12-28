//! sync_file_range 系统调用实现。
//!
//! 语义参考 Linux 6.6.21 `fs/sync.c`：该调用只控制文件数据页写回，
//! 不同步文件元数据，也不改变文件当前位置。

use alloc::string::ToString;
use alloc::vec::Vec;

use system_error::SystemError;

use crate::arch::{interrupt::TrapFrame, syscall::nr::SYS_SYNC_FILE_RANGE, MMArch};
use crate::filesystem::vfs::{
    file::{File, FileMode},
    FileType,
};
use crate::mm::MemoryManagementArch;
use crate::process::ProcessManager;
use crate::syscall::table::{FormattedSyscallParam, Syscall};

bitflags::bitflags! {
    struct SyncFileRangeFlags: u32 {
        const WAIT_BEFORE = 1;
        const WRITE = 2;
        const WAIT_AFTER = 4;
    }
}

pub struct SysSyncFileRangeHandle;

impl Syscall for SysSyncFileRangeHandle {
    fn num_args(&self) -> usize {
        4
    }

    fn handle(&self, args: &[usize], _frame: &mut TrapFrame) -> Result<usize, SystemError> {
        let fd = args[0] as i32;
        let offset = args[1] as i64;
        let nbytes = args[2] as i64;
        let raw_flags = args[3] as u32;

        do_sync_file_range(fd, offset, nbytes, raw_flags)?;
        Ok(0)
    }

    fn entry_format(&self, args: &[usize]) -> Vec<FormattedSyscallParam> {
        vec![
            FormattedSyscallParam::new("fd", (args[0] as i32).to_string()),
            FormattedSyscallParam::new("offset", (args[1] as i64).to_string()),
            FormattedSyscallParam::new("nbytes", (args[2] as i64).to_string()),
            FormattedSyscallParam::new("flags", format!("{:#x}", args[3] as u32)),
        ]
    }
}

fn do_sync_file_range(
    fd: i32,
    offset: i64,
    nbytes: i64,
    raw_flags: u32,
) -> Result<(), SystemError> {
    let file = {
        let binding = ProcessManager::current_pcb().fd_table();
        let fd_table_guard = binding.read();
        fd_table_guard
            .get_file_by_fd(fd)
            .ok_or(SystemError::EBADF)?
    };

    if file.mode().contains(FileMode::FMODE_PATH) {
        return Err(SystemError::EBADF);
    }

    let flags = SyncFileRangeFlags::from_bits(raw_flags).ok_or(SystemError::EINVAL)?;

    let endbyte = offset.checked_add(nbytes).ok_or(SystemError::EINVAL)?;
    if offset < 0 || endbyte < 0 || endbyte < offset {
        return Err(SystemError::EINVAL);
    }

    sync_file_range(&file, offset as usize, nbytes as usize, flags)
}

fn sync_file_range(
    file: &File,
    offset: usize,
    nbytes: usize,
    flags: SyncFileRangeFlags,
) -> Result<(), SystemError> {
    let inode = file.inode();
    let file_type = inode.metadata()?.file_type;
    if !matches!(
        file_type,
        FileType::File | FileType::BlockDevice | FileType::Dir | FileType::SymLink
    ) {
        return Err(SystemError::ESPIPE);
    }

    let endbyte = if nbytes == 0 {
        usize::MAX
    } else {
        offset.checked_add(nbytes).ok_or(SystemError::EINVAL)? - 1
    };
    let start_index = offset >> MMArch::PAGE_SHIFT;
    let end_index = endbyte >> MMArch::PAGE_SHIFT;

    let Some(page_cache) = inode.page_cache() else {
        return Ok(());
    };
    let manager = page_cache.manager();

    // WRITE-only remains asynchronous. Waiting ranges must push accepted
    // filesystem metadata before their first PageCache completion wait.
    let mut run = || {
        if flags.contains(SyncFileRangeFlags::WAIT_BEFORE) {
            manager.wait_writeback_range(start_index, end_index)?;
            file.check_and_advance_wb_error(&page_cache)?;
        }
        let mut writeback = None;
        if flags.contains(SyncFileRangeFlags::WRITE) {
            // This freezes the dirty generation visible to this invocation and
            // schedules its writeback.  It deliberately does not synchronously
            // drain later redirties: Linux uses WB_SYNC_ALL only for the complete
            // WRITE|WAIT_BEFORE|WAIT_AFTER combination, not every WRITE|WAIT_AFTER.
            writeback = Some(manager.start_writeback_range(start_index, end_index)?);
        }
        if flags.contains(SyncFileRangeFlags::WAIT_BEFORE) {
            if let Some(writeback) = writeback.as_ref() {
                // Linux defines WAIT_BEFORE|WRITE as a start-write-for-data-
                // integrity operation: every generation frozen by this call must
                // have returned from its backend writeout-start path. This does
                // not add a separate wait for already-published Writeback I/O,
                // although a Legacy write_pages() may itself be synchronous. A
                // delayed-allocation head may defer mapping, so do not confuse
                // merely scheduling a worker with this boundary.
                writeback.wait_for_submission()?;
                // A deferred ticket can fail while this call waits for its frozen
                // generation to reach writeout. Its callback records the same
                // terminal errseq as normal writeback completion, so this
                // start-write boundary must report it rather than returning a
                // false successful WAIT_BEFORE|WRITE.
                file.check_and_advance_wb_error(&page_cache)?;
            }
        }
        if flags.contains(SyncFileRangeFlags::WAIT_AFTER) {
            if let Some(writeback) = writeback.as_ref() {
                // A deferred token returns a claimed page to Dirty while its
                // producer runs.  Wait for the frozen generation to be submitted
                // (including its ticket-driven retries) before the ordinary
                // writeback wait; otherwise a transiently empty Writeback set
                // would let WAIT_AFTER return too early.
                writeback.wait_for_completion()?;
            } else {
                manager.wait_writeback_range(start_index, end_index)?;
            }
        }
        if flags.contains(SyncFileRangeFlags::WAIT_AFTER) {
            file.check_and_advance_wb_error(&page_cache)?;
        }

        Ok(())
    };
    if flags.intersects(SyncFileRangeFlags::WAIT_BEFORE | SyncFileRangeFlags::WAIT_AFTER) {
        inode.fs().with_sync_writeback(&mut run)
    } else {
        run()
    }
}

syscall_table_macros::declare_syscall!(SYS_SYNC_FILE_RANGE, SysSyncFileRangeHandle);
