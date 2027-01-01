use super::transfer_offset;
use crate::arch::syscall::nr::SYS_SPLICE;
use crate::filesystem::fsnotify::FsEvent;
use crate::filesystem::vfs::file::FileMode;
use crate::filesystem::vfs::vcore::file_size_limit_error;
use crate::filesystem::vfs::FileFlags;
use crate::filesystem::vfs::{file::File, syscall::SpliceFlags, FileType};
use crate::ipc::pipe::PipeRuntime;
use crate::process::resource::RLimitID;
use crate::process::ProcessManager;
use crate::syscall::table::Syscall;
use alloc::sync::Arc;
use alloc::vec::Vec;
use system_error::SystemError;

// Linux uses MAX_RW_COUNT (typically 0x7ffff000) as the upper bound.
const MAX_RW_COUNT: usize = 0x7ffff000;

/// See <https://man7.org/linux/man-pages/man2/splice.2.html>
///
/// splice() 在两个文件描述符之间移动数据，其中一个必须是管道。
pub struct SysSpliceHandle;

impl Syscall for SysSpliceHandle {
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

        // 参数校验
        if len == 0 {
            return Ok(0);
        }

        // 解析标志位（Linux rejects unknown flags）
        let mut splice_flags = SpliceFlags::from_bits(flags).ok_or(SystemError::EINVAL)?;

        let (file_in, file_out) = ProcessManager::current_pcb()
            .fd_table()
            .get_pair(fd_in, fd_out)
            .ok_or(SystemError::EBADF)?;
        let (mode_in, mode_out) = transfer_offset::modes(&file_in, &file_out)?;
        let in_is_pipe = file_in.file_type() == FileType::Pipe;
        let out_is_pipe = file_out.file_type() == FileType::Pipe;
        // Linux __do_splice rejects offsets on pipes without reading them.
        if (in_is_pipe && !off_in_ptr.is_null()) || (out_is_pipe && !off_out_ptr.is_null()) {
            return Err(SystemError::ESPIPE);
        }
        let output = transfer_offset::read(off_out_ptr)?;
        let input = transfer_offset::read(off_in_ptr)?;
        if !mode_in.contains(FileMode::FMODE_READ) || !mode_out.contains(FileMode::FMODE_WRITE) {
            return Err(SystemError::EBADF);
        }
        if !in_is_pipe && !out_is_pipe {
            return Err(SystemError::EINVAL);
        }
        if in_is_pipe
            && !out_is_pipe
            && (file_out.flags().contains(FileFlags::O_APPEND)
                || (output.is_some() && !mode_out.contains(FileMode::FMODE_PWRITE)))
        {
            return Err(SystemError::EINVAL);
        }
        let read_off_in = transfer_offset::position(input)?;
        let read_off_out = transfer_offset::position(output)?;

        // Linux: inherit O_NONBLOCK from pipe endpoints only.
        // Regular files may have O_NONBLOCK but it does not affect splice behavior.
        if (in_is_pipe && file_in.flags().contains(FileFlags::O_NONBLOCK))
            || (out_is_pipe && file_out.flags().contains(FileFlags::O_NONBLOCK))
        {
            splice_flags.insert(SpliceFlags::SPLICE_F_NONBLOCK);
        }

        // 检查是否为同一管道（Linux 6.6.21: do_splice 第 1263 行）
        // "Splicing to self would be fun, but..."
        if in_is_pipe && out_is_pipe && Arc::ptr_eq(&file_in.inode(), &file_out.inode()) {
            return Err(SystemError::EINVAL);
        }

        // 执行 splice
        let result = do_splice(
            &file_in,
            read_off_in,
            &file_out,
            read_off_out,
            len,
            splice_flags,
            in_is_pipe,
            out_is_pipe,
        )?;

        // 写回更新后的偏移量
        transfer_offset::advance(off_out_ptr, read_off_out, result)?;
        transfer_offset::advance(off_in_ptr, read_off_in, result)?;

        Ok(result)
    }

    fn entry_format(&self, args: &[usize]) -> Vec<crate::syscall::table::FormattedSyscallParam> {
        vec![
            crate::syscall::table::FormattedSyscallParam::new("fd_in", format!("{:#x}", args[0])),
            crate::syscall::table::FormattedSyscallParam::new("off_in", format!("{:#x}", args[1])),
            crate::syscall::table::FormattedSyscallParam::new("fd_out", format!("{:#x}", args[2])),
            crate::syscall::table::FormattedSyscallParam::new("off_out", format!("{:#x}", args[3])),
            crate::syscall::table::FormattedSyscallParam::new("len", format!("{:#x}", args[4])),
            crate::syscall::table::FormattedSyscallParam::new("flags", format!("{:#x}", args[5])),
        ]
    }
}

/// 执行 splice 操作的核心函数
#[allow(clippy::too_many_arguments)]
fn do_splice(
    file_in: &File,
    off_in: Option<usize>,
    file_out: &File,
    off_out: Option<usize>,
    len: usize,
    flags: SpliceFlags,
    in_is_pipe: bool,
    out_is_pipe: bool,
) -> Result<usize, SystemError> {
    let transferred = match (in_is_pipe, out_is_pipe) {
        (true, true) => splice_pipe_to_pipe(file_in, file_out, len, flags),
        (false, true) => splice_file_to_pipe(file_in, off_in, file_out, len, flags),
        (true, false) => splice_pipe_to_file(file_in, file_out, off_out, len, flags),
        (false, false) => unreachable!(),
    }?;

    if transferred > 0 {
        match (in_is_pipe, out_is_pipe) {
            (_, true) => {
                // The regular-file input path deliberately deferred ACCESS so
                // both pipe-output cases retain Linux's event order.
                file_out.notify_io_event(FsEvent::MODIFY);
                file_in.notify_io_event(FsEvent::ACCESS);
            }
            (true, false) => {
                // The held-pipe path publishes only after successful completion;
                // do not duplicate those notifications.
            }
            (false, false) => unreachable!(),
        }
    }

    Ok(transferred)
}

fn get_pipe_inode(file: &File) -> Result<Arc<PipeRuntime>, SystemError> {
    file.pipe_runtime()
}

/// Linux 语义（fs/splice.c: ipipe_prep）：
/// - 输入 pipe 为空且仍有 writer：SPLICE_F_NONBLOCK -> EAGAIN
/// - 输入 pipe 为空且无 writer：返回 0 (EOF)
fn nonblock_prep_pipe_read(pipe_in: &File, flags: SpliceFlags) -> Result<(), SystemError> {
    if !flags.contains(SpliceFlags::SPLICE_F_NONBLOCK) {
        return Ok(());
    }

    let pipe_inode = get_pipe_inode(pipe_in)?;
    pipe_inode.wait_readable(true)?;
    // EOF remains a successful preparation for the authoritative transfer.

    Ok(())
}

/// pipe 到 pipe 的数据传输
///
/// Transfer immediately available logical buffers up to the requested count.
/// Once progress is made, an empty input or full output returns that prefix.
fn splice_pipe_to_pipe(
    pipe_in: &File,
    pipe_out: &File,
    len: usize,
    flags: SpliceFlags,
) -> Result<usize, SystemError> {
    let in_pipe = get_pipe_inode(pipe_in)?;
    let out_pipe = get_pipe_inode(pipe_out)?;
    in_pipe.splice_to_pipe(&out_pipe, len, flags)
}

/// file 到 pipe 的数据传输
fn splice_file_to_pipe(
    file: &File,
    offset: Option<usize>,
    pipe: &File,
    len: usize,
    flags: SpliceFlags,
) -> Result<usize, SystemError> {
    if offset.is_some()
        && (file.mode().contains(FileMode::FMODE_STREAM)
            || !file.mode().contains(FileMode::FMODE_PREAD))
    {
        return Err(SystemError::EINVAL);
    }
    let mut position = offset.unwrap_or(0);
    splice_read_to_pipe(file, &mut position, offset.is_none(), pipe, len, flags)
}

/// Reserve pipe capacity before locking the implicit input position. Commit
/// that position before releasing the reservation; callers own notifications.
pub(super) fn splice_read_to_pipe(
    file: &File,
    position: &mut usize,
    implicit_position: bool,
    pipe: &File,
    len: usize,
    flags: SpliceFlags,
) -> Result<usize, SystemError> {
    File::recover_io(|| {
        try_splice_read_to_pipe(file, position, implicit_position, pipe, len, flags)
    })
}

fn try_splice_read_to_pipe(
    file: &File,
    position: &mut usize,
    implicit_position: bool,
    pipe: &File,
    len: usize,
    flags: SpliceFlags,
) -> Result<usize, crate::mm::allocation::MemoryAllocationError> {
    let pipe_inode = get_pipe_inode(pipe)?;
    let actor = crate::cgroup::memory::object_for_task(&ProcessManager::current_pcb());

    // A free logical slot admits an entire source page. Wait before taking
    // f_pos so a consumer can splice the full pipe back into this same OFD.
    let mut transaction = pipe_inode.begin_writer_transaction();
    let space = if flags.contains(SpliceFlags::SPLICE_F_NONBLOCK) {
        pipe_inode.writable_for_splice_nonblock(&transaction, None)?
    } else {
        pipe_inode.wait_writable_any_for_splice(&mut transaction)?
    };
    let _position_guard = if implicit_position {
        file.lock_position()
    } else {
        None
    };
    if implicit_position {
        *position = file.pos();
    }
    // Linux 6.6 vfs_splice_read checks the range that fits in free pipe slots.
    let len = len.min(space);
    verify_splice_range(*position, len)?;
    let page_size = <crate::arch::MMArch as crate::mm::MemoryManagementArch>::PAGE_SIZE;
    let source_offset = if file.inode().page_cache().is_some() {
        *position & (page_size - 1)
    } else {
        0
    };
    let limit = len.min(MAX_RW_COUNT).min(page_size - source_offset);
    let buf_size = splice_trusted_file_read_limit(file, Some(*position), limit).unwrap_or(limit);
    // Even zero-count/EOF requests perform pipe readiness checks above.
    if buf_size == 0 {
        return Ok(0);
    }
    // A pipe has no splice_read operation. Zero count above needs no reader.
    if file.file_type() == FileType::Pipe {
        return Err(SystemError::EINVAL.into());
    }
    // All output inventory and the scratch are born before consuming input.
    pipe_inode.prepare_output_storage(&transaction, &actor)?;
    let mut buffer = crate::ipc::pipe::buffer::PipeBuffer::try_new_bytes(buf_size, &actor)?;

    // 从文件读取
    // 为了满足 Linux 语义：若后续写入 pipe 被信号中断且未写入任何字节，
    // 则不应推进输入文件的 file position。
    let read_len = file.try_read_at_for_transfer(*position, buf_size, &mut buffer)?;

    if read_len == 0 {
        return Ok(0);
    }

    // 写入 pipe
    let written =
        pipe_inode.write_from_splice_locked(&mut transaction, &buffer[..read_len], source_offset);

    match written {
        Ok(write_len) => {
            *position += write_len;
            if implicit_position {
                file.commit_position(*position);
            }
            Ok(write_len)
        }
        Err(e) => Err(e.into()),
    }
}

fn splice_trusted_file_read_limit(
    file: &File,
    offset: Option<usize>,
    limit: usize,
) -> Option<usize> {
    if limit == 0 {
        return Some(0);
    }

    if matches!(file.file_type(), FileType::File) && splice_regular_file_has_trusted_size(file) {
        if let Ok(metadata) = file.metadata() {
            let size = metadata.size.max(0) as usize;
            let pos = offset.unwrap_or_else(|| file.pos());
            return Some(limit.min(size.saturating_sub(pos)));
        }
    }

    None
}

fn splice_regular_file_has_trusted_size(file: &File) -> bool {
    file.with_io_fs(|fs| matches!(fs.name(), "ext4" | "fat" | "tmpfs" | "ramfs"))
}

fn verify_splice_range(position: usize, len: usize) -> Result<(), SystemError> {
    if position.saturating_add(len) > isize::MAX as usize {
        return Err(SystemError::EINVAL);
    }
    Ok(())
}

/// pipe 到 file 的数据传输
fn splice_pipe_to_file(
    pipe: &File,
    file: &File,
    offset: Option<usize>,
    len: usize,
    flags: SpliceFlags,
) -> Result<usize, SystemError> {
    let pipe_inode = get_pipe_inode(pipe)?;
    let nonblock = flags.contains(SpliceFlags::SPLICE_F_NONBLOCK);

    // Linux verifies the original write range before checking pipe readiness.
    let position = offset.unwrap_or_else(|| file.pos());
    verify_splice_range(position, len)?;

    // Fast-path Linux ipipe_prep(): NONBLOCK + empty (with writers) => EAGAIN.
    nonblock_prep_pipe_read(pipe, flags)?;

    // Preserve early EFBIG without consuming pipe data. The authoritative
    // check below uses the current position after the pipe becomes readable.
    splice_write_limit(file, position, len)?;
    let buf_size = len.min(4096);
    let mut buffer = File::recover_io(|| {
        let actor = crate::cgroup::memory::object_for_task(&ProcessManager::current_pcb());
        crate::ipc::pipe::buffer::PipeBuffer::try_new_bytes(buf_size, &actor)
    })?;
    let written = File::recover_io(|| {
        let Some((read, hold)) =
            pipe_inode.splice_peek_hold_from_blocking(buf_size, &mut buffer, nonblock)?
        else {
            return Ok(0);
        };
        let _position_guard = if offset.is_none() {
            file.lock_position()
        } else {
            None
        };
        let write_offset = offset.unwrap_or_else(|| file.pos());
        // Retain the same pipe head and position until synchronous completion.
        // Unpublished primary failures release the hold before recovery.
        let attempt = (|| {
            if write_offset != position {
                verify_splice_range(write_offset, len)?;
            }
            let allowed = splice_write_limit(file, write_offset, read)?;
            file.try_write_for_transfer(write_offset, allowed, &buffer[..allowed], offset.is_none())
        })();
        match attempt {
            Ok(result) => {
                // Reclaim must not depend on the reserved pipe head. A sync
                // allocation failure is terminal here; never replay its data
                // or release and reacquire a potentially different head.
                let completed = file.finish_write_no_recovery(result);
                hold.finish(completed.as_ref().copied().unwrap_or(0));
                completed.map_err(Into::into)
            }
            Err(error) => Err(error),
        }
    })?;
    if written > 0 {
        file.notify_io_event(FsEvent::MODIFY);
        pipe.notify_io_event(FsEvent::ACCESS);
    }
    Ok(written)
}

/// Apply the regular-file size limit to a snapshotted output position.
fn splice_write_limit(file: &File, position: usize, len: usize) -> Result<usize, SystemError> {
    if file.file_type() != FileType::File {
        return Ok(len);
    }
    let current = ProcessManager::current_pcb();
    let limit = current.get_rlimit(RLimitID::Fsize).rlim_cur;
    if limit == u64::MAX {
        return Ok(len);
    }
    let limit = limit as usize;
    if position >= limit {
        return Err(file_size_limit_error());
    }
    Ok(len.min(limit - position))
}

syscall_table_macros::declare_syscall!(SYS_SPLICE, SysSpliceHandle);
