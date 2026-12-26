#[path = "softirqd.rs"]
mod softirqd;

use core::{
    fmt::Debug,
    intrinsics::unlikely,
    ptr::null_mut,
    sync::atomic::{
        compiler_fence, fence, AtomicBool, AtomicPtr, AtomicU64, AtomicUsize, Ordering,
    },
};

use alloc::sync::Arc;
use log::{debug, info};
use num_traits::FromPrimitive;
use system_error::SystemError;

use crate::{
    arch::CurrentIrqArch,
    exception::InterruptArch,
    libs::rwlock::RwLock,
    mm::percpu::PerCpu,
    process::{preempt::PreemptGuard, ProcessControlBlock, ProcessFlags, ProcessManager},
    sched::cputime,
    smp::{core::smp_get_processor_id, cpu::ProcessorId},
    time::{clocksource::HZ, timer::clock},
};

// Size the tables for every bit that can be published in the pending mask.
pub(crate) const NR_SOFTIRQS: usize = VecStatus::all().bits().ilog2() as usize + 1;
const MAX_SOFTIRQ_RESTART: i32 = 20;
// Match Linux msecs_to_jiffies(2), rounding up to the current tick granularity.
const MAX_SOFTIRQ_TIME_JIFFIES: u64 = (2 * HZ).div_ceil(1000);

static SOFTIRQ_VECTORS: Softirq = Softirq::new();
static INITIALIZED: AtomicBool = AtomicBool::new(false);

pub fn softirq_init() -> Result<(), SystemError> {
    INITIALIZED
        .compare_exchange(false, true, Ordering::Release, Ordering::Relaxed)
        .map_err(|_| SystemError::EBUSY)?;
    info!("Softirq initialized.");
    Ok(())
}

#[inline]
pub fn softirq_vectors() -> &'static Softirq {
    assert!(
        INITIALIZED.load(Ordering::Acquire),
        "softirq used before initialization"
    );
    &SOFTIRQ_VECTORS
}

/// Returns whether the current CPU is executing a softirq callback.
///
/// Unlike `preempt_count`, this does not classify an arbitrary preempt-disabled
/// task as interrupt context. It is also safe before softirq initialization.
#[inline]
pub fn in_softirq() -> bool {
    INITIALIZED.load(Ordering::Acquire)
        && SOFTIRQ_VECTORS
            .local(smp_get_processor_id())
            .active
            .load(Ordering::Relaxed)
}

/// 软中断向量号码
#[allow(dead_code)]
#[repr(u8)]
#[derive(FromPrimitive, Copy, Clone, Debug, PartialEq, Eq)]
pub enum SoftirqNumber {
    /// 时钟软中断信号
    TIMER = 0,
    VideoRefresh = 1, //帧缓冲区刷新软中断
    TASKLET = 2,
    RCU = 3,
    SRCU = 4,
    MemoryNotify = 5,
}

impl From<u64> for SoftirqNumber {
    fn from(value: u64) -> Self {
        return <Self as FromPrimitive>::from_u64(value).unwrap();
    }
}

bitflags! {
    #[derive(Default)]
    pub struct VecStatus: u64 {
        const TIMER = 1 << 0;
        const VIDEO_REFRESH = 1 << 1;
        const TASKLET = 1 << 2;
        const RCU = 1 << 3;
        const SRCU = 1 << 4;
        const MEMORY_NOTIFY = 1 << 5;
    }
}

impl From<SoftirqNumber> for VecStatus {
    fn from(value: SoftirqNumber) -> Self {
        return Self::from_bits_truncate(1 << (value as u64));
    }
}

pub trait SoftirqVec: Send + Sync + Debug {
    fn run(&self);
}

/// A thin, permanently valid publication target for a built-in handler.
#[derive(Debug)]
pub(crate) struct StaticAction(pub &'static dyn SoftirqVec);

enum Handler {
    Static(&'static StaticAction),
    Dynamic(Arc<dyn SoftirqVec>),
}

impl Handler {
    fn run(&self) {
        match self {
            Self::Static(action) => action.0.run(),
            Self::Dynamic(handler) => handler.run(),
        }
    }
}

#[repr(align(64))]
#[derive(Debug)]
struct LocalState {
    pending: AtomicU64,
    active: AtomicBool,
    accounting_start: AtomicU64,
    bh_depth: AtomicUsize,
}

impl LocalState {
    // Called with local IRQs masked. Only the executor can consume pending
    // bits. Nested IRQs and BH restores leave them for the active pass.
    #[inline]
    fn can_run(&self) -> bool {
        self.pending.load(Ordering::Acquire) != 0
            && self.bh_depth.load(Ordering::SeqCst) == 0
            && !self.active.load(Ordering::Relaxed)
    }
}

/// The executor and nested clockevents access this cursor only on the
/// owning CPU with interrupts masked. Daemon work leaves it inactive.
pub(crate) fn accounting_start(cpu: ProcessorId) -> &'static AtomicU64 {
    &SOFTIRQ_VECTORS.local(cpu).accounting_start
}

// BH guards can be used before handler registration.
#[inline]
pub(super) fn bh_depth(cpu: ProcessorId) -> &'static AtomicUsize {
    &SOFTIRQ_VECTORS.local(cpu).bh_depth
}

#[derive(Debug)]
pub struct Softirq {
    // The table lock serializes all writers, including static publication.
    dynamic: RwLock<[Option<Arc<dyn SoftirqVec>>; NR_SOFTIRQS]>,
    builtins: [AtomicPtr<StaticAction>; NR_SOFTIRQS],
    cpus: [LocalState; PerCpu::MAX_CPU_NUM as usize],
}

impl Softirq {
    const fn new() -> Self {
        Self {
            dynamic: RwLock::new([const { None }; NR_SOFTIRQS]),
            builtins: [const { AtomicPtr::new(null_mut()) }; NR_SOFTIRQS],
            cpus: [const {
                LocalState {
                    pending: AtomicU64::new(0),
                    active: AtomicBool::new(false),
                    accounting_start: AtomicU64::new(u64::MAX),
                    bh_depth: AtomicUsize::new(0),
                }
            }; PerCpu::MAX_CPU_NUM as usize],
        }
    }

    #[inline]
    fn local(&self, cpu: ProcessorId) -> &LocalState {
        &self.cpus[cpu.data() as usize]
    }

    #[inline]
    fn pending_for(&self, cpu: ProcessorId) -> &AtomicU64 {
        &self.local(cpu).pending
    }

    pub fn register_softirq(
        &self,
        number: SoftirqNumber,
        handler: Arc<dyn SoftirqVec>,
    ) -> Result<i32, SystemError> {
        self.register(number, Handler::Dynamic(handler)).map(|()| 0)
    }

    pub(crate) fn register_static(
        &self,
        number: SoftirqNumber,
        handler: &'static StaticAction,
    ) -> Result<(), SystemError> {
        self.register(number, Handler::Static(handler))
    }

    fn register(&self, number: SoftirqNumber, handler: Handler) -> Result<(), SystemError> {
        let i = number as usize;
        let mut table = self.dynamic.write_irqsave();
        if table[i].is_some() || !self.builtins[i].load(Ordering::Relaxed).is_null() {
            return Err(SystemError::EINVAL);
        }
        match handler {
            Handler::Static(action) => {
                self.builtins[i].store(core::ptr::from_ref(action).cast_mut(), Ordering::Release)
            }
            Handler::Dynamic(action) => table[i] = Some(action),
        }
        Ok(())
    }

    #[inline]
    fn builtin(&self, i: usize) -> Option<Handler> {
        let ptr = self.builtins[i].load(Ordering::Acquire);
        // SAFETY: Only shared references to static actions are published.
        // Unregistering removes visibility but never frees the action.
        unsafe { ptr.as_ref() }.map(Handler::Static)
    }

    #[cold]
    fn lookup_slow(&self, i: usize) -> Option<Handler> {
        let table = self.dynamic.read_irqsave();
        self.builtin(i)
            .or_else(|| table[i].clone().map(Handler::Dynamic))
    }

    /// A callback already acquired can finish. A bit already taken by the
    /// executor resolves to the handler installed when that bit is dispatched.
    pub fn unregister_softirq(&self, number: SoftirqNumber) {
        let i = number as usize;
        let mut table = self.dynamic.write_irqsave();
        self.builtins[i].store(null_mut(), Ordering::Release);
        let retired = table[i].take();
        // Keep the CPU pinned and exclude re-registration until the old
        // local pending bit is gone. Other CPUs own their respective bits.
        self.pending_for(smp_get_processor_id())
            .fetch_and(!VecStatus::from(number).bits(), Ordering::SeqCst);
        drop(table);
        drop(retired);
    }

    #[inline(never)]
    fn run_pending(&self, cpu: ProcessorId, local: &LocalState, current: &ProcessControlBlock) {
        let active = &local.active;
        let _preempt_guard = PreemptGuard::new();
        active.store(true, Ordering::Relaxed);
        let _active_guard = SoftirqActiveGuard(active);
        // Match Linux softirq context accounting: softirq handlers run with a
        // non-zero preempt count even though local IRQs may be enabled below.
        // This prevents a timer IRQ nested inside task-context softirq handling
        // from scheduling away before the softirq handler returns.
        // Each callback must leave the same pinned task balanced, including retries.
        // Never copy an interrupted reader's depth into the lock count.
        let entry_count = current.non_rcu_preempt_count();
        #[cfg(debug_assertions)]
        let readers = current.rcu_read_depth();
        let start = clock();
        let mut max_restart = MAX_SOFTIRQ_RESTART;
        loop {
            compiler_fence(Ordering::SeqCst);
            let pending = local.pending.swap(0, Ordering::SeqCst);
            compiler_fence(Ordering::SeqCst);

            unsafe { CurrentIrqArch::interrupt_enable() };
            // Consume only this snapshot. New raises belong to the next pass.
            let mut remaining = pending;
            while remaining != 0 {
                let i = remaining.trailing_zeros() as usize;
                remaining &= remaining - 1;
                let handler = self.builtin(i).or_else(|| self.lookup_slow(i));
                let Some(handler) = handler else {
                    continue;
                };

                super::interrupt_context::count_softirq(cpu, i);
                handler.run();
                #[cfg(debug_assertions)]
                debug_assert_eq!(readers, current.rcu_read_depth(), "unbalanced RCU reader");
                let count = current.non_rcu_preempt_count();
                if unlikely(entry_count != count) {
                    debug!(
                        "entered softirq {:?} with preempt_count {:?},exited with {:?}",
                        i, entry_count, count
                    );
                    unsafe { ProcessManager::restore_non_rcu_preempt_count(entry_count) };
                }
            }
            unsafe { CurrentIrqArch::interrupt_disable() };
            max_restart -= 1;
            compiler_fence(Ordering::SeqCst);
            let has_pending = local.pending.load(Ordering::SeqCst) != 0;
            compiler_fence(Ordering::SeqCst);
            if has_pending
                && clock().wrapping_sub(start) < MAX_SOFTIRQ_TIME_JIFFIES
                && !current.flags().contains(ProcessFlags::NEED_SCHEDULE)
                && max_restart > 0
            {
                continue;
            }
            // Handlers and their guards have returned. Continue residual work
            // on this CPU without adding scheduler calls to atomic-only raises.
            if has_pending {
                softirqd::kick_local(cpu);
            }
            break;
        }
    }

    #[cfg(test)]
    pub(crate) fn local_pending(&self) -> bool {
        self.pending_for(smp_get_processor_id())
            .load(Ordering::Acquire)
            != 0
    }

    pub fn raise_softirq(&self, softirq_num: SoftirqNumber) {
        let guard = unsafe { CurrentIrqArch::save_and_disable_irq() };
        let processor_id = smp_get_processor_id();

        self.pending_for(processor_id)
            .fetch_or(VecStatus::from(softirq_num).bits(), Ordering::SeqCst);

        compiler_fence(Ordering::SeqCst);

        drop(guard);
        // debug!("raise_softirq exited");
    }

    #[allow(dead_code)]
    pub unsafe fn clear_softirq_pending(&self, softirq_num: SoftirqNumber) {
        compiler_fence(Ordering::SeqCst);
        self.pending_for(smp_get_processor_id())
            .fetch_and(!VecStatus::from(softirq_num).bits(), Ordering::SeqCst);
        compiler_fence(Ordering::SeqCst);
    }
}

struct SoftirqActiveGuard<'a>(&'a AtomicBool);

impl Drop for SoftirqActiveGuard<'_> {
    fn drop(&mut self) {
        self.0.store(false, Ordering::Relaxed);
    }
}

/// 处理 softirq。
///
/// 如果本 CPU BH 被禁用，则直接返回，保留 pending 让 `LocalBhDisableGuard` 的 drop
/// 或未来某次 IRQ 退出点补跑。
#[inline(never)]
/// Run pending softirqs for the current CPU.
///
/// Callers must enter with local IRQs disabled.  Handlers may temporarily
/// enable IRQs, but this function always returns with them disabled.
/// Share the interrupted task with the caller only when work runs.
///
/// # Safety
/// The task slot must be empty or hold the running task.
/// The caller must be on `cpu` with local IRQs masked. Accounting uses
/// that CPU's private clock and counters until the executor returns.
pub(super) unsafe fn do_softirq(cpu: ProcessorId, task: &mut Option<Arc<ProcessControlBlock>>) {
    let local = SOFTIRQ_VECTORS.local(cpu);
    if !local.can_run() {
        return;
    }
    let vectors = softirq_vectors();
    fence(Ordering::SeqCst);
    // Like Linux ksoftirqd, charge daemon work to its schedulable task.
    // Identity also covers IRQ-exit softirqs outside its draining section.
    let current = task.get_or_insert_with(ProcessManager::current_pcb);
    let run = || vectors.run_pending(cpu, local, current);
    if is_current_softirqd(cpu, current) {
        run();
    } else {
        // SAFETY: IRQs are disabled on entry. run_pending disables preemption
        // before enabling IRQs and masks them again before restoring preemption.
        unsafe { cputime::account_softirq(cpu, run) };
    }
    fence(Ordering::SeqCst);
}

/// Decision for one IRQ-off attempt to enter idle on this CPU.
#[cfg(target_arch = "x86_64")]
pub(crate) struct IdleSoftirqs<'a> {
    pending: &'a AtomicU64,
    residual: bool,
}

#[cfg(target_arch = "x86_64")]
impl !Send for IdleSoftirqs<'_> {}

#[cfg(target_arch = "x86_64")]
impl IdleSoftirqs<'_> {
    pub(crate) fn can_stop_tick(&self) -> bool {
        !self.residual
    }

    pub(crate) fn can_halt(&self) -> bool {
        self.residual || self.pending.load(Ordering::Acquire) == 0
    }
}

/// Service work raised outside IRQ exit before stopping the local tick.
///
/// # Safety
/// The caller must be the current idle task, IRQ-off, outside RCU idle
/// and without locks. Callbacks may enable IRQs and request scheduling.
#[cfg(target_arch = "x86_64")]
pub(crate) unsafe fn prepare_idle(idle: &crate::process::CurrentTask) -> IdleSoftirqs<'_> {
    debug_assert!(!CurrentIrqArch::is_irq_enabled());
    let cpu = smp_get_processor_id();
    let pending = SOFTIRQ_VECTORS.pending_for(cpu);
    let residual = if pending.load(Ordering::Acquire) != 0 {
        // SAFETY: the caller pins the current idle task with IRQs disabled.
        unsafe { do_softirq(cpu, &mut Some(idle.pcb().clone())) };
        pending.load(Ordering::Acquire) != 0
    } else {
        false
    };
    IdleSoftirqs { pending, residual }
}

/// Start permanent per-CPU residual-work executors after SMP initialization.
pub(crate) fn start_workers() -> Result<(), SystemError> {
    softirqd::start()
}

/// Local permanent daemon identity shared by IRQ and task CPU accounting.
/// Caller holds local IRQs disabled and supplies the running task.
pub(crate) fn is_current_softirqd(cpu: ProcessorId, current: &Arc<ProcessControlBlock>) -> bool {
    softirqd::is_local_worker(cpu, current)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Debug)]
    struct Probe(AtomicU64);

    impl SoftirqVec for Probe {
        fn run(&self) {
            self.0.fetch_add(1, Ordering::Relaxed);
        }
    }

    #[cfg(target_arch = "x86_64")]
    #[test]
    fn idle_rechecks_new_work_and_preserves_the_residual_tick() {
        let pending = AtomicU64::new(0);
        let clean = IdleSoftirqs {
            pending: &pending,
            residual: false,
        };
        assert!(clean.can_stop_tick() && clean.can_halt());
        pending.store(VecStatus::TIMER.bits(), Ordering::Release);
        assert!(!clean.can_halt());
        let busy = IdleSoftirqs {
            pending: &pending,
            residual: true,
        };
        assert!(!busy.can_stop_tick() && busy.can_halt());
    }

    #[test]
    fn nested_bh_restore_keeps_irqs_masked() {
        use crate::exception::bottom_half::local_bh_disable;

        let _irq = unsafe { CurrentIrqArch::save_and_disable_irq() };
        let depth = bh_depth(smp_get_processor_id());
        let before = depth.load(Ordering::SeqCst);
        let outer = local_bh_disable();
        let inner = local_bh_disable();
        assert_eq!(depth.load(Ordering::SeqCst), before + 2);
        drop(inner);
        assert_eq!(depth.load(Ordering::SeqCst), before + 1);
        assert!(!CurrentIrqArch::is_irq_enabled());
        drop(outer);
        assert_eq!(depth.load(Ordering::SeqCst), before);
        assert!(!CurrentIrqArch::is_irq_enabled());
    }

    #[test]
    fn deferred_softirq_survives_nested_bh_and_active_executor() {
        static TABLE: Softirq = Softirq::new();
        let _irq = unsafe { CurrentIrqArch::save_and_disable_irq() };
        let local = TABLE.local(smp_get_processor_id());
        assert!(!local.can_run());
        local.bh_depth.store(2, Ordering::SeqCst);
        TABLE.raise_softirq(SoftirqNumber::TIMER);
        assert!(!local.can_run());
        local.bh_depth.store(1, Ordering::SeqCst);
        assert!(!local.can_run());
        local.active.store(true, Ordering::Relaxed);
        local.bh_depth.store(0, Ordering::SeqCst);
        assert!(!local.can_run());
        local.active.store(false, Ordering::Relaxed);
        assert!(local.can_run());
        assert_eq!(
            local.pending.swap(0, Ordering::SeqCst),
            VecStatus::TIMER.bits()
        );
        assert!(!local.can_run());
    }

    #[test]
    fn replace_softirq_while_previous_handler_is_in_flight() {
        static TABLE: Softirq = Softirq::new();
        static FIXED: Probe = Probe(AtomicU64::new(0));
        static ACTION: StaticAction = StaticAction(&FIXED);
        let vector = SoftirqNumber::TIMER;
        let i = vector as usize;
        let dynamic = Arc::new(Probe(AtomicU64::new(0)));
        let lookup = || TABLE.builtin(i).or_else(|| TABLE.lookup_slow(i));
        assert!(lookup().is_none());
        TABLE.register_static(vector, &ACTION).unwrap();
        assert_eq!(
            TABLE.register_softirq(vector, dynamic.clone()),
            Err(SystemError::EINVAL)
        );
        let first = lookup().unwrap();
        let irq = unsafe { CurrentIrqArch::save_and_disable_irq() };
        TABLE.raise_softirq(vector);
        TABLE.unregister_softirq(vector);
        assert!(!TABLE.local_pending());
        TABLE.register_softirq(vector, dynamic.clone()).unwrap();
        TABLE.raise_softirq(vector);
        assert!(TABLE.local_pending());
        TABLE.unregister_softirq(vector);
        drop(irq);
        first.run();
        assert_eq!(FIXED.0.load(Ordering::Relaxed), 1);

        TABLE.register_softirq(vector, dynamic.clone()).unwrap();
        assert_eq!(
            TABLE.register_static(vector, &ACTION),
            Err(SystemError::EINVAL)
        );
        let second = lookup().unwrap();
        TABLE.unregister_softirq(vector);
        TABLE.register_static(vector, &ACTION).unwrap();
        assert_eq!(Arc::strong_count(&dynamic), 2);
        second.run();
        drop(second);
        assert_eq!(dynamic.0.load(Ordering::Relaxed), 1);
        assert_eq!(Arc::strong_count(&dynamic), 1);
        TABLE.unregister_softirq(vector);
        assert!(lookup().is_none());
    }
}
