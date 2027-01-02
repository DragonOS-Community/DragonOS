//! System call handler for ioctls.

use crate::arch::interrupt::TrapFrame;
use crate::arch::syscall::nr::SYS_IOCTL;
use crate::filesystem::vfs::fasync::{set_file_fasync, FAsyncHandlerPolicy};
use crate::filesystem::vfs::file::File;
use crate::filesystem::vfs::file::FileFlags;
use crate::filesystem::vfs::{FileType, InodeMode};
use crate::syscall::table::FormattedSyscallParam;
use crate::syscall::table::Syscall;
use system_error::SystemError;

use alloc::string::ToString;
use alloc::sync::Arc;
use alloc::vec::Vec;

use crate::process::ProcessManager;
use crate::syscall::user_access::{UserBufferReader, UserBufferWriter};

// 通用文件描述符ioctl命令常量
const FIONREAD: u32 = 0x541b;
const FIONBIO: u32 = 0x5421; // Set/clear non-blocking i/o
const FIONCLEX: u32 = 0x5450; // Clear close-on-exec flag
const FIOCLEX: u32 = 0x5451; // Set close-on-exec flag
const FIOASYNC: u32 = 0x5452; // Set/clear async i/o
const FIOSETOWN: u32 = 0x8901; // Set owner (pid)
const SIOCSPGRP: u32 = 0x8902; // Set process group
const FIOGETOWN: u32 = 0x8903; // Get owner (pid)
const SIOCGPGRP: u32 = 0x8904; // Get process group

/// Handler for the `ioctl` system call.
pub struct SysIoctlHandle;

impl Syscall for SysIoctlHandle {
    /// Returns the number of arguments this syscall takes (3).
    fn num_args(&self) -> usize {
        3
    }

    /// Sends a command to the device corresponding to the file descriptor.
    ///
    /// # Arguments
    ///
    /// * `fd` - File descriptor number
    /// * `cmd` - Device-dependent request code
    ///
    /// # Returns
    ///
    /// * `Ok(usize)` - On success, returns 0
    /// * `Err(SystemError)` - On failure, returns a POSIX error code
    fn handle(&self, args: &[usize], _frame: &mut TrapFrame) -> Result<usize, SystemError> {
        let fd = Self::fd(args);
        let cmd = Self::cmd(args);
        let data = Self::data(args);

        let binding = ProcessManager::current_pcb().fd_table();
        let fd_table_guard = binding.read();

        let file = fd_table_guard
            .get_file_by_fd(fd as i32)
            .ok_or(SystemError::EBADF)?;

        // drop guard 以避免无法调度的问题
        drop(fd_table_guard);

        // 检查文件是否以 O_PATH 打开，如果是则返回 EBADF
        if file.flags().contains(FileFlags::O_PATH) {
            return Err(SystemError::EBADF);
        }

        if cmd == FIONREAD && file.file_type() == FileType::File {
            let metadata = file.metadata()?;
            // Anonymous descriptors such as inotify have their own FIONREAD.
            let mode = file.inode_ref().stat_mode(&metadata);
            if mode & InodeMode::S_IFMT == InodeMode::S_IFREG {
                // Linux returns the low 32 bits even when positioned past EOF.
                let remaining = (metadata.size as i32).wrapping_sub(file.pos() as i32);
                let mut out =
                    UserBufferWriter::new(data as *mut i32, core::mem::size_of::<i32>(), true)?;
                out.copy_one_to_user(&remaining, 0)?;
                return Ok(0);
            }
        }

        // 处理通用文件描述符ioctl命令
        match cmd {
            FIONBIO => {
                return Self::handle_fionbio(&file, data);
            }
            FIONCLEX | FIOCLEX => {
                // close_on_exec 是 per-fd 属性，需要通过 fd 表设置
                ProcessManager::current_pcb()
                    .fd_table()
                    .set_cloexec(fd as i32, cmd == FIOCLEX)?;
                return Ok(0);
            }
            FIOASYNC => {
                return Self::handle_fioasync(&file, fd as i32, data);
            }
            FIOSETOWN | SIOCSPGRP => {
                return Self::handle_fiosetown(&file, data);
            }
            FIOGETOWN | SIOCGPGRP => {
                return Self::handle_ownership_get(&file, data, cmd);
            }
            _ => {
                // 其他命令转发给inode处理
                let mut recovery = crate::mm::allocation::AllocationRecoveryState::default();
                loop {
                    // The single attempt owns the private guard. It is gone
                    // before recovery, and drivers admit resources before
                    // their irreversible VM/peer/fd publication.
                    let result = file.inode().ioctl(cmd, data, file.private_data.lock());
                    match result {
                        Ok(value) => return Ok(value),
                        Err(crate::mm::allocation::MemoryAllocationError::System(
                            SystemError::ENOIOCTLCMD,
                        )) => return Err(SystemError::ENOTTY),
                        Err(error) => error.recover(&mut recovery)?,
                    }
                }
            }
        }
    }

    /// Formats the syscall arguments for display/debugging purposes.
    fn entry_format(&self, args: &[usize]) -> Vec<FormattedSyscallParam> {
        vec![
            FormattedSyscallParam::new("fd", Self::fd(args).to_string()),
            FormattedSyscallParam::new("cmd", format!("{:#x}", Self::cmd(args))),
            FormattedSyscallParam::new("data", format!("{:#x}", Self::data(args))),
        ]
    }
}

impl SysIoctlHandle {
    /// Extracts the file descriptor argument from syscall parameters.
    fn fd(args: &[usize]) -> usize {
        args[0]
    }

    /// Extracts the command argument from syscall parameters.
    fn cmd(args: &[usize]) -> u32 {
        args[1] as u32
    }

    /// Extracts the data argument from syscall parameters.
    fn data(args: &[usize]) -> usize {
        args[2]
    }

    /// Handle FIONBIO command: set/clear non-blocking I/O
    fn handle_fionbio(file: &File, data: usize) -> Result<usize, SystemError> {
        // 检查data指针是否为null
        if data == 0 {
            return Err(SystemError::EFAULT);
        }

        // 从用户空间读取int值
        let user_reader =
            UserBufferReader::new(data as *const i32, core::mem::size_of::<i32>(), true)?;
        let value = user_reader.buffer_protected(0)?.read_one::<i32>(0)?;

        // 获取当前文件标志
        let mut flags = file.flags();
        if value != 0 {
            flags.insert(FileFlags::O_NONBLOCK);
        } else {
            flags.remove(FileFlags::O_NONBLOCK);
        }

        // 更新文件标志
        file.set_flags(flags)?;
        Ok(0)
    }

    /// Handle FIOASYNC command: set/clear asynchronous I/O
    fn handle_fioasync(file: &Arc<File>, fd: i32, data: usize) -> Result<usize, SystemError> {
        // 检查data指针是否为null
        if data == 0 {
            return Err(SystemError::EFAULT);
        }

        // 从用户空间读取int值
        let user_reader =
            UserBufferReader::new(data as *const i32, core::mem::size_of::<i32>(), true)?;
        let value = user_reader.buffer_protected(0)?.read_one::<i32>(0)?;

        set_file_fasync(file, fd, value != 0, FAsyncHandlerPolicy::Required)?;
        Ok(0)
    }

    /// Handle FIOSETOWN command: set file owner for SIGIO/SIGURG signals
    fn handle_fiosetown(file: &Arc<File>, data: usize) -> Result<usize, SystemError> {
        // 检查data指针是否为null
        if data == 0 {
            return Err(SystemError::EFAULT);
        }

        // 从用户空间读取pid值
        let user_reader =
            UserBufferReader::new(data as *const i32, core::mem::size_of::<i32>(), true)?;
        let pid_value = user_reader.buffer_protected(0)?.read_one::<i32>(0)?;

        file.set_owner(pid_value)?;
        Ok(0)
    }

    /// Handle FIOGETOWN and SIOCGPGRP commands: get file owner/process group
    fn handle_ownership_get(file: &File, data: usize, _cmd: u32) -> Result<usize, SystemError> {
        // 检查data指针是否为null
        if data == 0 {
            return Err(SystemError::EFAULT);
        }

        let value_to_write = file.owner();

        // 将pid值写入用户空间
        let mut user_writer =
            UserBufferWriter::new(data as *mut i32, core::mem::size_of::<i32>(), true)?;
        user_writer
            .buffer_protected(0)?
            .write_one(0, &value_to_write)?;

        Ok(0)
    }
}

syscall_table_macros::declare_syscall!(SYS_IOCTL, SysIoctlHandle);
