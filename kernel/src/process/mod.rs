pub mod abi;
pub(crate) mod children;
pub mod cputime;
pub mod cred;
pub mod exec;
pub(crate) mod exec_args;
mod exec_cred;
pub mod execve;
pub mod exit;
pub mod fork;
pub mod geteuid;
pub mod idle;
pub mod itimer;
pub mod kthread;
pub mod namespace;
pub mod pid;
pub mod pidfd;
pub mod posix_timer;
pub mod preempt;
pub mod process_group;
pub mod ptrace;
pub mod resource;
pub mod rseq;
pub mod seccomp;
pub mod session;
pub mod shebang;
pub mod signal;
pub mod stdio;
pub mod syscall;
pub mod trace;
#[cfg(target_arch = "x86_64")]
pub mod uprobe;
pub mod usermodehelper;
pub mod wait;

use core::sync::atomic::AtomicUsize;

mod info;
mod kstack;
mod manager;
mod sched_info;
mod state;
mod task;
pub(crate) use task::run_resource_birth_selftest;

int_like!(RawPid, AtomicRawPid, usize, AtomicUsize);

pub use cputime::ProcessCpuTime;
pub(crate) use cred::Cred;
#[allow(unused_imports)]
pub(crate) use info::TASK_COMM_LEN;
pub use info::{ProcessBasicInfo, ProcessSignalInfo, ThreadInfo};
pub use itimer::ProcessItimers;
#[allow(unused_imports)]
pub use kstack::KernelStack;
#[cfg(target_arch = "loongarch64")]
pub(crate) use kstack::BSP_IDLE_STACK_SPACE;
#[allow(unused_imports)]
pub(crate) use manager::SchedChangeRequest;
pub(crate) use manager::{
    account_context_switch, account_successful_fork, dec_visible_thread_count,
    inc_visible_thread_count, lock_fs_refs_copy, lock_fs_refs_pivot, snapshot_all_processes,
    snapshot_all_processes_into, CurrentTask, FsRefsReadGuard,
};
#[allow(unused_imports)]
pub use manager::{
    max_threads, nr_context_switches, nr_threads, set_max_threads, total_forks, ProcessManager,
};
use manager::{PTRACE_RELATION_LOCK, __PROCESS_MANAGEMENT_INIT_DONE};
pub(crate) use process_group::Pgid;
#[allow(unused_imports)]
pub(crate) use sched_info::NewTaskPlacement;
#[allow(unused_imports)]
pub use sched_info::{PiProtected, ProcessSchedulerInfo};
pub use state::{AtomicProcessFlags, ExitState, ProcessFlags, ProcessState};
pub use task::{ProcessControlBlock, RcuReadGuard};

pub fn process_init() {
    ProcessManager::init();
}

/// A single strong reference transferred through the switch ABI. The outgoing
/// stack may never resume, so neither owner can be borrowed from that stack.
#[repr(transparent)]
pub(crate) struct SwitchOwner(*const ());

impl SwitchOwner {
    #[inline]
    pub(crate) fn new(task: alloc::sync::Arc<ProcessControlBlock>) -> Self {
        Self(alloc::sync::Arc::into_raw(task).cast())
    }

    #[inline]
    unsafe fn into_task(self) -> alloc::sync::Arc<ProcessControlBlock> {
        // SAFETY: the private constructor transferred exactly one Arc.
        unsafe { alloc::sync::Arc::from_raw(self.0.cast()) }
    }
}

/// Encode the optional destination in one register without depending on
/// Option's layout or reserving any processor identifier.
#[repr(transparent)]
pub(crate) struct SwitchTarget(u64);

impl SwitchTarget {
    #[inline]
    pub(crate) fn new(cpu: Option<crate::smp::cpu::ProcessorId>) -> Self {
        Self(cpu.map_or(u64::MAX, |id| u64::from(id.data())))
    }

    #[inline]
    fn cpu(self) -> Option<crate::smp::cpu::ProcessorId> {
        (self.0 != u64::MAX).then(|| crate::smp::cpu::ProcessorId::new(self.0 as u32))
    }
}

/// # Safety
/// Only the switch trampoline may call this, once on the incoming stack,
/// with both architecture locks held and the three arguments intact.
#[cfg(any(target_arch = "x86_64", target_arch = "riscv64"))]
#[inline(never)]
pub(crate) unsafe extern "C" fn switch_finish_hook(
    prev: SwitchOwner,
    next: SwitchOwner,
    target: SwitchTarget,
) {
    unsafe { ProcessManager::switch_finish_hook(prev.into_task(), next.into_task(), target.cpu()) };
}
