use crate::alloc::vec::Vec;
use crate::arch::interrupt::TrapFrame;
use crate::process::ProcessManager;
use crate::{
    arch::ipc::signal::SigSet,
    arch::syscall::nr::SYS_RT_SIGPROCMASK,
    ipc::signal::{set_sigprocmask, SigHow},
    syscall::{
        table::{FormattedSyscallParam, Syscall},
        user_access::{UserBufferReader, UserBufferWriter},
    },
};
use core::mem::size_of;
use syscall_table_macros::declare_syscall;
use system_error::SystemError; // 添加 Vec
pub struct SysRtSigprocmaskHandle;

/// # SYS_SIGPROCMASK系统调用函数，用于设置或查询当前进程的信号屏蔽字
///
/// ## 参数
///
/// - `how`: 指示如何修改信号屏蔽字
/// - `nset`: 新的信号屏蔽字
/// - `oset`: 旧的信号屏蔽字的指针，由于可以是NULL，所以用Option包装
/// - `sigsetsize`: 信号集的大小
///
/// ## 返回值
///
/// 成功：0
/// 失败：错误码
///
/// ## 说明
/// 根据 https://man7.org/linux/man-pages/man2/sigprocmask.2.html ，传进来的oldset和newset都是指针类型，这里选择传入usize然后转换为u64的指针类型
pub(super) fn do_kernel_rt_sigprocmask(
    how: i32,
    newset: usize,
    oldset: usize,
    sigsetsize: usize,
) -> Result<usize, SystemError> {
    if sigsetsize != size_of::<SigSet>() {
        return Err(SystemError::EINVAL);
    }

    let previous = if newset != 0 {
        // Linux copies the set before interpreting how. The common setter
        // removes SIGKILL and SIGSTOP from the resulting mask.
        let reader = UserBufferReader::new(newset as *const SigSet, sigsetsize, true)?;
        let mask = reader.read_one_from_user::<SigSet>(0)?;
        set_sigprocmask(SigHow::try_from(how)?, mask)?
    } else {
        // A query ignores how.
        let pcb = ProcessManager::current_pcb();
        let mask = *pcb.sig_info_irqsave().sig_blocked();
        mask
    };

    if oldset != 0 {
        UserBufferWriter::new(oldset as *mut SigSet, sigsetsize, true)?
            .copy_one_to_user(&previous, 0)?;
    }

    Ok(0)
}

impl SysRtSigprocmaskHandle {
    #[inline(always)]
    fn how(args: &[usize]) -> i32 {
        // 第一个参数是 how
        args[0] as i32
    }

    #[inline(always)]
    fn nset(args: &[usize]) -> usize {
        // 第二个参数是新信号集的指针
        args[1]
    }

    #[inline(always)]
    fn oset(args: &[usize]) -> usize {
        // 第三个参数是旧信号集的指针
        args[2]
    }

    #[inline(always)]
    fn sigsetsize(args: &[usize]) -> usize {
        // 第四个参数是 Sigset 的大小
        args[3]
    }
}

impl Syscall for SysRtSigprocmaskHandle {
    fn num_args(&self) -> usize {
        4
    }

    fn entry_format(&self, args: &[usize]) -> Vec<FormattedSyscallParam> {
        let how = Self::how(args);
        let nset_ptr = Self::nset(args);
        let oset_ptr = Self::oset(args);
        let sigsetsize = Self::sigsetsize(args);

        vec![
            FormattedSyscallParam::new("how", format!("{:#x}", how)),
            FormattedSyscallParam::new("nset", format!("{:#x}", nset_ptr)),
            FormattedSyscallParam::new("oset", format!("{:#x}", oset_ptr)),
            FormattedSyscallParam::new("sigsetsize", format!("{}", sigsetsize)),
        ]
    }

    fn handle(&self, args: &[usize], _frame: &mut TrapFrame) -> Result<usize, SystemError> {
        let how = Self::how(args);
        let nset = Self::nset(args);
        let oset = Self::oset(args);
        let sigsetsize = Self::sigsetsize(args);

        do_kernel_rt_sigprocmask(how, nset, oset, sigsetsize)
    }
}

declare_syscall!(SYS_RT_SIGPROCMASK, SysRtSigprocmaskHandle);
