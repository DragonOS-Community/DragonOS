//! copy_file_range 系统调用实现
//!
//! 参考: Linux 6.6.21 fs/read_write.c
//! 文档: https://man7.org/linux/man-pages/man2/copy_file_range.2.html

use super::transfer_offset;
use crate::arch::syscall::nr::SYS_COPY_FILE_RANGE;
use crate::filesystem::fsnotify::FsEvent;
use crate::filesystem::vfs::file::{File, FileFlags, FileMode};
use crate::filesystem::vfs::mount::MountFS;
use crate::filesystem::vfs::FileType;
use crate::process::ProcessManager;
use crate::syscall::table::Syscall;
use alloc::sync::Arc;
use alloc::vec;
use alloc::vec::Vec;
use system_error::SystemError;

/// copy_file_range 系统调用处理结构体
pub struct SysCopyFileRangeHandle;

impl Syscall for SysCopyFileRangeHandle {
    fn num_args(&self) -> usize {
        6
    }

    fn handle(
        &self,
        args: &[usize],
        _frame: &mut crate::arch::interrupt::TrapFrame,
    ) -> Result<usize, SystemError> {
        let fd_in = args[0] as i32;
        let off_in_ptr = args[1] as *mut i64;
        let fd_out = args[2] as i32;
        let off_out_ptr = args[3] as *mut i64;
        let len = args[4];
        let flags = args[5] as u32;

        log::trace!(
            "copy_file_range: fd_in={}, off_in_ptr={:?}, fd_out={}, off_out_ptr={:?}, len={}, flags={}",
            fd_in, off_in_ptr, fd_out, off_out_ptr, len, flags
        );

        do_copy_file_range(fd_in, off_in_ptr, fd_out, off_out_ptr, len, flags)
    }

    fn entry_format(&self, args: &[usize]) -> Vec<crate::syscall::table::FormattedSyscallParam> {
        vec![
            crate::syscall::table::FormattedSyscallParam::new(
                "fd_in",
                format!("{}", args[0] as i32),
            ),
            crate::syscall::table::FormattedSyscallParam::new("off_in", format!("{:#x}", args[1])),
            crate::syscall::table::FormattedSyscallParam::new(
                "fd_out",
                format!("{}", args[2] as i32),
            ),
            crate::syscall::table::FormattedSyscallParam::new("off_out", format!("{:#x}", args[3])),
            crate::syscall::table::FormattedSyscallParam::new("len", format!("{:#x}", args[4])),
            crate::syscall::table::FormattedSyscallParam::new("flags", format!("{:#x}", args[5])),
        ]
    }
}

syscall_table_macros::declare_syscall!(SYS_COPY_FILE_RANGE, SysCopyFileRangeHandle);

/// 执行 copy_file_range 系统调用
///
/// # 参数
/// - `fd_in`: 源文件描述符
/// - `off_in_ptr`: 源文件偏移指针（NULL 表示使用文件当前偏移）
/// - `fd_out`: 目标文件描述符
/// - `off_out_ptr`: 目标文件偏移指针（NULL 表示使用文件当前偏移）
/// - `len`: 要拷贝的字节数
/// - `flags`: 标志位（目前必须为 0）
fn do_copy_file_range(
    fd_in: i32,
    off_in_ptr: *mut i64,
    fd_out: i32,
    off_out_ptr: *mut i64,
    len: usize,
    flags: u32,
) -> Result<usize, SystemError> {
    let (in_file, out_file) = ProcessManager::current_pcb()
        .fd_table()
        .get_pair(fd_in, fd_out)
        .ok_or(SystemError::EBADF)?;

    let (mode_in, mode_out) = transfer_offset::modes(&in_file, &out_file)?;
    let input = transfer_offset::read(off_in_ptr)?;
    let output = transfer_offset::read(off_out_ptr)?;
    if flags != 0 {
        return Err(SystemError::EINVAL);
    }
    generic_file_rw_checks(&in_file, &out_file, mode_in, mode_out)?;
    check_copy_filesystem(&in_file, &out_file)?;
    // Linux checks unsigned position + count for wrap before rejecting
    // negative signed offsets. Keep the bit pattern until both checks run.
    let pos_in = input.map(|pos| pos as usize);
    let pos_out = output.map(|pos| pos as usize);
    let copied = copy_file_range_impl(&in_file, pos_in, &out_file, pos_out, len)?;

    if copied > 0 {
        // The transfer is committed. Linux attempts both updates even if
        // the input position cannot be written back.
        let first = transfer_offset::advance(off_in_ptr, pos_in, copied);
        let second = transfer_offset::advance(off_out_ptr, pos_out, copied);
        first.and(second)?;
    }
    Ok(copied)
}

/// 通用文件读写检查（参考 Linux generic_file_rw_checks）
fn generic_file_rw_checks(
    file_in: &Arc<File>,
    file_out: &Arc<File>,
    mode_in: FileMode,
    mode_out: FileMode,
) -> Result<(), SystemError> {
    let input = file_in.file_type();
    let output = file_out.file_type();

    // 不允许拷贝目录
    if input == FileType::Dir || output == FileType::Dir {
        return Err(SystemError::EISDIR);
    }

    // 只支持普通文件
    if input != FileType::File || output != FileType::File {
        return Err(SystemError::EINVAL);
    }

    // 检查源文件读权限
    if !mode_in.contains(FileMode::FMODE_READ) {
        return Err(SystemError::EBADF);
    }

    // 检查目标文件写权限
    if !mode_out.contains(FileMode::FMODE_WRITE) {
        return Err(SystemError::EBADF);
    }

    // 目标文件不能是 O_APPEND 模式
    if file_out.flags().contains(FileFlags::O_APPEND) {
        return Err(SystemError::EBADF);
    }

    Ok(())
}

fn copy_file_range_impl(
    in_file: &Arc<File>,
    pos_in: Option<usize>,
    out_file: &Arc<File>,
    pos_out: Option<usize>,
    len: usize,
) -> Result<usize, SystemError> {
    // Explicit offsets do not participate in the shared-position transaction.
    // Sorting and deduplication also cover two descriptors of the same OFD.
    let _positions = File::lock_position_pair(
        pos_in.is_none().then_some(in_file.as_ref()),
        pos_out.is_none().then_some(out_file.as_ref()),
    );
    let start_pos_in = pos_in.unwrap_or_else(|| in_file.pos());
    let start_pos_out = pos_out.unwrap_or_else(|| out_file.pos());
    let md_in = in_file.metadata()?;
    if md_in.size < 0 {
        return Err(SystemError::EINVAL);
    }
    start_pos_in
        .checked_add(len)
        .ok_or(SystemError::EOVERFLOW)?;
    start_pos_out
        .checked_add(len)
        .ok_or(SystemError::EOVERFLOW)?;
    if start_pos_in > i64::MAX as usize || start_pos_out > i64::MAX as usize {
        return Err(SystemError::EINVAL);
    }
    let actual_len = len.min((md_in.size as usize).saturating_sub(start_pos_in));
    if actual_len == 0 {
        return Ok(0);
    }

    let md_out = out_file.metadata()?;
    if md_in.inode_id == md_out.inode_id
        && md_in.dev_id == md_out.dev_id
        && overlaps(start_pos_in, actual_len, start_pos_out, actual_len)
    {
        return Err(SystemError::EINVAL);
    }

    const BUF_SIZE: usize = 4096;
    let mut buffer = vec![0u8; BUF_SIZE].into_boxed_slice();
    let mut total_copied = 0usize;
    let mut current_pos_in = start_pos_in;
    let mut current_pos_out = start_pos_out;
    let mut completion_error = None;

    while total_copied < actual_len {
        let to_copy = (actual_len - total_copied).min(BUF_SIZE);
        let read_len =
            match in_file.read_at_for_transfer(current_pos_in, to_copy, &mut buffer[..to_copy]) {
                Ok(0) => break,
                Ok(read) => read,
                Err(_) if total_copied > 0 => break,
                Err(error) => return Err(error),
            };
        let completed = match File::recover_io(|| {
            out_file.try_write_for_transfer(current_pos_out, read_len, &buffer[..read_len], false)
        }) {
            Ok(completed) => completed,
            Err(_) if total_copied > 0 => break,
            Err(error) => return Err(error),
        };
        let written = match out_file.finish_write(completed) {
            Ok(written) => written,
            Err(error) => {
                if total_copied == 0 {
                    completion_error = Some(error);
                }
                break;
            }
        };
        total_copied += written;
        current_pos_in += written;
        current_pos_out += written;
        if pos_in.is_none() {
            in_file.commit_position(current_pos_in);
        }
        if pos_out.is_none() {
            out_file.commit_position(current_pos_out);
        }
        if written < read_len {
            break;
        }
    }

    if total_copied > 0 {
        in_file.notify_io_event(FsEvent::ACCESS);
        out_file.notify_io_event(FsEvent::MODIFY);
    }
    completion_error.map_or(Ok(total_copied), Err)
}

// With no filesystem-specific offload, require a shared superblock before
// EOF clipping so callers can fall back to read/write on EXDEV.
fn check_copy_filesystem(in_file: &File, out_file: &File) -> Result<(), SystemError> {
    let in_fs = in_file.inode().fs();
    let out_fs = out_file.inode().fs();
    let same_superblock = match (
        in_fs.as_any_ref().downcast_ref::<MountFS>(),
        out_fs.as_any_ref().downcast_ref::<MountFS>(),
    ) {
        // Bind mounts and mount-namespace copies have distinct MountFS
        // wrappers but retain the same superblock state.
        (Some(input), Some(output)) => {
            Arc::ptr_eq(&input.super_block_state(), &output.super_block_state())
        }
        (None, None) => Arc::ptr_eq(&in_fs, &out_fs),
        // A raw backend does not identify a particular mounted superblock.
        _ => false,
    };
    if same_superblock {
        Ok(())
    } else {
        Err(SystemError::EXDEV)
    }
}

/// 检查两个范围是否重叠
#[inline]
fn overlaps(start1: usize, len1: usize, start2: usize, len2: usize) -> bool {
    let end1 = start1.saturating_add(len1);
    let end2 = start2.saturating_add(len2);
    start1 < end2 && start2 < end1
}
