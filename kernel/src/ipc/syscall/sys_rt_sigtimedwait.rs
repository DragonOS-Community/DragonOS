//! System call handler for rt_sigtimedwait.
//!
//! This module implements the rt_sigtimedwait system call, which allows a process
//! to wait for specific signals with an optional timeout.

use crate::arch::interrupt::TrapFrame;
use crate::arch::ipc::signal::{SigSet, Signal};
use crate::arch::syscall::nr::SYS_RT_SIGTIMEDWAIT;
use crate::arch::CurrentIrqArch;
use crate::exception::InterruptArch;
use crate::ipc::signal::{restore_saved_sigmask, set_user_sigmask};
use crate::ipc::signal_types::{PosixSigInfo, SigInfo};
use crate::process::ProcessManager;
use crate::process::ProcessState;
use crate::sched::PreparedSleep;
use crate::syscall::{
    table::{FormattedSyscallParam, Syscall},
    user_access::{UserBufferReader, UserBufferWriter},
};
use crate::time::{sleep::sleep_until_monotonic, timekeeping::monotonic_now, PosixTimeSpec};
use alloc::vec::Vec;
use core::mem::size_of;
use syscall_table_macros::declare_syscall;
use system_error::SystemError;

pub struct SysRtSigtimedwaitHandle;

/// 实现 rt_sigtimedwait 系统调用的核心逻辑
///
/// ## 参数
///
/// - `uthese`: 要等待的信号集合指针
/// - `uinfo`: 用于返回信号信息的 siginfo 结构体指针（可为 NULL）
/// - `uts`: 超时时间指针（可为 NULL 表示无限等待）
/// - `sigsetsize`: 信号集大小
/// - `from_user`: 是否来自用户态
///
/// ## 返回值
///
/// - `Ok(sig_num)`: 捕获到的信号号
/// - `Err(SystemError::EAGAIN)`: 超时
/// - `Err(SystemError::EINTR)`: 被非目标信号打断
/// - `Err(SystemError::EINVAL)`: 参数错误
/// - `Err(SystemError::EFAULT)`: 用户空间访问错误
pub fn do_kernel_rt_sigtimedwait(
    uthese: *const SigSet,
    uinfo: *mut PosixSigInfo,
    uts: *const PosixTimeSpec,
    sigsetsize: usize,
    from_user: bool,
) -> Result<usize, SystemError> {
    // 验证 sigsetsize 参数
    if sigsetsize != size_of::<SigSet>() {
        return Err(SystemError::EINVAL);
    }

    // 从用户空间读取信号集合
    let these = if uthese.is_null() {
        return Err(SystemError::EINVAL);
    } else {
        let reader = UserBufferReader::new(uthese, size_of::<SigSet>(), from_user)?;
        let sigset = reader.read_one_from_user::<SigSet>(0)?;
        // 移除不可屏蔽的信号 SIGKILL 和 SIGSTOP
        let mut sigset_val = SigSet::from_bits(sigset.bits()).ok_or(SystemError::EINVAL)?;
        sigset_val.remove(SigSet::from(Signal::SIGKILL));
        sigset_val.remove(SigSet::from(Signal::SIGSTOP));
        sigset_val
    };

    // Construct wait/block semantics: consistent with Linux.
    // While waiting, temporarily remove awaited from blocked, and preserve the
    // original mask in real_blocked.
    let awaited = these;

    // Compute the timeout. Linux validates the timeout before modifying the
    // temporary signal mask, to avoid leaking temporary mask state along
    // EINVAL/EFAULT paths.
    let deadline = if uts.is_null() {
        None // infinite wait
    } else {
        let reader = UserBufferReader::new(uts, size_of::<PosixTimeSpec>(), from_user)?;
        let timeout = reader.read_one_from_user::<PosixTimeSpec>(0)?;
        let deadline = compute_deadline(timeout)?;
        Some(deadline)
    };

    // 快速路径：先尝试从队列中获取信号
    if let Some((sig, info)) = try_dequeue_signal(&awaited) {
        // 如果用户提供了 uinfo 指针，拷贝信号信息
        if !uinfo.is_null() {
            copy_posix_siginfo_to_user(uinfo, &info, from_user)?;
        }
        return Ok(sig as usize);
    }

    if let Some(deadline) = deadline {
        if is_timeout_expired(deadline) {
            return Err(SystemError::EAGAIN_OR_EWOULDBLOCK);
        }
    }

    // 设置新的信号掩码以准备睡眠，临时地解除对用户等待信号的阻塞，让信号到达时能正确唤醒睡眠中的进程
    let pcb = ProcessManager::current_pcb();
    let mut new_blocked = *pcb.sig_info_irqsave().sig_blocked();
    new_blocked.remove(awaited);
    set_sigtimedwait_real_blocked();
    // 应用新掩码（内部会自动保存旧掩码到 saved_sigmask ，用于后续恢复）
    set_user_sigmask(&mut new_blocked);
    // 必须重新计算 pending，因为 blocked 变了，可能某些 pending 信号现在变得可见了
    pcb.recalc_sigpending();

    // Restoring the mask may retarget shared pending signals. Claim an
    // awaited signal first, and never copy to userspace under the temporary mask.
    let result = wait_for_signal(&awaited, deadline);
    restore_sigtimedwait_mask();
    let (sig, info) = result.or_else(|err| try_dequeue_signal(&awaited).ok_or(err))?;
    if !uinfo.is_null() {
        copy_posix_siginfo_to_user(uinfo, &info, from_user)?;
    }
    Ok(sig as usize)
}

fn wait_for_signal(
    awaited: &SigSet,
    deadline: Option<PosixTimeSpec>,
) -> Result<(Signal, SigInfo), SystemError> {
    let pcb = ProcessManager::current_pcb();
    loop {
        if let Some(signal) = try_dequeue_signal(awaited) {
            return Ok(signal);
        }
        if deadline.is_some_and(is_timeout_expired) {
            return Err(SystemError::EAGAIN_OR_EWOULDBLOCK);
        }

        // A sibling may have consumed a shared signal. Retry against the
        // original deadline unless there is still work for this task.
        pcb.recalc_sigpending();
        if Signal::pending_stop_or_freeze(&pcb)
            || (pcb.has_pending_signal_fast() && has_other_unblocked_signal(awaited))
        {
            return Err(SystemError::EINTR);
        }

        if let Some(end) = deadline {
            match sleep_until_monotonic(end) {
                Ok(()) | Err(SystemError::ERESTARTSYS) => continue,
                Err(err) => return Err(err),
            }
        }

        let irq = unsafe { CurrentIrqArch::save_and_disable_irq() };
        let sleep = PreparedSleep::new(irq, ProcessState::Blocked(true))?;
        if Signal::signal_pending_state(true, false, sleep.current()) {
            sleep.cancel();
        } else {
            sleep.schedule(false);
        }
    }
}

fn set_sigtimedwait_real_blocked() {
    let pcb = ProcessManager::current_pcb();
    let mut siginfo = pcb.sig_info_mut();
    let blocked = *siginfo.sig_blocked();
    *siginfo.real_blocked_mut() = blocked;
}

fn restore_sigtimedwait_mask() {
    restore_saved_sigmask();
    let pcb = ProcessManager::current_pcb();
    *pcb.sig_info_mut().real_blocked_mut() = SigSet::empty();
}

/// 尝试从信号队列中取出信号
fn try_dequeue_signal(awaited: &SigSet) -> Option<(Signal, SigInfo)> {
    let (sig, info) = ProcessManager::current_pcb().dequeue_pending_signal(&!*awaited);
    if sig == Signal::INVALID {
        None
    } else {
        info.map(|info| (sig, info))
    }
}

/// 检查是否有未屏蔽的待处理信号
fn has_other_unblocked_signal(awaited: &SigSet) -> bool {
    let pcb = ProcessManager::current_pcb();
    let siginfo_guard = pcb.sig_info_irqsave();
    let pending_set = siginfo_guard.sig_pending().signal();
    let blocked = *siginfo_guard.sig_blocked();
    drop(siginfo_guard);
    let shared_pending_set = pcb.process_signal().shared_pending_signal();
    !(pending_set.union(shared_pending_set) & !blocked & !*awaited).is_empty()
}

/// 计算超时截止时间
fn compute_deadline(timeout: PosixTimeSpec) -> Result<PosixTimeSpec, SystemError> {
    if !timeout.is_valid_timeout() {
        return Err(SystemError::EINVAL);
    }

    let now = monotonic_now();
    Ok(now.saturating_add_ktime(&timeout))
}

/// 检查是否超时
fn is_timeout_expired(deadline: PosixTimeSpec) -> bool {
    let now = monotonic_now();
    now.to_ktime_ns() >= deadline.to_ktime_ns()
}

/// 将 PosixSigInfo 拷贝到用户空间
fn copy_posix_siginfo_to_user(
    uinfo: *mut PosixSigInfo,
    info: &SigInfo,
    from_user: bool,
) -> Result<(), SystemError> {
    if uinfo.is_null() {
        return Ok(());
    }

    let posix_siginfo = info.convert_to_posix_siginfo();
    let mut writer = UserBufferWriter::new(uinfo, size_of::<PosixSigInfo>(), from_user)?;
    writer.copy_one_to_user(&posix_siginfo, 0)?;
    Ok(())
}

impl SysRtSigtimedwaitHandle {
    #[inline(always)]
    fn uthese(args: &[usize]) -> *const SigSet {
        args[0] as *const SigSet
    }

    #[inline(always)]
    fn uinfo(args: &[usize]) -> *mut PosixSigInfo {
        args[1] as *mut PosixSigInfo
    }

    #[inline(always)]
    fn uts(args: &[usize]) -> *const PosixTimeSpec {
        args[2] as *const PosixTimeSpec
    }

    #[inline(always)]
    fn sigsetsize(args: &[usize]) -> usize {
        args[3]
    }
}

impl Syscall for SysRtSigtimedwaitHandle {
    fn num_args(&self) -> usize {
        4
    }

    fn entry_format(&self, args: &[usize]) -> Vec<FormattedSyscallParam> {
        let uthese = Self::uthese(args);
        let uinfo = Self::uinfo(args);
        let uts = Self::uts(args);
        let sigsetsize = Self::sigsetsize(args);

        vec![
            FormattedSyscallParam::new("uthese", format!("{:#x}", uthese as usize)),
            FormattedSyscallParam::new("uinfo", format!("{:#x}", uinfo as usize)),
            FormattedSyscallParam::new("uts", format!("{:#x}", uts as usize)),
            FormattedSyscallParam::new("sigsetsize", format!("{}", sigsetsize)),
        ]
    }

    fn handle(&self, args: &[usize], _frame: &mut TrapFrame) -> Result<usize, SystemError> {
        let uthese = Self::uthese(args);
        let uinfo = Self::uinfo(args);
        let uts = Self::uts(args);
        let sigsetsize = Self::sigsetsize(args);
        do_kernel_rt_sigtimedwait(uthese, uinfo, uts, sigsetsize, true)
    }
}

declare_syscall!(SYS_RT_SIGTIMEDWAIT, SysRtSigtimedwaitHandle);
