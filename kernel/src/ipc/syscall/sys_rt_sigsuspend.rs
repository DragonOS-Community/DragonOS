use syscall_table_macros::declare_syscall;
use system_error::SystemError;

use crate::arch::ipc::signal::{SigSet, Signal};
use crate::arch::syscall::nr::SYS_RT_SIGSUSPEND;
use crate::arch::CurrentIrqArch;
use crate::exception::InterruptArch;
use crate::ipc::signal::set_user_sigmask;
use crate::process::ProcessManager;
use crate::sched::{schedule, SchedMode};
use crate::{
    mm::VirtAddr,
    syscall::{
        table::{FormattedSyscallParam, Syscall},
        user_access::UserBufferReader,
    },
};

/// See <https://man7.org/linux/man-pages/man2/rt_sigsuspend.2.html>
pub struct SysRtSigSuspend;
impl Syscall for SysRtSigSuspend {
    fn num_args(&self) -> usize {
        2
    }

    fn handle(
        &self,
        args: &[usize],
        _frame: &mut crate::arch::interrupt::TrapFrame,
    ) -> Result<usize, system_error::SystemError> {
        let sigsetsize = args[1];
        if sigsetsize != size_of::<SigSet>() {
            return Err(SystemError::EINVAL);
        }

        let reader = UserBufferReader::new(
            VirtAddr::new(args[0]).as_ptr::<u64>(),
            core::mem::size_of::<u64>(),
            true,
        )?;
        let mask = reader.read_one_from_user::<u64>(0)?;
        let mut mask = SigSet::from_bits_truncate(mask);
        // It is not possible to block SIGKILL or SIGSTOP; specifying these
        // signals in mask, has no effect on the thread's signal mask.
        mask -= SigSet::SIGKILL;
        mask -= SigSet::SIGSTOP;

        let pcb = ProcessManager::current_pcb();

        set_user_sigmask(&mut mask);
        log::trace!("Process enter rt_sigsuspend, new mask: {mask:?}");
        loop {
            let irq_guard = unsafe { CurrentIrqArch::save_and_disable_irq() };
            ProcessManager::mark_sleep(true)?;
            if Signal::signal_pending_state(true, false, &pcb) {
                ProcessManager::undo_mark_sleep();
                return Err(SystemError::ERESTARTNOHAND);
            }
            drop(irq_guard);
            schedule(SchedMode::SM_NONE);
        }
    }

    fn entry_format(
        &self,
        args: &[usize],
    ) -> alloc::vec::Vec<crate::syscall::table::FormattedSyscallParam> {
        vec![FormattedSyscallParam::new(
            "mask",
            format!("{:#x}", args[0]),
        )]
    }
}

declare_syscall!(SYS_RT_SIGSUSPEND, SysRtSigSuspend);
