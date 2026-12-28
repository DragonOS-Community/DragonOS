//! Absolute timers. Queue keys remain in their original clock domain.
//! Publication, cancellation and expiry consume only previously prepared storage.
use alloc::{
    boxed::Box,
    sync::{Arc, Weak},
};
use core::sync::atomic::{AtomicU64, AtomicU8, Ordering};

use system_error::SystemError;

use super::{timekeeping, timer::TimerFunction, PosixTimeSpec};
use crate::{
    exception::softirq::{softirq_vectors, SoftirqNumber},
    libs::{
        rbtree::{PreparedNode, RBTree},
        spinlock::{SpinLock, SpinLockGuard},
        wait_queue::Waker,
    },
    smp::cpu::ProcessorId,
};

use super::deadline::{self, DeadlineCallback, DeadlineEvent};

const PREPARED: u8 = 0;
const QUEUED: u8 = 1;
const FIRED: u8 = 2;
const CANCELLED: u8 = 3;
const CLOCK_SET_BUDGET: usize = 20;
type TimerTree = RBTree<AbsoluteTimer, Callback>;
type TimerNode = PreparedNode<AbsoluteTimer, Callback>;

// The detached node uniquely owns delivery. Waiters need no boxed adapter.
#[derive(Debug)]
enum Callback {
    // None means the key itself holds the notification.
    Notify(Option<Arc<Waker>>),
    Function(Box<dyn TimerFunction>),
}

impl Callback {
    fn run(self, timer: &AbsoluteTimer) {
        match self {
            Self::Notify(None) => {
                let Identity::Wake(waker, _) = &timer.0 else {
                    unreachable!("inline wake owns its notification through the key")
                };
                waker.wake();
            }
            Self::Notify(Some(waker)) => {
                waker.wake();
            }
            Self::Function(mut callback) => {
                let _ = callback.run();
            }
        }
    }
}

const _: () = assert!(TimerNode::allocation_layout().size() <= 64);
const _: () = assert!(core::mem::size_of::<TimerState>() <= 16);

struct AbsoluteBase {
    monotonic: TimerTree,
    boottime: TimerTree,
    realtime: TimerTree,
    // Installed once and never removed: event.cancel cannot retire its last Arc.
    driver: Option<Arc<DeadlineEvent>>,
}

/// Notification hints only. Dispatch rechecks each selected timer under BASE.
#[derive(Default)]
struct TimerHeads {
    monotonic: Option<u64>,
    boottime: Option<u64>,
    realtime: Option<u64>,
}

impl TimerHeads {
    fn is_empty(&self) -> bool {
        self.monotonic.is_none() && self.boottime.is_none() && self.realtime.is_none()
    }

    fn due(&self, now: &timekeeping::TimerClockSnapshot) -> bool {
        self.monotonic.is_some_and(|head| head <= now.monotonic)
            || self.boottime.is_some_and(|head| head <= now.boottime)
            || self
                .realtime
                .is_some_and(|head| i128::from(head) <= now.realtime)
    }
}

impl AbsoluteBase {
    fn heads(&self) -> TimerHeads {
        TimerHeads {
            monotonic: self.head_deadline(AbsoluteClock::Monotonic),
            boottime: self.head_deadline(AbsoluteClock::Boottime),
            realtime: self.head_deadline(AbsoluteClock::Realtime),
        }
    }

    fn new() -> Self {
        Self {
            monotonic: RBTree::new(),
            boottime: RBTree::new(),
            realtime: RBTree::new(),
            driver: None,
        }
    }

    fn tree(&self, domain: AbsoluteClock) -> &TimerTree {
        match domain {
            AbsoluteClock::Monotonic => &self.monotonic,
            AbsoluteClock::Boottime => &self.boottime,
            AbsoluteClock::Realtime => &self.realtime,
        }
    }

    fn head_deadline(&self, domain: AbsoluteClock) -> Option<u64> {
        self.tree(domain)
            .get_first()
            .map(|(timer, _)| timer.deadline_ns())
    }

    fn tree_mut(&mut self, domain: AbsoluteClock) -> &mut TimerTree {
        match domain {
            AbsoluteClock::Monotonic => &mut self.monotonic,
            AbsoluteClock::Boottime => &mut self.boottime,
            AbsoluteClock::Realtime => &mut self.realtime,
        }
    }
}

lazy_static! {
    static ref BASE: SpinLock<AbsoluteBase> = SpinLock::new(AbsoluteBase::new());
}

#[derive(Debug)]
struct TimerNotification;

// An IRQ can deliver the same task notification as a sleep deadline. Leave
// function callbacks, rearmable owners and cross-domain ordering to TIMER.
#[cfg(target_arch = "x86_64")]
fn take_irq_wake(base: &mut AbsoluteBase, now: impl FnOnce() -> u64) -> Option<TimerNode> {
    if !base.realtime.is_empty() || !base.boottime.is_empty() {
        return None;
    }
    base.monotonic.extract_first_if(|timer, callback| {
        matches!(callback, Callback::Notify(_))
            && !matches!(timer.0, Identity::Rearmable(..))
            && mark_due(timer, now)
    })
}

#[cfg(target_arch = "x86_64")]
fn irq_successor(head: Option<u64>, now: u64) -> (DriverUpdate, Option<u64>) {
    if head.is_some_and(|deadline| deadline <= now) {
        (DriverUpdate::Due, None)
    } else {
        (DriverUpdate::Ready, head)
    }
}

#[cfg(target_arch = "x86_64")]
fn deliver_irq_wake(expiry: &deadline::Expiration<'_>) -> Result<Option<u64>, ()> {
    // The owner queue is unlocked during dispatch. Never wait for a remote
    // BASE holder or use the detached driver's deadline to select a waiter.
    let mut base = BASE.try_lock_irqsave().map_err(|_| ())?;
    // This driver is installed once. All explicit updates take BASE, so
    // the detached event is still ours unless its generation changed.
    if !expiry.is_current() {
        return Err(());
    }
    let now = timekeeping::monotonic_ns();
    let node = take_irq_wake(&mut base, || now).ok_or(())?;
    // Only monotonic timers remain. The owner commits the successor before
    // leaving the IRQ, unless a newer explicit update takes precedence.
    let heads = base.heads();
    let (update, next) = irq_successor(heads.monotonic, now);
    notification::publish(&heads, &update);
    drop(base);
    let (timer, callback) = node.into_pair();
    callback.run(&timer);
    // A precise interrupt need not coincide with a periodic tick.
    if matches!(update, DriverUpdate::Due) {
        softirq_vectors().raise_softirq(SoftirqNumber::TIMER);
    }
    Ok(next)
}

impl DeadlineCallback for TimerNotification {
    fn expire(&self, _expiry: deadline::Expiration<'_>) -> Option<u64> {
        #[cfg(target_arch = "x86_64")]
        if deadline::global_timer_capable() {
            if let Ok(next) = deliver_irq_wake(&_expiry) {
                return next;
            }
        }
        softirq_vectors().raise_softirq(SoftirqNumber::TIMER);
        None
    }
}

/// Called once, after registering TIMER softirq and outside resource locks.
/// Failure leaves the existing periodic service available.
pub(super) fn init_deadline_driver() -> Result<(), SystemError> {
    let callback = Arc::try_new(TimerNotification).map_err(|_| SystemError::ENOMEM)?;
    let event =
        DeadlineEvent::try_new(ProcessorId::new(0), callback).map_err(|_| SystemError::ENOMEM)?;
    let mut base = BASE.lock_irqsave();
    assert!(
        base.driver.is_none(),
        "absolute timer driver initialized twice"
    );
    base.driver = Some(event);
    drop(base);
    refresh_deadline_driver();
    Ok(())
}

/// Only the driver covered by a successful refresh can replace periodic
/// service. Due timers need a softirq, including on periodic backends.
enum DriverUpdate {
    Ready,
    Periodic,
    Due,
}

// Keep the IRQ and idle paths out of the BASE -> clockevent lock order.
// Readers never use this hint to remove a timer or suppress a driver refresh.
#[cfg(target_arch = "x86_64")]
mod notification {
    use super::{DriverUpdate, TimerHeads};
    use core::sync::atomic::{AtomicU64, Ordering};

    const UNAVAILABLE: u64 = u64::MAX;
    const EMPTY: u64 = u64::MAX - 1;
    const CHECK_BASE: u64 = u64::MAX - 2;
    static HEAD: AtomicU64 = AtomicU64::new(UNAVAILABLE);

    fn encode(heads: &TimerHeads, update: &DriverUpdate) -> u64 {
        if !matches!(update, DriverUpdate::Ready) {
            return UNAVAILABLE;
        }
        // Absolute realtime and boottime can move relative to monotonic.
        // Resolve those and all reserved values in their original domains.
        if heads.realtime.is_some() || heads.boottime.is_some() {
            return CHECK_BASE;
        }
        heads.monotonic.map_or(EMPTY, |head| head.min(CHECK_BASE))
    }

    pub(super) fn publish(heads: &TimerHeads, update: &DriverUpdate) {
        HEAD.store(encode(heads, update), Ordering::Release);
    }

    pub(super) fn ready() -> bool {
        HEAD.load(Ordering::Acquire) != UNAVAILABLE
    }

    fn due(head: u64, now: impl FnOnce() -> u64) -> Option<bool> {
        match head {
            UNAVAILABLE | CHECK_BASE => None,
            EMPTY => Some(false),
            deadline => Some(deadline <= now()),
        }
    }

    pub(super) fn due_hint() -> Option<bool> {
        due(
            HEAD.load(Ordering::Acquire),
            super::timekeeping::monotonic_ns,
        )
    }

    #[cfg(feature = "mm_selftest")]
    pub(super) fn selftest() -> bool {
        let mut heads = TimerHeads::default();
        let ready = |heads: &TimerHeads| encode(heads, &DriverUpdate::Ready);
        if encode(&heads, &DriverUpdate::Periodic) != UNAVAILABLE
            || encode(&heads, &DriverUpdate::Due) != UNAVAILABLE
            || due(ready(&heads), || unreachable!()) != Some(false)
        {
            return false;
        }
        for deadline in [0, 7, CHECK_BASE - 1, CHECK_BASE, EMPTY, UNAVAILABLE] {
            heads.monotonic = Some(deadline);
            let head = ready(&heads);
            if deadline >= CHECK_BASE {
                if head != CHECK_BASE || due(head, || unreachable!()).is_some() {
                    return false;
                }
            } else if due(head, || deadline) != Some(true)
                || (deadline != 0 && due(head, || deadline - 1) != Some(false))
            {
                return false;
            }
        }
        heads.monotonic = Some(7);
        heads.realtime = Some(0);
        if ready(&heads) != CHECK_BASE {
            return false;
        }
        heads.realtime = None;
        heads.boottime = Some(8);
        ready(&heads) == CHECK_BASE
    }
}

#[cfg(target_arch = "x86_64")]
pub(super) fn idle_deadline_ready() -> bool {
    // The busy check is conservative. A later change must either pass
    // through the owner queue held by idle or supply its own notification.
    !BASE.is_locked() && notification::ready()
}

/// Callers must release timekeeper/owner queue locks before acquiring BASE.
pub(crate) fn refresh_deadline_driver() {
    let base = BASE.lock_irqsave();
    let raise = refresh_locked(&base);
    drop(base);
    if raise {
        softirq_vectors().raise_softirq(SoftirqNumber::TIMER);
    }
}

fn refresh_locked(base: &AbsoluteBase) -> bool {
    let heads = base.heads();
    let update = update_driver(base, &heads);
    // Activation and cancellation refresh every changed head under BASE.
    // Removal during dispatch can only leave an earlier hint until the
    // unconditional end-of-pass refresh. Never carry a tree reference out.
    #[cfg(target_arch = "x86_64")]
    notification::publish(&heads, &update);
    matches!(update, DriverUpdate::Due)
}

// TK read is released before event.arm/cancel: owner queue programming itself
// reads TK. Never carry a TK guard into the deadline owner queue.
fn update_driver(base: &AbsoluteBase, heads: &TimerHeads) -> DriverUpdate {
    let driver = &base.driver;
    if heads.is_empty() {
        if let Some(event) = driver.as_ref() {
            event.cancel();
            return DriverUpdate::Ready;
        }
        return DriverUpdate::Periodic;
    }

    let now = timekeeping::timer_clock_snapshot();
    if heads.due(&now) {
        // Never turn an expired frontier into a stream of 1ns hardware IRQs.
        // The softirq's running owner rechecks this frontier after releasing
        // its gate, including when another CPU consumed a pending notification.
        if let Some(event) = driver.as_ref() {
            event.cancel();
        }
        return DriverUpdate::Due;
    }

    let Some(event) = driver.as_ref() else {
        return DriverUpdate::Periodic;
    };
    if !deadline::global_timer_capable() {
        event.cancel();
        return DriverUpdate::Periodic;
    }
    let boot_projected = heads
        .boottime
        .map(|head| now.monotonic.saturating_add(head - now.boottime));
    let real_projected = heads.realtime.map(|head| {
        let remaining = (i128::from(head) - now.realtime).min(i128::from(u64::MAX)) as u64;
        now.monotonic.saturating_add(remaining)
    });
    let next = [heads.monotonic, boot_projected, real_projected]
        .into_iter()
        .flatten()
        .min()
        .expect("absolute timer queue has a deadline");
    // A capability/initialization transition can race admission. Keep the
    // original queue published and periodically serviced if arming fails.
    if event.arm(next).is_err() {
        event.cancel();
        return DriverUpdate::Periodic;
    }
    DriverUpdate::Ready
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum AbsoluteClock {
    #[default]
    Monotonic,
    Boottime,
    Realtime,
}

impl AbsoluteClock {
    pub(crate) fn now_ns(self) -> u64 {
        match self {
            Self::Monotonic => return timekeeping::monotonic_ns().min(i64::MAX as u64),
            Self::Boottime => timekeeping::boottime_now(),
            Self::Realtime => timekeeping::realtime_now(),
        }
        .to_ktime_ns()
    }
}

#[derive(Debug)]
pub(crate) struct TimerState {
    deadline_ns: AtomicU64,
    state: AtomicU8,
}

impl TimerState {
    fn new(deadline_ns: u64) -> Self {
        Self {
            deadline_ns: AtomicU64::new(deadline_ns),
            state: AtomicU8::new(PREPARED),
        }
    }

    pub(crate) fn unused() -> Self {
        Self::new(u64::MAX)
    }

    // Deadlines are capped at KTIME_MAX. Only the winner constructs a key
    // for this slot. BASE publishes the node; the claim transfers no data.
    // Never recycle the slot, even if node preparation subsequently fails.
    fn claim(&self, deadline_ns: u64) -> bool {
        self.deadline_ns
            .compare_exchange(u64::MAX, deadline_ns, Ordering::Relaxed, Ordering::Relaxed)
            .is_ok()
    }
}

/// The owner serializes rearming and cancellation. Expiry runs without BASE.
pub(crate) trait Rearmable: core::fmt::Debug + Send + Sync {
    fn expired(self: Arc<Self>, timer: ExpiredTimer);
}

#[derive(Debug)]
struct RearmableState {
    slot: TimerState,
    owner: Weak<dyn Rearmable>,
}

/// Exclusive ownership of a detached node. Only this node may be requeued,
/// and only while its owner still recognizes the original setting.
#[derive(Debug)]
pub(crate) struct ExpiredTimer(TimerNode);

impl ExpiredTimer {
    pub(crate) fn matches(&mut self, timer: &AbsoluteTimer) -> bool {
        self.0.key_mut() == timer
    }

    pub(crate) fn rearm(mut self, deadline_ns: u64) {
        let timer = self.0.key_mut().clone();
        let slot = timer.slot();
        slot.deadline_ns.store(deadline_ns, Ordering::Relaxed);
        slot.state.store(PREPARED, Ordering::Release);
        PreparedAbsoluteTimer {
            timer,
            node: self.0,
        }
        .activate();
    }
}

#[derive(Clone, Debug)]
enum Identity {
    Rearmable(Arc<RearmableState>, AbsoluteClock),
    Wake(Arc<Waker>, AbsoluteClock),
    Standalone(Arc<TimerState>, AbsoluteClock),
}

/// The queue key pins its state. A deadline can only change while detached.
/// One-shot identities keep their original deadline even after delivery.
#[derive(Clone, Debug)]
pub(crate) struct AbsoluteTimer(Identity);

impl AbsoluteTimer {
    fn slot(&self) -> &TimerState {
        match &self.0 {
            Identity::Wake(waker, _) => waker.timer_slot().unwrap(),
            Identity::Standalone(state, _) => state,
            Identity::Rearmable(state, _) => &state.slot,
        }
    }

    fn clock(&self) -> AbsoluteClock {
        match &self.0 {
            Identity::Wake(_, clock)
            | Identity::Standalone(_, clock)
            | Identity::Rearmable(_, clock) => *clock,
        }
    }

    fn deadline_ns(&self) -> u64 {
        self.slot().deadline_ns.load(Ordering::Relaxed)
    }
}

impl PartialEq for AbsoluteTimer {
    fn eq(&self, other: &Self) -> bool {
        core::ptr::eq(self.slot(), other.slot())
    }
}
impl Eq for AbsoluteTimer {}

impl Ord for AbsoluteTimer {
    fn cmp(&self, other: &Self) -> core::cmp::Ordering {
        self.deadline_ns()
            .cmp(&other.deadline_ns())
            .then_with(|| core::ptr::from_ref(self.slot()).cmp(&core::ptr::from_ref(other.slot())))
    }
}

impl PartialOrd for AbsoluteTimer {
    fn partial_cmp(&self, other: &Self) -> Option<core::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

#[derive(Debug)]
pub(crate) struct PreparedAbsoluteTimer {
    timer: AbsoluteTimer,
    node: TimerNode,
}

impl PreparedAbsoluteTimer {
    pub(crate) fn timer(&self) -> AbsoluteTimer {
        self.timer.clone()
    }

    /// Infallible, one-shot publication. An earlier cancellation stays cancelled.
    pub(crate) fn activate(self) -> AbsoluteTimer {
        let timer = self.timer;
        let mut base = BASE.lock_irqsave();
        let before = base.head_deadline(timer.clock());
        let rejected = publish(base.tree_mut(timer.clock()), &timer, self.node);
        let raise = before != base.head_deadline(timer.clock()) && refresh_locked(&base);
        drop(base);
        drop(rejected);
        if raise {
            softirq_vectors().raise_softirq(SoftirqNumber::TIMER);
        }
        timer
    }
}

impl AbsoluteTimer {
    /// The callback must be nonblocking and must not enter a futex registry;
    /// expiry may run in either TIMER softirq or clock-set syscall context.
    pub(crate) fn try_prepare(
        clock: AbsoluteClock,
        deadline: PosixTimeSpec,
        callback: Box<dyn TimerFunction>,
    ) -> Result<PreparedAbsoluteTimer, SystemError> {
        if !deadline.is_valid_timeout() {
            return Err(SystemError::EINVAL);
        }
        Self::prepare(clock, deadline.to_ktime_ns(), Callback::Function(callback))
    }

    pub(crate) fn try_prepare_rearmable(
        clock: AbsoluteClock,
        deadline_ns: u64,
        owner: Weak<dyn Rearmable>,
    ) -> Result<PreparedAbsoluteTimer, SystemError> {
        let state = Arc::try_new(RearmableState {
            slot: TimerState::new(deadline_ns),
            owner,
        })
        .map_err(|_| SystemError::ENOMEM)?;
        let timer = Self(Identity::Rearmable(state, clock));
        let node = PreparedNode::try_new(timer.clone(), Callback::Notify(None))
            .map_err(|_| SystemError::ENOMEM)?;
        Ok(PreparedAbsoluteTimer { timer, node })
    }

    pub(crate) fn try_prepare_wake(
        clock: AbsoluteClock,
        deadline: PosixTimeSpec,
        waker: Arc<Waker>,
    ) -> Result<PreparedAbsoluteTimer, SystemError> {
        if !deadline.is_valid_timeout() {
            return Err(SystemError::EINVAL);
        }
        Self::try_prepare_wake_ns(clock, deadline.to_ktime_ns(), waker)
    }

    pub(crate) fn try_prepare_wake_ns(
        clock: AbsoluteClock,
        deadline_ns: u64,
        waker: Arc<Waker>,
    ) -> Result<PreparedAbsoluteTimer, SystemError> {
        Self::prepare(clock, deadline_ns, Callback::Notify(Some(waker)))
    }

    fn prepare(
        clock: AbsoluteClock,
        deadline_ns: u64,
        callback: Callback,
    ) -> Result<PreparedAbsoluteTimer, SystemError> {
        let deadline_ns = deadline_ns.min(i64::MAX as u64);
        let (identity, callback) = match callback {
            Callback::Notify(Some(waker))
                if waker.timer_slot().is_some_and(|s| s.claim(deadline_ns)) =>
            {
                (Identity::Wake(waker, clock), Callback::Notify(None))
            }
            // Multiple timers may target the same notification. Each must
            // keep independent ordering, cancellation and sticky expiry.
            callback => {
                let state =
                    Arc::try_new(TimerState::new(deadline_ns)).map_err(|_| SystemError::ENOMEM)?;
                (Identity::Standalone(state, clock), callback)
            }
        };
        let timer = Self(identity);
        let node =
            PreparedNode::try_new(timer.clone(), callback).map_err(|_| SystemError::ENOMEM)?;
        Ok(PreparedAbsoluteTimer { timer, node })
    }

    /// One-shot expiry is sticky, even after a later backward step.
    pub(crate) fn fired(&self) -> bool {
        self.slot().state.load(Ordering::Acquire) == FIRED
    }

    /// A callback already selected for expiry may still run after cancellation.
    pub(crate) fn cancel(&self) -> bool {
        // An already selected callback owns its detached node. A rearmable
        // owner serializes cancel with rearm and rejects retired settings.
        if matches!(self.slot().state.load(Ordering::Acquire), FIRED | CANCELLED) {
            return false;
        }
        let mut base = BASE.lock_irqsave();
        let before = base.head_deadline(self.clock());
        let (cancelled, retired) = cancel_in(base.tree_mut(self.clock()), self);
        let raise =
            cancelled && before != base.head_deadline(self.clock()) && refresh_locked(&base);
        drop(base);
        drop(retired);
        if raise {
            softirq_vectors().raise_softirq(SoftirqNumber::TIMER);
        }
        cancelled
    }
}

// Caller retires returned storage outside the base lock.
fn publish(tree: &mut TimerTree, timer: &AbsoluteTimer, node: TimerNode) -> Option<TimerNode> {
    if timer.slot().state.load(Ordering::Relaxed) == PREPARED {
        timer.slot().state.store(QUEUED, Ordering::Release);
        tree.insert_prepared(node);
        None
    } else {
        Some(node)
    }
}

fn cancel_in(tree: &mut TimerTree, timer: &AbsoluteTimer) -> (bool, Option<TimerNode>) {
    let state = timer.slot().state.load(Ordering::Relaxed);
    if state == FIRED || state == CANCELLED {
        return (false, None);
    }
    timer.slot().state.store(CANCELLED, Ordering::Release);
    (true, tree.extract(timer))
}

fn try_base() -> Result<SpinLockGuard<'static, AbsoluteBase>, SystemError> {
    for _ in 0..10 {
        if let Ok(base) = BASE.try_lock_irqsave() {
            return Ok(base);
        }
    }
    Err(SystemError::EAGAIN_OR_EWOULDBLOCK)
}

// Sample only after selecting the current head under BASE. A clock step or
// queue replacement before locking must not supply a stale expiry decision.
fn mark_due(timer: &AbsoluteTimer, sample_clock: impl FnOnce() -> u64) -> bool {
    if timer.deadline_ns() > sample_clock() {
        return false;
    }
    timer.slot().state.store(FIRED, Ordering::Release);
    true
}

fn take_sampled_due(tree: &mut TimerTree, sample_clock: impl FnOnce() -> u64) -> Option<TimerNode> {
    tree.extract_first_if(|timer, _| mark_due(timer, sample_clock))
}

pub(super) const DOMAINS: [AbsoluteClock; 3] = [
    AbsoluteClock::Monotonic,
    AbsoluteClock::Realtime,
    AbsoluteClock::Boottime,
];

/// Return the number of domains visited and whether a callback ran.
/// Release BASE before retiring the node. A callback may change any queue,
/// so never detach a second timer or carry a head across the callback.
pub(super) fn run_one_due(domains: &[AbsoluteClock]) -> (usize, bool) {
    let Ok(mut base) = try_base() else {
        // Let the next domain retry independently on contention.
        return (1, false);
    };
    for (index, &domain) in domains.iter().enumerate() {
        if let Some(mut node) = take_sampled_due(base.tree_mut(domain), || domain.now_ns()) {
            drop(base);
            if let Identity::Rearmable(state, _) = &node.key_mut().0 {
                if let Some(owner) = state.owner.upgrade() {
                    owner.expired(ExpiredTimer(node));
                }
            } else {
                let (timer, callback) = node.into_pair();
                callback.run(&timer);
            }
            return (index + 1, true);
        }
    }
    (domains.len(), false)
}

/// A busy base warrants a conservative notification on the tickless path.
/// Periodic backends retry a bounded number of times before the next tick.
pub(super) fn may_have_due_timer() -> bool {
    #[cfg(target_arch = "x86_64")]
    {
        if BASE.is_locked() {
            return true;
        }
        if let Some(due) = notification::due_hint() {
            return due;
        }
    }
    #[cfg(target_arch = "x86_64")]
    let heads = match BASE.try_lock_irqsave() {
        Ok(base) => base.heads(),
        Err(_) => return true,
    };
    #[cfg(not(target_arch = "x86_64"))]
    let heads = match try_base() {
        Ok(base) => base.heads(),
        Err(_) => return false,
    };
    !heads.is_empty() && heads.due(&timekeeping::timer_clock_snapshot())
}

/// Called without the timekeeper write lock. No callback takes a PI registry
/// lock; expiry is serialized by removing the selected node, not by the ordinary
/// softirq's running gate, so concurrent clock-set/softirq drains are safe.
pub(super) fn clock_was_set() {
    for _ in 0..CLOCK_SET_BUDGET {
        if !run_one_due(&[AbsoluteClock::Realtime]).1 {
            break;
        }
    }
    // The refresh also notifies any remaining due work, even without a driver.
    refresh_deadline_driver();
}

/// Isolated clocks and queues: these checks never set wall time, publish a real
/// timer, raise a softirq, or rely on the machine's rate of progress.
#[cfg(feature = "mm_selftest")]
pub(super) fn queue_selftest() -> Result<bool, SystemError> {
    #[cfg(target_arch = "x86_64")]
    if !notification::selftest() {
        return Ok(false);
    }
    let now = timekeeping::TimerClockSnapshot {
        monotonic: 7,
        boottime: 11,
        realtime: -1,
    };
    let mut heads = TimerHeads::default();
    if !heads.is_empty() || heads.due(&now) {
        return Ok(false);
    }
    heads.monotonic = Some(8);
    heads.boottime = Some(12);
    heads.realtime = Some(0);
    if heads.is_empty() || heads.due(&now) {
        return Ok(false);
    }
    for sample in [
        timekeeping::TimerClockSnapshot {
            monotonic: 8,
            ..now
        },
        timekeeping::TimerClockSnapshot {
            boottime: 12,
            ..now
        },
        timekeeping::TimerClockSnapshot { realtime: 0, ..now },
    ] {
        if !heads.due(&sample) {
            return Ok(false);
        }
    }

    use core::sync::atomic::AtomicU32;

    #[derive(Debug)]
    struct Count(Arc<AtomicU32>);
    impl TimerFunction for Count {
        fn run(&mut self) -> Result<(), SystemError> {
            self.0.fetch_add(1, Ordering::Relaxed);
            Ok(())
        }
    }
    fn prepare(
        deadline: i64,
        counter: &Arc<AtomicU32>,
    ) -> Result<PreparedAbsoluteTimer, SystemError> {
        let callback = Box::try_new(Count(counter.clone())).map_err(|_| SystemError::ENOMEM)?;
        AbsoluteTimer::try_prepare(
            AbsoluteClock::Realtime,
            PosixTimeSpec::new(0, deadline),
            callback,
        )
    }
    type Queue = SpinLock<TimerTree>;
    fn activate_in(queue: &Queue, prepared: PreparedAbsoluteTimer) -> AbsoluteTimer {
        let PreparedAbsoluteTimer { timer, node } = prepared;
        let rejected = super::absolute_timer::publish(&mut queue.lock_irqsave(), &timer, node);
        drop(rejected);
        timer
    }
    fn cancel_in(queue: &Queue, timer: &AbsoluteTimer) -> bool {
        let (changed, retired) = super::absolute_timer::cancel_in(&mut queue.lock_irqsave(), timer);
        drop(retired);
        changed
    }
    fn pin_head(queue: &Queue) -> Result<Option<AbsoluteTimer>, SystemError> {
        Ok(queue
            .lock_irqsave()
            .get_first()
            .map(|(timer, _)| timer.clone()))
    }
    fn take_sampled_due(
        queue: &Queue,
        now: impl FnOnce() -> u64,
    ) -> Option<(AbsoluteTimer, Callback)> {
        let node = super::absolute_timer::take_sampled_due(&mut queue.lock_irqsave(), now);
        node.map(TimerNode::into_pair)
    }
    let queue = SpinLock::new(RBTree::new());
    let counter = Arc::try_new(AtomicU32::new(0)).map_err(|_| SystemError::ENOMEM)?;
    let old = activate_in(&queue, prepare(100, &counter)?);
    if !cancel_in(&queue, &old) || old.fired() {
        return Ok(false);
    }
    // Replacing the head and stepping back must leave the new timer queued.
    let new = activate_in(&queue, prepare(75, &counter)?);
    if take_sampled_due(&queue, || 50).is_some() || new.fired() {
        return Ok(false);
    }
    let (due, callback) = take_sampled_due(&queue, || 75).ok_or(SystemError::EINVAL)?;
    if due != new || !due.fired() || cancel_in(&queue, &due) || pin_head(&queue)?.is_some() {
        return Ok(false);
    }
    // Firing is irreversible even if the wall clock subsequently steps back.
    callback.run(&due);
    if !due.fired() || counter.load(Ordering::Relaxed) != 1 {
        return Ok(false);
    }
    let cancelled = prepare(90, &counter)?;
    let cancelled_handle = cancelled.timer();
    if !cancel_in(&queue, &cancelled_handle) {
        return Ok(false);
    }
    activate_in(&queue, cancelled);
    if pin_head(&queue)?.is_some() {
        return Ok(false);
    }

    #[cfg(target_arch = "x86_64")]
    {
        let mut base = AbsoluteBase::new();
        let (_waiter, waker) = crate::libs::wait_queue::Waiter::try_new_pair()?;
        let mut insert = |clock, callback| -> Result<AbsoluteTimer, SystemError> {
            let prepared = AbsoluteTimer::prepare(clock, 70, callback)?;
            let timer = prepared.timer;
            assert!(publish(base.tree_mut(clock), &timer, prepared.node).is_none());
            Ok(timer)
        };
        let first = insert(
            AbsoluteClock::Monotonic,
            Callback::Notify(Some(waker.clone())),
        )?;
        let second = insert(
            AbsoluteClock::Monotonic,
            Callback::Notify(Some(waker.clone())),
        )?;
        let other = insert(AbsoluteClock::Boottime, Callback::Notify(Some(waker)))?;
        if !matches!(first.0, Identity::Wake(..))
            || !matches!(second.0, Identity::Standalone(..))
            || first == second
            || take_irq_wake(&mut base, || 70).is_some()
            || !super::absolute_timer::cancel_in(&mut base.boottime, &other).0
            || take_irq_wake(&mut base, || 69).is_some()
        {
            return Ok(false);
        }
        let node = take_irq_wake(&mut base, || 70).ok_or(SystemError::EINVAL)?;
        let head = base.head_deadline(AbsoluteClock::Monotonic);
        if !matches!(irq_successor(head, 70), (DriverUpdate::Due, None))
            || !matches!(irq_successor(head, 69), (DriverUpdate::Ready, Some(70)))
            || !matches!(irq_successor(None, 70), (DriverUpdate::Ready, None))
            || first.fired() == second.fired()
            || base.monotonic.len() != 1
            || !node.into_pair().0.fired()
        {
            return Ok(false);
        }
        let mut base = AbsoluteBase::new();
        let callback = Box::try_new(Count(counter.clone())).map_err(|_| SystemError::ENOMEM)?;
        let prepared =
            AbsoluteTimer::prepare(AbsoluteClock::Monotonic, 70, Callback::Function(callback))?;
        if publish(&mut base.monotonic, &prepared.timer, prepared.node).is_some()
            || take_irq_wake(&mut base, || 70).is_some()
            || prepared.timer.fired()
        {
            return Ok(false);
        }
    }

    // A maximum deadline cannot alias the unclaimed sentinel. Failure to
    // allocate the first node leaves the same notification usable for retry.
    {
        let (_waiter, waker) = crate::libs::wait_queue::Waiter::try_new_pair()?;
        let prepare_wake =
            |ns| AbsoluteTimer::try_prepare_wake_ns(AbsoluteClock::Monotonic, ns, waker.clone());
        {
            let _deny = crate::mm::oom::denial::Scope::enter(true);
            if !matches!(prepare_wake(u64::MAX), Err(SystemError::ENOMEM)) {
                return Ok(false);
            }
        }
        let retry = prepare_wake(80)?;
        if !matches!(retry.timer.0, Identity::Standalone(..)) || retry.timer.deadline_ns() != 80 {
            return Ok(false);
        }
        let handle = retry.timer();
        if !cancel_in(&queue, &handle)
            || activate_in(&queue, retry).fired()
            || pin_head(&queue)?.is_some()
        {
            return Ok(false);
        }
    }

    // Equal deadlines are independent. Cancel one, then race cancellation
    // against selection of the other. Only the selected node owns a wake.
    let (waiter, waker) = crate::libs::wait_queue::Waiter::try_new_pair()?;
    let wake = AbsoluteTimer::try_prepare_wake_ns(AbsoluteClock::Realtime, 70, waker.clone())?;
    let sibling = prepare(70, &counter)?;
    {
        let _deny = crate::mm::oom::denial::Scope::enter(true);
        let timer = activate_in(&queue, wake);
        let sibling = activate_in(&queue, sibling);
        if !cancel_in(&queue, &sibling) || sibling.cancel() {
            return Ok(false);
        }
        let (selected, callback) = take_sampled_due(&queue, || 70).ok_or(SystemError::EINVAL)?;
        if selected != timer || !timer.fired() || timer.cancel() || pin_head(&queue)?.is_some() {
            return Ok(false);
        }
        callback.run(&selected);
        if waker.wake() {
            return Ok(false);
        }
        waiter.wait(false)?;
        if !waker.wake() || !crate::mm::oom::denial::probe_denied() {
            return Ok(false);
        }
    }

    // Publication, removal and callback execution remain usable when the heap
    // rejects allocations. All callback/Arc/node owners were prepared earlier.
    let cancelled = prepare(80, &counter)?;
    let fired = prepare(70, &counter)?;
    let _deny = crate::mm::oom::denial::Scope::enter(true);
    let cancelled = activate_in(&queue, cancelled);
    let fired = activate_in(&queue, fired);
    if !cancel_in(&queue, &cancelled) {
        return Ok(false);
    }
    let (due, callback) = take_sampled_due(&queue, || 100).ok_or(SystemError::EINVAL)?;
    callback.run(&due);
    Ok(due == fired
        && due.fired()
        && counter.load(Ordering::Relaxed) == 2
        && pin_head(&queue)?.is_none()
        && crate::mm::oom::denial::probe_denied())
}
