use core::sync::atomic::{AtomicBool, Ordering};

use crate::{
    arch::syscall::nr::*,
    process::{ProcessControlBlock, ProcessFlags, ProcessManager},
    sched::{schedule, SchedMode},
    syscall::user_access::check_and_clone_cstr,
};

use log::{info, warn};
use system_error::SystemError;
use table::{syscall_table, syscall_table_init};

use crate::arch::interrupt::TrapFrame;

pub mod iov;
pub mod misc;
pub mod trace;

mod sys_getrandom;
mod sys_sysinfo;
pub mod table;
pub mod user_access;
pub mod user_buffer;

// 与linux不一致的调用，在linux基础上累加
pub const SYS_PUT_STRING: usize = 100000;
pub const SYS_SBRK: usize = 100001;
/// todo: 该系统调用与Linux不一致，将来需要删除该系统调用！！！ 删的时候记得改C版本的libc
pub const SYS_CLOCK: usize = 100002;

#[derive(Debug)]
pub struct Syscall;

impl Syscall {
    /// 初始化系统调用
    #[inline(never)]
    pub fn init() -> Result<(), SystemError> {
        static INIT_FLAG: AtomicBool = AtomicBool::new(false);
        let prev = INIT_FLAG.swap(true, Ordering::SeqCst);
        if prev {
            panic!("Cannot initialize syscall more than once!");
        }
        info!("Initializing syscall...");
        let r = crate::arch::syscall::arch_syscall_init();
        info!("Syscall init successfully!");

        return r;
    }
    /// 系统调用分发器，用于分发系统调用。
    ///
    /// 与[handle]不同，这个函数会捕获系统调用处理函数的panic，返回错误码。
    #[cfg(any(target_arch = "x86_64", target_arch = "riscv64"))]
    pub fn catch_handle(
        syscall_num: usize,
        args: &[usize],
        frame: &mut TrapFrame,
    ) -> Result<usize, SystemError> {
        use crate::debug::panic::kernel_catch_unwind;
        let res = kernel_catch_unwind(|| Self::handle(syscall_num, args, frame))?;
        res
    }

    /// Called only on the active task's syscall stack.
    #[inline]
    fn current_flags() -> ProcessFlags {
        #[cfg(target_arch = "x86_64")]
        {
            let mut flags = ProcessFlags::empty();
            // SAFETY: Syscalls run on a bound stack after process init. The
            // run queue or switch handoff owns the task even across migration.
            // Only the flag word escapes this borrow.
            unsafe {
                ProcessControlBlock::arch_with_current_pcb(|task| flags = task.flags().load());
            }
            flags
        }
        #[cfg(not(target_arch = "x86_64"))]
        ProcessManager::current_pcb().flags().load()
    }

    /// @brief 系统调用分发器，用于分发系统调用。
    ///
    /// 这个函数内，需要根据系统调用号，调用对应的系统调用处理函数。
    /// 并且，对于用户态传入的指针参数，需要在本函数内进行越界检查，防止访问到内核空间。
    #[inline(never)]
    pub fn handle(
        _syscall_num: usize,
        _args: &[usize],
        frame: &mut TrapFrame,
    ) -> Result<usize, SystemError> {
        #[cfg(all(target_arch = "x86_64", feature = "ebpf"))]
        crate::perf::syscall_entry(_syscall_num, _args.len());
        let current_pcb = ProcessManager::current_pcb();
        if current_pcb.ptrace_report_syscall_entry() {
            // SYSEMU: skip the real syscall, return the current return register.
            return Ok(frame.get_syscall_return());
        }
        // The ptrace syscall-enter-stop may have rewritten the syscall number/args; re-fetch them from the frame.
        let nr_raw = frame.get_orig_syscall_nr();
        if nr_raw == -1 {
            // Emit a matching exit-stop to pair with the entry-stop that already
            // happened, then skip execution.
            ProcessControlBlock::ptrace_report_syscall_exit(current_pcb.flags().load());
            return Ok(frame.get_syscall_return());
        }
        let mut dispatch_nr = nr_raw as usize;
        let mut dispatch_args = crate::process::seccomp::frame_syscall_args(frame);
        let mut seccomp_skipped = false;
        // Transfer ownership so a fatal filter action can drop the last local
        // reference before exiting without unwinding this stack.
        match crate::process::seccomp::secure_computing(
            current_pcb,
            dispatch_nr,
            &dispatch_args,
            frame,
        ) {
            Ok(crate::process::seccomp::SeccompDecision::Allow) => {}
            Ok(crate::process::seccomp::SeccompDecision::AllowAfterTrace) => {
                // Linux reloads the syscall number after entry work because
                // SECCOMP_RET_TRACE lets the tracer rewrite the register frame.
                // DragonOS dispatch also carries an explicit argument array,
                // so refresh all six arguments from that same frame snapshot.
                let nr_after_trace = frame.get_orig_syscall_nr();
                debug_assert!(
                    nr_after_trace >= 0,
                    "seccomp TRACE returned Allow with a negative syscall number"
                );
                dispatch_nr = nr_after_trace as usize;
                dispatch_args = crate::process::seccomp::frame_syscall_args(frame);
            }
            Ok(crate::process::seccomp::SeccompDecision::Skip(ret)) => {
                frame.set_return_value(ret);
                seccomp_skipped = true;
            }
            Err(e) => {
                frame.set_return_value(e.to_posix_errno() as i64 as u64 as usize);
                seccomp_skipped = true;
            }
        }

        defer::defer!({
            if Self::current_flags().contains(ProcessFlags::NEED_SCHEDULE) {
                schedule(SchedMode::SM_PREEMPT);
            }
        });

        // Execute the real syscall when seccomp did not intercept it; skip execution when it did.
        // User-task birth/exec prepares high wait storage, not individual
        // syscalls: even exit and sigreturn need no new metadata admission.
        debug_assert!(!frame.is_from_user() || crate::cgroup::memory::high::current_prepared());
        if !seccomp_skipped {
            // First try to obtain the handler from the syscall_table
            if let Some(handler) = syscall_table().get(dispatch_nr) {
                let show = false;
                if show {
                    log::debug!(
                        "pid: {} Syscall {} called with args {}",
                        ProcessManager::current_pid().data(),
                        handler.name,
                        handler.args_string(&dispatch_args)
                    );
                }

                // Linux-style syscall tracepoints (aligned with
                // include/trace/events/syscalls.h). Static-key guarded, so
                // disabled events cost a single unlikely jump.
                if dispatch_nr == SYS_EXECVE || dispatch_nr == SYS_WRITE {
                    let mut tp_args = [0u64; 6];
                    for (i, arg) in dispatch_args.iter().take(6).enumerate() {
                        tp_args[i] = *arg as u64;
                    }
                    if dispatch_nr == SYS_EXECVE {
                        trace::trace_sys_enter_execve(SYS_EXECVE as i32, tp_args);
                    } else {
                        trace::trace_sys_enter_write(SYS_WRITE as i32, tp_args);
                    }
                }
                let r = handler.inner_handle.handle(&dispatch_args, frame);
                if show {
                    log::debug!(
                        "pid: {} Syscall {} returned {:?}",
                        ProcessManager::current_pid().data(),
                        handler.name,
                        r
                    );
                }

                // Write the final return value into the return-value register
                let (rax_value, ret_value) = match r {
                    Ok(v) => (v, v as i64),
                    Err(e) => {
                        let errno = e.to_posix_errno() as i64;
                        (errno as u64 as usize, errno)
                    }
                };
                frame.set_return_value(rax_value);
                if dispatch_nr == SYS_EXECVE {
                    // Match Linux sys_exit: the traced `ret` is the raw
                    // syscall return value (-errno on failure).
                    trace::trace_sys_exit_execve(SYS_EXECVE as i32, ret_value);
                }
            } else {
                // fallback: an unregistered or unknown syscall.
                let r = match dispatch_nr {
                    #[cfg(not(feature = "ebpf"))]
                    SYS_BPF => Err(SystemError::ENOSYS),
                    SYS_PUT_STRING => Self::put_string(
                        dispatch_args[0] as *const u8,
                        dispatch_args[1] as u32,
                        dispatch_args[2] as u32,
                    ),
                    SYS_SBRK => {
                        let incr = dispatch_args[0] as isize;
                        crate::mm::syscall::sys_sbrk::sys_sbrk(incr)
                    }
                    SYS_CLOCK => Self::clock(),
                    SYS_SYSLOG => Self::do_syslog(
                        dispatch_args[0] as i32,
                        dispatch_args[1],
                        dispatch_args[2] as i32,
                        frame.is_from_user(),
                    ),
                    SYS_FSYNC => {
                        warn!("SYS_FSYNC has not yet been implemented");
                        Ok(0)
                    }
                    _ => {
                        log::error!(
                            "Unsupported syscall ID: {} -> {}, args: {:?}",
                            dispatch_nr,
                            syscall_number_to_str(dispatch_nr),
                            dispatch_args
                        );
                        Err(SystemError::ENOSYS)
                    }
                };
                let rax_value: usize = match &r {
                    Ok(v) => *v,
                    Err(e) => e.to_posix_errno() as i64 as u64 as usize,
                };
                frame.set_return_value(rax_value);
            }
        }

        // Unified ptrace syscall-exit-stop: every path must go through exit-stop.
        ProcessControlBlock::ptrace_report_syscall_exit(Self::current_flags());

        // Return the return-value register (ptrace may have rewritten it via POKEUSER);
        return Ok(frame.get_syscall_return());
    }

    pub fn put_string(
        s: *const u8,
        front_color: u32,
        back_color: u32,
    ) -> Result<usize, SystemError> {
        // todo: 删除这个系统调用
        let s = check_and_clone_cstr(s, Some(4096))?
            .into_string()
            .map_err(|_| SystemError::EINVAL)?;
        let fr = (front_color & 0x00ff0000) >> 16;
        let fg = (front_color & 0x0000ff00) >> 8;
        let fb = front_color & 0x000000ff;
        let br = (back_color & 0x00ff0000) >> 16;
        let bg = (back_color & 0x0000ff00) >> 8;
        let bb = back_color & 0x000000ff;
        print!("\x1B[38;2;{fr};{fg};{fb};48;2;{br};{bg};{bb}m{s}\x1B[0m");
        return Ok(s.len());
    }
}

#[inline(never)]
pub fn syscall_init() -> Result<(), SystemError> {
    syscall_table_init()?;
    Ok(())
}
