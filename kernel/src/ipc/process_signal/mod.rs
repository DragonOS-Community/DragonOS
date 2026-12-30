//! Thread-group signal identity and lifecycle, shared only by CLONE_THREAD.
mod child_wait;
mod cpu_time;
mod exec;
mod job_control;
mod pending;

use core::fmt::Debug;
use core::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use alloc::sync::{Arc, Weak};

use system_error::SystemError;

use self::child_wait::ChildWaitQueue;
use crate::{
    arch::ipc::signal::{SigSet, Signal},
    cgroup::memory::{accounting::KernelByteKind, object::ObjectAccount, owned::OwnedBox},
    ipc::signal_types::{SigCode, SigPending, SignalFlags},
    libs::rwlock::{RwLock, RwLockReadGuard, RwLockWriteGuard},
    libs::spinlock::{SpinLock, SpinLockGuard},
    libs::wait_queue::WaitQueue,
    mm::{allocation::MemoryAllocationError, ucontext::AddressSpace},
    process::{
        pid::{Pid, PidType},
        resource::RUsage,
        ProcessControlBlock, RawPid,
    },
};

/// Producer state for the old leader of a non-leader exec transaction.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum GroupExecLeaderPhase {
    Pending,
    Exiting,
    Ready,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum GroupExecCancelResult {
    Canceled,
    Committed,
    NotOwner,
}

#[repr(u8)]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum NaturalParentNotifyPhase {
    Idle,
    Pending,
    Done,
}

/// Non-copyable proof that a caller owns the one natural-parent notification
/// transaction for a particular leader.
#[derive(Debug)]
pub struct NaturalParentNotifyToken {
    owner: Weak<ProcessControlBlock>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ReapTransition {
    Blocked,
    NotZombie,
    Reportable,
    TraceClaimed,
    Reaped,
}

pub struct ProcessSignalState {
    body: OwnedBox<ProcessSignalStateData>,
}

/// The uniquely allocated thread-group entity. Observing its Arc identity
/// does not create another entity or retain its storage after last strong drop.
struct ProcessSignalStateData {
    inner: RwLock<InnerProcessSignalState>,
    /// Monotonic observation of established GROUP_EXIT. Scheduler readers
    /// cannot nest the authoritative inner lock underneath rq.
    group_exit_started: AtomicBool,
    /// Written once under inner, published by group_exit_started. Readers
    /// include the terminal init exit path, which cannot wait for inner.
    group_exit_code: AtomicUsize,
    /// Linux signal_struct::live belongs to the group, even across leader changes.
    live: AtomicUsize,
    group_exec_wait_queue: WaitQueue,
    /// Child state changes belong to the thread group, not its current leader.
    /// Unlike the per-task trapping queue, this survives a leader's exit.
    child_wait_queue: ChildWaitQueue,
    children: SpinLock<crate::process::children::Children>,
    /// Reaped child usage follows the thread group across leader changes.
    children_rusage: SpinLock<RUsage>,
    pending: SpinLock<SigPending>,
    posix_timers: SpinLock<crate::process::posix_timer::ProcessPosixTimers>,
    cpu_events: Arc<crate::time::cpu_events::CpuEventDomain>,
    cpu_time_adjustment: SpinLock<crate::sched::cputime::AdjustedCpuTime>,
}

impl Debug for ProcessSignalState {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("ProcessSignalState").finish()
    }
}

pub struct InnerProcessSignalState {
    /// 进程级信号投递的轮转游标，对应 Linux `signal_struct::curr_target`。
    pub curr_target: Option<Weak<ProcessControlBlock>>,
    pub flags: SignalFlags,
    /// 最近一次 job-control stop 的信号号，用于 wait(WSTOPPED) 填充 WSTOPSIG。
    pub stop_signal: Signal,
    /// Identity of the current thread-group stop transaction. Zero is reserved
    /// for the initial state; begin/cancel transitions advance it so delayed
    /// ptrace participants cannot complete a later stop.
    group_stop_generation: u64,
    /// Generation-bound participants which have yet to reach their own safe
    /// stop boundary, including both ordinary and ptraced group members.
    group_stop_pending_ptraced: usize,
    /// 线程组 exec（de-thread）当前执行者
    pub group_exec_task: Option<Weak<ProcessControlBlock>>,
    /// 线程组 exec（de-thread）等待计数（仿照 Linux 的 signal_struct::notify_count）
    pub group_exec_notify_count: isize,
    /// Stable old leader and its producer state for non-leader exec.
    group_exec_old_leader: Option<Weak<ProcessControlBlock>>,
    group_exec_leader_phase: Option<GroupExecLeaderPhase>,
    /// Monotonically increasing transaction generation. Zero is reserved for
    /// the absence of a per-task token.
    group_exec_generation: u64,
    /// The mm selected by the OOM killer for this thread group.
    ///
    /// The reserve entitlement is not decided by this metadata alone. Callers
    /// must go through `oom::current_is_oom_victim()`, which also verifies that
    /// the task is already fatal/exiting.
    pub oom_tgid: Option<RawPid>,
    pub oom_mm_id: Option<u64>,
    pub oom_mm: Option<Arc<AddressSpace>>,
    pub pids: [Option<Arc<Pid>>; PidType::PIDTYPE_MAX],
}

impl ProcessSignalState {
    pub(crate) fn try_new_for(
        creator: &Arc<ObjectAccount>,
    ) -> Result<Arc<Self>, MemoryAllocationError> {
        let storage = OwnedBox::prepare(creator, KernelByteKind::SlabUnreclaimable)?
            .try_allocate()
            .map_err(|_| SystemError::ENOMEM)?;
        let inner = InnerProcessSignalState::try_default()?;
        let body = storage.init(ProcessSignalStateData {
            inner: RwLock::new(inner),
            group_exit_started: AtomicBool::new(false),
            group_exit_code: AtomicUsize::new(0),
            live: AtomicUsize::new(1),
            group_exec_wait_queue: WaitQueue::default(),
            child_wait_queue: ChildWaitQueue::new(),
            children: SpinLock::new(Default::default()),
            children_rusage: SpinLock::new(RUsage::default()),
            pending: SpinLock::new(SigPending::default()),
            posix_timers: SpinLock::new(crate::process::posix_timer::ProcessPosixTimers::default()),
            cpu_events: crate::time::cpu_events::CpuEventDomain::try_new_for(creator)?,
            cpu_time_adjustment: SpinLock::new(crate::sched::cputime::AdjustedCpuTime::default()),
        });
        Ok(Arc::try_new(Self { body }).map_err(|_| SystemError::ENOMEM)?)
    }

    pub(crate) fn add_child_rusage(&self, usage: &RUsage) {
        self.body
            .children_rusage
            .lock()
            .add_assign_saturating(usage);
    }

    pub(crate) fn children_rusage(&self) -> RUsage {
        *self.body.children_rusage.lock()
    }

    pub(crate) fn cpu_time_adjustment(&self) -> &SpinLock<crate::sched::cputime::AdjustedCpuTime> {
        &self.body.cpu_time_adjustment
    }

    pub(crate) fn posix_timers(
        &self,
    ) -> &SpinLock<crate::process::posix_timer::ProcessPosixTimers> {
        &self.body.posix_timers
    }

    /// Called once at thread publication, after the group exec/exit check.
    pub(crate) fn publish_thread(&self) {
        let previous = self.body.live.fetch_add(1, Ordering::Relaxed);
        assert_ne!(previous, 0, "cannot publish a thread into a dead group");
    }

    /// Only the last live thread performs group finalization.
    pub(crate) fn exit_thread_is_last(&self) -> bool {
        let previous = self.body.live.fetch_sub(1, Ordering::AcqRel);
        assert_ne!(previous, 0, "thread-group live count underflow");
        previous == 1
    }

    pub(crate) fn group_exiting(&self) -> bool {
        self.body.group_exit_started.load(Ordering::Acquire)
    }

    fn inner(&self) -> RwLockReadGuard<'_, InnerProcessSignalState> {
        self.body.inner.read_irqsave()
    }

    pub(crate) fn children(&self) -> &SpinLock<crate::process::children::Children> {
        &self.body.children
    }

    pub(crate) fn child_wait_queue(&self) -> &ChildWaitQueue {
        &self.body.child_wait_queue
    }

    fn inner_mut(&self) -> RwLockWriteGuard<'_, InnerProcessSignalState> {
        self.body.inner.write_irqsave()
    }

    pub fn inner_read(&self) -> RwLockReadGuard<'_, InnerProcessSignalState> {
        self.inner()
    }

    /// Transfer the old strong mm reference to the caller. It may be the last
    /// reference, so its destruction must happen outside signal/task locks.
    #[must_use]
    pub fn record_oom_victim_mm(
        &self,
        tgid: RawPid,
        mm: &Arc<AddressSpace>,
    ) -> Option<Arc<AddressSpace>> {
        let mut g = self.inner_mut();
        g.oom_tgid = Some(tgid);
        g.oom_mm_id = Some(mm.id());
        g.oom_mm.replace(mm.clone())
    }

    pub fn clear_oom_mm_if(&self, tgid: RawPid, mm_id: u64) -> bool {
        let mut g = self.inner_mut();
        if g.oom_tgid != Some(tgid) || g.oom_mm_id != Some(mm_id) {
            return false;
        }
        g.oom_tgid = None;
        g.oom_mm_id = None;
        g.oom_mm = None;
        true
    }

    pub fn oom_victim_mm_matches(&self, tgid: RawPid) -> bool {
        let g = self.inner();
        g.oom_tgid == Some(tgid) && g.oom_mm.is_some()
    }

    /// Observe the mm actually selected for this thread group, not a task's
    /// possibly replaced current mm. The observer must not pin its final drop.
    pub(crate) fn recorded_oom_victim(&self, tgid: RawPid) -> Option<(u64, Weak<AddressSpace>)> {
        let g = self.inner();
        if g.oom_tgid != Some(tgid) {
            return None;
        }
        let mm = g.oom_mm.as_ref()?;
        let id = g.oom_mm_id?;
        (id == mm.id()).then(|| (id, Arc::downgrade(mm)))
    }

    pub fn curr_target(&self) -> Option<Arc<ProcessControlBlock>> {
        self.inner().curr_target.as_ref().and_then(Weak::upgrade)
    }

    pub fn set_curr_target(&self, task: &Arc<ProcessControlBlock>) {
        self.inner_mut().curr_target = Some(Arc::downgrade(task));
    }

    pub fn clear_curr_target(&self) {
        self.inner_mut().curr_target = None;
    }

    // ===== Signal flags helpers =====
    pub fn flags(&self) -> SignalFlags {
        self.inner().flags
    }

    pub fn flags_contains(&self, flag: SignalFlags) -> bool {
        self.inner().flags.contains(flag)
    }

    pub fn flags_insert(&self, flag: SignalFlags) {
        let mut g = self.inner_mut();
        g.flags.insert(flag);
    }

    pub fn flags_remove(&self, flag: SignalFlags) {
        let mut g = self.inner_mut();
        g.flags.remove(flag);
    }

    pub fn flags_test_and_clear(&self, flag: SignalFlags, clear: bool) -> bool {
        let mut g = self.inner_mut();
        if !g.flags.contains(flag) {
            return false;
        }
        if clear {
            g.flags.remove(flag);
        }
        true
    }

    fn weak_matches(
        weak: &Option<Weak<ProcessControlBlock>>,
        task: &Arc<ProcessControlBlock>,
    ) -> bool {
        weak.as_ref()
            .map(|candidate| Weak::ptr_eq(candidate, &Arc::downgrade(task)))
            .unwrap_or(false)
    }

    fn clear_group_exec_locked(g: &mut InnerProcessSignalState) {
        g.flags.remove(SignalFlags::GROUP_EXEC);
        g.group_exec_task = None;
        g.group_exec_old_leader = None;
        g.group_exec_leader_phase = None;
        g.group_exec_notify_count = 0;
    }

    fn try_reap_natural_child_inner(
        &self,
        candidate: &Arc<ProcessControlBlock>,
        consume: bool,
        token: Option<&NaturalParentNotifyToken>,
    ) -> ReapTransition {
        let g = self.inner_mut();
        if g.flags.contains(SignalFlags::GROUP_EXEC)
            && Self::weak_matches(&g.group_exec_old_leader, candidate)
        {
            return ReapTransition::Blocked;
        }

        if candidate.natural_parent_notify_phase() == NaturalParentNotifyPhase::Pending {
            let owns_notification = token
                .map(|token| Weak::ptr_eq(&token.owner, &Arc::downgrade(candidate)))
                .unwrap_or(false);
            if !owns_notification {
                return ReapTransition::Blocked;
            }
        }

        if !candidate.is_zombie() {
            return ReapTransition::NotZombie;
        }
        if !consume {
            return ReapTransition::Reportable;
        }
        if candidate.try_mark_dead_from_zombie() {
            ReapTransition::Reaped
        } else {
            ReapTransition::NotZombie
        }
    }

    // ===== PIDs helpers =====
    pub fn pid(&self, ty: PidType) -> Option<Arc<Pid>> {
        self.inner().pids[ty as usize].clone()
    }

    pub fn set_pid(&self, ty: PidType, pid: Option<Arc<Pid>>) {
        let mut g = self.inner_mut();
        g.pids[ty as usize] = pid;
    }

    // ===== Refcount helpers =====
}

impl Default for InnerProcessSignalState {
    fn default() -> Self {
        Self::try_default().expect("failed to allocate signal actions")
    }
}

impl InnerProcessSignalState {
    fn try_default() -> Result<Self, SystemError> {
        Ok(Self {
            pids: core::array::from_fn(|_| None),
            stop_signal: Signal::SIGSTOP,
            group_stop_generation: 0,
            group_stop_pending_ptraced: 0,
            curr_target: None,
            flags: SignalFlags::empty(),
            group_exec_task: None,
            group_exec_notify_count: 0,
            group_exec_old_leader: None,
            group_exec_leader_phase: None,
            group_exec_generation: 0,
            oom_tgid: None,
            oom_mm_id: None,
            oom_mm: None,
        })
    }
}
