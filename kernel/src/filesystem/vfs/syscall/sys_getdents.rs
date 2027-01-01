//! System call handler for getting directory entries.

use system_error::SystemError;

use crate::arch::interrupt::TrapFrame;
use crate::arch::syscall::nr::{SYS_GETDENTS, SYS_GETDENTS64};
use crate::filesystem::vfs::{DirentFormat, FilldirContext};
use crate::mm::VirtAddr;
use crate::process::ProcessManager;
use crate::syscall::table::FormattedSyscallParam;
use crate::syscall::table::Syscall;
use alloc::string::ToString;
use alloc::vec::Vec;

/// System call handler for the `getdents` syscall (旧格式)
///
/// Reads directory entries from a directory file descriptor using linux_dirent format.
pub struct SysGetdentsHandle;

/// System call handler for the `getdents64` syscall (新格式)
///
/// Reads directory entries from a directory file descriptor using linux_dirent64 format.
pub struct SysGetdents64Handle;

fn do_getdents(args: &[usize], format: DirentFormat) -> Result<usize, SystemError> {
    let fd = args[0] as i32;
    let file = ProcessManager::current_pcb()
        .fd_table()
        .read()
        .get_file_by_fd(fd)
        .ok_or(SystemError::EBADF)?;

    // Linux stores the unsigned count in a signed int in the fill callback.
    // A nonpositive capacity rejects the first record, but EOF still returns zero.
    let capacity = (args[2] as i32).max(0) as usize;
    let mut ctx = FilldirContext::new(VirtAddr::new(args[1]), capacity, format);
    let result = file.read_dir(&mut ctx);
    if ctx.current_pos == 0 {
        result?;
    }
    Ok(ctx.current_pos)
}

impl Syscall for SysGetdentsHandle {
    /// Returns the number of arguments expected by the `getdents` syscall
    fn num_args(&self) -> usize {
        3
    }

    /// # 获取目录中的数据 (旧格式 linux_dirent)
    ///
    /// ## 参数
    /// - fd 文件描述符号
    /// - buf 输出缓冲区
    ///
    /// ## 返回值
    fn handle(&self, args: &[usize], _frame: &mut TrapFrame) -> Result<usize, SystemError> {
        do_getdents(args, DirentFormat::Getdents)
    }

    /// Formats the syscall parameters for display/debug purposes
    fn entry_format(&self, args: &[usize]) -> Vec<FormattedSyscallParam> {
        vec![
            FormattedSyscallParam::new("fd", args[0].to_string()),
            FormattedSyscallParam::new("buf", format!("{:#x}", args[1])),
            FormattedSyscallParam::new("count", args[2].to_string()),
        ]
    }
}

impl Syscall for SysGetdents64Handle {
    /// Returns the number of arguments expected by the `getdents64` syscall
    fn num_args(&self) -> usize {
        3
    }

    /// # 获取目录中的数据 (新格式 linux_dirent64)
    ///
    /// ## 参数
    /// - fd 文件描述符号
    /// - buf 输出缓冲区
    ///
    /// ## 返回值
    fn handle(&self, args: &[usize], _frame: &mut TrapFrame) -> Result<usize, SystemError> {
        do_getdents(args, DirentFormat::Getdents64)
    }

    /// Formats the syscall parameters for display/debug purposes
    fn entry_format(&self, args: &[usize]) -> Vec<FormattedSyscallParam> {
        vec![
            FormattedSyscallParam::new("fd", args[0].to_string()),
            FormattedSyscallParam::new("buf", format!("{:#x}", args[1])),
            FormattedSyscallParam::new("count", args[2].to_string()),
        ]
    }
}

syscall_table_macros::declare_syscall!(SYS_GETDENTS, SysGetdentsHandle);
syscall_table_macros::declare_syscall!(SYS_GETDENTS64, SysGetdents64Handle);
