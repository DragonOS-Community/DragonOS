use core::{
    fmt,
    str::FromStr,
    sync::atomic::{AtomicUsize, Ordering},
};

use super::RawPid;

impl fmt::Display for RawPid {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.0)
    }
}

impl FromStr for RawPid {
    type Err = core::num::ParseIntError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        let pid = usize::from_str(s)?;
        Ok(RawPid(pid))
    }
}

impl RawPid {
    /// This RawPid has not been assigned yet and will be initialized later.
    /// This state should only appear during process/thread creation.
    pub const UNASSIGNED: RawPid = RawPid(usize::MAX - 1);
    pub const MAX_VALID: RawPid = RawPid(usize::MAX - 32);

    pub fn is_valid(&self) -> bool {
        self.0 >= Self::MAX_VALID.0
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProcessState {
    /// The process is running on a CPU or in a run queue.
    Runnable,
    /// The process is waiting for an event to occur.
    /// The bool indicates whether the wait is interruptible.
    /// - If true, pending signals may interrupt the wait.
    /// - If false, only an explicit resource wake completes the sleep.
    Blocked(bool),
    /// An uninterruptible resource wait that fatal signals may wake.
    /// Corresponds to Linux TASK_UNINTERRUPTIBLE | TASK_WAKEKILL.
    BlockedKillable,
    /// An idle uninterruptible wait that does not contribute to load average.
    BlockedIdle,
    /// The process was stopped by a signal.
    Stopped,
    /// The process has exited; usize holds the raw wait status used by Linux wait(2) family.
    ///
    /// Normal exit: `(exit_code & 0xff) << 8`; signal termination: signal number in the low 7 bits.
    /// wait4/waitpid return this value as-is; only waitid `si_status` needs decoding from it.
    Exited(usize),
}

#[repr(u8)]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ExitState {
    Running = 0,
    Zombie = 1,
    Dead = 2,
    /// A consuming ptrace waiter owns the zombie while it detaches and decides
    /// whether to cascade it to the natural parent or reap it finally.
    TraceClaimed = 3,
}

impl ExitState {
    pub(super) fn from_u8(v: u8) -> Self {
        match v {
            1 => ExitState::Zombie,
            2 => ExitState::Dead,
            3 => ExitState::TraceClaimed,
            _ => ExitState::Running,
        }
    }
}

mod state_bits {
    pub const TASK_RUNNING: u32 = 0x0000;
    pub const TASK_INTERRUPTIBLE: u32 = 0x0001;
    pub const TASK_UNINTERRUPTIBLE: u32 = 0x0002;
    pub const TASK_NOLOAD: u32 = 0x0400;
    pub const TASK_IDLE: u32 = TASK_UNINTERRUPTIBLE | TASK_NOLOAD;
    pub const TASK_WAKEKILL: u32 = 0x0100;
    pub const TASK_KILLABLE: u32 = TASK_UNINTERRUPTIBLE | TASK_WAKEKILL;
    pub const TASK_STOPPED: u32 = 0x0004;
    pub const TASK_DEAD_MARKER: u32 = 0x0080;
    pub const EXIT_CODE_SHIFT: u32 = 12;
}

#[allow(dead_code)]
impl ProcessState {
    #[inline(always)]
    pub fn is_runnable(&self) -> bool {
        return matches!(self, ProcessState::Runnable);
    }

    #[inline(always)]
    pub const fn is_blocked(&self) -> bool {
        matches!(
            self,
            ProcessState::Blocked(_) | ProcessState::BlockedKillable | ProcessState::BlockedIdle
        )
    }
    #[inline(always)]
    pub const fn is_blocked_interruptable(&self) -> bool {
        return matches!(self, ProcessState::Blocked(true));
    }

    /// A fatal-only sleep; ordinary signals and return-to-user work do not wake it.
    #[inline(always)]
    pub const fn is_killable(&self) -> bool {
        matches!(self, Self::BlockedKillable)
    }

    /// Sleeps contributing to the runqueue's uninterruptible load count.
    #[inline(always)]
    pub const fn contributes_to_load(&self) -> bool {
        matches!(self, Self::Blocked(false) | Self::BlockedKillable)
    }

    /// Returns `true` if the process state is [`Exited`].
    #[inline(always)]
    pub fn is_exited(&self) -> bool {
        return matches!(self, ProcessState::Exited(_));
    }

    /// Returns `true` if the process state is [`Stopped`].
    ///
    /// [`Stopped`]: ProcessState::Stopped
    #[inline(always)]
    pub fn is_stopped(&self) -> bool {
        matches!(self, ProcessState::Stopped)
    }

    /// Returns raw wait status if the process state is [`Exited`].
    #[inline(always)]
    pub fn raw_wstatus(&self) -> Option<usize> {
        match self {
            ProcessState::Exited(code) => Some(*code),
            _ => None,
        }
    }

    /// Returns raw wait status if the process state is [`Exited`].
    ///
    /// Kept for existing call sites; new wait code should prefer
    /// [`ProcessState::raw_wstatus`] to avoid confusing raw wait status with
    /// the user-visible exit code.
    #[inline(always)]
    pub fn exit_code(&self) -> Option<usize> {
        self.raw_wstatus()
    }

    #[inline]
    pub const fn to_u32(self) -> u32 {
        match self {
            ProcessState::Runnable => state_bits::TASK_RUNNING,
            ProcessState::Blocked(true) => state_bits::TASK_INTERRUPTIBLE,
            ProcessState::Blocked(false) => state_bits::TASK_UNINTERRUPTIBLE,
            ProcessState::BlockedKillable => state_bits::TASK_KILLABLE,
            ProcessState::BlockedIdle => state_bits::TASK_IDLE,
            ProcessState::Stopped => state_bits::TASK_STOPPED,
            ProcessState::Exited(code) => {
                state_bits::TASK_DEAD_MARKER | ((code as u32) << state_bits::EXIT_CODE_SHIFT)
            }
        }
    }

    #[inline]
    pub fn from_u32(val: u32) -> Self {
        if val & state_bits::TASK_DEAD_MARKER != 0 {
            let code = (val >> state_bits::EXIT_CODE_SHIFT) as usize;
            ProcessState::Exited(code)
        } else {
            match val {
                v if v == state_bits::TASK_RUNNING => ProcessState::Runnable,
                v if v == state_bits::TASK_INTERRUPTIBLE => ProcessState::Blocked(true),
                v if v == state_bits::TASK_UNINTERRUPTIBLE => ProcessState::Blocked(false),
                v if v == state_bits::TASK_IDLE => ProcessState::BlockedIdle,
                v if v == state_bits::TASK_KILLABLE => ProcessState::BlockedKillable,
                v if v == state_bits::TASK_STOPPED => ProcessState::Stopped,
                _ => {
                    panic!(
                        "ProcessState::from_u32: corrupted state value 0x{val:08x}, \
                         this indicates memory corruption or a kernel bug"
                    );
                }
            }
        }
    }
}

// State storage must not confuse TASK_KILLABLE with the exited-state marker.
const _: () = {
    assert!(ProcessState::BlockedKillable.to_u32() == 0x102);
    assert!(state_bits::TASK_KILLABLE & state_bits::TASK_DEAD_MARKER == 0);
    assert!(ProcessState::BlockedKillable.is_blocked());
    assert!(ProcessState::BlockedKillable.contributes_to_load());
    assert!(ProcessState::BlockedKillable.is_killable());
    assert!(!ProcessState::Blocked(true).contributes_to_load());
    assert!(!ProcessState::Blocked(false).is_killable());
    assert!(ProcessState::BlockedIdle.to_u32() == 0x402);
    assert!(state_bits::TASK_IDLE & state_bits::TASK_DEAD_MARKER == 0);
    assert!(ProcessState::BlockedIdle.is_blocked());
    assert!(!ProcessState::BlockedIdle.contributes_to_load());
    assert!(!ProcessState::BlockedIdle.is_blocked_interruptable());
    assert!(!ProcessState::BlockedIdle.is_killable());
};

bitflags! {
    /// Process control block flags.
    pub struct ProcessFlags: usize {
        /// This PCB represents a kernel thread.
        const KTHREAD = 1 << 0;
        /// This process needs to be scheduled.
        const NEED_SCHEDULE = 1 << 1;
        /// Process shares resources with its parent due to vfork.
        const VFORK = 1 << 2;
        /// Process cannot be frozen.
        const NOFREEZE = 1 << 3;
        /// Process is exiting.
        const EXITING = 1 << 4;
        /// Process was woken up by a terminating signal.
        const WAKEKILL = 1 << 5;
        /// Process exited due to receiving a signal (killed by a signal).
        const SIGNALED = 1 << 6;
        /// Process needs to be migrated to another CPU.
        const NEED_MIGRATE = 1 << 7;
        /// Randomized virtual address space; primarily used for dynamic linker
        /// loading.
        const RANDOMIZE = 1 << 8;
        /// Process has a pending signal (a fast-check flag).
        /// Equivalent to Linux's TIF_SIGPENDING.
        const HAS_PENDING_SIGNAL = 1 << 9;
        /// Process needs to restore a previously saved signal mask.
        const RESTORE_SIG_MASK = 1 << 10;
        /// Forked but didn't exec.
        const FORKNOEXEC = 1 << 11;
        /// Process needs to handle rseq before returning to userspace.
        const NEED_RSEQ = 1 << 12;
        /// Process is waiting for an I/O operation to complete (used for iowait
        /// accounting).
        const IN_IOWAIT = 1 << 13;
        /// First user return must perform the best-effort CLONE_CHILD_SETTID write.
        const NEED_CHILD_TID = 1 << 14;
        /// PID links and visible-thread accounting have already been released.
        const PID_UNHASHED = 1 << 15;
        /// Task is currently traced by another task.
        const PTRACED = 1 << 16;
        /// PTRACE_SEIZE was used to attach (not PTRACE_ATTACH/TRACEME).
        const PT_SEIZED = 1 << 17;
        /// A ptrace stop/attach transition is in flight; guards re-entrancy.
        const TRAPPING = 1 << 18;
        /// A deferred ptrace stop is pending; consumed on return-to-user path.
        const PENDING_PTRACE_STOP = 1 << 19;
        /// Tracee is reporting a PTRACE_EVENT_STOP (seized initial/event stop).
        const PTRACE_EVENT_STOP = 1 << 20;
        /// PTRACE_O_TRACESYSGOOD-style syscall-stop reporting (0x80 in status).
        const TRACE_SYSCALL = 1 << 21;
        /// Single-step (TF) tracing requested by the debugger.
        const TRACE_SINGLESTEP = 1 << 22;
        /// PTRACE_SYSEMU: skip the syscall on resume.
        const TRACE_SYSEMU = 1 << 23;
        /// Task has hardware debug registers (DR0-3/DR7) configured via
        /// PTRACE_POKEUSER; context switch loads/clears them accordingly.
        const HW_DEBUG_REGS = 1 << 24;
        /// x86 #DB work is recorded and must be committed/restored at the
        /// return-to-user boundary, never in exception context.
        const PENDING_DEBUG = 1 << 25;
        /// Deferred memory.high reclaim/backpressure at a lock-free user boundary.
        const NEED_MEMORY_HIGH = 1 << 26;
        /// Defer dirty-page throttling until resource locks are released.
        const NEED_DIRTY_BALANCE = 1 << 34;
        /// cgroup freezer work at a lock-free user-return boundary.
        const NEED_CGROUP_FREEZE = 1 << 27;
        /// Job-control stop deferred until a lock-free task-context boundary.
        const PENDING_GROUP_STOP = 1 << 28;
        /// Lexically scoped reserve access; never inherited by fork.
        const RECLAIM_RESERVE = 1 << 31;
        const OOM_EXIT_RESERVE = 1 << 32;
        const WRITEBACK_RESERVE = 1 << 33;
        /// Native x86 panic diagnostics or unwinding are active on this task.
        #[cfg(all(target_arch = "x86_64", not(feature = "pvm")))]
        const PANICKING = 1 << 35;
        /// Selftest-only ordinary heap denial; never inherited by fork.
        #[cfg(feature = "mm_selftest")]
        const OOM_HEAP_DENIED = 1 << 29;
        /// A committed selftest OOM victim remains denied through exit.
        #[cfg(feature = "mm_selftest")]
        const OOM_HEAP_VICTIM = 1 << 30;
    }
}

impl ProcessFlags {
    pub const fn fork_inherited(&self) -> Self {
        Self::from_bits_truncate(self.bits & Self::RANDOMIZE.bits)
    }

    pub const fn exit_to_user_mode_work(&self) -> Self {
        Self::from_bits_truncate(self.bits & Self::exit_to_user_mode_mask())
    }

    pub const fn exit_to_user_mode_mask() -> usize {
        Self::NEED_SCHEDULE.bits
            | Self::HAS_PENDING_SIGNAL.bits
            | Self::NEED_RSEQ.bits
            | Self::PENDING_PTRACE_STOP.bits
            | Self::PENDING_DEBUG.bits
            | Self::NEED_MEMORY_HIGH.bits
            | Self::NEED_DIRTY_BALANCE.bits
            | Self::NEED_CGROUP_FREEZE.bits
            | Self::PENDING_GROUP_STOP.bits
            | Self::NEED_CHILD_TID.bits
    }

    /// Test and clear flags.
    ///
    /// ## Parameters
    ///
    /// - `rhs`: The flags to test and clear.
    ///
    /// ## Returns
    ///
    /// `true` if the flags were set before clearing, otherwise `false`.
    pub const fn test_and_clear(&mut self, rhs: Self) -> bool {
        let r = (self.bits & rhs.bits) != 0;
        self.bits &= !rhs.bits;
        r
    }
}

/// Atomic storage for process flags.
#[derive(Debug, Default)]
pub struct AtomicProcessFlags {
    bits: AtomicUsize,
}
impl AtomicProcessFlags {
    pub const fn new() -> Self {
        Self {
            bits: AtomicUsize::new(0),
        }
    }

    /// Restore a selftest scope without clearing a concurrently committed
    /// victim's sticky denial, or briefly exposing its heap to an interrupt.
    #[cfg(feature = "mm_selftest")]
    pub(crate) fn finish_oom_heap_scope(&self, was_denied: bool) {
        if was_denied {
            return;
        }
        let _ = self
            .bits
            .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |bits| {
                Some(if bits & ProcessFlags::OOM_HEAP_VICTIM.bits() != 0 {
                    bits | ProcessFlags::OOM_HEAP_DENIED.bits()
                } else {
                    bits & !ProcessFlags::OOM_HEAP_DENIED.bits()
                })
            });
    }

    #[inline]
    pub fn insert(&self, flags: ProcessFlags) {
        self.bits.fetch_or(flags.bits(), Ordering::Relaxed);
    }

    #[inline]
    pub fn remove(&self, flags: ProcessFlags) {
        self.bits.fetch_and(!flags.bits(), Ordering::Relaxed);
    }

    #[inline]
    pub fn contains(&self, flags: ProcessFlags) -> bool {
        (self.bits.load(Ordering::Relaxed) & flags.bits()) == flags.bits()
    }

    /// Once task exit has committed, unwinding to a syscall would resume a
    /// partially dismantled task. A second panic cannot safely unwind either.
    #[cfg(all(target_arch = "x86_64", not(feature = "pvm"), target_os = "none"))]
    pub(crate) fn try_begin_panic(&self) -> bool {
        let old = self
            .bits
            .fetch_or(ProcessFlags::PANICKING.bits(), Ordering::Relaxed);
        old & (ProcessFlags::PANICKING | ProcessFlags::EXITING).bits() == 0
    }

    #[inline]
    pub fn test_and_clear(&self, flags: ProcessFlags) -> bool {
        let old = self.bits.fetch_and(!flags.bits(), Ordering::Relaxed);
        (old & flags.bits()) != 0
    }

    #[inline]
    pub fn intersects(&self, flags: ProcessFlags) -> bool {
        (self.bits.load(Ordering::Relaxed) & flags.bits()) != 0
    }

    #[inline]
    pub fn load(&self) -> ProcessFlags {
        ProcessFlags::from_bits_truncate(self.bits.load(Ordering::Relaxed))
    }

    #[inline]
    pub fn store(&self, flags: ProcessFlags) {
        self.bits.store(flags.bits(), Ordering::Relaxed);
    }
}
