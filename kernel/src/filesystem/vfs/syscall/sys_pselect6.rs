use alloc::vec::Vec;
use core::mem::size_of;

use system_error::SystemError;

use crate::{
    arch::{ipc::signal::SigSet, syscall::nr::SYS_PSELECT6},
    filesystem::{
        poll::{poll_select_deadline, poll_select_finish, PollTimeType},
        vfs::syscall::sys_select::do_sys_select,
    },
    ipc::signal::set_user_sigmask,
    process::ProcessManager,
    syscall::{
        table::{FormattedSyscallParam, Syscall},
        user_access::UserBufferReader,
    },
    time::PosixTimeSpec,
};

/// MaskWithSize结构，用于pselect6系统调用
/// 参考Linux内核: include/linux/syscalls.h
#[repr(C)]
#[derive(Clone, Copy)]
struct MaskWithSize {
    mask: usize,      // sigset_t* 指针
    mask_size: usize, // size_t
}

pub struct SysPselect6;
impl Syscall for SysPselect6 {
    fn num_args(&self) -> usize {
        6
    }

    fn handle(
        &self,
        args: &[usize],
        _frame: &mut crate::arch::interrupt::TrapFrame,
    ) -> Result<usize, SystemError> {
        let nfds = args[0] as i32;
        let readfds_addr = args[1];
        let writefds_addr = args[2];
        let exceptfds_addr = args[3];
        let timeout_ptr = args[4];
        let sigmask_ptr = args[5];

        let mask = if sigmask_ptr != 0 {
            Some(
                UserBufferReader::new(
                    sigmask_ptr as *const MaskWithSize,
                    size_of::<MaskWithSize>(),
                    true,
                )?
                .read_one_from_user::<MaskWithSize>(0)?,
            )
        } else {
            None
        };

        // 处理timeout参数（timespec）
        let mut end_time = None;
        if timeout_ptr != 0 {
            let tsreader = UserBufferReader::new(
                timeout_ptr as *const PosixTimeSpec,
                size_of::<PosixTimeSpec>(),
                true,
            )?;
            let ts = tsreader.buffer_protected(0)?.read_one::<PosixTimeSpec>(0)?;

            if !ts.is_valid_timeout() {
                return Err(SystemError::EINVAL);
            }
            end_time = Some(poll_select_deadline(ts));
        }

        // Linux copies the argument pair before the timeout, then checks
        // the actual mask only if its pointer is non-null.
        if let Some(mask) = mask.filter(|arg| arg.mask != 0) {
            if mask.mask_size != size_of::<SigSet>() {
                return Err(SystemError::EINVAL);
            }
            let mut sigmask =
                UserBufferReader::new(mask.mask as *const SigSet, size_of::<SigSet>(), true)?
                    .read_one_from_user::<SigSet>(0)?;
            set_user_sigmask(&mut sigmask);
            ProcessManager::current_pcb().recalc_sigpending();
        }

        // 执行select操作
        let result = do_sys_select(
            nfds,
            [readfds_addr, writefds_addr, exceptfds_addr],
            end_time,
        );

        // 更新用户空间的timeout为剩余时间（使用TimeSpec类型）
        poll_select_finish(end_time, timeout_ptr, PollTimeType::TimeSpec, result)
    }

    fn entry_format(&self, args: &[usize]) -> Vec<crate::syscall::table::FormattedSyscallParam> {
        vec![
            FormattedSyscallParam::new("nfds", format!("{}", args[0])),
            FormattedSyscallParam::new("readfds", format!("{:#x}", args[1])),
            FormattedSyscallParam::new("writefds", format!("{:#x}", args[2])),
            FormattedSyscallParam::new("exceptfds", format!("{:#x}", args[3])),
            FormattedSyscallParam::new("timeout", format!("{:#x}", args[4])),
            FormattedSyscallParam::new("sigmask", format!("{:#x}", args[5])),
        ]
    }
}

syscall_table_macros::declare_syscall!(SYS_PSELECT6, SysPselect6);
