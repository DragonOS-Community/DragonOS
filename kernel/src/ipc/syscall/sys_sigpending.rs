use crate::arch::interrupt::TrapFrame;
use crate::{
    alloc::vec::Vec,
    arch::ipc::signal::SigSet,
    arch::syscall::nr::SYS_RT_SIGPENDING,
    process::ProcessManager,
    syscall::{
        table::{FormattedSyscallParam, Syscall},
        user_access::UserBufferWriter,
    },
};
use core::mem::size_of;
use syscall_table_macros::declare_syscall;
use system_error::SystemError;
pub struct SysSigpendingHandle;

#[inline(never)]
pub(super) fn do_kernel_rt_sigpending(
    user_sigset_ptr: usize,
    sigsetsize: usize,
) -> Result<usize, SystemError> {
    if sigsetsize > size_of::<SigSet>() {
        return Err(SystemError::EINVAL);
    }

    // Unlike signal-mask inputs, rt_sigpending accepts any output prefix.
    if sigsetsize == 0 {
        return Ok(0);
    }
    let mut writer = UserBufferWriter::new(user_sigset_ptr as *mut u8, sigsetsize, true)?;

    let pcb = ProcessManager::current_pcb();
    let siginfo_guard = pcb.sig_info_irqsave();
    let pending_set = siginfo_guard.sig_pending().signal();
    let blocked_set = *siginfo_guard.sig_blocked();
    drop(siginfo_guard);
    let shared_pending_set = pcb.process_signal().shared_pending_signal();

    let pending = pending_set
        .union(shared_pending_set)
        .intersection(blocked_set);
    writer.copy_to_user(&pending.bits().to_ne_bytes()[..sigsetsize], 0)?;

    Ok(0)
}

impl Syscall for SysSigpendingHandle {
    fn num_args(&self) -> usize {
        2 // sigpending(sigset_t *set)
    }
    fn entry_format(&self, args: &[usize]) -> Vec<FormattedSyscallParam> {
        vec![
            FormattedSyscallParam::new("user_sigset_ptr", format!("{}", args[0])),
            FormattedSyscallParam::new("sigsetsize", format!("{}", args[1])),
        ]
    }
    fn handle(&self, args: &[usize], _frame: &mut TrapFrame) -> Result<usize, SystemError> {
        let user_sigset = SysSigpendingHandle::user_sigset_ptr(args);
        let size = SysSigpendingHandle::sigsetsize(args);

        do_kernel_rt_sigpending(user_sigset, size)
    }
}

impl SysSigpendingHandle {
    #[inline(always)]
    fn user_sigset_ptr(args: &[usize]) -> usize {
        // 第一个参数是用户空间信号集的指针
        args[0]
    }

    #[inline(always)]
    fn sigsetsize(args: &[usize]) -> usize {
        // 第二个参数是 sigset_t 的大小
        args[1]
    }
}

declare_syscall!(SYS_RT_SIGPENDING, SysSigpendingHandle);
