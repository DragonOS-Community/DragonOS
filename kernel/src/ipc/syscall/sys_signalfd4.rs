use crate::arch::interrupt::TrapFrame;
use crate::arch::syscall::nr::SYS_SIGNALFD4;
use crate::filesystem::vfs::file::{File, FileFlags, FileMode};
use crate::filesystem::vfs::FilePrivateData;
use crate::ipc::signalfd::{read_user_sigset, SignalFdFlags, SignalFdInode};
use crate::process::ProcessManager;
use crate::syscall::table::{FormattedSyscallParam, Syscall};
use alloc::sync::Arc;
use alloc::vec::Vec;
use system_error::SystemError;

pub struct SysSignalFd4Handle;

impl SysSignalFd4Handle {
    #[inline(always)]
    fn fd(args: &[usize]) -> i32 {
        args[0] as i32
    }

    #[inline(always)]
    fn mask_ptr(args: &[usize]) -> usize {
        args[1]
    }

    #[inline(always)]
    fn mask_size(args: &[usize]) -> usize {
        args[2]
    }

    #[inline(always)]
    fn flags(args: &[usize]) -> u32 {
        args[3] as u32
    }
}

impl Syscall for SysSignalFd4Handle {
    fn num_args(&self) -> usize {
        4
    }

    fn handle(&self, args: &[usize], _frame: &mut TrapFrame) -> Result<usize, SystemError> {
        let fd = Self::fd(args);
        let mask_ptr = Self::mask_ptr(args);
        let mask_size = Self::mask_size(args);
        let flags = Self::flags(args);

        let mask = read_user_sigset(mask_ptr, mask_size)?;
        let flags = SignalFdFlags::from_bits(flags).ok_or(SystemError::EINVAL)?;

        if fd == -1 {
            let storage = crate::filesystem::vfs::file::PreparedFile::new_recovering()?;
            let inode = Arc::new(SignalFdInode::new(mask));
            let mut file_flags = FileFlags::O_RDWR;
            if flags.contains(SignalFdFlags::SFD_NONBLOCK) {
                file_flags |= FileFlags::O_NONBLOCK;
            }
            let file = File::new_with_private_data_prepared_recovering(
                inode,
                file_flags,
                FilePrivateData::SignalFd(file_flags),
                storage,
            )?;
            let cloexec = flags.contains(SignalFdFlags::SFD_CLOEXEC);
            let current = ProcessManager::current_pcb();
            let binding = current.fd_table();
            let file = Arc::try_new(file).map_err(|_| SystemError::ENOMEM)?;
            let fd = File::recover_io(|| {
                binding.alloc_fd_arc(
                    file.clone(),
                    cloexec,
                    current.nofile_soft_limit(),
                    &crate::cgroup::memory::object_for_task(&current),
                )
            })?;
            return Ok(fd as usize);
        }

        // 更新已存在的 signalfd
        let pcb = ProcessManager::current_pcb();
        let fd_table = pcb.fd_table();
        let file = fd_table
            .read()
            .get_file_by_fd_not_raw(fd, FileMode::FMODE_PATH)
            .ok_or(SystemError::EBADF)?;

        let inode = file.inode();
        let sfd = inode
            .as_any_ref()
            .downcast_ref::<SignalFdInode>()
            .ok_or(SystemError::EINVAL)?;

        // Creation flags are validated but do not modify an existing file
        // description or a descriptor number that may have been reused.
        sfd.replace_mask(mask, &pcb);
        Ok(fd as usize)
    }

    fn entry_format(&self, args: &[usize]) -> Vec<FormattedSyscallParam> {
        vec![
            FormattedSyscallParam::new("fd", format!("{}", Self::fd(args))),
            FormattedSyscallParam::new("mask", format!("{:#x}", Self::mask_ptr(args))),
            FormattedSyscallParam::new("mask_size", format!("{}", Self::mask_size(args))),
            FormattedSyscallParam::new("flags", format!("{:#x}", Self::flags(args))),
        ]
    }
}

syscall_table_macros::declare_syscall!(SYS_SIGNALFD4, SysSignalFd4Handle);
