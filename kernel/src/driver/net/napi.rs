use crate::driver::net::{Iface, IfacePollScope};
use crate::init::initcall::INITCALL_SUBSYS;
use crate::libs::spinlock::SpinLock;
use crate::libs::wait_queue::{Waiter, Waker};
use crate::process::kthread::{KernelThreadClosure, KernelThreadMechanism};
use alloc::boxed::Box;
use alloc::string::ToString;
use alloc::sync::{Arc, Weak};
use core::sync::atomic::AtomicU32;
pub(crate) use napi_state::ScheduleState;
use napi_state::{CompleteState, ResumeState};
use system_error::SystemError;
use unified_init::macros::unified_init;

mod queue;
use queue::PollList;

struct Scheduler {
    pending: PollList,
    sleeper: Option<Arc<Waker>>,
}

static SCHEDULER: SpinLock<Scheduler> = SpinLock::new(Scheduler {
    pending: PollList::new(),
    sleeper: None,
});

/// # NAPI 结构体
///
/// https://elixir.bootlin.com/linux/v6.13/source/include/linux/netdevice.h#L359
#[derive(Debug)]
pub struct NapiStruct {
    /// NAPI实例状态
    pub state: AtomicU32,
    /// NAPI实例权重，表示每次轮询时处理的最大包数
    pub weight: usize,
    /// 唯一id
    pub napi_id: usize,
    /// 指向所属网卡的弱引用
    pub net_device: Weak<dyn Iface>,
    next: SpinLock<Option<Arc<NapiStruct>>>,
}

impl NapiStruct {
    pub fn new(net_device: Arc<dyn Iface>, weight: usize) -> Arc<Self> {
        Arc::new(Self {
            state: AtomicU32::new(NapiState::empty().bits()),
            weight,
            napi_id: net_device.nic_id(),
            net_device: Arc::downgrade(&net_device),
            next: SpinLock::new(None),
        })
    }

    /// Creates a NAPI instance that cannot be scheduled until its device
    /// registration transaction has committed.
    pub fn new_disabled(net_device: Arc<dyn Iface>, weight: usize) -> Arc<Self> {
        let napi = Self::new(net_device, weight);
        napi_disable(&napi);
        napi
    }

    fn poll(&self, budget: usize) -> Option<(Arc<dyn Iface>, NapiPollResult)> {
        if let Some(iface) = self.net_device.upgrade() {
            let result = match iface.common().poll_scope() {
                IfacePollScope::None => NapiPollResult::idle(),
                IfacePollScope::LocalOnly | IfacePollScope::Full => iface.poll_napi(budget),
            };
            return Some((iface, result));
        } else {
            log::error!(
                "NAPI instance {}: associated net device is gone",
                self.napi_id
            );
        }
        None
    }
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct NapiPollResult {
    pub work_done: usize,
    pub poll_again: bool,
}

impl NapiPollResult {
    pub const fn new(work_done: usize, poll_again: bool) -> Self {
        Self {
            work_done,
            poll_again,
        }
    }

    pub const fn idle() -> Self {
        Self::new(0, false)
    }
}

bitflags! {
    /// # NAPI状态标志
    ///
    /// https://elixir.bootlin.com/linux/v6.13/source/include/linux/netdevice.h#L398
    pub struct NapiState:u32{
        /// Poll is scheduled. 这是最核心的状态，表示NAPI实例已被调度，
        /// 存在于某个CPU的poll_list中等待处理。
        const SCHED             = 1 << 0;
        /// Missed a poll. 如果在NAPI实例被调度后但在实际处理前又有新的数据到达，
        const MISSED            = 1 << 1;
        /// Disable pending. NAPI正在被禁用，不应再被调度。
        const DISABLE           = 1 << 2;
        const NPSVC             = 1 << 3;
        /// NAPI added to system lists. 表示NAPI实例已注册到设备中。
        const LISTED            = 1 << 4;
        const NO_BUSY_POLL      = 1 << 5;
        const IN_BUSY_POLL      = 1 << 6;
        const PREFER_BUSY_POLL  = 1 << 7;
        /// The poll is performed inside its own thread.
        /// 一个可选的高级功能，表示此NAPI由专用内核线程处理。
        const THREADED          = 1 << 8;
        const SCHED_THREADED    = 1 << 9;
        /// Reversible administrative pause, separate from teardown DISABLE.
        const PAUSED            = 1 << 10;
    }
}

#[inline(never)]
#[unified_init(INITCALL_SUBSYS)]
pub fn napi_init() -> Result<(), SystemError> {
    let closure: Box<dyn Fn() -> i32 + Send + Sync + 'static> = Box::new(move || {
        net_rx_action();
        0
    });
    let closure = KernelThreadClosure::EmptyClosure((closure, ()));
    let name = "napi_handler".to_string();
    let _pcb = KernelThreadMechanism::create_and_run(closure, name)
        .ok_or("")
        .expect("create napi_handler thread failed");

    log::info!("napi initialized successfully");
    Ok(())
}

fn net_rx_action() {
    const NET_RX_PACKET_BUDGET: usize = 300;
    const NET_RX_POLL_BUDGET: usize = 64;
    const NET_RX_TIME_BUDGET_US: i64 = 2_000;

    let (waiter, waker) = Waiter::new_pair();
    loop {
        let mut active = {
            let mut scheduler = SCHEDULER.lock_irqsave();
            // An interruptible wait may have returned without a producer.
            scheduler.sleeper = None;
            core::mem::take(&mut scheduler.pending)
        };

        let started_at = crate::time::Instant::now().total_micros();
        let mut packets_left = NET_RX_PACKET_BUDGET;
        let mut polls_left = NET_RX_POLL_BUDGET;
        let mut repoll = PollList::new();

        while !active.is_empty() {
            let elapsed = crate::time::Instant::now().total_micros() - started_at;
            // The worker is preemptible. If it is descheduled after sampling
            // `started_at` but before the first poll, the elapsed-time budget
            // may already be exhausted when it resumes. Requeueing without
            // one poll would permit a zero-progress yield/requeue livelock.
            let attempted_poll = polls_left < NET_RX_POLL_BUDGET;
            if polls_left == 0
                || packets_left == 0
                || (attempted_poll && elapsed >= NET_RX_TIME_BUDGET_US)
            {
                break;
            }

            let napi = active.pop_front().unwrap();
            let budget = core::cmp::min(napi.weight, packets_left);
            polls_left -= 1;

            if napi_is_disabled(&napi) {
                continue;
            }
            if napi_state::complete_paused(&napi.state) {
                continue;
            }

            let Some((iface, result)) = napi.poll(budget) else {
                // A registered NAPI must not outlive its interface. Clear the state to avoid
                // retaining an owner forever; device teardown is responsible for stopping DMA.
                napi_complete(napi);
                continue;
            };

            debug_assert!(result.work_done <= budget);
            packets_left = packets_left.saturating_sub(core::cmp::min(result.work_done, budget));

            if result.poll_again || result.work_done >= budget {
                repoll.push_back(napi);
            } else {
                iface.napi_complete(napi);
            }
        }

        let mut scheduler = SCHEDULER.lock_irqsave();
        // Preserve FIFO order within each class across a budget boundary.
        active.append(&mut scheduler.pending);
        active.append(&mut repoll);
        if !active.is_empty() {
            scheduler.pending = active;
            drop(scheduler);
            crate::sched::sched_yield();
            continue;
        }

        // Publish the sole consumer under the lock that proved the list
        // empty. A notification before wait() is retained by the waiter.
        scheduler.sleeper = Some(waker.clone());
        drop(scheduler);
        let _ = waiter.wait(true);
    }
}

pub(crate) fn napi_complete_state(napi: &NapiStruct) -> CompleteState {
    napi_state::complete(&napi.state)
}

/// Complete a NAPI instance which has no device-specific callback handshake.
pub fn napi_complete(napi: Arc<NapiStruct>) {
    if napi_complete_state(&napi) == CompleteState::Missed {
        __napi_schedule(napi);
    }
}

/// Reversibly pause polling for an administratively down interface.
fn napi_pause(napi: &NapiStruct) {
    napi_state::pause(&napi.state);
}

/// Pause new scheduling and wait until the queued or active owner observes it.
/// Callers must not hold a lock needed by the poll path.
pub(crate) fn napi_pause_and_wait(napi: &NapiStruct) {
    napi_pause(napi);
    while napi.state.load(core::sync::atomic::Ordering::Acquire) & napi_state::SCHED != 0 {
        crate::sched::sched_yield();
    }
}

/// Resume polling while preserving the unique queued/active owner.
pub(crate) fn napi_resume(napi: Arc<NapiStruct>) {
    if napi_state::resume(&napi.state) == ResumeState::Acquired {
        __napi_schedule(napi);
    }
}

/// Permanently stop scheduling a NAPI instance whose device can no longer be
/// polled. This must be a single atomic transition: completing twice can race
/// a scheduler and orphan its newly acquired owner.
pub(crate) fn napi_disable(napi: &NapiStruct) {
    napi_state::disable(&napi.state);
}

/// Publishes a previously disabled NAPI instance after device registration.
pub(crate) fn napi_enable(napi: &NapiStruct) {
    napi.state.fetch_and(
        !NapiState::DISABLE.bits(),
        core::sync::atomic::Ordering::Release,
    );
}

pub(crate) fn napi_schedule_prep(napi: &NapiStruct) -> ScheduleState {
    napi_state::schedule_prep(&napi.state)
}

pub(crate) fn __napi_schedule(napi: Arc<NapiStruct>) {
    if napi_is_disabled(&napi) {
        return;
    }
    debug_assert_ne!(
        napi.state.load(core::sync::atomic::Ordering::Relaxed) & napi_state::SCHED,
        0
    );
    let sleeper = {
        let mut scheduler = SCHEDULER.lock_irqsave();
        scheduler.pending.push_back(napi);
        scheduler.sleeper.take()
    };
    if let Some(waker) = sleeper {
        waker.wake();
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum NapiScheduleResult {
    Accepted,
    Disabled,
    Detached,
}

#[inline]
pub fn napi_is_disabled(napi: &NapiStruct) -> bool {
    napi.state.load(core::sync::atomic::Ordering::Acquire) & napi_state::DISABLE != 0
}

/// Acquire a NAPI owner, let the device mask callbacks, then publish it once.
pub fn napi_schedule(napi: Arc<NapiStruct>) -> NapiScheduleResult {
    match napi_schedule_prep(&napi) {
        ScheduleState::Disabled => return NapiScheduleResult::Disabled,
        ScheduleState::Missed => return NapiScheduleResult::Accepted,
        ScheduleState::Acquired => {}
    }

    let Some(iface) = napi.net_device.upgrade() else {
        log::error!(
            "NAPI instance {} scheduled after its interface was removed",
            napi.napi_id
        );
        napi_disable(&napi);
        return NapiScheduleResult::Detached;
    };
    iface.napi_poll_begin();
    if napi_is_disabled(&napi) || napi_state::complete_paused(&napi.state) {
        return NapiScheduleResult::Disabled;
    }
    __napi_schedule(napi);
    NapiScheduleResult::Accepted
}
