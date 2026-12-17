use core::{
    fmt::Debug,
    intrinsics::unlikely,
    sync::atomic::{AtomicU64, AtomicU8, Ordering},
    time::Duration,
};

use alloc::{boxed::Box, sync::Arc};
use log::{error, info, warn};
use system_error::SystemError;

use crate::{
    arch::CurrentIrqArch,
    exception::{
        softirq::{softirq_vectors, SoftirqNumber, SoftirqVec, StaticAction},
        InterruptArch,
    },
    libs::{
        rbtree::{PreparedNode, RBTree},
        spinlock::{SpinLock, SpinLockGuard},
    },
    process::{ProcessControlBlock, ProcessManager},
    sched::PreparedSleep,
};

use super::{absolute_timer, jiffies::NSEC_PER_JIFFY};

const MAX_TIMEOUT: i64 = i64::MAX;
const TIMER_RUN_CYCLE_THRESHOLD: usize = 20;
static TIMER_JIFFIES: AtomicU64 = AtomicU64::new(0);

type TimerTree = RBTree<(u64, usize), Arc<Timer>>;

struct TimerQueue {
    tree: SpinLock<TimerTree>,
    head: AtomicU64,
}

static TIMER_LIST: TimerQueue = TimerQueue::new();

impl TimerQueue {
    const EMPTY: u64 = u64::MAX;
    // Both upper endpoints are legal. Resolve them from the tree.
    const CHECK_TREE: u64 = u64::MAX - 1;

    const fn new() -> Self {
        Self {
            tree: SpinLock::new(RBTree::new()),
            head: AtomicU64::new(Self::EMPTY),
        }
    }

    fn publish(&self, tree: &TimerTree) {
        let head = tree
            .get_first()
            .map_or(Self::EMPTY, |(key, _)| key.0.min(Self::CHECK_TREE));
        self.head.store(head, Ordering::Release);
    }

    fn insert(&self, mut node: PreparedNode<(u64, usize), Arc<Timer>>) -> bool {
        let mut tree = self.tree.lock_irqsave();
        let key = *node.key_mut();
        if tree.get(&key).is_some() {
            return false;
        }
        tree.insert_prepared(node);
        self.publish(&tree);
        true
    }

    fn remove(&self, timer: &Timer) -> Option<Arc<Timer>> {
        let mut tree = self.tree.lock_irqsave();
        let removed = tree.remove(&timer.queue_key())?;
        self.publish(&tree);
        Some(removed)
    }

    // CPU0 samples under the deadline owner lock before stopping its tick.
    // An insertion missed by that snapshot checks idle_wake under the same
    // owner lock after releasing the tree lock.
    #[cfg(any(target_arch = "x86_64", feature = "mm_selftest"))]
    fn first_expire(&self) -> Result<Option<u64>, SystemError> {
        match self.head.load(Ordering::Acquire) {
            Self::EMPTY => Ok(None),
            Self::CHECK_TREE => self.try_head(),
            expiry => Ok(Some(expiry)),
        }
    }

    fn try_head(&self) -> Result<Option<u64>, SystemError> {
        let tree = self
            .tree
            .try_lock_irqsave()
            .map_err(|_| SystemError::EAGAIN_OR_EWOULDBLOCK)?;
        Ok(tree.get_first().map(|(key, _)| key.0))
    }

    fn pop_due(&self, now: impl Fn() -> u64) -> Option<Arc<Timer>> {
        let head = self.head.load(Ordering::Acquire);
        if head == Self::EMPTY || head > now() {
            return None;
        }
        // A concurrent cancellation can expose a later timer.
        let mut tree = self.tree.try_lock_irqsave().ok()?;
        let (key, _) = tree.get_first()?;
        if key.0 > now() {
            return None;
        }
        let (_, timer) = tree.pop_first()?;
        self.publish(&tree);
        Some(timer)
    }
}

/// 定时器要执行的函数的特征
pub trait TimerFunction: Send + Sync + Debug {
    fn run(&mut self) -> Result<(), SystemError>;
}
// # Jiffies结构体（注意这是一段时间的jiffies数而不是某一时刻的定时器时间片）

int_like!(Jiffies, u64);

impl Jiffies {
    /// ## 返回接下来的n_jiffies对应的定时器时间片
    pub fn timer_jiffies(&self) -> u64 {
        let result = TIMER_JIFFIES.load(Ordering::SeqCst) + self.data();
        result
    }
}

impl From<Jiffies> for Duration {
    /// # Jiffies转Duration
    ///
    /// ## 参数
    ///
    /// jiffies： 一段时间的jiffies数
    ///
    /// ### 返回值
    ///
    /// Duration： 这段时间的Duration形式
    fn from(jiffies: Jiffies) -> Self {
        let ms = jiffies.data() / 1_000_000 * NSEC_PER_JIFFY as u64;
        let result = Duration::from_millis(ms);
        result
    }
}

impl From<Duration> for Jiffies {
    /// # Duration 转 Jiffies
    ///
    /// ## 参数
    ///
    /// ms： 表示一段时间的Duration类型
    ///
    /// ### 返回值
    ///
    /// Jiffies结构体： 这段时间的Jiffies数
    fn from(ms: Duration) -> Self {
        let jiffies = ms.as_millis() as u64 * 1_000_000 / NSEC_PER_JIFFY as u64;
        let result = Jiffies::new(jiffies);
        result
    }
}

#[derive(Debug)]
/// WakeUpHelper函数对应的结构体
pub struct WakeUpHelper {
    pcb: Arc<ProcessControlBlock>,
}

impl WakeUpHelper {
    pub fn new(pcb: Arc<ProcessControlBlock>) -> Box<WakeUpHelper> {
        return Box::new(WakeUpHelper { pcb });
    }
}

impl TimerFunction for WakeUpHelper {
    fn run(&mut self) -> Result<(), SystemError> {
        ProcessManager::wakeup(&self.pcb).ok();
        return Ok(());
    }
}

#[derive(Debug)]
pub struct Timer {
    expire_jiffies: u64,
    inner: SpinLock<InnerTimer>,
}

/// Owns every allocation required to publish a timer. Kept outside Timer to
/// avoid a self-cycle; dropping an unpublished activation releases everything.
#[derive(Debug)]
pub(crate) struct PreparedTimer {
    timer: Arc<Timer>,
    node: PreparedNode<(u64, usize), Arc<Timer>>,
}

impl PreparedTimer {
    pub(crate) fn timer(&self) -> Arc<Timer> {
        self.timer.clone()
    }

    pub(crate) fn activate(self) {
        self.timer.publish(self.node);
    }
}

impl Timer {
    /// @brief 创建一个定时器（单位：ms）
    ///
    /// @param timer_func 定时器需要执行的函数对应的结构体
    ///
    /// @param expire_jiffies 定时器结束时刻
    ///
    /// @return 定时器结构体
    pub fn new(timer_func: Box<dyn TimerFunction>, expire_jiffies: u64) -> Arc<Self> {
        Self::try_new(timer_func, expire_jiffies).expect("timer allocation failed")
    }

    fn try_new(
        timer_func: Box<dyn TimerFunction>,
        expire_jiffies: u64,
    ) -> Result<Arc<Self>, SystemError> {
        Arc::try_new(Timer {
            expire_jiffies,
            inner: SpinLock::new(InnerTimer {
                timer_func: Some(timer_func),
                triggered: false,
            }),
        })
        .map_err(|_| SystemError::ENOMEM)
    }

    pub(crate) fn try_prepare(
        timer_func: Box<dyn TimerFunction>,
        expire_jiffies: u64,
    ) -> Result<PreparedTimer, SystemError> {
        let timer = Self::try_new(timer_func, expire_jiffies)?;
        let node = PreparedNode::try_new(timer.queue_key(), timer.clone())
            .map_err(|_| SystemError::ENOMEM)?;
        Ok(PreparedTimer { timer, node })
    }

    pub fn inner(&self) -> SpinLockGuard<'_, InnerTimer> {
        return self.inner.lock_irqsave();
    }

    fn queue_key(&self) -> (u64, usize) {
        (self.expire_jiffies, self as *const Self as usize)
    }

    pub fn expire_jiffies(&self) -> u64 {
        self.expire_jiffies
    }

    /// @brief 将定时器插入到定时器队列中
    pub fn activate(self: &Arc<Self>) {
        let node = PreparedNode::try_new(self.queue_key(), self.clone())
            .expect("timer queue allocation failed");
        self.publish(node);
    }

    fn publish(&self, node: PreparedNode<(u64, usize), Arc<Timer>>) {
        if !TIMER_LIST.insert(node) {
            warn!("Timer already in list");
            return;
        }
        // Publishing a timer can shorten an idle CPU0's clockevent target.
        #[cfg(target_arch = "x86_64")]
        crate::time::deadline::kick_timer_owner(self.expire_jiffies());
    }

    #[inline]
    fn run(&self) {
        let mut timer = self.inner();
        timer.triggered = true;
        let func = timer.timer_func.take();
        drop(timer);
        let r = func.map(|mut f| f.run()).unwrap_or(Ok(()));
        if unlikely(r.is_err()) {
            error!(
                "Failed to run timer function: {self:?} {:?}",
                r.as_ref().err().unwrap()
            );
        }
    }

    /// ## 判断定时器是否已经触发
    pub fn timeout(&self) -> bool {
        self.inner().triggered
    }

    /// ## 取消定时器任务
    pub fn cancel(&self) -> bool {
        let removed = TIMER_LIST.remove(self);
        drop(removed);
        true
    }
}

/// 定时器类型
#[derive(Debug)]
pub struct InnerTimer {
    /// 定时器需要执行的函数结构体
    pub timer_func: Option<Box<dyn TimerFunction>>,
    /// 判断该计时器是否触发
    triggered: bool,
}

#[derive(Debug)]
pub struct DoTimerSoftirq {
    state: AtomicU8,
}

impl DoTimerSoftirq {
    const IDLE: u8 = 0;
    const RUNNING: u8 = 1;
    const RECHECK: u8 = 2;

    pub const fn new() -> Self {
        Self {
            state: AtomicU8::new(Self::IDLE),
        }
    }

    fn set_run(&self) -> bool {
        // The caller already consumed its local TIMER bit. Publish that
        // observation even if another contender has requested a recheck.
        self.state
            .fetch_update(Ordering::AcqRel, Ordering::Acquire, |old| {
                Some(if old == Self::IDLE {
                    Self::RUNNING
                } else {
                    Self::RECHECK
                })
            })
            == Ok(Self::IDLE)
    }

    fn finish_pass(&self, completed: usize) -> bool {
        // A racing CPU either hands off its notification here or starts
        // the next pass itself. Release ownership even at the budget limit.
        let state = self.state.swap(Self::IDLE, Ordering::AcqRel);
        state == Self::RECHECK || completed == TIMER_RUN_CYCLE_THRESHOLD
    }
}

impl SoftirqVec for DoTimerSoftirq {
    fn run(&self) {
        if !self.set_run() {
            return;
        }
        super::clocksource::run_due_watchdog();
        // Round-robin all four queues. An empty ordinary queue must not
        // suppress absolute timers, and one busy domain must not starve others.
        let mut completed = 0;
        let mut idle = 0;
        let mut domain = 0;
        const QUEUES: usize = 1 + absolute_timer::DOMAINS.len();
        while completed < TIMER_RUN_CYCLE_THRESHOLD && idle < QUEUES {
            let (visited, ran) = if domain == 0 {
                (1, run_one_jiffies_timer())
            } else {
                // Stop at the ordinary queue or after one full idle rotation.
                let count = (QUEUES - domain).min(QUEUES - idle);
                let start = domain - 1;
                absolute_timer::run_one_due(&absolute_timer::DOMAINS[start..start + count])
            };
            domain = (domain + visited) % QUEUES;
            if ran {
                completed += 1;
                idle = 0;
            } else {
                idle += visited;
            }
        }
        let recheck_coarse = self.finish_pass(completed);
        // Refresh all absolute domains after releasing the gate. A competing
        // tick may also have advanced past our last coarse queue scan.
        absolute_timer::refresh_deadline_driver();
        if recheck_coarse && coarse_timer_due() {
            softirq_vectors().raise_softirq(SoftirqNumber::TIMER);
        }
    }
}

/// 初始化系统定时器
#[inline(never)]
pub fn timer_init() {
    static TIMER: DoTimerSoftirq = DoTimerSoftirq::new();
    static ACTION: StaticAction = StaticAction(&TIMER);
    softirq_vectors()
        .register_static(SoftirqNumber::TIMER, &ACTION)
        .expect("Failed to register timer softirq");
    if let Err(error) = absolute_timer::init_deadline_driver() {
        warn!("absolute timer clockevent unavailable: {error:?}");
    }
    info!("timer initialized successfully");
}

/// 计算接下来n毫秒对应的定时器时间片
#[allow(dead_code)]
pub fn next_n_ms_timer_jiffies(expire_ms: u64) -> u64 {
    relative_timer_jiffies(clock(), u128::from(expire_ms) * 1_000_000)
}
/// 计算接下来n微秒对应的定时器时间片
pub fn next_n_us_timer_jiffies(expire_us: u64) -> u64 {
    relative_timer_jiffies(clock(), u128::from(expire_us) * 1_000)
}

pub(super) fn relative_timer_jiffies(now: u64, duration_ns: u128) -> u64 {
    if duration_ns == 0 {
        return now;
    }
    let ticks = duration_ns
        .div_ceil(NSEC_PER_JIFFY as u128)
        .min(u64::MAX as u128) as u64;
    // `now` identifies a tick already in progress. Include that partial tick
    // so a positive real duration cannot expire before its requested deadline.
    now.saturating_add(ticks.saturating_add(1))
}

/// @brief 让pcb休眠timeout个jiffies
///
/// @param timeout 需要休眠的时间(单位：jiffies)
///
/// @return Ok(i64) 剩余需要休眠的时间(单位：jiffies)
///
/// @return Err(SystemError) 错误码
pub fn schedule_timeout(mut timeout: i64) -> Result<i64, SystemError> {
    // debug!("schedule_timeout");
    if timeout == MAX_TIMEOUT {
        let irq_guard = unsafe { CurrentIrqArch::save_and_disable_irq() };
        PreparedSleep::for_timeout(irq_guard).schedule(false);
        return Ok(MAX_TIMEOUT);
    } else if timeout < 0 {
        error!("timeout can't less than 0");
        return Err(SystemError::EINVAL);
    } else {
        // 禁用中断，防止在这段期间发生调度，造成死锁
        let irq_guard = unsafe { CurrentIrqArch::save_and_disable_irq() };

        timeout += TIMER_JIFFIES.load(Ordering::SeqCst) as i64;
        let timer = Timer::new(
            WakeUpHelper::new(ProcessManager::current_pcb()),
            timeout as u64,
        );
        let sleep = PreparedSleep::for_timeout(irq_guard);
        timer.activate();

        sleep.schedule(false);

        // 如果定时器没有超时（被信号中断或其他原因唤醒），则取消定时器
        if !timer.timeout() {
            timer.cancel();
        }

        let time_remaining: i64 = timeout - TIMER_JIFFIES.load(Ordering::SeqCst) as i64;
        if time_remaining >= 0 {
            // 被提前唤醒，返回剩余时间
            return Ok(time_remaining);
        } else {
            return Ok(0);
        }
    }
}

/// Earliest CPU0 coarse expiry, including maintenance outside TIMER_LIST.
#[cfg(target_arch = "x86_64")]
pub(super) fn idle_wake_jiffies() -> Result<Option<u64>, SystemError> {
    // These sleepers have no individual deadline published to the timer
    // owner. Absolute timers likewise need the periodic service if their
    // precise notification driver is unavailable.
    if crate::mm::fault_recovery::needs_periodic_tick() || !absolute_timer::idle_deadline_ready() {
        return Err(SystemError::EAGAIN_OR_EWOULDBLOCK);
    }
    Ok([
        TIMER_LIST.first_expire()?,
        super::clocksource::watchdog_deadline()?,
        crate::mm::page::reclaim_wait::next_deadline(),
        crate::mm::compaction::background::next_deadline(),
        crate::driver::virtio::virtio_balloon::next_deadline(),
    ]
    .into_iter()
    .flatten()
    .min())
}

fn run_one_jiffies_timer() -> bool {
    let timer = TIMER_LIST.pop_due(clock);
    let Some(timer) = timer else {
        return false;
    };
    timer.run();
    true
}

// A contended queue alone must not cause an unbounded softirq restart.
fn coarse_timer_due() -> bool {
    super::clocksource::watchdog_due(clock())
        || TIMER_LIST
            .try_head()
            .is_ok_and(|head| head.is_some_and(|end| end <= clock()))
}

#[cfg(target_arch = "x86_64")]
pub(super) fn due_or_busy(head: Result<Option<u64>, SystemError>) -> bool {
    head.map_or(true, |value| value.is_some_and(|end| end <= clock()))
}

/// 处理本地定时器中断
pub fn run_local_timer() {
    assert!(!CurrentIrqArch::is_irq_enabled());
    #[cfg(target_arch = "x86_64")]
    {
        // IRQ-off maintenance gets one chance to notify. A busy queue may
        // contain an earlier deadline than any visible one. Keep the bounded
        // softirq budget recheck separate so contention cannot feed itself.
        if due_or_busy(super::clocksource::watchdog_deadline())
            || due_or_busy(TIMER_LIST.first_expire())
            || absolute_timer::may_have_due_timer()
        {
            softirq_vectors().raise_softirq(SoftirqNumber::TIMER);
        }
    }
    #[cfg(not(target_arch = "x86_64"))]
    if coarse_timer_due() || absolute_timer::may_have_due_timer() {
        softirq_vectors().raise_softirq(SoftirqNumber::TIMER);
    }
}

/// Pure count commit. Global timekeeping's write lock serializes all writers.
/// No maintenance, clock read, wakeup or queue operation is allowed here.
pub(super) fn add_timer_jiffies(add: u64) {
    if add != 0 {
        TIMER_JIFFIES
            .fetch_update(Ordering::SeqCst, Ordering::SeqCst, |now| {
                now.checked_add(add)
            })
            .expect("jiffies counter overflow");
    }
}

/// CPU0 IRQ maintenance only, after releasing the timekeeper write lock.
pub(super) fn timer_tick_maintenance() {
    let now = clock();
    crate::mm::page::reclaim_wait::tick(now);
    #[cfg(target_arch = "x86_64")]
    crate::mm::compaction::background::tick(now);
    crate::driver::virtio::virtio_balloon::tick(now);
    crate::mm::fault_recovery::tick();
}

pub fn clock() -> u64 {
    return TIMER_JIFFIES.load(Ordering::SeqCst);
}

#[cfg(feature = "mm_selftest")]
pub(crate) fn heap_denied_activation_selftest() -> Result<bool, SystemError> {
    use crate::mm::oom::denial;
    #[derive(Debug)]
    struct Noop;
    impl TimerFunction for Noop {
        fn run(&mut self) -> Result<(), SystemError> {
            Ok(())
        }
    }
    let callback = Box::try_new(Noop).map_err(|_| SystemError::ENOMEM)?;
    let timer = Timer::try_new(callback, clock().saturating_add(u64::MAX / 2))?;
    let prepared =
        PreparedNode::try_new(timer.queue_key(), timer.clone()).map_err(|_| SystemError::ENOMEM)?;
    let rejected = {
        let _deny = denial::Scope::enter(true);
        PreparedNode::try_new(timer.queue_key(), timer.clone()).is_err()
    };
    let token = PreparedTimer {
        timer: timer.clone(),
        node: prepared,
    };
    let _deny = denial::Scope::enter(true);
    let before = denial::probe_denied();
    token.activate();
    let registered = TIMER_LIST
        .tree
        .lock_irqsave()
        .get(&timer.queue_key())
        .is_some();
    timer.cancel();
    let removed = TIMER_LIST
        .tree
        .lock_irqsave()
        .get(&timer.queue_key())
        .is_none();
    Ok(before && rejected && registered && removed && denial::probe_denied())
}

/// Isolated queue checks invoked only by the existing feature selftest report.
/// No production queue membership, jiffies, pending bits or callbacks are changed.
#[cfg(feature = "mm_selftest")]
pub(crate) fn queue_frontier_selftest() -> Result<bool, SystemError> {
    if !absolute_timer::queue_selftest()? {
        return Ok(false);
    }
    #[derive(Debug)]
    struct Noop;
    impl TimerFunction for Noop {
        fn run(&mut self) -> Result<(), SystemError> {
            Ok(())
        }
    }

    let tick_ns = NSEC_PER_JIFFY as u128;
    let now = 7;
    if relative_timer_jiffies(now, 0) != now
        || relative_timer_jiffies(now, 1) != now + 2
        || relative_timer_jiffies(now, tick_ns - 1) != now + 2
        || relative_timer_jiffies(now, tick_ns) != now + 2
        || relative_timer_jiffies(now, tick_ns + 1) != now + 3
        || relative_timer_jiffies(u64::MAX - 1, 1) != u64::MAX
        || relative_timer_jiffies(now, u128::MAX) != u64::MAX
    {
        return Ok(false);
    }
    // Convert wide before multiplication: saturating a millisecond value to
    // u64 microseconds first would silently shorten a large legal timeout.
    let max_us = relative_timer_jiffies(now, u128::from(u64::MAX) * 1_000);
    let max_ms = relative_timer_jiffies(now, u128::from(u64::MAX) * 1_000_000);
    if max_us <= now || max_ms <= max_us || max_ms == u64::MAX {
        return Ok(false);
    }

    let timers = TimerQueue::new();
    if timers.first_expire() != Ok(None) {
        return Ok(false);
    }
    let mut owners = alloc::vec::Vec::new();
    owners
        .try_reserve_exact(6)
        .map_err(|_| SystemError::ENOMEM)?;
    for deadline in [20, 10, 10, 0, u64::MAX, u64::MAX - 1] {
        let callback = Box::try_new(Noop).map_err(|_| SystemError::ENOMEM)?;
        let timer = Timer::try_new(callback, deadline)?;
        let node = PreparedNode::try_new(timer.queue_key(), timer.clone())
            .map_err(|_| SystemError::ENOMEM)?;
        if !timers.insert(node) {
            return Ok(false);
        }
        owners.push(timer);
    }
    {
        let _locked = timers.tree.lock_irqsave();
        if timers.first_expire() != Ok(Some(0)) || timers.pop_due(|| 0).is_some() {
            return Ok(false);
        }
    }
    let take = |now, index: usize| {
        timers
            .pop_due(|| now)
            .is_some_and(|timer| Arc::ptr_eq(&timer, &owners[index]))
    };
    // An absolute timer started a pass before the coarse deadline. The
    // tick CPU consumes its own softirq bit after that pass's last scan.
    let gate = DoTimerSoftirq::new();
    if !take(0, 3)
        || !gate.set_run()
        || timers.pop_due(|| 9).is_some()
        || gate.set_run()
        || gate.set_run()
        || !gate.finish_pass(1)
        || timers.try_head() != Ok(Some(10))
        || !gate.set_run()
        || gate.finish_pass(0)
        || !gate.set_run()
        || !gate.finish_pass(TIMER_RUN_CYCLE_THRESHOLD)
        || !gate.set_run()
        || gate.finish_pass(0)
    {
        return Ok(false);
    }
    if timers.remove(&owners[1]).is_none()
        || timers.first_expire() != Ok(Some(10))
        || !take(10, 2)
        || timers.pop_due(|| 19).is_some()
        || !take(20, 0)
        || timers.first_expire() != Ok(Some(u64::MAX - 1))
    {
        return Ok(false);
    }
    {
        let _locked = timers.tree.lock_irqsave();
        if timers.first_expire() != Err(SystemError::EAGAIN_OR_EWOULDBLOCK) {
            return Ok(false);
        }
    }
    Ok(take(u64::MAX - 1, 5)
        && timers.first_expire() == Ok(Some(u64::MAX))
        && timers.pop_due(|| u64::MAX - 1).is_none()
        && take(u64::MAX, 4)
        && timers.first_expire() == Ok(None))
}
