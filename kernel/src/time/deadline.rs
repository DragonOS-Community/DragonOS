//! Fixed-owner monotonic deadline events, sharing the architecture clockevent
//! with the ordinary scheduler tick. This is not a userspace hrtimer API.
use alloc::{boxed::Box, sync::Arc};
use core::{
    alloc::AllocError,
    fmt::Debug,
    sync::atomic::{AtomicBool, AtomicU64, Ordering},
};

#[path = "deadline_queue.rs"]
mod queue;
use queue::{DeadlineQueue, Node};
use system_error::SystemError;

use super::{
    clocksource::HZ,
    tick_common::{run_global_maintenance, tick_handle_periodic},
    timekeeping,
    timer::run_local_timer,
};
use crate::{
    arch::{interrupt::TrapFrame, CurrentIrqArch},
    exception::interrupt_context::IrqContext,
    exception::InterruptArch,
    libs::spinlock::SpinLock,
    mm::percpu::PerCpu,
    sched::cputime::Tick,
    smp::{core::smp_get_processor_id, cpu::ProcessorId},
};

const TICK_NS: u64 = 1_000_000_000 / HZ;
/// Upper bound on how long an idle CPU may skip the periodic tick when no
/// earlier clockevent work is queued. Keeps jiffies, clocksource watchdog and
/// periodic global maintenance within a bounded delay.
#[cfg(target_arch = "x86_64")]
const MAX_IDLE_NS: u64 = TICK_NS.saturating_mul(125);
const MAX_CALLBACKS: usize = 32;
// Regression-only count of ready-queue programming attempts, including fallback.
// Ordinary kernels have no counter or accounting on this path.
#[cfg(feature = "mm_selftest")]
static PROGRAM_ATTEMPTS: [core::sync::atomic::AtomicU64; PerCpu::MAX_CPU_NUM as usize] =
    [const { core::sync::atomic::AtomicU64::new(0) }; PerCpu::MAX_CPU_NUM as usize];
static CONTINUOUS: AtomicBool = AtomicBool::new(false);
static CAPABLE: [AtomicBool; PerCpu::MAX_CPU_NUM as usize] =
    [const { AtomicBool::new(false) }; PerCpu::MAX_CPU_NUM as usize];
// Shared handshake: CPU0 publishes its intent to stop before sampling the
// APs. An AP atomically clears its bit and observes the previous CPU0 bit.
#[cfg(target_arch = "x86_64")]
static IDLE_CPUS: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0);
// Align the whole slot, including the lock written on every local rearm.
#[cfg_attr(target_arch = "x86_64", repr(align(64)))]
struct OwnerQueue {
    lock: SpinLock<Queue>,
}

static QUEUES: [OwnerQueue; PerCpu::MAX_CPU_NUM as usize] = [const {
    OwnerQueue {
        lock: SpinLock::new(Queue::new()),
    }
}; PerCpu::MAX_CPU_NUM as usize];

type Key = (u64, usize);
#[derive(Debug)]
struct Pending {
    event: Arc<DeadlineEvent>,
    generation: u64,
}

// Borrows the detached generation only for the duration of the callback.
pub struct Expiration<'a> {
    pub now_ns: u64,
    pending: &'a Pending,
}

impl Expiration<'_> {
    /// A later explicit arm or cancellation supersedes this delivery.
    /// Callers relying on this observation must serialize those updates.
    pub fn is_current(&self) -> bool {
        self.pending.event.generation.load(Ordering::Acquire) == self.pending.generation
    }
}

struct Queue {
    ready: bool,
    // The clockevent handler will program the final head before returning.
    servicing: bool,
    next_tick: u64,
    // One advisory accounting boundary per CPU. It owns no task references.
    runtime_check: u64,
    runtime_start: u64,
    #[cfg(target_arch = "x86_64")]
    idle_wake: Option<u64>,
    pending: DeadlineQueue,
}
impl Queue {
    const fn new() -> Self {
        Self {
            ready: false,
            servicing: false,
            next_tick: 0,
            runtime_check: u64::MAX,
            runtime_start: 0,
            #[cfg(target_arch = "x86_64")]
            idle_wake: None,
            pending: DeadlineQueue::new(),
        }
    }

    fn arm_runtime_check(&mut self, deadline: u64, start: u64) -> Option<u64> {
        if deadline >= self.next_tick || deadline >= self.runtime_check {
            return None;
        }
        let previous = self.next_deadline();
        // A runtime query can shorten the deadline without accounting any
        // user or system time. Keep the entire unpaid interval until dispatch.
        if self.runtime_check == u64::MAX {
            self.runtime_start = start;
        }
        self.runtime_check = deadline;
        Some(previous)
    }

    /// Advance the phase once and return the number of elapsed boundaries.
    fn consume_ticks(&mut self, now: u64) -> u64 {
        let Some(overdue) = now.checked_sub(self.next_tick) else {
            return 0;
        };
        let periods = overdue / TICK_NS + 1;
        self.next_tick = self
            .next_tick
            .saturating_add(periods.saturating_mul(TICK_NS));
        periods
    }

    /// Bound deferral from the last local tick boundary. An overdue tick
    /// must not start a fresh maintenance interval after a long vCPU stall.
    #[cfg(target_arch = "x86_64")]
    fn idle_limit(&self, now: u64) -> u64 {
        self.next_tick
            .saturating_sub(TICK_NS)
            .min(now)
            .saturating_add(MAX_IDLE_NS)
    }

    fn event_deadline(&self) -> Option<u64> {
        self.pending.first_key().map(|key| key.0)
    }

    fn next_deadline(&self) -> u64 {
        self.effective_deadline(self.event_deadline())
    }

    /// The periodic tick shares the clockevent with queued deadlines.
    fn effective_deadline(&self, event: Option<u64>) -> u64 {
        let tick = self.next_tick;
        #[cfg(target_arch = "x86_64")]
        let tick = self.idle_wake.unwrap_or(tick);
        event.unwrap_or(u64::MAX).min(tick).min(self.runtime_check)
    }

    /// Decide under the owner lock. The producer can migrate as soon as the
    /// lock is released, so return the remote destination, not a need to recheck.
    fn commit_change(
        &self,
        previous: u64,
        owner: ProcessorId,
        cpu: ProcessorId,
    ) -> Option<ProcessorId> {
        // Publishers on either CPU serialize with the final device write.
        if self.servicing {
            return None;
        }
        let next = self.next_deadline();
        if previous == next {
            return None;
        }
        if cpu != owner {
            return Some(owner);
        }
        program_next(cpu, self, next, timekeeping::clockevent_sample);
        None
    }
}

/// The callback runs on the event owner with IRQs disabled, without the
/// owner queue lock. It must not sleep. Returning a deadline rearms the same
/// generation, unless an explicit arm/cancel happened during the callback.
pub trait DeadlineCallback: Debug + Send + Sync {
    fn expire(&self, expiry: Expiration<'_>) -> Option<u64>;
}

#[derive(Debug)]
enum State {
    Spare(Box<Node>),
    Queued(Key),
}

impl State {
    fn queued(&self) -> Option<Key> {
        match self {
            Self::Spare(_) => None,
            Self::Queued(key) => Some(*key),
        }
    }
}

// Only this module can pair an owner ID with a queue guard or access
// the interior of an event's queue-protected state.
mod owner {
    use super::{ProcessorId, Queue, State, QUEUES};
    use crate::libs::spinlock::SpinLockGuard;
    use core::cell::UnsafeCell;

    #[derive(Debug)]
    pub(super) struct EventState {
        owner: ProcessorId,
        value: UnsafeCell<State>,
    }

    // SAFETY: The owner is immutable. Access to the cell requires exclusive
    // access to its owner's guard, including in diagnostics and selftests.
    unsafe impl Sync for EventState {}
    const _: () = {
        fn require_send<T: Send>() {}
        let _ = require_send::<State>;
    };

    impl EventState {
        pub(super) fn new(owner: ProcessorId, state: State) -> Self {
            Self {
                owner,
                value: UnsafeCell::new(state),
            }
        }

        pub(super) fn owner(&self) -> ProcessorId {
            self.owner
        }
    }

    pub(super) struct OwnerGuard {
        owner: ProcessorId,
        guard: SpinLockGuard<'static, Queue>,
    }

    impl OwnerGuard {
        pub(super) fn lock(owner: ProcessorId) -> Self {
            let guard = QUEUES[owner.data() as usize].lock.lock_irqsave();
            Self { owner, guard }
        }

        /// Called during IRQ-off clockevent processing or idle transitions.
        pub(super) fn local_irq_disabled(cpu: ProcessorId) -> Self {
            use crate::{arch::CurrentIrqArch, exception::InterruptArch};
            debug_assert!(!CurrentIrqArch::is_irq_enabled());
            // SAFETY: All callers drop this guard before running callbacks,
            // halting the CPU or restoring local IRQs.
            let guard = unsafe { QUEUES[cpu.data() as usize].lock.lock_irq_disabled() };
            Self { owner: cpu, guard }
        }

        pub(super) fn queue(&mut self) -> &mut Queue {
            &mut self.guard
        }

        pub(super) fn parts<'a>(
            &'a mut self,
            state: &'a EventState,
        ) -> (&'a mut Queue, &'a mut State) {
            assert_eq!(self.owner, state.owner);
            // SAFETY: Both constructors lock the unique static queue for
            // this owner. Neither borrow can outlive the guard or event,
            // and the mutable guard borrow excludes a second projection.
            (&mut self.guard, unsafe { &mut *state.value.get() })
        }
    }
}

use owner::{EventState, OwnerGuard};

#[derive(Debug)]
pub struct DeadlineEvent {
    callback: Arc<dyn DeadlineCallback>,
    // Detached callbacks can check for explicit updates without the owner lock.
    generation: AtomicU64,
    state: EventState,
}

impl DeadlineEvent {
    pub fn new(owner: ProcessorId, callback: Arc<dyn DeadlineCallback>) -> Arc<Self> {
        Self::try_new(owner, callback).expect("deadline event allocation failed")
    }

    pub fn try_new(
        owner: ProcessorId,
        callback: Arc<dyn DeadlineCallback>,
    ) -> Result<Arc<Self>, AllocError> {
        let spare = Node::try_new()?;
        Arc::try_new(Self {
            callback,
            generation: AtomicU64::new(0),
            state: EventState::new(owner, State::Spare(spare)),
        })
    }

    // Explicit changes invalidate even an already detached callback. Both
    // writers are serialized, so publication does not require an atomic RMW.
    fn invalidate_pending(&self) {
        let next = self.generation.load(Ordering::Relaxed).wrapping_add(1);
        self.generation.store(next, Ordering::Release);
    }

    pub fn arm(self: &Arc<Self>, deadline_ns: u64) -> Result<(), SystemError> {
        let owner = self.state.owner();
        // Existing users must be able to restart after clocksource downgrade.
        // Admission requiring sub-tick precision checks supported() separately;
        // already admitted work still receives periodic-tick fallback service.
        if !cfg!(any(target_arch = "x86_64", target_arch = "riscv64"))
            || owner.data() as usize >= QUEUES.len()
        {
            return Err(SystemError::EOPNOTSUPP_OR_ENOTSUP);
        }
        let mut guard = OwnerGuard::lock(owner);
        let (queue, state) = guard.parts(&self.state);
        // Admission and device selection must observe the same pinned CPU.
        let cpu = smp_get_processor_id();
        if !queue.ready || (owner != cpu && !remote_supported()) {
            return Err(SystemError::EOPNOTSUPP_OR_ENOTSUP);
        }
        let key = (deadline_ns, Arc::as_ptr(self) as usize);
        self.invalidate_pending();
        if state.queued() == Some(key) {
            // The node carries no generation until it leaves the queue.
            return Ok(());
        }
        let previous_deadline = queue.next_deadline();
        let mut node = match core::mem::replace(state, State::Queued(key)) {
            State::Spare(mut node) => {
                node.event = Some(self.clone());
                node
            }
            State::Queued(old) => queue
                .pending
                .remove(&old)
                .expect("queued deadline node missing"),
        };
        node.key = key;
        queue.pending.insert(node);
        let notify = queue.commit_change(previous_deadline, owner, cpu);
        drop(guard);
        if let Some(owner) = notify {
            notify_owner(owner);
        }
        Ok(())
    }

    /// Cancel queued work and automatic rearm. A callback that has passed
    /// its generation check may still run to completion.
    pub fn cancel(&self) {
        let owner = self.state.owner();
        if owner.data() as usize >= QUEUES.len() {
            // Such an event can never arm; cancellation remains a safe no-op.
            return;
        }
        let mut guard = OwnerGuard::lock(owner);
        let (queue, state) = guard.parts(&self.state);
        self.invalidate_pending();
        let Some(key) = state.queued() else {
            return;
        };
        let previous_deadline = queue.next_deadline();
        let cpu = smp_get_processor_id();
        let mut node = queue
            .pending
            .remove(&key)
            .expect("queued deadline node missing");
        let retired = node.event.take();
        *state = State::Spare(node);
        let notify = queue.commit_change(previous_deadline, owner, cpu);
        drop(guard);
        drop(retired);
        if let Some(owner) = notify {
            notify_owner(owner);
        }
    }
}

pub fn now_ns() -> u64 {
    timekeeping::monotonic_ns()
}

pub fn supported() -> bool {
    supported_on(smp_get_processor_id())
}

fn supported_on(cpu: ProcessorId) -> bool {
    #[cfg(target_arch = "riscv64")]
    if crate::smp::cpu::smp_cpu_manager_initialized()
        && crate::smp::cpu::smp_cpu_manager().present_cpus_count() > 1
    {
        // Generic remote clockevent IPIs are not implemented on this backend.
        return false;
    }
    cfg!(any(target_arch = "x86_64", target_arch = "riscv64"))
        && CONTINUOUS.load(Ordering::Acquire)
        && CAPABLE[cpu.data() as usize].load(Ordering::Acquire)
}
const fn remote_supported() -> bool {
    cfg!(target_arch = "x86_64")
}

/// New sub-tick consumers may execute on any online CPU. Local fallback is
/// still allowed for already admitted events after a capability downgrade.
pub(crate) fn all_online_supported() -> bool {
    supported()
        && crate::smp::cpu::smp_cpu_manager()
            .online_cpus()
            .iter_cpu()
            .all(|cpu| CAPABLE[cpu.data() as usize].load(Ordering::Acquire))
}

/// Queue readiness is checked authoritatively by arm under its owner lock.
pub(crate) fn global_timer_capable() -> bool {
    let owner = ProcessorId::new(0);
    if !cfg!(any(target_arch = "x86_64", target_arch = "riscv64"))
        || !CONTINUOUS.load(Ordering::Acquire)
        || !crate::smp::cpu::smp_cpu_manager_initialized()
        || !CAPABLE[0].load(Ordering::Acquire)
    {
        return false;
    }
    let manager = crate::smp::cpu::smp_cpu_manager();
    if !manager.is_online_cpu(owner) {
        return false;
    }
    if !remote_supported() && manager.present_cpus_count() > 1 {
        return false;
    }
    true
}

/// Called after dropping the timekeeper write lock. An event deadline must
/// never be driven by jiffies itself: that would stop the tick which advances it.
pub(crate) fn clocksource_changed(continuous: bool) {
    // Keep skip-self notifications and the final local reprogram on one CPU.
    let _pin = crate::process::preempt::PreemptGuard::new();
    CONTINUOUS.store(continuous, Ordering::Release);
    for (index, slot) in QUEUES.iter().enumerate() {
        let ready = slot.lock.lock_irqsave().ready;
        if ready {
            kick_owner(ProcessorId::new(index as u32));
        }
    }
    reprogram_local();
    super::absolute_timer::refresh_deadline_driver();
}

pub fn init_local() {
    let cpu = smp_get_processor_id();
    #[cfg(target_arch = "x86_64")]
    let capable = crate::arch::driver::apic::apic_timer::deadline_capable();
    #[cfg(target_arch = "riscv64")]
    let capable = crate::arch::time::riscv_time_base_freq() > 0;
    #[cfg(not(any(target_arch = "x86_64", target_arch = "riscv64")))]
    let capable = false;
    CAPABLE[cpu.data() as usize].store(capable, Ordering::Release);
    timekeeping::init_jiffies_tick();
    let mut queue = QUEUES[cpu.data() as usize].lock.lock_irqsave();
    queue.next_tick = now_ns().saturating_add(TICK_NS);
    queue.ready = true;
    program_locked(cpu, &queue);
    drop(queue);
    super::absolute_timer::refresh_deadline_driver();
}

#[cfg(all(target_arch = "x86_64", feature = "pvm"))]
pub(crate) fn cancel_local_cpu_start() {
    let cpu = smp_get_processor_id().data() as usize;
    QUEUES[cpu].lock.lock_irqsave().ready = false;
    CAPABLE[cpu].store(false, Ordering::Release);
}

/// Account a short grant before the next periodic tick. Nested groups
/// share the earliest check. A context switch may make it early, but the
/// handler always re-evaluates the actual running task under its rq lock.
#[inline]
pub(crate) fn check_runtime_after(cpu: ProcessorId, remaining: i64, start: u64) {
    if remaining <= 0 || remaining >= TICK_NS as i64 || !supported_on(cpu) {
        return;
    }
    // The owner rq pins the caller. Remote accounting may shorten the
    // running task's credit, so use the same notification as a timer arm.
    let mut guard = OwnerGuard::lock(cpu);
    let queue = guard.queue();
    let deadline = now_ns().saturating_add(remaining as u64);
    let Some(previous) = queue.arm_runtime_check(deadline, start) else {
        return;
    };
    let notify = queue.commit_change(previous, cpu, smp_get_processor_id());
    drop(guard);
    if let Some(owner) = notify {
        notify_owner(owner);
    }
}

pub fn reprogram_local() {
    // Pin before selecting the queue, including for task-context callers.
    let _irq = unsafe { CurrentIrqArch::save_and_disable_irq() };
    reprogram_pinned(smp_get_processor_id());
}

fn reprogram_pinned(cpu: ProcessorId) {
    program_locked(cpu, OwnerGuard::local_irq_disabled(cpu).queue());
}

#[cfg(target_arch = "x86_64")]
fn all_other_online_cpus_idle(idle: u64) -> bool {
    let manager = crate::smp::cpu::smp_cpu_manager();
    manager
        .possible_cpus()
        .iter_cpu()
        .all(|cpu| cpu.data() == 0 || !manager.is_online_cpu(cpu) || idle & (1 << cpu.data()) != 0)
}

/// Prepare the local clockevent after draining pending local softirqs.
#[cfg(target_arch = "x86_64")]
pub(crate) fn enter_idle() {
    let owner = smp_get_processor_id();
    if !supported_on(owner) {
        return;
    }
    let cpu = owner.data();
    let replenish = crate::sched::idle::prepare_idle(cpu as usize);
    let mut guard = OwnerGuard::local_irq_disabled(owner);
    let queue = guard.queue();
    if !queue.ready {
        return;
    }

    queue.runtime_check = u64::MAX;
    // RT periods use the scheduler clock, not the clockevent epoch.
    // Sample the monotonic base first so a deschedule between the two
    // reads cannot postpone replenishment by the duration of the stall.
    let mut wake = u64::MAX;
    if let Some(replenish) = replenish {
        let now = now_ns();
        let remaining = replenish.saturating_sub(
            crate::sched::clock::SchedClock::local_clock_irq_disabled(owner),
        );
        if remaining < TICK_NS {
            // Keep the regular tick, which runs the bandwidth update.
            return;
        }
        wake = now.saturating_add(remaining);
    }

    const { assert!(PerCpu::MAX_CPU_NUM <= u64::BITS) };
    let bit = 1u64 << cpu;
    let idle = IDLE_CPUS.fetch_or(bit, Ordering::AcqRel);
    if cpu == 0 {
        // Once the intent is visible, an AP leaving idle either invalidates
        // our snapshot or sends a clockevent IPI, including during these reads.
        let Some(expire) = all_other_online_cpus_idle(idle)
            .then(super::timer::idle_wake_jiffies)
            .and_then(Result::ok)
        else {
            IDLE_CPUS.fetch_and(!bit, Ordering::Release);
            return;
        };
        if let Some(expire) = expire {
            wake = wake.min(timekeeping::jiffies_deadline_ns(expire));
        }
    }

    // Sample after inspecting the queues. Use the same clock and TSC anchor
    // for the admission check and the locked hardware commit.
    let event = queue.event_deadline();
    let sample = timekeeping::clockevent_sample();
    wake = wake.min(queue.idle_limit(sample.monotonic));
    if cpu == 0 && wake <= sample.monotonic {
        IDLE_CPUS.fetch_and(!bit, Ordering::Release);
        return;
    }
    queue.idle_wake = Some(wake);
    program_next(owner, queue, queue.effective_deadline(event), || sample);
}

#[cfg(target_arch = "x86_64")]
fn take_idle(cpu: u32, time_published: bool) -> Option<u64> {
    let bit = 1u64 << cpu;
    if IDLE_CPUS.load(Ordering::Relaxed) & bit == 0 {
        return None;
    }
    // An AP that sees CPU0's bit clear must be able to use the refreshed
    // jiffies immediately. Publish the catch-up before clearing that bit.
    if cpu == 0 && !time_published {
        timekeeping::advance_jiffies(|_| false);
    }
    Some(IDLE_CPUS.fetch_and(!bit, Ordering::AcqRel))
}

#[cfg(target_arch = "x86_64")]
fn notify_idle_exit(cpu: u32, idle: u64) {
    if cpu != 0 && idle & 1 != 0 {
        // The IPI is asynchronous. Refresh the coarse time base locally
        // before an IRQ handler or a new task can arm a relative timer.
        timekeeping::advance_jiffies(|_| false);
        notify_owner(ProcessorId::new(0));
    }
}

/// Leave idle on a non-timer wake or an aborted halt with IRQs masked.
/// Return whether this CPU already handled the clockevent reprogram.
#[cfg(target_arch = "x86_64")]
pub(crate) fn exit_idle(owner: ProcessorId) -> bool {
    debug_assert_eq!(owner, smp_get_processor_id());
    let cpu = owner.data();
    let Some(idle) = take_idle(cpu, false) else {
        return false;
    };
    let (skipped, rearmed) = {
        let mut guard = OwnerGuard::local_irq_disabled(owner);
        let queue = guard.queue();
        queue.idle_wake = None;
        // Resume the tick from the same sample that charges idle time.
        // Publish before unlock so a later head change will rearm locally
        // or notify this CPU by IPI, including during maintenance below.
        let sample = timekeeping::clockevent_sample();
        let skipped = queue.consume_ticks(sample.monotonic);
        program_next(owner, queue, queue.next_deadline(), || sample);
        (skipped, queue.ready)
    };
    if skipped != 0 {
        crate::sched::cputime::account_tick(Tick::Idle(skipped));
    }
    notify_idle_exit(cpu, idle);
    if cpu == 0 {
        run_global_maintenance();
        run_local_timer();
    }
    rearmed
}

/// Timer publication releases the timer-list lock before checking the owner
/// queue. It either precedes the idle snapshot or sees the armed idle wakeup.
#[cfg(target_arch = "x86_64")]
pub(crate) fn kick_timer_owner(expire_jiffies: u64) {
    let queue = QUEUES[0].lock.lock_irqsave();
    if queue
        .idle_wake
        .is_some_and(|wake| timekeeping::jiffies_deadline_ns(expire_jiffies) < wake)
    {
        drop(queue);
        notify_owner(ProcessorId::new(0));
    }
}

#[cfg(target_arch = "x86_64")]
static OUT_OF_RANGE: AtomicU64 = AtomicU64::new(0);

#[cfg(target_arch = "x86_64")]
pub(crate) fn out_of_range_count() -> u64 {
    OUT_OF_RANGE.load(Ordering::Relaxed)
}

#[cfg(target_arch = "x86_64")]
impl Queue {
    // Bound the device interval without changing the absolute event. The
    // interrupt handler checks time again before delivering any callback.
    fn device_delta(&self, next: u64, now: u64, counter: &AtomicU64) -> u64 {
        let delta = next.saturating_sub(now).max(1);
        let limit = if self.idle_wake.is_some() {
            MAX_IDLE_NS
        } else {
            TICK_NS
        };
        if delta > limit {
            counter.fetch_add(1, Ordering::Relaxed);
            return limit;
        }
        delta
    }
}

#[cfg(target_arch = "x86_64")]
pub(crate) fn device_delta_selftest() -> bool {
    let mut queue = Queue::new();
    let count = AtomicU64::new(0);
    queue.next_tick = TICK_NS + 1;
    let delta = |q: &Queue, now| q.device_delta(q.next_deadline(), now, &count);
    let active = delta(&queue, 1) == TICK_NS
        && delta(&queue, TICK_NS + 2) == 1
        && count.load(Ordering::Relaxed) == 0
        && delta(&queue, 0) == TICK_NS
        && count.load(Ordering::Relaxed) == 1;
    queue.idle_wake = Some(MAX_IDLE_NS);
    let idle = delta(&queue, 0) == MAX_IDLE_NS && count.load(Ordering::Relaxed) == 1;
    queue.idle_wake = Some(u64::MAX);
    active && idle && delta(&queue, 0) == MAX_IDLE_NS && count.load(Ordering::Relaxed) == 2
}

fn program_locked(cpu: ProcessorId, queue: &Queue) {
    program_next(
        cpu,
        queue,
        queue.next_deadline(),
        timekeeping::clockevent_sample,
    );
}

// The owner lock keeps the selected deadline stable through device programming.
fn program_next(
    cpu: ProcessorId,
    queue: &Queue,
    next: u64,
    sample: impl FnOnce() -> timekeeping::ClockeventSample,
) {
    if !queue.ready {
        return;
    }
    #[cfg(feature = "mm_selftest")]
    PROGRAM_ATTEMPTS[cpu.data() as usize].fetch_add(1, Ordering::Relaxed);
    if !supported_on(cpu) {
        #[cfg(target_arch = "x86_64")]
        crate::arch::driver::apic::apic_timer::restore_periodic();
        #[cfg(target_arch = "riscv64")]
        crate::driver::clocksource::timer_riscv::program_deadline_delta(TICK_NS);
        return;
    }
    let sample = sample();
    #[cfg(target_arch = "x86_64")]
    let delta = queue.device_delta(next, sample.monotonic, &OUT_OF_RANGE);
    #[cfg(target_arch = "riscv64")]
    let delta = next.saturating_sub(sample.monotonic).max(1);
    #[cfg(target_arch = "x86_64")]
    crate::arch::driver::apic::apic_timer::program_deadline_delta(delta, sample.tsc);
    #[cfg(target_arch = "riscv64")]
    crate::driver::clocksource::timer_riscv::program_deadline_delta(delta);
}

/// Caller must be pinned through its subsequent local reprogram.
fn kick_owner(owner: ProcessorId) {
    if owner != smp_get_processor_id() {
        notify_owner(owner);
    }
}

/// Do not recheck the caller CPU: a remote producer can migrate after unlock.
fn notify_owner(owner: ProcessorId) {
    #[cfg(not(target_arch = "x86_64"))]
    let _ = owner;
    #[cfg(target_arch = "x86_64")]
    crate::arch::interrupt::ipi::send_ipi(
        crate::exception::ipi::IpiKind::SpecVector(crate::exception::HardwareIrqNumber::new(
            crate::arch::interrupt::ipi::IPI_NUM_CLOCKEVENT.data(),
        )),
        crate::exception::ipi::IpiTarget::Specified(owner),
    );
}

pub(crate) fn handle_clockevent(frame: &TrapFrame, context: &mut IrqContext) {
    let cpu = context.cpu();
    let owner = cpu.data() == 0;
    #[cfg(target_arch = "x86_64")]
    let mut idle = if context.outermost() && !owner {
        take_idle(cpu.data(), false)
    } else {
        None
    };
    let fallback = !supported_on(cpu);
    let mut elapsed = 0;
    let mut maintenance = false;
    let mut runtime_start = None;
    let was_servicing;
    {
        let mut guard = OwnerGuard::local_irq_disabled(cpu);
        let queue = guard.queue();
        was_servicing = core::mem::replace(&mut queue.servicing, true);
        if queue.runtime_check != u64::MAX && queue.runtime_check <= now_ns() {
            runtime_start = Some(queue.runtime_start);
            queue.runtime_check = u64::MAX;
        }
        if owner {
            // Queue before timekeeper, as in deadline programming. Publish
            // the global count before any AP can observe our idle bit clear.
            let advanced = timekeeping::advance_jiffies(|now| {
                elapsed = queue.consume_ticks(now);
                fallback || elapsed != 0
            });
            maintenance = advanced || fallback || elapsed != 0;
            #[cfg(target_arch = "x86_64")]
            if context.outermost() {
                idle = take_idle(cpu.data(), true);
                maintenance |= idle.is_some();
            }
        } else {
            elapsed = queue.consume_ticks(now_ns());
        }
        #[cfg(target_arch = "x86_64")]
        if idle.is_some() {
            queue.idle_wake = None;
        }
    }
    #[cfg(target_arch = "x86_64")]
    if let Some(mask) = idle {
        notify_idle_exit(cpu.data(), mask);
    }
    if maintenance {
        run_global_maintenance();
        #[cfg(not(target_arch = "x86_64"))]
        run_local_timer();
    }
    let tick = fallback || elapsed != 0;
    if tick {
        let current = context.current();
        let charge = Tick::Current {
            pcb: current,
            user_tick: frame.is_from_user(),
        };
        #[cfg(target_arch = "x86_64")]
        let charge = charge.after_idle(idle.is_some(), elapsed);
        tick_handle_periodic(cpu, charge, current);
    } else if let Some(start) = runtime_start {
        crate::sched::check_fair_runtime(cpu, context.current(), start, frame.is_from_user());
    }
    if fallback {
        OwnerGuard::local_irq_disabled(cpu).queue().next_tick = now_ns().saturating_add(TICK_NS);
    }
    let mut remaining = MAX_CALLBACKS;
    let mut rearm: Option<(Pending, u64)> = None;
    loop {
        let (pending, now) = {
            let mut guard = OwnerGuard::local_irq_disabled(cpu);
            // Commit even at the callback limit, before selecting the head
            // for the next dispatch or the final device write.
            if let Some((pending, deadline)) = rearm.take() {
                if let Err(stale) = pending.rearm(&mut guard, deadline) {
                    // A callback destructor can itself acquire the queue.
                    drop(guard);
                    drop(stale);
                    continue;
                }
            }
            let queue = guard.queue();
            // Sample after acquiring the queue. A remote publisher may have
            // replaced the head while we waited for the lock.
            let event = queue.event_deadline();
            let sample = timekeeping::clockevent_sample();
            let now = sample.monotonic;
            // Even after the last callback, commit the latest head under
            // the lock before handing programming back to publishers.
            if remaining == 0 || event.is_none_or(|deadline| deadline > now) {
                queue.servicing = was_servicing;
                program_next(cpu, queue, queue.effective_deadline(event), || sample);
                break;
            }
            let node = queue.pending.pop_first().unwrap();
            (restore_spare(&mut guard, node), now)
        };
        remaining -= 1;
        rearm = pending.dispatch(now);
    }
    // A precise callback may already have delivered the wake. Check coarse
    // timers and the absolute fallback after dropping the owner queue lock,
    // including when the callback budget ran out or the device fell back.
    #[cfg(target_arch = "x86_64")]
    if maintenance {
        run_local_timer();
    }
}

/// Caller holds the owner queue. Restore the single spare before releasing it,
/// so a remote arm can immediately reuse the node even while dispatch is pending.
fn restore_spare(guard: &mut OwnerGuard, mut node: Box<Node>) -> Pending {
    let event = node.event.take().expect("queued deadline event missing");
    let generation = {
        let (_, state) = guard.parts(&event.state);
        assert_eq!(state.queued(), Some(node.key));
        *state = State::Spare(node);
        event.generation.load(Ordering::Relaxed)
    };
    Pending { event, generation }
}

impl Pending {
    fn dispatch(self, now_ns: u64) -> Option<(Self, u64)> {
        let expiry = Expiration {
            now_ns,
            pending: &self,
        };
        if !expiry.is_current() {
            return None;
        }
        let deadline = self.event.callback.expire(expiry)?;
        Some((self, deadline))
    }

    fn rearm(self, guard: &mut OwnerGuard, deadline: u64) -> Result<(), Self> {
        let (_, state) = guard.parts(&self.event.state);
        if self.event.generation.load(Ordering::Relaxed) != self.generation {
            return Err(self);
        }
        let key = (deadline, Arc::as_ptr(&self.event) as usize);
        let State::Spare(mut node) = core::mem::replace(state, State::Queued(key)) else {
            unreachable!("a queued event must have a newer generation");
        };
        // The queue lock still excludes every mutation. Transfer the
        // dispatch reference back to the node without cloning it.
        node.key = key;
        node.event = Some(self.event);
        guard.queue().pending.insert(node);
        Ok(())
    }
}

/// Production generation and queue primitives, without changing interrupt
/// delivery or relying on a userspace test syscall.
pub fn run_selftests() {
    #[cfg(feature = "mm_selftest")]
    deadline_queue_selftest();
    use alloc::sync::Weak;
    #[derive(Debug)]
    struct Probe {
        calls: AtomicU64,
        cancel: AtomicBool,
        arm: AtomicBool,
        event: SpinLock<Weak<DeadlineEvent>>,
    }
    impl DeadlineCallback for Probe {
        fn expire(&self, expiry: Expiration<'_>) -> Option<u64> {
            let now = expiry.now_ns;
            self.calls.fetch_add(1, Ordering::Relaxed);
            if self.cancel.load(Ordering::Relaxed) {
                let event = self.event.lock_irqsave().upgrade();
                event.unwrap().cancel();
            }
            if self.arm.load(Ordering::Relaxed) {
                let event = self.event.lock_irqsave().upgrade();
                event.unwrap().arm(now.saturating_add(2 * TICK_NS)).unwrap();
            }
            Some(now.saturating_add(TICK_NS))
        }
    }
    let _preempt = crate::process::preempt::PreemptGuard::new();
    if supported() {
        let probe = Arc::new(Probe {
            calls: AtomicU64::new(0),
            cancel: AtomicBool::new(false),
            arm: AtomicBool::new(false),
            event: SpinLock::new(Weak::new()),
        });
        let event = DeadlineEvent::new(smp_get_processor_id(), probe.clone());
        *probe.event.lock_irqsave() = Arc::downgrade(&event);
        let irq = unsafe { CurrentIrqArch::save_and_disable_irq() };
        #[cfg(feature = "mm_selftest")]
        nonhead_reprogram_selftest(&event);
        let node_identity = state_spare_identity(&event);
        let now = now_ns();
        let deadline = now.saturating_add(TICK_NS);
        let key = (deadline, Arc::as_ptr(&event) as usize);
        let deliver = |pending: Pending| {
            if let Some((pending, next)) = pending.dispatch(deadline) {
                let mut guard = OwnerGuard::lock(event.state.owner());
                let result = pending.rearm(&mut guard, next);
                drop(guard);
                drop(result);
            }
        };
        let pop = || {
            let mut guard = OwnerGuard::lock(event.state.owner());
            let node = guard.queue().pending.remove(&key).unwrap();
            restore_spare(&mut guard, node)
        };
        event
            .arm(deadline)
            .expect("deadline selftest owner unavailable");
        let popped = pop();
        event.cancel();

        deliver(popped);
        assert_eq!(
            probe.calls.load(Ordering::Relaxed),
            0,
            "cancel must suppress a popped generation"
        );

        // Reusing the same key must invalidate a detached delivery and
        // deliver the newest generation exactly once.
        event.arm(deadline).unwrap();
        let stale = pop();
        event.arm(deadline).unwrap();
        event.arm(deadline).unwrap();
        let latest = pop();
        assert_eq!(latest.generation, stale.generation.wrapping_add(2));
        deliver(stale);
        assert_eq!(probe.calls.load(Ordering::Relaxed), 0);
        deliver(latest);
        assert_eq!(probe.calls.load(Ordering::Relaxed), 1);
        assert!(queued_key(&event).is_some(), "callback deadline must rearm");
        event.cancel();

        // Pop atomically returns the spare. A new explicit arm can reuse it
        // before dispatch; the old popped generation must not call/rearm.
        event.arm(deadline).unwrap();
        let popped = pop();
        event.arm(deadline.saturating_add(TICK_NS)).unwrap();
        deliver(popped);
        assert_eq!(probe.calls.load(Ordering::Relaxed), 1);
        event.cancel();

        probe.arm.store(true, Ordering::Relaxed);
        event.arm(deadline).unwrap();
        let popped = pop();
        deliver(popped);
        assert_eq!(probe.calls.load(Ordering::Relaxed), 2);
        assert_eq!(
            queued_key(&event).unwrap().0,
            deadline.saturating_add(2 * TICK_NS),
            "explicit callback arm must defeat automatic old rearm"
        );
        event.cancel();
        probe.arm.store(false, Ordering::Relaxed);

        probe.cancel.store(true, Ordering::Relaxed);
        event.arm(deadline).unwrap();
        let popped = pop();
        deliver(popped);
        assert_eq!(probe.calls.load(Ordering::Relaxed), 3);
        assert!(
            queued_key(&event).is_none(),
            "callback cancel must prevent old rearm"
        );
        assert!(!QUEUES[event.state.owner().data() as usize]
            .lock
            .lock_irqsave()
            .pending
            .contains_key(&key));
        assert_eq!(state_spare_identity(&event), node_identity);
        reprogram_local();
        drop(irq);
    }
}

/// Tests the public remote-owner contract, not IPI ordering or exact latency.
/// Keep this separate from run_selftests(), whose local tests pin their caller.
#[cfg(all(feature = "mm_selftest", target_arch = "x86_64"))]
pub(crate) fn run_remote_owner_selftest() -> Option<bool> {
    use crate::{
        process::{
            kthread::{KernelThreadClosure, KernelThreadMechanism},
            preempt::PreemptGuard,
            ProcessManager,
        },
        sched::completion::Completion,
        smp::cpu::{smp_cpu_manager, smp_cpu_manager_initialized},
    };
    use alloc::string::ToString;
    use core::sync::atomic::AtomicUsize;

    #[derive(Debug)]
    struct ResultState {
        callback_done: Completion,
        worker_done: Completion,
        abort: AtomicBool,
        calls: AtomicUsize,
        cpu: AtomicUsize,
        when: AtomicU64,
    }
    // No event/PCB reference: late callbacks retain only their own result data.
    impl DeadlineCallback for ResultState {
        fn expire(&self, expiry: Expiration<'_>) -> Option<u64> {
            let now = expiry.now_ns;
            self.cpu
                .store(smp_get_processor_id().data() as usize, Ordering::Relaxed);
            self.when.store(now, Ordering::Relaxed);
            self.calls.fetch_add(1, Ordering::Release);
            self.callback_done.complete();
            None
        }
    }

    fn exercise(event: &Arc<DeadlineEvent>, result: &ResultState, producer: ProcessorId) -> bool {
        if smp_get_processor_id() != producer
            || producer == event.state.owner()
            || result.abort.load(Ordering::Acquire)
            || KernelThreadMechanism::should_stop(&ProcessManager::current_pcb())
        {
            return false;
        }
        {
            let _pin = PreemptGuard::new();
            let generation = event.generation.load(Ordering::Acquire);
            if event.arm(u64::MAX - 2).is_err() || event.arm(u64::MAX - 1).is_err() {
                return false;
            }
            event.cancel();
            if queued_key(event).is_some()
                || event.generation.load(Ordering::Relaxed) != generation.wrapping_add(3)
                || result.calls.load(Ordering::Acquire) != 0
            {
                return false;
            }
        }
        for expected in 1..=2 {
            if result.abort.load(Ordering::Acquire)
                || KernelThreadMechanism::should_stop(&ProcessManager::current_pcb())
            {
                return false;
            }
            let deadline = {
                let _pin = PreemptGuard::new();
                if smp_get_processor_id() != producer {
                    return false;
                }
                let deadline = now_ns().saturating_add(100_000);
                if event.arm(deadline).is_err() {
                    return false;
                }
                deadline
            };
            // No pin or queue/rq lock may span this sleep.
            if !matches!(result.callback_done.wait_for_completion_timeout(HZ as i64), Ok(left) if left > 0)
                || result.abort.load(Ordering::Acquire)
                || result.calls.load(Ordering::Acquire) != expected
                || result.cpu.load(Ordering::Relaxed) != event.state.owner().data() as usize
                || result.when.load(Ordering::Relaxed) < deadline
            {
                return false;
            }
        }
        true
    }

    if !smp_cpu_manager_initialized() || !all_online_supported() {
        return None;
    }
    let online = smp_cpu_manager().online_cpus();
    let mut cpus = online.iter_cpu();
    let owner = cpus.next()?;
    let producer = cpus.next()?;
    if !CurrentIrqArch::is_irq_enabled() || ProcessManager::current_pcb().preempt_count() != 0 {
        return Some(false);
    }
    let Ok(result) = Arc::try_new(ResultState {
        callback_done: Completion::new(),
        worker_done: Completion::new(),
        abort: AtomicBool::new(false),
        calls: AtomicUsize::new(0),
        cpu: AtomicUsize::new(usize::MAX),
        when: AtomicU64::new(0),
    }) else {
        return Some(false);
    };
    let Ok(event) = DeadlineEvent::try_new(owner, result.clone()) else {
        return Some(false);
    };
    let worker_event = event.clone();
    let worker_result = result.clone();
    let Ok(closure) = Box::try_new(move || {
        let ok = exercise(&worker_event, &worker_result, producer);
        worker_result.worker_done.complete();
        if ok {
            0
        } else {
            1
        }
    }) else {
        return Some(false);
    };
    let Some(worker) = KernelThreadMechanism::create_on_cpu(
        KernelThreadClosure::EmptyClosure((closure, ())),
        "deadline-remote-selftest".to_string(),
        producer,
    ) else {
        return Some(false);
    };
    let completed = ProcessManager::wakeup(&worker).is_ok()
        && matches!(result.worker_done.wait_for_completion_timeout((5 * HZ) as i64), Ok(left) if left > 0);
    // Stop cannot release a private completion wait by itself. Wake that wait
    // first, join every created producer, then cancel its final possible arm.
    result.abort.store(true, Ordering::Release);
    result.callback_done.complete_all();
    let stopped = KernelThreadMechanism::stop(&worker);
    event.cancel();
    Some(completed && stopped == Ok(0) && result.calls.load(Ordering::Acquire) == 2)
}

#[cfg(feature = "mm_selftest")]
fn deadline_queue_selftest() {
    fn insert(queue: &mut Queue, deadline: u64, id: usize) {
        let mut node = Node::try_new().expect("deadline fixture allocation");
        node.key = (deadline, id);
        queue.pending.insert(node);
    }
    let mut queue = Queue::new();
    #[cfg(target_arch = "x86_64")]
    {
        queue.next_tick = TICK_NS + 100;
        assert_eq!(queue.idle_limit(99), MAX_IDLE_NS + 99);
        assert_eq!(queue.idle_limit(100), MAX_IDLE_NS + 100);
        assert_eq!(queue.idle_limit(MAX_IDLE_NS + 101), MAX_IDLE_NS + 100);
        queue.next_tick = u64::MAX;
        assert_eq!(queue.idle_limit(u64::MAX), u64::MAX);
    }
    queue.next_tick = 100;
    assert_eq!(queue.next_deadline(), 100);
    insert(&mut queue, 200, 1);
    assert_eq!(queue.next_deadline(), 100);
    insert(&mut queue, 50, 2);
    assert_eq!(queue.next_deadline(), 50);
    let mut node = queue.pending.remove(&(50, 2)).unwrap();
    node.key = (150, 2);
    queue.pending.insert(node);
    assert_eq!(queue.next_deadline(), 100);
    queue.pending.remove(&(150, 2)).unwrap();
    insert(&mut queue, 50, 2);
    insert(&mut queue, 50, 3);
    queue.pending.remove(&(50, 2)).unwrap();
    assert_eq!(queue.next_deadline(), 50);
    queue.pending.remove(&(50, 3)).unwrap();
    assert_eq!(queue.next_deadline(), 100);
    insert(&mut queue, 100, 4);
    assert_eq!(queue.next_deadline(), 100);
    queue.pending.remove(&(100, 4)).unwrap();
    assert_eq!(queue.next_deadline(), 100);
    queue.pending.remove(&(200, 1)).unwrap();
    assert_eq!(queue.next_deadline(), 100);

    assert_eq!(queue.arm_runtime_check(90, 10), Some(100));
    assert_eq!(queue.arm_runtime_check(89, 80), Some(90));
    assert_eq!(queue.arm_runtime_check(95, 85), None);
    assert_eq!(queue.runtime_start, 10);
    assert_eq!(queue.next_deadline(), 89);
    queue.runtime_check = u64::MAX;
    assert_eq!(queue.arm_runtime_check(99, 91), Some(100));
    assert_eq!(queue.runtime_start, 91);
    queue.runtime_check = u64::MAX;

    // A remote update needs exactly one notification if the head changes.
    // The destination is fixed even when the producer later migrates.
    let owner = ProcessorId::new(0);
    let producer = ProcessorId::new(1);
    assert_eq!(queue.commit_change(100, owner, producer), None);
    assert_eq!(queue.commit_change(101, owner, producer), Some(owner));

    // Changes during dispatch are consumed by the final locked commit.
    queue.servicing = true;
    insert(&mut queue, 40, 5);
    assert_eq!(queue.commit_change(100, owner, producer), None);
    queue.pending.remove(&(40, 5)).unwrap();
    assert_eq!(queue.commit_change(40, owner, producer), None);
    queue.servicing = false;
    assert_eq!(queue.commit_change(40, owner, producer), Some(owner));

    assert_eq!(queue.consume_ticks(99), 0);
    assert_eq!(queue.consume_ticks(100), 1);
    assert_eq!(queue.consume_ticks(100), 0);
    assert_eq!(queue.consume_ticks(100 + 4 * TICK_NS - 1), 3);
    assert_eq!(queue.next_deadline(), 100 + 4 * TICK_NS);
}

/// Reuse the prepared event: this IRQ-off interval performs no allocation.
/// Remote producers may change pending work, but cannot change our next_tick or
/// execute this CPU's programming/IPI path until IRQs are restored. Both far
/// deadlines remain after next_tick regardless of any remote pending events.
#[cfg(feature = "mm_selftest")]
fn nonhead_reprogram_selftest(event: &Arc<DeadlineEvent>) {
    assert!(!CurrentIrqArch::is_irq_enabled());
    let cpu = smp_get_processor_id();
    assert_eq!(event.state.owner(), cpu);
    let next_tick = QUEUES[cpu.data() as usize].lock.lock_irqsave().next_tick;
    assert!(next_tick < u64::MAX - 2);
    let attempts = &PROGRAM_ATTEMPTS[cpu.data() as usize];
    let before = attempts.load(Ordering::Relaxed);
    event.arm(u64::MAX - 2).unwrap();
    event.arm(u64::MAX - 1).unwrap();
    event.cancel();
    assert_eq!(
        attempts.load(Ordering::Relaxed) - before,
        0,
        "nonhead deadline mutations must not reprogram clockevent"
    );
    let before = attempts.load(Ordering::Relaxed);
    reprogram_local();
    assert_eq!(attempts.load(Ordering::Relaxed) - before, 1);
}

fn queued_key(event: &DeadlineEvent) -> Option<Key> {
    OwnerGuard::lock(event.state.owner())
        .parts(&event.state)
        .1
        .queued()
}

fn state_spare_identity(event: &DeadlineEvent) -> usize {
    let mut guard = OwnerGuard::lock(event.state.owner());
    match guard.parts(&event.state).1 {
        State::Spare(node) => &**node as *const Node as usize,
        State::Queued(_) => 0,
    }
}

/// Exercise real interrupt delivery after a local clockevent downgrade. This
/// debug selftest must run from the serialized kthread selftest entry with IRQs
/// enabled. It changes neither the global clocksource nor other CPUs' modes.
pub fn run_fallback_selftest() -> bool {
    use crate::{arch::CurrentTimeArch, process::preempt::PreemptGuard, time::TimeArch};
    use core::hint::spin_loop;

    if !CurrentIrqArch::is_irq_enabled() {
        return false;
    }
    // Pin the capability override to one CPU, but keep interrupts enabled so
    // the ordinary tick and the actual deadline IRQ can make progress.
    let _preempt = PreemptGuard::new();
    if !supported() {
        return false;
    }

    #[derive(Debug)]
    struct FallbackProbe {
        calls: AtomicU64,
        delivered_in_fallback: AtomicBool,
    }
    impl DeadlineCallback for FallbackProbe {
        fn expire(&self, _: Expiration<'_>) -> Option<u64> {
            self.delivered_in_fallback
                .store(!supported(), Ordering::Release);
            self.calls.fetch_add(1, Ordering::Release);
            None
        }
    }
    struct Restore {
        cpu: ProcessorId,
        capable: bool,
        event: Arc<DeadlineEvent>,
    }
    impl Drop for Restore {
        fn drop(&mut self) {
            let _irq = unsafe { CurrentIrqArch::save_and_disable_irq() };
            self.event.cancel();
            CAPABLE[self.cpu.data() as usize].store(self.capable, Ordering::Release);
            reprogram_local();
            if self.cpu.data() == 0 {
                // A refresh during fallback may have cancelled the shared
                // absolute timer notification while CPU0 was not capable.
                super::absolute_timer::refresh_deadline_driver();
            }
        }
    }

    let cpu = smp_get_processor_id();
    let probe = Arc::new(FallbackProbe {
        calls: AtomicU64::new(0),
        delivered_in_fallback: AtomicBool::new(false),
    });
    let event = DeadlineEvent::new(cpu, probe.clone());
    let _restore = Restore {
        cpu,
        capable: CAPABLE[cpu.data() as usize].load(Ordering::Acquire),
        event: event.clone(),
    };
    let initial_jiffies;
    {
        let _irq = unsafe { CurrentIrqArch::save_and_disable_irq() };
        if event.arm(now_ns().saturating_add(2 * TICK_NS)).is_err() {
            return false;
        }
        initial_jiffies = super::timer::clock();
        CAPABLE[cpu.data() as usize].store(false, Ordering::Release);
        reprogram_local();
    }

    // The timeout does not depend on the clockevent being tested. An iteration
    // cap also bounds failure if the architecture cycle counter stops.
    let start = CurrentTimeArch::get_cycles();
    let cycle_budget = CurrentTimeArch::cal_expire_cycles(100_000_000).wrapping_sub(start);
    for _ in 0..10_000_000 {
        if probe.calls.load(Ordering::Acquire) != 0
            && super::timer::clock().wrapping_sub(initial_jiffies) != 0
        {
            return probe.delivered_in_fallback.load(Ordering::Acquire);
        }
        if CurrentTimeArch::get_cycles().wrapping_sub(start) >= cycle_budget {
            break;
        }
        spin_loop();
    }
    false
}
