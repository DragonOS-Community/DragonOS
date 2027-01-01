use crate::arch::ipc::signal::Signal;
use core::mem::{offset_of, size_of};

use crate::arch::interrupt::TrapFrame;
use crate::arch::syscall::nr::SYS_WAITID;
use crate::ipc::signal_types::PosixSigInfo;
use crate::process::abi::WaitOption;
use crate::process::exit::{kernel_waitid, WaitIdInfo};
use crate::process::resource::RUsage;
use crate::process::wait::WaitSelector;
use crate::process::ProcessManager;
use crate::syscall::table::{FormattedSyscallParam, Syscall};
use crate::syscall::user_access::UserBufferWriter;
use alloc::vec::Vec;
use system_error::SystemError;

pub struct SysWaitId;

struct ResolvedWaitIdSelector {
    selector: WaitSelector,
    pidfd_nonblock: bool,
}

impl SysWaitId {
    #[inline(always)]
    fn which(args: &[usize]) -> u32 {
        args[0] as u32
    }
    #[inline(always)]
    fn upid(args: &[usize]) -> i32 {
        args[1] as i32
    }
    #[inline(always)]
    fn infop(args: &[usize]) -> *mut PosixSigInfo {
        args[2] as *mut PosixSigInfo
    }
    #[inline(always)]
    fn options(args: &[usize]) -> usize {
        args[3]
    }
    #[inline(always)]
    fn rusage(args: &[usize]) -> *mut RUsage {
        args[4] as *mut RUsage
    }

    fn resolve_selector(which: u32, upid: i32) -> Result<ResolvedWaitIdSelector, SystemError> {
        if which == 3 {
            if upid < 0 {
                return Err(SystemError::EINVAL);
            }
            let target = ProcessManager::current_pcb().pidfd_target_from_fd(upid)?;
            Ok(ResolvedWaitIdSelector {
                selector: WaitSelector::Pid(target.pid()),
                pidfd_nonblock: target.is_nonblock(),
            })
        } else {
            Ok(ResolvedWaitIdSelector {
                selector: WaitSelector::from_waitid(which, upid)?,
                pidfd_nonblock: false,
            })
        }
    }

    fn wait(args: &[usize], usage: Option<&mut RUsage>) -> Result<Option<WaitIdInfo>, SystemError> {
        let which = Self::which(args);
        let upid = Self::upid(args);
        let options_bits = Self::options(args);
        let options = WaitOption::from_bits(options_bits as u32).ok_or(SystemError::EINVAL)?;
        // 至少包含一个事件位
        if !(options.contains(WaitOption::WEXITED)
            || options.contains(WaitOption::WSTOPPED)
            || options.contains(WaitOption::WCONTINUED))
        {
            return Err(SystemError::EINVAL);
        }

        // which/upid → WaitSelector (P_ALL=0, P_PID=1, P_PGID=2, P_PIDFD=3)
        let resolved = Self::resolve_selector(which, upid)?;

        kernel_waitid(resolved.selector, options, usage, resolved.pidfd_nonblock)
    }

    // Linux waitid writes only these six fields, even on an error or no event.
    // Preserve padding, accounting fields and the rest of the siginfo union.
    fn write_info(ptr: *mut PosixSigInfo, event: Option<&WaitIdInfo>) -> Result<(), SystemError> {
        let mut out = UserBufferWriter::new(ptr, size_of::<PosixSigInfo>(), true)?;
        let (signo, code, pid, uid, status) = match event {
            Some(info) => (
                Signal::SIGCHLD as i32,
                info.cause,
                info.pid.data() as i32,
                info.uid,
                info.status,
            ),
            None => (0, 0, 0, 0, 0),
        };
        // Each group consists of three adjacent 32-bit ABI fields. Skip
        // the alignment word between the header and the SIGCHLD payload.
        out.copy_one_to_user(&[signo, 0, code], offset_of!(PosixSigInfo, si_signo))?;
        out.copy_one_to_user(
            &[pid as u32, uid, status as u32],
            offset_of!(PosixSigInfo, _sifields._sigchld.si_pid),
        )
    }
}

impl Syscall for SysWaitId {
    fn num_args(&self) -> usize {
        5
    }

    fn handle(&self, args: &[usize], _frame: &mut TrapFrame) -> Result<usize, SystemError> {
        let infop = Self::infop(args);
        let rusage = Self::rusage(args);
        let mut usage = (!rusage.is_null()).then(RUsage::default);
        let result = Self::wait(args, usage.as_mut());
        let event = result.as_ref().ok().and_then(Option::as_ref);

        // A failed rusage copy takes precedence and leaves siginfo untouched.
        if let (Some(_), Some(usage)) = (event, usage.as_ref()) {
            UserBufferWriter::new(rusage, size_of::<RUsage>(), true)?.copy_one_to_user(usage, 0)?;
        }
        if !infop.is_null() {
            Self::write_info(infop, event)?;
        }
        result.map(|_| 0)
    }

    fn entry_format(&self, args: &[usize]) -> Vec<FormattedSyscallParam> {
        vec![
            FormattedSyscallParam::new("which", format!("{:#x}", Self::which(args))),
            FormattedSyscallParam::new("upid", format!("{:#x}", Self::upid(args))),
            FormattedSyscallParam::new("infop", format!("{:#x}", Self::infop(args) as usize)),
            FormattedSyscallParam::new("options", format!("{:#x}", Self::options(args))),
            FormattedSyscallParam::new("rusage", format!("{:#x}", Self::rusage(args) as usize)),
        ]
    }
}

syscall_table_macros::declare_syscall!(SYS_WAITID, SysWaitId);
