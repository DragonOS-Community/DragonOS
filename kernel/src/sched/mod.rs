#[cfg(feature = "sched_selftest")]
pub(crate) mod affinity_selftest;
pub(crate) mod cfs_bandwidth;
pub mod clock;
pub mod completion;
pub mod cputime;
pub mod fair;
pub mod fair_group;
pub mod fair_tree;
#[cfg(feature = "fifo_demo")]
pub mod fifo_demo;
pub mod idle;
pub mod loadavg;
pub mod pelt;
mod pelt_list;
pub mod policy;
pub mod prio;
pub mod realtime;
pub(crate) mod stats;
pub mod syscall;

use core::{
    intrinsics::{likely, unlikely},
    sync::atomic::{compiler_fence, fence, AtomicU8, AtomicUsize, Ordering},
};

use alloc::{
    sync::{Arc, Weak},
    vec::Vec,
};
use system_error::SystemError;

use crate::{
    arch::{cpu::current_cpu_id, ipc::signal::Signal, CurrentIrqArch},
    exception::{InterruptArch, IrqFlagsGuard},
    init::initial_kthread::{get_system_state, SystemState},
    libs::{
        cpumask::{AtomicCpuMask, CpuMask},
        lazy_init::Lazy,
        spinlock::{SpinLock, SpinLockGuard},
    },
    mm::percpu::{PerCpu, PerCpuVar},
    process::{
        account_context_switch, preempt::PreemptGuard, CurrentTask, PiProtected,
        ProcessControlBlock, ProcessFlags, ProcessManager, ProcessState,
    },
    sched::idle::IdleScheduler,
    smp::{
        core::smp_get_processor_id,
        cpu::{smp_cpu_manager, smp_cpu_manager_initialized, ProcessorId},
    },
    time::{clocksource::HZ, timer::clock},
};

use self::{
    clock::{ClockUpdataFlag, SchedClock},
    cputime::irq_time_read,
    fair::{CfsRunQueue, CompletelyFairScheduler, FairSchedEntity},
    prio::{PrioUtil, DEFAULT_PRIO, MAX_PRIO, MAX_RT_PRIO, NICE_WIDTH},
    realtime::RealtimeScheduler,
};

pub use policy::{LinuxSchedPolicy, SchedClass};

pub static IDLE_CPUS: AtomicCpuMask = AtomicCpuMask::new();

// 这里虽然rq是percpu的，但是在负载均衡的时候需要修改对端cpu的rq，所以仍需加锁
static CPU_RUNQUEUE: Lazy<PerCpuVar<Arc<CpuRunQueue>>> = PerCpuVar::define_lazy();

pub const SCHED_FIXEDPOINT_SHIFT: u64 = 10;
#[allow(dead_code)]
pub const SCHED_FIXEDPOINT_SCALE: u64 = 1 << SCHED_FIXEDPOINT_SHIFT;
#[allow(dead_code)]
pub const SCHED_CAPACITY_SHIFT: u64 = SCHED_FIXEDPOINT_SHIFT;
#[allow(dead_code)]
pub const SCHED_CAPACITY_SCALE: u64 = 1 << SCHED_CAPACITY_SHIFT;

#[inline]
pub fn cpu_rq(cpu: usize) -> Arc<CpuRunQueue> {
    CPU_RUNQUEUE.ensure();
    unsafe {
        CPU_RUNQUEUE
            .get()
            .force_get(ProcessorId::new(cpu as u32))
            .clone()
    }
}

#[inline]
fn task_is_idle(pcb: &Arc<ProcessControlBlock>) -> bool {
    pcb.sched_info().sched_class() == SchedClass::Idle
}

#[inline]
pub(crate) fn rq_is_idle_cpu(rq: &LockedRunQueue<'_>) -> bool {
    task_is_idle(rq.current()) && rq.nr_running() == 0
}

#[inline]
pub fn cpu_is_online(cpu: ProcessorId) -> bool {
    smp_cpu_manager().is_online_cpu(cpu)
}

pub(crate) fn try_current_task(cpu: ProcessorId) -> Option<Arc<ProcessControlBlock>> {
    cpu_rq(cpu.data() as usize).try_current_task()
}

pub fn nr_iowait() -> u32 {
    smp_cpu_manager()
        .present_cpus()
        .iter_cpu()
        .map(|cpu| cpu_rq(cpu.data() as usize).nr_iowait() as u32)
        .sum()
}

#[inline]
fn boot_in_progress() -> bool {
    matches!(
        get_system_state(),
        SystemState::Booting | SystemState::Scheduling | SystemState::FreeingInitMem
    )
}

pub fn pick_idle_cpu(allowed: &CpuMask) -> Option<ProcessorId> {
    if !smp_cpu_manager_initialized() {
        return IDLE_CPUS.first_and(allowed);
    }

    allowed
        .iter_cpu()
        .find(|&cpu| IDLE_CPUS.get(cpu) && cpu_is_online(cpu))
}

#[inline]
fn cpu_allowed_and_online(allowed: &CpuMask, cpu: ProcessorId) -> bool {
    allowed.get(cpu).unwrap_or(false) && (!smp_cpu_manager_initialized() || cpu_is_online(cpu))
}

#[inline]
fn first_allowed_online_cpu(allowed: &CpuMask) -> Option<ProcessorId> {
    allowed
        .iter_cpu()
        .find(|&cpu| !smp_cpu_manager_initialized() || cpu_is_online(cpu))
}

fn rq_nr_running(cpu: ProcessorId) -> usize {
    cpu_rq(cpu.data() as usize).nr_running()
}

fn select_fork_idle_cpu(allowed: &CpuMask, fallback_cpu: ProcessorId) -> Option<ProcessorId> {
    let idle_cpu = allowed
        .iter_cpu()
        .find(|&cpu| cpu_allowed_and_online(allowed, cpu) && IDLE_CPUS.get(cpu))?;

    if idle_cpu == fallback_cpu || !cpu_allowed_and_online(allowed, fallback_cpu) {
        return Some(idle_cpu);
    }

    // Linux does fork balancing at first wakeup, but it is still a load decision.
    // If the parent rq has no extra queued work, placing the first child locally
    // lets later fork bursts spread naturally as rq.nr_running changes. Once the
    // parent rq has more queued work than the idle sibling, prefer the idle CPU.
    if rq_nr_running(fallback_cpu) <= rq_nr_running(idle_cpu) {
        return Some(fallback_cpu);
    }

    Some(idle_cpu)
}

fn select_least_loaded_cpu(allowed: &CpuMask, fallback_cpu: ProcessorId) -> ProcessorId {
    let mut best_cpu = fallback_cpu;
    let mut best_load = usize::MAX;

    for cpu in allowed.iter_cpu() {
        if !cpu_allowed_and_online(allowed, cpu) {
            continue;
        }

        let load = rq_nr_running(cpu);
        if load < best_load || (load == best_load && cpu == fallback_cpu) {
            best_cpu = cpu;
            best_load = load;
        }
    }

    best_cpu
}

/// 选择目标 CPU。调用者必须在 pi_lock 保护下读取 cpus_allowed 并传入，
pub fn select_task_rq(
    pcb: &Arc<ProcessControlBlock>,
    prev_cpu: ProcessorId,
    wake_flags: WakeupFlags,
    allowed: &CpuMask,
) -> ProcessorId {
    let current_cpu = smp_get_processor_id();
    let fallback_cpu = if cpu_allowed_and_online(allowed, prev_cpu) {
        prev_cpu
    } else if cpu_allowed_and_online(allowed, current_cpu) {
        current_cpu
    } else {
        first_allowed_online_cpu(allowed)
            .or_else(|| allowed.iter_cpu().next())
            .unwrap_or(prev_cpu)
    };

    if wake_flags.contains(WakeupFlags::WF_SYNC)
        && pcb.sched_info().sched_class() == SchedClass::Fair
        && cpu_allowed_and_online(allowed, current_cpu)
        && rq_nr_running(current_cpu) == 1
    {
        return current_cpu;
    }

    if pcb.sched_info().sched_class() != SchedClass::Fair {
        return fallback_cpu;
    }

    if pcb.flags().contains(ProcessFlags::KTHREAD) {
        // Keep cache locality and the existing affinity-change fallback.
        // Redirect remote wakeups without turning local ones into IPIs.
        if wake_flags.contains(WakeupFlags::WF_TTWU)
            && prev_cpu != current_cpu
            && smp_cpu_manager_initialized()
            && cpu_allowed_and_online(allowed, prev_cpu)
            && !IDLE_CPUS.get(prev_cpu)
        {
            return pick_idle_cpu(allowed).unwrap_or(fallback_cpu);
        }
        return fallback_cpu;
    }

    if wake_flags.contains(WakeupFlags::WF_FORK) {
        return select_fork_idle_cpu(allowed, fallback_cpu)
            .unwrap_or_else(|| select_least_loaded_cpu(allowed, fallback_cpu));
    }

    if wake_flags.contains(WakeupFlags::WF_TTWU) {
        if let Some(idle_cpu) = pick_idle_cpu(allowed) {
            return idle_cpu;
        }

        return select_least_loaded_cpu(allowed, fallback_cpu);
    }

    fallback_cpu
}

pub const SCHED_FEATURES: SchedFeature = SchedFeature::GENTLE_FAIR_SLEEPERS
    .union(SchedFeature::START_DEBIT)
    .union(SchedFeature::WAKEUP_PREEMPTION)
    .union(SchedFeature::NONTASK_CAPACITY)
    .union(SchedFeature::TTWU_QUEUE)
    .union(SchedFeature::SIS_UTIL)
    .union(SchedFeature::RT_PUSH_IPI)
    .union(SchedFeature::PLACE_LAG)
    .union(SchedFeature::PLACE_DEADLINE_INITIAL)
    .union(SchedFeature::RUN_TO_PARITY)
    .union(SchedFeature::ALT_PERIOD)
    .union(SchedFeature::BASE_SLICE)
    .union(SchedFeature::UTIL_EST)
    .union(SchedFeature::UTIL_EST_FASTUP);

pub trait Scheduler {
    /// ## 加入当任务进入可运行状态时调用。它将调度实体（任务）放到红黑树中，增加nr_running变量的值。
    fn enqueue(rq: &mut LockedRunQueue<'_>, pcb: &Arc<ProcessControlBlock>, flags: EnqueueFlag);

    /// ## 当任务不再可运行时被调用，对应的调度实体被移出红黑树。它减少nr_running变量的值。
    fn dequeue(rq: &mut LockedRunQueue<'_>, pcb: &Arc<ProcessControlBlock>, flags: DequeueFlag);

    /// ## 主动让出cpu，这个函数的行为基本上是出队，紧接着入队
    fn yield_task(rq: &mut LockedRunQueue<'_>);

    /// ## 检查进入可运行状态的任务能否抢占当前正在运行的任务
    fn check_preempt_current(
        rq: &mut LockedRunQueue<'_>,
        pcb: &Arc<ProcessControlBlock>,
        flags: WakeupFlags,
    );

    /// ## 选择接下来最适合运行的任务
    #[allow(dead_code)]
    fn pick_task(rq: &mut LockedRunQueue<'_>) -> Option<Arc<ProcessControlBlock>>;

    /// ## 选择接下来最适合运行的任务
    fn pick_next_task(rq: &mut LockedRunQueue<'_>) -> Option<Arc<ProcessControlBlock>>;

    /// ## 被时间滴答函数调用，它可能导致进程切换。驱动了运行时抢占。
    fn tick(rq: &mut LockedRunQueue<'_>, pcb: &Arc<ProcessControlBlock>, queued: bool);

    /// ## 在进程fork时，如需加入cfs，则调用
    fn task_fork(pcb: Arc<ProcessControlBlock>);

    fn put_prev_task(rq: &mut LockedRunQueue<'_>, prev: &Arc<ProcessControlBlock>);
}

#[derive(Debug)]
pub struct TaskGroup {
    /// CFS管理的调度实体，percpu的
    pub(crate) entities: Vec<Arc<FairSchedEntity>>,
    /// 每个CPU的CFS运行队列
    pub(crate) cfs: Vec<Arc<CfsRunQueue>>,
    /// 父节点
    pub(crate) parent: Option<Arc<TaskGroup>>,

    load: Arc<fair_group::GroupLoad>,
    pub(crate) idle: core::sync::atomic::AtomicBool,
    pub(crate) children: [SpinLock<Vec<Weak<TaskGroup>>>; PerCpu::MAX_CPU_NUM as usize],
    /// Initialized exactly once before this group is registered or published.
    pub(crate) bandwidth: Lazy<Arc<cfs_bandwidth::CfsBandwidth>>,
    pub(crate) retired: core::sync::atomic::AtomicBool,
}

#[derive(Debug, Default)]
pub struct LoadWeight {
    /// 负载权重
    pub weight: u64,
    /// weight的倒数，方便计算
    pub inv_weight: u32,
}

impl LoadWeight {
    /// 用于限制权重在一个合适的区域内
    pub const SCHED_FIXEDPOINT_SHIFT: u32 = 10;

    pub const WMULT_SHIFT: u32 = 32;
    pub const WMULT_CONST: u32 = !0;

    pub const NICE_0_LOAD_SHIFT: u32 = Self::SCHED_FIXEDPOINT_SHIFT + Self::SCHED_FIXEDPOINT_SHIFT;
    pub const NICE_0_LOAD: u64 = 1u64 << Self::NICE_0_LOAD_SHIFT;
    /// Relative weights of the fair scheduling class, indexed by
    /// `prio - MAX_RT_PRIO` for `prio` in `[MAX_RT_PRIO, MAX_PRIO)`.
    ///
    /// The length is `NICE_WIDTH` rather than a literal so the table cannot
    /// drift away from the priority range it indexes.
    pub const SCHED_PRIO_TO_WEIGHT: [u64; NICE_WIDTH as usize] = [
        88761, 71755, 56483, 46273, 36291, 29154, 23254, 18705, 14949, 11916, 9548, 7620, 6100,
        4904, 3906, 3121, 2501, 1991, 1586, 1277, 1024, 820, 655, 526, 423, 335, 272, 215, 172,
        137, 110, 87, 70, 56, 45, 36, 29, 23, 18, 15,
    ];

    pub fn update_load_add(&mut self, inc: u64) {
        self.weight += inc;
        self.inv_weight = 0;
    }

    pub fn update_load_sub(&mut self, dec: u64) {
        self.weight -= dec;
        self.inv_weight = 0;
    }

    /// Scaled fair class weight for a fair class priority.
    ///
    /// `prio` must be an internal priority in `[MAX_RT_PRIO, MAX_PRIO)`. The
    /// assert is deliberately not a clamp: a clamp would silently give an
    /// out-of-domain priority (for example an RT task, or a stale value
    /// computed from the wrong priority space) the weight of nice 19, hiding
    /// the caller's bug behind a plausible looking runqueue weight.
    ///
    /// This is the single place that maps a priority to a scaled weight, so
    /// the assert and the table index cannot drift apart between the
    /// assign-into-a-fresh-entity path ([`FairSchedEntity::set_load_weight_from_prio`])
    /// and the reweight-an-existing-entity path
    /// ([`crate::sched::fair::CfsState::reweight_entity`]).
    pub const fn weight_from_prio(prio: i32) -> u64 {
        assert!(
            prio >= MAX_RT_PRIO && prio < MAX_PRIO,
            "weight_from_prio: prio is outside [MAX_RT_PRIO, MAX_PRIO)"
        );
        let index = (prio - MAX_RT_PRIO) as usize;
        Self::scale_load(Self::SCHED_PRIO_TO_WEIGHT[index])
    }

    /// ## 更新负载权重的倒数
    pub fn update_inv_weight(&mut self) {
        // 已经更新
        if likely(self.inv_weight != 0) {
            return;
        }

        let w = Self::scale_load_down(self.weight);

        if unlikely(w >= Self::WMULT_CONST as u64) {
            // 高位有数据
            self.inv_weight = 1;
        } else if unlikely(w == 0) {
            // 倒数去最大
            self.inv_weight = Self::WMULT_CONST;
        } else {
            // 计算倒数
            self.inv_weight = Self::WMULT_CONST / w as u32;
        }
    }

    /// ## 计算任务的执行时间差
    ///
    /// 计算公式：(delta_exec * (weight * self.inv_weight)) >> WMULT_SHIFT
    pub fn calculate_delta(&mut self, delta_exec: u64, weight: u64) -> u64 {
        // 降低精度
        let mut fact = Self::scale_load_down(weight);

        // 记录fact高32位
        let mut fact_hi = (fact >> 32) as u32;
        // 用于恢复
        let mut shift = Self::WMULT_SHIFT;

        self.update_inv_weight();

        if unlikely(fact_hi != 0) {
            // 这里表示高32位还有数据
            // 需要计算最高位，然后继续调整fact
            let fs = 32 - fact_hi.leading_zeros();
            shift -= fs;

            // 确保高32位全为0
            fact >>= fs;
        }

        // 这里确定了fact已经在32位内
        fact *= self.inv_weight as u64;

        fact_hi = (fact >> 32) as u32;

        if fact_hi != 0 {
            // 这里表示高32位还有数据
            // 需要计算最高位，然后继续调整fact
            let fs = 32 - fact_hi.leading_zeros();
            shift -= fs;

            // 确保高32位全为0
            fact >>= fs;
        }

        return ((delta_exec as u128 * fact as u128) >> shift) as u64;
    }

    /// ## 将负载权重缩小到到一个小的范围中计算，相当于减小精度计算
    pub const fn scale_load_down(mut weight: u64) -> u64 {
        if weight != 0 {
            weight >>= Self::SCHED_FIXEDPOINT_SHIFT;

            if weight < 2 {
                weight = 2;
            }
        }
        weight
    }

    #[allow(dead_code)]
    pub const fn scale_load(weight: u64) -> u64 {
        weight << Self::SCHED_FIXEDPOINT_SHIFT
    }
}

// Linux states this invariant in `kernel/sched/sched.h`: the fair class weight
// for nice 0 must be exactly NICE_0_LOAD.
//
// DragonOS relies on it in two independent places — `FairSchedEntity::new`
// starts every entity at `NICE_0_LOAD`, and `sched_fork` derives the load from
// `static_prio` via `set_load_weight_from_prio` — and the two only agree while
// `DEFAULT_PRIO` maps to the table's NICE_0_LOAD entry. Pinning it here means a
// future change to the priority space fails the build instead of silently
// giving non-forked tasks a different weight from forked ones.
const _: () = assert!(
    LoadWeight::scale_load(LoadWeight::SCHED_PRIO_TO_WEIGHT[(DEFAULT_PRIO - MAX_RT_PRIO) as usize])
        == LoadWeight::NICE_0_LOAD
);

pub trait SchedArch {
    /// 开启当前核心的调度
    fn enable_sched_local();
    /// 关闭当前核心的调度
    #[allow(dead_code)]
    fn disable_sched_local();

    /// 在第一次开启调度之前，进行初始化工作。
    ///
    /// 注意区别于sched_init，这个函数只是做初始化时钟的工作等等。
    fn initial_setup_sched_local() {}
}

#[repr(u8)]
enum ReschedIpi {
    Immediate,
    Deferred,
    Pending,
}

/// ## PerCpu的运行队列，其中维护了各个调度器对应的rq
#[allow(dead_code)]
#[derive(Debug)]
pub struct CpuRunQueue {
    lock: SpinLock<RunQueueState>,
    cpu: ProcessorId,
    cfs: Arc<CfsRunQueue>,
    // Placement and accounting may sample these without the queue lock.
    nr_running: AtomicUsize,
    nr_iowait: AtomicUsize,
    resched_ipi: AtomicU8,
}

mod ownership;
use ownership::QueueKey;
pub use ownership::RunQueueGuard;

/// The guard lends the stable identity and unique state for one transaction.
pub struct LockedRunQueue<'a> {
    key: QueueKey<'a>,
    state: &'a mut RunQueueState,
}

// A borrowed transaction must stay on the CPU that masked interrupts.
impl !Send for LockedRunQueue<'_> {}
impl !Sync for LockedRunQueue<'_> {}

impl core::ops::Deref for LockedRunQueue<'_> {
    type Target = CpuRunQueue;

    fn deref(&self) -> &CpuRunQueue {
        self.key.queue()
    }
}

#[derive(Debug)]
struct RunQueueState {
    clock_task: u64,
    clock: u64,
    prev_irq_time: u64,
    prev_steal_time_rq: u64,
    clock_updata_flags: ClockUpdataFlag,

    /// 过载
    overload: bool,

    /// 被阻塞的任务数量
    nr_uninterruptible: usize,

    /// 记录上次更新负载时间
    calc_load_update: u64,
    calc_load_active: isize,

    /// CPU-local active/blocked CFS queues in child-before-parent order.
    /// Weak payloads do not pin deleted CPU controller instances. Unique nodes
    /// are prepared by each CFS queue, not allocated during wakeup or tick.
    cfs_pelt_queues: pelt_list::PeltList,

    rt: realtime::RealtimeRunQueue,
    runnable_stop: Option<Arc<ProcessControlBlock>>,

    clock_pelt: u64,
    lost_idle_time: u64,

    stats: stats::RunQueueStats,

    /// 当前在运行队列上执行的进程
    current: Option<Arc<ProcessControlBlock>>,

    idle: Weak<ProcessControlBlock>,
}

impl CpuRunQueue {
    #[inline]
    pub fn cpu(&self) -> ProcessorId {
        self.cpu
    }

    pub fn new(cpu: ProcessorId) -> Self {
        Self {
            resched_ipi: AtomicU8::new(ReschedIpi::Immediate as u8),
            cpu,
            nr_running: AtomicUsize::new(0),
            nr_iowait: AtomicUsize::new(0),
            cfs: Arc::new(CfsRunQueue::new()),
            lock: SpinLock::new(RunQueueState {
                clock_task: 0,
                clock: 0,
                prev_irq_time: 0,
                prev_steal_time_rq: 0,
                clock_updata_flags: ClockUpdataFlag::empty(),
                overload: false,
                nr_uninterruptible: 0,
                calc_load_update: clock() + (5 * HZ + 1),
                calc_load_active: 0,
                cfs_pelt_queues: pelt_list::PeltList::default(),
                rt: realtime::RealtimeRunQueue::new(),
                runnable_stop: None,
                clock_pelt: 0,
                lost_idle_time: 0,
                stats: stats::RunQueueStats::default(),
                current: None,
                idle: Weak::new(),
            }),
        }
    }

    /// The PI guard keeps interrupts masked for the nested transaction.
    pub(crate) fn lock_under_pi<'a>(
        &'a self,
        _pi: &'a SpinLockGuard<'_, PiProtected>,
    ) -> RunQueueGuard<'a> {
        self.lock_irq_disabled()
    }

    /// Advisory placement snapshot, equivalent to Linux's lockless rq load
    /// reads. This does not publish task state or authorize queue mutations;
    /// enqueue, dequeue and migration still require the runqueue lock.
    #[inline]
    pub fn nr_running(&self) -> usize {
        self.nr_running.load(Ordering::Relaxed)
    }

    /// Best-effort current-task snapshot for lockup diagnostics.
    ///
    /// The caller must tolerate `None`: a stalled CPU may itself hold the
    /// runqueue lock, so diagnostic code must never spin waiting for it.
    pub(crate) fn try_current_task(&self) -> Option<Arc<ProcessControlBlock>> {
        let guard = self.lock.try_lock_irqsave().ok()?;
        let current = guard.current.clone();
        drop(guard);
        current
    }

    pub fn cfs_rq(&self) -> Arc<CfsRunQueue> {
        self.cfs.clone()
    }

    /// Snapshot the number of tasks waiting for I/O.
    #[inline]
    pub fn nr_iowait(&self) -> usize {
        self.nr_iowait.load(Ordering::Relaxed)
    }

    pub fn dec_nr_iowait(&self) {
        let result = self
            .nr_iowait
            .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |nr| nr.checked_sub(1));
        debug_assert!(result.is_ok(), "nr_iowait underflow");
    }
}

impl LockedRunQueue<'_> {
    pub fn enqueue_task(&mut self, pcb: &Arc<ProcessControlBlock>, flags: EnqueueFlag) {
        if !flags.contains(EnqueueFlag::ENQUEUE_NOCLOCK) {
            self.update_rq_clock();
        }

        if !flags.contains(EnqueueFlag::ENQUEUE_RESTORE) {
            pcb.sched_info().sched_stat.enqueue(self.state.clock);
        }

        match pcb.sched_info().sched_class() {
            SchedClass::Stop => {
                assert!(
                    self.state.runnable_stop.is_none(),
                    "duplicate stop task on rq"
                );
                self.state.runnable_stop = Some(pcb.clone());
                self.add_nr_running(1);
            }
            SchedClass::Realtime => RealtimeScheduler::enqueue(self, pcb, flags),
            SchedClass::Fair => CompletelyFairScheduler::enqueue(self, pcb, flags),
            SchedClass::Idle => IdleScheduler::enqueue(self, pcb, flags),
        }

        // TODO:https://code.dragonos.org.cn/xref/linux-6.6.21/kernel/sched/core.c#239
    }

    pub fn dequeue_task(&mut self, pcb: &Arc<ProcessControlBlock>, flags: DequeueFlag) {
        // TODO:sched_core

        if !flags.contains(DequeueFlag::DEQUEUE_NOCLOCK) {
            self.update_rq_clock()
        }

        if !flags.contains(DequeueFlag::DEQUEUE_SAVE) {
            let state = &mut *self.state;
            pcb.sched_info()
                .sched_stat
                .dequeue(&mut state.stats, state.clock);
        }

        match pcb.sched_info().sched_class() {
            SchedClass::Stop => {
                let queued = self
                    .state
                    .runnable_stop
                    .take()
                    .expect("missing stop task on rq");
                assert!(Arc::ptr_eq(&queued, pcb));
                self.sub_nr_running(1);
            }
            SchedClass::Realtime => RealtimeScheduler::dequeue(self, pcb, flags),
            SchedClass::Fair => CompletelyFairScheduler::dequeue(self, pcb, flags),
            SchedClass::Idle => IdleScheduler::dequeue(self, pcb, flags),
        }
    }

    /// Stop tasks have no time slice or bandwidth budget. Charge actual
    /// elapsed task time against the same rq clock used by the other classes.
    fn account_stop_runtime(&self, task: &ProcessControlBlock) {
        let se = task.sched_info().sched_entity();
        let delta = self.state.clock_task.saturating_sub(se.exec_start());
        se.charge_runtime(self.state.clock_task, delta);
        task.add_sum_exec_runtime(delta);
        task.account_cgroup_runtime(delta);
    }

    pub(crate) fn put_prev_task_for_class(
        &mut self,
        class: SchedClass,
        pcb: &Arc<ProcessControlBlock>,
    ) {
        match class {
            SchedClass::Stop => self.account_stop_runtime(pcb),
            SchedClass::Realtime => RealtimeScheduler::put_prev_task(self, pcb),
            SchedClass::Fair => CompletelyFairScheduler::put_prev_task(self, pcb),
            SchedClass::Idle => IdleScheduler::put_prev_task(self, pcb),
        }
    }

    pub(crate) fn set_next_task_for_class(
        &mut self,
        class: SchedClass,
        pcb: &Arc<ProcessControlBlock>,
    ) {
        match class {
            SchedClass::Stop => pcb
                .sched_info()
                .sched_entity()
                .set_exec_start(self.state.clock_task),
            SchedClass::Realtime => RealtimeScheduler::set_next_task(self, pcb),
            SchedClass::Fair => CompletelyFairScheduler::set_next_task(self, pcb),
            SchedClass::Idle => {}
        }
    }

    /// Apply the reachable subset of Linux `check_class_changed()` semantics.
    pub(crate) fn check_scheduler_changed(
        &mut self,
        pcb: &Arc<ProcessControlBlock>,
        old_class: SchedClass,
        old_prio: i32,
    ) {
        if pcb.sched_info().on_rq() != OnRq::Queued {
            return;
        }

        let new_class = pcb.sched_info().sched_class();
        let new_prio = pcb.sched_info().prio();
        if old_class == new_class && old_prio == new_prio {
            return;
        }

        if !self.is_current(pcb) {
            self.check_preempt_current(pcb, WakeupFlags::empty());
            return;
        }

        if old_class != new_class {
            if old_class == SchedClass::Realtime && new_class == SchedClass::Fair {
                self.resched_current();
            }
            return;
        }

        if new_class == SchedClass::Realtime
            && new_prio > old_prio
            && self
                .state
                .rt
                .highest_prio()
                .is_some_and(|highest| highest < new_prio as usize)
        {
            self.resched_current();
        }

        // Linux `prio_changed_fair()`: the running task just made itself less
        // important, so it has to give the CPU back. Unlike the realtime case
        // there is no queue scan — the fair class picks by virtual runtime, so
        // the only thing that can immediately deserve the CPU more is the
        // already-runnable set, which `resched_current()` will re-evaluate.
        //
        // Priority is inverted: a numerically larger `prio` is a *lower*
        // priority, i.e. a larger nice value.
        //
        // `rq->cfs.nr_running == 1` means the task is the only runnable fair
        // task, so a reschedule could only re-elect it; Linux skips the
        // request entirely and so does this.
        if new_class == SchedClass::Fair
            && new_prio > old_prio
            && pcb
                .sched_info()
                .sched_entity()
                .cfs_rq()
                .read(self.key)
                .nr_running()
                > 1
        {
            self.resched_current();
        }
    }

    /// 将任务加入运行队列，设置 on_rq = Queued。
    pub fn activate_task(&mut self, pcb: &Arc<ProcessControlBlock>, mut flags: EnqueueFlag) {
        // 1. 迁移标志处理
        if pcb.sched_info().on_rq() == OnRq::Migrating {
            flags |= EnqueueFlag::ENQUEUE_MIGRATED;
        }

        // 2. enqueue_task
        self.enqueue_task(pcb, flags);

        // 3. 设置 on_rq = Queued
        pcb.sched_info().set_on_rq(OnRq::Queued);
    }

    // A Fair task can be queued below a throttled ancestor without
    // reaching the root. Keep an existing idle kick intact, including
    // the retry from a remote policy change.
    #[inline]
    fn suppress_wakeup(&self, current: SchedClass, waking: SchedClass) -> bool {
        match waking {
            SchedClass::Realtime => self.state.rt.is_throttled(),
            SchedClass::Fair => {
                current == SchedClass::Idle
                    && self.nr_running() == 0
                    && !self.current().flags().contains(ProcessFlags::NEED_SCHEDULE)
            }
            _ => false,
        }
    }

    /// 检查对应的task是否可以抢占当前运行的task
    pub fn check_preempt_current(&mut self, pcb: &Arc<ProcessControlBlock>, flags: WakeupFlags) {
        let current = self.current();
        let current_class = current.sched_info().sched_class();
        let waking_class = pcb.sched_info().sched_class();

        if self.suppress_wakeup(current_class, waking_class) {
            return;
        }

        if waking_class == current_class {
            match current_class {
                SchedClass::Fair => {
                    CompletelyFairScheduler::check_preempt_current(self, pcb, flags)
                }
                SchedClass::Realtime => RealtimeScheduler::check_preempt_current(self, pcb, flags),
                SchedClass::Stop => {}
                SchedClass::Idle => IdleScheduler::check_preempt_current(self, pcb, flags),
            }
        } else if waking_class.outranks(current_class) {
            // 调度优先级更高
            self.resched_current();
        }

        self.note_reschedule();
    }

    /// 远端策略调整场景下的保守抢占检查。
    ///
    /// Linux wakeup path 会在持有目标 rq 锁且目标 rq 时钟已更新后执行完整的
    /// wakeup-preempt 检查；DragonOS 的 `ProcessManager::wakeup()` queued fast path
    /// 也遵循这个约束。该函数只用于没有先更新目标 rq clock 的裸远端路径，
    /// 因此只能保留那些不依赖 `rq.clock_task` 最新值的抢占决策：
    /// - 更高调度类抢占；
    /// - FIFO 优先级抢占；
    /// - idle 被非 idle 任务抢占。
    ///
    /// CFS 的 wakeup-preempt 需要像 Linux `check_preempt_wakeup()` 一样先更新当前实体；
    /// 调用者若不能证明已持目标 rq lock 并更新 rq clock，就必须在这里跳过。
    pub fn check_preempt_remote(&mut self, pcb: &Arc<ProcessControlBlock>, flags: WakeupFlags) {
        let current = self.current();
        let current_class = current.sched_info().sched_class();
        let next_class = pcb.sched_info().sched_class();

        if self.suppress_wakeup(current_class, next_class) {
            return;
        }

        if current.flags().contains(ProcessFlags::NEED_SCHEDULE) {
            if current_class == SchedClass::Idle {
                self.resched_current();
            }
            return;
        }

        if next_class.outranks(current_class) {
            self.resched_current();
        } else if next_class == current_class {
            match current_class {
                SchedClass::Fair => {}
                SchedClass::Realtime => RealtimeScheduler::check_preempt_current(self, pcb, flags),
                SchedClass::Stop => {}
                SchedClass::Idle => IdleScheduler::check_preempt_current(self, pcb, flags),
            }
        }

        self.note_reschedule();
    }

    // The rq lock keeps the current task stable through the class check.
    fn note_reschedule(&mut self) {
        let current = self.current();
        if current.sched_info().on_rq() == OnRq::Queued
            && current.flags().contains(ProcessFlags::NEED_SCHEDULE)
        {
            self.state
                .clock_updata_flags
                .insert(ClockUpdataFlag::RQCF_REQ_SKIP);
        }
    }

    /// 设置 on_rq，将任务移出运行队列
    pub fn deactivate_task(&mut self, pcb: &Arc<ProcessControlBlock>, flags: DequeueFlag) {
        // 1. 根据标志设置 on_rq 状态
        pcb.sched_info().set_on_rq(
            if flags.intersects(DequeueFlag::DEQUEUE_SLEEP | DequeueFlag::DEQUEUE_STOPPED) {
                OnRq::None
            } else {
                OnRq::Migrating
            },
        );

        // 2. dequeue_task
        self.dequeue_task(pcb, flags);
    }

    #[inline]
    pub fn update_rq_clock(&mut self) {
        // 需要跳过这次时钟更新
        if self
            .state
            .clock_updata_flags
            .contains(ClockUpdataFlag::RQCF_ACT_SKIP)
        {
            return;
        }

        // The caller holds the target rq lock with local IRQs disabled.
        let clock = SchedClock::rq_clock_irq_disabled(self.cpu);
        if clock < self.state.clock {
            return;
        }

        let delta = clock - self.state.clock;
        self.state.clock += delta;
        // error!("clock {}", self.state.clock);
        self.update_rq_clock_task(delta);
    }

    /// 更新任务时钟
    pub fn update_rq_clock_task(&mut self, mut delta: u64) {
        let mut irq_delta = irq_time_read(self.cpu) - self.state.prev_irq_time;
        compiler_fence(Ordering::SeqCst);

        if irq_delta > delta {
            irq_delta = delta;
        }

        self.state.prev_irq_time += irq_delta;

        delta -= irq_delta;

        if let Some(total) = cputime::steal_clock(self.cpu) {
            delta -= cputime::rq_steal_time(total, &mut self.state.prev_steal_time_rq, delta);
        }

        // todo: psi?

        compiler_fence(Ordering::SeqCst);
        self.state.clock_task += delta;
        compiler_fence(Ordering::SeqCst);
        // This platform currently models CPU and frequency capacity as 1024.
        // Linux's scaled PELT delta is therefore exactly task-clock delta,
        // including idle time. No capacity-induced lost idle time exists.
        self.state.clock_pelt = self.state.clock_task;
    }

    pub fn calculate_global_load_tick(&mut self) {
        loadavg::calc_global_load_tick(self);
    }

    // Only tasks visible at the root can take an idle CPU. This includes
    // bandwidth replenishment, which does not go through task activation.
    #[inline]
    fn publish_runnable(&mut self, count: usize, idle: &AtomicCpuMask) {
        let prev = self.nr_running();
        let next = prev + count;
        self.nr_running.store(next, Ordering::Relaxed);
        if prev == 0 && next != 0 && self.state.current.as_ref().is_some_and(task_is_idle) {
            idle.clear(self.cpu);
        }
        if prev < 2 && next >= 2 && !self.state.overload {
            self.state.overload = true;
        }
    }

    pub fn add_nr_running(&mut self, nr_running: usize) {
        self.publish_runnable(nr_running, &IDLE_CPUS);
        loadavg::inc_nr_running(nr_running);
    }

    pub fn sub_nr_running(&mut self, count: usize) {
        let next = self.nr_running() - count;
        self.nr_running.store(next, Ordering::Relaxed);
        loadavg::dec_nr_running(count);
        if next < 2 && self.state.overload {
            self.state.overload = false;
        }
    }

    pub fn dec_nr_uninterruptible(&mut self) {
        if self.state.nr_uninterruptible > 0 {
            self.state.nr_uninterruptible -= 1;
            loadavg::dec_nr_uninterruptible(1);
        }
    }

    #[inline]
    fn current(&self) -> &Arc<ProcessControlBlock> {
        // Borrow only under the rq lock. A diagnostic snapshot that
        // outlives the lock must take its own reference.
        self.state
            .current
            .as_ref()
            .expect("runqueue has no current task")
    }

    #[inline]
    pub(crate) fn is_current(&self, pcb: &Arc<ProcessControlBlock>) -> bool {
        Arc::ptr_eq(self.current(), pcb)
    }

    #[inline]
    pub(crate) fn set_current(&mut self, pcb: &Arc<ProcessControlBlock>) {
        self.state.current = Some(pcb.clone());
    }

    #[inline]
    pub fn set_idle(&mut self, pcb: Weak<ProcessControlBlock>) {
        self.state.idle = pcb;
    }

    #[inline]
    pub fn clock_task(&self) -> u64 {
        self.state.clock_task
    }

    /// 重新调度当前进程
    pub fn resched_current(&self) {
        let current = self.current();
        let cpu = self.cpu;
        let already_requested = current.flags().contains(ProcessFlags::NEED_SCHEDULE);
        current.flags().insert(ProcessFlags::NEED_SCHEDULE);
        if cpu == smp_get_processor_id() {
            return;
        }

        // A remote idle CPU may be halted; kick it even if the flag was already
        // set so it observes the pending reschedule promptly.
        if already_requested && current.sched_info().sched_class() != SchedClass::Idle {
            return;
        }

        if self.resched_ipi.load(Ordering::Relaxed) == ReschedIpi::Immediate as u8 {
            send_resched_ipi(cpu);
        } else {
            self.resched_ipi
                .store(ReschedIpi::Pending as u8, Ordering::Relaxed);
        }
    }

    /// 选择下一个task
    pub fn pick_next_task(&mut self, prev: &Arc<ProcessControlBlock>) -> Arc<ProcessControlBlock> {
        debug_assert_eq!(prev.sched_info().on_cpu(), Some(self.cpu));

        // RT runtime must be current before class selection. DragonOS picks
        // `next` before calling put_prev_task(), so accounting only there can
        // select another RT task from a runqueue which has already exhausted
        // its bandwidth.
        RealtimeScheduler::update_bandwidth(self, prev.sched_info().sched_class());

        let mut next = self.state.runnable_stop.clone();

        if next.is_none() && self.state.rt.nr_running() > 0 {
            next = RealtimeScheduler::pick_next_task(self);
        }

        if next.is_none() {
            next = CompletelyFairScheduler::pick_next_task(self);
        }

        if next.is_none()
            && !task_is_idle(prev)
            && prev.sched_info().state().is_runnable()
            && prev.sched_info().on_rq() == OnRq::Queued
            && !(prev.sched_info().sched_class() == SchedClass::Realtime
                && self.state.rt.is_throttled())
            && !(prev.sched_info().sched_class() == SchedClass::Fair
                && CompletelyFairScheduler::task_throttled(self, prev))
        {
            next = Some(prev.clone());
        }

        let next = next.unwrap_or_else(|| self.state.idle.upgrade().unwrap());

        if !Arc::ptr_eq(prev, &next) {
            match (
                prev.sched_info().sched_class(),
                next.sched_info().sched_class(),
            ) {
                (SchedClass::Fair, SchedClass::Fair) => {
                    CompletelyFairScheduler::switch_task(self, prev, &next);
                }
                (previous_class, selected_class) => {
                    self.put_prev_task_for_class(previous_class, prev);
                    self.set_next_task_for_class(selected_class, &next);
                }
            }
        }

        next
    }
}

bitflags! {
    pub struct SchedFeature:u32 {
        /// 给予睡眠任务仅有 50% 的服务赤字。这意味着睡眠任务在被唤醒后会获得一定的服务，但不能过多地占用资源。
        const GENTLE_FAIR_SLEEPERS = 1 << 0;
        /// 将新任务排在前面，以避免已经运行的任务被饿死
        const START_DEBIT = 1 << 1;
        /// 允许唤醒时抢占当前任务。
        const WAKEUP_PREEMPTION = 1 << 5;
        /// 基于任务未运行时间来减少 CPU 的容量。
        const NONTASK_CAPACITY = 1 << 6;
        /// 将远程唤醒排队到目标 CPU，并使用调度器 IPI 处理它们，以减少运行队列锁的争用。
        const TTWU_QUEUE = 1 << 7;
        /// 在唤醒时尝试限制对最后级联缓存（LLC）域的无谓扫描。
        const SIS_UTIL = 1 << 8;
        /// 在 RT（Real-Time）任务迁移时，通过发送 IPI 来减少 CPU 之间的锁竞争。
        const RT_PUSH_IPI = 1 << 9;
        /// 启用估计的 CPU 利用率功能，用于调度决策。
        const UTIL_EST = 1 << 10;
        const UTIL_EST_FASTUP = 1 << 11;
        /// 启用备选调度周期
        const ALT_PERIOD = 1 << 12;
        /// 启用基本时间片
        const BASE_SLICE = 1 << 13;
        /// EEVDF: once picked, keep running until ineligible or it gets a new slice.
        const RUN_TO_PARITY = 1 << 14;
        /// EEVDF: preserve virtual lag when placing entities.
        const PLACE_LAG = 1 << 15;
        /// EEVDF: give initial forked entities half a slice.
        const PLACE_DEADLINE_INITIAL = 1 << 16;
    }

    pub struct EnqueueFlag: u8 {
        const ENQUEUE_WAKEUP	= 0x01;
        const ENQUEUE_RESTORE	= 0x02;
        const ENQUEUE_MOVE	= 0x04;
        const ENQUEUE_NOCLOCK	= 0x08;

        /// Place a realtime task at the head of its priority bucket.
        const ENQUEUE_HEAD      = 0x10;

        const ENQUEUE_MIGRATED	= 0x40;

        const ENQUEUE_INITIAL	= 0x80;
    }

    pub struct DequeueFlag: u8 {
        const DEQUEUE_SLEEP		= 0x01;
        const DEQUEUE_SAVE		= 0x02; /* Matches ENQUEUE_RESTORE */
        const DEQUEUE_MOVE		= 0x04; /* Matches ENQUEUE_MOVE */
        const DEQUEUE_NOCLOCK		= 0x08; /* Matches ENQUEUE_NOCLOCK */

        /// 任务因 job-control stop（如 SIGSTOP/SIGTSTP）不可运行而出队。
        ///
        /// 这不是 sleep，也不是 migrate：应当将 OnRq 置为 None。
        const DEQUEUE_STOPPED		= 0x10;
    }

    pub struct WakeupFlags: u8 {
        /* Wake flags. The first three directly map to some SD flag value */
        const WF_EXEC         = 0x02; /* Wakeup after exec; maps to SD_BALANCE_EXEC */
        const WF_FORK         = 0x04; /* Wakeup after fork; maps to SD_BALANCE_FORK */
        const WF_TTWU         = 0x08; /* Wakeup;            maps to SD_BALANCE_WAKE */

        const WF_SYNC         = 0x10; /* Waker goes to sleep after wakeup */
        const WF_MIGRATED     = 0x20; /* Internal use, task got migrated */
        const WF_CURRENT_CPU  = 0x40; /* Prefer to move the wakee to the current CPU. */
    }

    pub struct SchedMode: u8 {
        /*
        * Constants for the sched_mode argument of __schedule().
        *
        * The mode argument allows RT enabled kernels to differentiate a
        * preemption from blocking on an 'sleeping' spin/rwlock. Note that
        * SM_MASK_PREEMPT for !RT has all bits set, which allows the compiler to
        * optimize the AND operation out and just check for zero.
        */
        /// 在调度过程中不会再次进入队列，即需要手动唤醒
        const SM_NONE			= 0x0;
        /// 重新加入队列，即当前进程被抢占，需要时钟调度
        const SM_PREEMPT		= 0x1;
        /// rt相关
        const SM_RTLOCK_WAIT		= 0x2;
        /// 默认与SM_PREEMPT相同
        const SM_MASK_PREEMPT	= Self::SM_PREEMPT.bits;
    }
}

#[derive(Copy, Clone, Debug, PartialEq)]
#[repr(u8)]
pub enum OnRq {
    Queued,
    Migrating,
    None,
}

/// A sub-tick runtime check must not charge a tick or advance PELT twice.
pub(crate) fn check_fair_runtime(
    cpu: ProcessorId,
    current: &Arc<ProcessControlBlock>,
    start: u64,
    user: bool,
) {
    cputime::flush_softirq(cpu);
    let owner = cpu_rq(cpu.data() as usize);
    let mut guard = owner.lock_irq_disabled();
    let mut rq = guard.locked();
    if rq.is_current(current) && current.sched_info().sched_class() == SchedClass::Fair {
        rq.update_rq_clock();
        CompletelyFairScheduler::update_current_chain(&rq, current);
        // A stale timer may straddle a switch. Limit the sample to both
        // the armed interval and the current uninterrupted execution.
        let delta = rq
            .clock_task()
            .saturating_sub(start)
            .min(current.sched_info().sched_entity.current_slice_runtime());
        drop(guard);
        // CPU timers may signal a task and acquire a runqueue lock.
        cputime::account_partial_tick(current, user, delta);
    }
}

/// The clockevent handler keeps local interrupts disabled through accounting
/// and scheduler maintenance, even if IRQ time consumes the entire tick.
pub(crate) fn scheduler_tick(
    cpu: ProcessorId,
    charge: cputime::Tick<'_>,
    current: &Arc<ProcessControlBlock>,
) {
    cputime::account_tick(charge);
    fence(Ordering::SeqCst);
    let cpu_idx = cpu.data() as usize;

    // 获取当前CPU的请求队列
    let source = cpu_rq(cpu_idx);

    let mut guard = source.lock_irq_disabled();
    let rq = &mut guard.locked();

    // Task switches publish rq.state.current with local interrupts masked.
    debug_assert!(rq.is_current(current));

    // 更新请求队列时钟
    rq.update_rq_clock();
    let current_class = current.sched_info().sched_class();
    RealtimeScheduler::update_bandwidth(rq, current_class);
    match current_class {
        SchedClass::Realtime => RealtimeScheduler::tick(rq, current, false),
        SchedClass::Fair => CompletelyFairScheduler::tick(rq, current, false),
        SchedClass::Stop => {}
        SchedClass::Idle => IdleScheduler::tick(rq, current, false),
    }
    let retired_pelt = CompletelyFairScheduler::update_blocked_averages(rq);

    rq.calculate_global_load_tick();

    // Only an overloaded CPU has work to spare. Recheck under the
    // source lock after selecting a destination.
    let balance = rq.state.overload && current_class == SchedClass::Fair;
    drop(guard);
    // Expired Weak payloads can free their control block; never do this under
    // the runqueue lock. PeltNode Drop iteratively destroys the owned chain.
    drop(retired_pelt);
    if unlikely(balance) && !IDLE_CPUS.is_empty() {
        balance_current(&source, current);
    }
}

// Local IRQs still pin the interrupted task. Never wait for pi_lock or
// acquire it under the rq lock. An affinity change takes precedence.
#[cold]
fn balance_current(source: &CpuRunQueue, current: &Arc<ProcessControlBlock>) {
    if !smp_cpu_manager_initialized() || current.flags().contains(ProcessFlags::KTHREAD) {
        return;
    }
    let info = current.sched_info();
    let Some(pi) = info.try_pi_lock_irqsave() else {
        return;
    };
    if pi.nr_cpus_allowed < 2
        || info.migrate_to().is_some()
        || info.sched_class() != SchedClass::Fair
        || info.on_rq() != OnRq::Queued
    {
        return;
    }

    let group = info.cpu_group();
    for dest in pi.cpus_allowed.iter_cpu() {
        if dest == source.cpu || !IDLE_CPUS.get(dest) || !cpu_is_online(dest) {
            continue;
        }
        let target = cpu_rq(dest.data() as usize);
        if target.nr_running() != 0 {
            continue;
        }
        if let Some(group) = &group {
            // An idle CPU may still have a throttled group hierarchy.
            // Never wait on a remote rq from the clock interrupt.
            let Some(mut guard) = target.try_lock() else {
                continue;
            };
            let remote = guard.locked();
            if group.cfs_rq(dest).read(remote.key).throttled_count != 0 {
                continue;
            }
        }
        // The remote guard is gone. Local IRQs pin current and pi
        // serializes affinity changes. Never wait for a busy source.
        let Some(mut guard) = source.try_lock() else {
            return;
        };
        let rq = guard.locked();
        debug_assert!(rq.is_current(current));
        if rq.state.overload && !CompletelyFairScheduler::task_throttled(&rq, current) {
            mark_current_for_migration(current, dest);
        }
        return;
    }
}

/// ## 执行调度
/// 若preempt_count不为0则报错
#[inline]
pub fn schedule(sched_mod: SchedMode) {
    let _guard = unsafe { CurrentIrqArch::save_and_disable_irq() };
    let current = ProcessManager::current_pcb();
    assert_eq!(current.preempt_count(), 0);
    schedule_switch(sched_mod, current);
}

/// Keep the current task and its IRQ guard together from publication through
/// the last notification and signal checks. Only the running task can enter.
#[must_use = "cancel the prepared sleep or schedule it"]
pub(crate) struct PreparedSleep {
    current: Arc<ProcessControlBlock>,
    irq: IrqFlagsGuard,
}

impl PreparedSleep {
    pub(crate) fn new(irq: IrqFlagsGuard, state: ProcessState) -> Result<Self, SystemError> {
        Self::new_for(irq, state, None)
    }

    pub(crate) fn new_for(
        irq: IrqFlagsGuard,
        state: ProcessState,
        task: Option<&CurrentTask>,
    ) -> Result<Self, SystemError> {
        let current = task.map_or_else(ProcessManager::current_pcb, |task| task.pcb().clone());
        ProcessManager::mark_sleep_state(&current, state, false)?;
        Ok(Self { current, irq })
    }

    pub(crate) fn current(&self) -> &Arc<ProcessControlBlock> {
        &self.current
    }

    pub(crate) fn cancel(self) {
        ProcessManager::cancel_sleep(&self.current);
    }

    pub(crate) fn schedule(self, io: bool) {
        let Self { current, irq } = self;
        assert_eq!(current.preempt_count(), 0);
        if io {
            // Account the entire voluntary sleep, including the dequeue.
            current.flags().insert(ProcessFlags::IN_IOWAIT);
            schedule_switch(SchedMode::SM_NONE, current.clone());
            current.flags().remove(ProcessFlags::IN_IOWAIT);
            drop(current);
        } else {
            schedule_switch(SchedMode::SM_NONE, current);
        }
        drop(irq);
    }
}

/// Idle can enter with interrupts enabled. Pin the CPU before selecting its rq.
pub fn __schedule(sched_mod: SchedMode) {
    let _guard = unsafe { CurrentIrqArch::save_and_disable_irq() };
    __schedule_with_current(sched_mod, ProcessManager::current_pcb());
}

/// IRQ return and terminal exit already hold the interrupted or exiting task
/// with local interrupts disabled. Consume that reference before switching.
pub(crate) fn __schedule_with_current(sched_mod: SchedMode, current: Arc<ProcessControlBlock>) {
    if sched_mod.contains(SchedMode::SM_MASK_PREEMPT) && current.preempt_count() > 0 {
        current.flags().insert(ProcessFlags::NEED_SCHEDULE);
        return;
    }
    schedule_switch(sched_mod, current);
}

fn schedule_switch(sched_mod: SchedMode, prev: Arc<ProcessControlBlock>) {
    assert!(!CurrentIrqArch::is_irq_enabled());
    let rq = cpu_rq(smp_get_processor_id().data() as usize);
    crate::rcu::note_context_switch(&prev);

    // TODO: hrtick_clear(rq);

    let mut guard = rq.lock_irq_disabled();
    let rq = &mut guard.locked();
    // 对标 Linux __schedule() rq_lock 后的 smp_mb__after_spinlock()：
    // x86_64 (TSO) 上 spinlock 已含 full barrier，此处为冗余；RISC-V 上必要。
    fence(Ordering::SeqCst);

    rq.state.clock_updata_flags =
        ClockUpdataFlag::from_bits_truncate(rq.state.clock_updata_flags.bits() << 1);

    rq.update_rq_clock();
    rq.state.clock_updata_flags = ClockUpdataFlag::RQCF_UPDATE;

    // 对标 Linux __schedule() 的 prev_state 检查：
    //   Linux 条件: (!(sched_mode & SM_MASK_PREEMPT) && prev_state)
    //   ——非抢占 + prev 非 RUNNING 时进入 deactivate 分支。
    //
    // DragonOS 扩展：SM_PREEMPT 路径也需处理非 runnable 的 prev，
    // 因为异步任务停止可在发送端上下文将远端 current 设为 Stopped（仅 kick 不 dequeue），
    // 导致远端 IPI 退出时 prev 已非 runnable 但仍在 runqueue 上。
    // 此时必须在这里完成唯一一次出队。
    //
    // on_rq == Queued 守卫保证 deactivate 幂等：
    //   若 stop_task 已出队（!is_current 分支），此处 on_rq != Queued，跳过。
    //   若 stop_task 未出队（远端 current 分支），此处 on_rq == Queued，执行出队。
    let mut prev_state = prev.sched_info().state();
    if !prev_state.is_runnable() {
        let interruptible = prev_state.is_blocked_interruptable();
        let wake_kill = prev_state.is_stopped() || prev_state.is_killable();

        // signal_pending_state 仅对 SM_NONE（自愿调度）生效：
        //   TASK_INTERRUPTIBLE → 有任意信号 → 恢复 RUNNING
        //   TASK_STOPPED / TASK_KILLABLE → 仅 SIGKILL → 恢复 RUNNING
        //   TASK_UNINTERRUPTIBLE → 不检查信号，直接 deactivate
        // SM_PREEMPT（被抢占）不检查信号，因为异步 stop 不应被信号恢复。
        let signal_wake = !sched_mod.contains(SchedMode::SM_MASK_PREEMPT)
            && Signal::signal_pending_state(interruptible, wake_kill, &prev);

        if signal_wake {
            prev.sched_info().set_state(ProcessState::Runnable);
            prev_state = ProcessState::Runnable;
        } else {
            let _ = take_current_migration_target(&prev);

            if prev.sched_info().on_rq() == OnRq::Queued {
                // sched_contributes_to_load 在 deactivate_task 之前
                if prev_state.contributes_to_load() {
                    rq.state.nr_uninterruptible += 1;
                    loadavg::inc_nr_uninterruptible(1);
                }

                rq.deactivate_task(
                    &prev,
                    DequeueFlag::DEQUEUE_SLEEP | DequeueFlag::DEQUEUE_NOCLOCK,
                );

                if prev_state.is_exited() && prev.sched_info().sched_class() == SchedClass::Fair {
                    CompletelyFairScheduler::task_dead_fair(rq, &prev);
                }

                // nr_iowait++ happens after deactivate_task.
                if prev_state.is_blocked() && prev.flags().contains(ProcessFlags::IN_IOWAIT) {
                    rq.nr_iowait.fetch_add(1, Ordering::Relaxed);
                }
            }
        }
    }

    let mut migrate_prev_to = None;
    if prev_state.is_runnable() {
        if let Some(dest_cpu) = take_current_migration_target(&prev) {
            // 当前任务迁移在真正切出当前 CPU 时才标记 rseq migrate，
            // 避免在迁移请求发起后、任务仍运行在旧 CPU 时过早处理 NEED_RSEQ。
            crate::process::rseq::Rseq::on_migrate(&prev);

            debug_assert!(
                !task_is_idle(&prev),
                "idle task must not be migrated through current task migration"
            );
            debug_assert!(
                cpu_is_online(dest_cpu),
                "current task migration target {:?} must be online",
                dest_cpu
            );
            // Do not read cpus_allowed under rq_lock: sched_setaffinity uses
            // pi_lock -> rq_lock. The switch tail, after releasing this rq,
            // revalidates the destination under pi_lock immediately before
            // enqueue and therefore closes concurrent affinity changes
            // without introducing rq_lock -> pi_lock inversion here.

            rq.deactivate_task(
                &prev,
                DequeueFlag::DEQUEUE_MOVE | DequeueFlag::DEQUEUE_NOCLOCK,
            );

            // A runnable parent is still current and therefore absent from
            // its timeline. Leave the chain intact until pick_next_task
            // selects a sibling or puts the previous group back on the tree.
            // Keep task_cpu unstable until the switch tail owns pi_lock and
            // commits the destination enqueue. External task_rq_lock-style
            // operations must not mutate scheduler state against the old rq
            // during this lockless migration interval.
            debug_assert_eq!(prev.sched_info().on_rq(), OnRq::Migrating);
            migrate_prev_to = Some(dest_cpu);
        }
    }

    let next = rq.pick_next_task(&prev);
    let next_idle = task_is_idle(&next);
    let prev_idle = task_is_idle(&prev);
    if next_idle {
        IDLE_CPUS.set(rq.cpu);
    }

    prev.flags().remove(ProcessFlags::NEED_SCHEDULE);
    fence(Ordering::SeqCst);
    if likely(!Arc::ptr_eq(&prev, &next)) {
        crate::process::rseq::Rseq::on_preempt(&prev);

        assert!(
            next.sched_info().try_mark_running(),
            "scheduler selected a task which is still running on another CPU"
        );
        // A preempted task stays queued. A sleeping or migrating task has
        // already left this rq and will open a new interval on activation.
        if !prev_idle && prev.sched_info().on_rq() == OnRq::Queued {
            prev.sched_info().sched_stat.enqueue(rq.state.clock);
        }
        if !next_idle {
            let state = &mut *rq.state;
            next.sched_info()
                .sched_stat
                .arrive(&mut state.stats, state.clock);
        }
        // The switch handoff owns prev until the old stack is inactive,
        // so replacing the slot cannot release the last reference here.
        debug_assert!(rq.is_current(&prev));
        rq.set_current(&next);
        compiler_fence(Ordering::SeqCst);
        account_context_switch();
        drop(guard);

        unsafe { ProcessManager::switch_process(prev, next, migrate_prev_to) };
    } else {
        assert!(
            migrate_prev_to.is_none(),
            "current task migration must switch away from the migrated task"
        );
        // A tick preempt request may pick the same task again. It still reached
        // the scheduler from a preemptible return-to-user boundary, so rseq must
        // observe a bounded preempt event even when no other entity is chosen.
        if sched_mod.contains(SchedMode::SM_MASK_PREEMPT) {
            crate::process::rseq::Rseq::on_preempt(&prev);
        }
        drop(guard);
        assert!(
            Arc::ptr_eq(&ProcessManager::current_pcb(), &prev),
            "{}",
            ProcessManager::current_pcb().basic().name()
        );
    }
}

pub fn sched_fork(pcb: &Arc<ProcessControlBlock>) -> Result<(), SystemError> {
    let current = ProcessManager::current_pcb();
    let (mut fork_prio, mut fork_static_prio, mut fork_policy, reset_on_fork) = {
        let pi_guard = current.sched_info().pi_lock_irqsave();
        (
            current.sched_info().normal_prio(),
            current.sched_info().static_prio(),
            current.sched_info().policy(),
            pi_guard.sched_reset_on_fork(),
        )
    };

    if reset_on_fork {
        if fork_policy.is_realtime() {
            // Linux resets RT children to SCHED_NORMAL at nice 0.
            fork_policy = LinuxSchedPolicy::Normal;
            fork_prio = prio::DEFAULT_PRIO;
            fork_static_prio = prio::DEFAULT_PRIO;
        } else if fork_static_prio < prio::DEFAULT_PRIO {
            // Fair children preserve non-negative nice, but reset negative
            // nice to zero when RESET_ON_FORK is set.
            fork_prio = prio::DEFAULT_PRIO;
            fork_static_prio = prio::DEFAULT_PRIO;
        }
    }

    // 子进程是 TASK_NEW，不可见。可以直接写裸字段
    // 子进程继承父进程的 prio、static_prio、normal_prio
    pcb.sched_info().set_prio(fork_prio);
    pcb.sched_info().set_static_prio(fork_static_prio);
    pcb.sched_info().set_normal_prio(fork_prio);
    pcb.sched_info()
        .pi_lock_irqsave()
        .set_sched_reset_on_fork(false);

    if PrioUtil::dl_prio(fork_prio) {
        return Err(SystemError::EAGAIN_OR_EWOULDBLOCK);
    }
    debug_assert_eq!(
        PrioUtil::rt_prio(fork_prio),
        fork_policy.is_realtime(),
        "fork policy and inherited normal priority disagree"
    );
    pcb.sched_info().set_policy(fork_policy);
    pcb.sched_info().set_effective_priority(fork_prio);

    pcb.sched_info()
        .sched_entity()
        .set_load_weight_from_prio(fork_static_prio);

    pcb.sched_info()
        .sched_entity()
        .init_entity_runnable_average();

    Ok(())
}

pub fn sched_cgroup_fork(pcb: &Arc<ProcessControlBlock>) {
    let fork_cpu = smp_get_processor_id();

    __set_task_cpu(pcb, fork_cpu);
    match pcb.sched_info().sched_class() {
        SchedClass::Realtime => RealtimeScheduler::task_fork(pcb.clone()),
        SchedClass::Stop => {}
        SchedClass::Fair => CompletelyFairScheduler::task_fork(pcb.clone()),
        SchedClass::Idle => unreachable!("a fork child cannot use the idle scheduling class"),
    }

    debug_assert_eq!(
        pcb.sched_info().sched_entity().cfs_rq().rq().cpu(),
        fork_cpu,
        "fork-time task_fork must only charge the local rq clock"
    );
}

fn __set_task_cpu(pcb: &Arc<ProcessControlBlock>, cpu: ProcessorId) {
    debug_assert!(
        cpu_is_online(cpu) || boot_in_progress(),
        "__set_task_cpu target cpu {:?} must be online outside boot",
        cpu
    );

    let on_rq = pcb.sched_info().on_rq();
    let old_cpu = pcb.sched_info().on_cpu();
    // Sleeping tasks retain their binding; cgroup moves rebind under pi/rq.
    // Migrating tasks still need the original detach/rebind, even on return
    // to their source CPU after an affinity change.
    if old_cpu == Some(cpu) && on_rq == OnRq::None {
        return;
    }
    if pcb.sched_info().sched_class() == SchedClass::Fair
        && (on_rq == OnRq::Migrating || old_cpu.is_some_and(|old_cpu| old_cpu != cpu))
    {
        CompletelyFairScheduler::prepare_task_rq_migration(pcb);
    }

    fair_group::bind_task_group_cpu(pcb, cpu);
}

/// 对标 Linux ttwu_queue + ttwu_do_activate
/// The caller keeps local IRQs disabled through enqueue and notification.
pub(crate) fn enqueue_task_on_cpu(
    pcb: &Arc<ProcessControlBlock>,
    target_cpu: ProcessorId,
    wake_flags: WakeupFlags,
    pi: &SpinLockGuard<'_, PiProtected>,
) {
    assert!(
        !pcb.sched_info().is_running(),
        "cannot enqueue a task before its previous switch-out completes"
    );
    __set_task_cpu(pcb, target_cpu);
    pcb.sched_info().set_on_cpu(Some(target_cpu));

    let rq = cpu_rq(target_cpu.data() as usize);
    let mut guard = rq.lock_under_pi(pi);
    let rq = &mut guard.locked();
    let remote = target_cpu != smp_get_processor_id();
    if remote {
        rq.resched_ipi
            .store(ReschedIpi::Deferred as u8, Ordering::Relaxed);
    }

    rq.update_rq_clock();

    rq.activate_task(
        pcb,
        EnqueueFlag::ENQUEUE_WAKEUP | EnqueueFlag::ENQUEUE_NOCLOCK,
    );

    rq.check_preempt_current(pcb, wake_flags);
    let notify = if remote {
        let pending = rq.resched_ipi.load(Ordering::Relaxed) == ReschedIpi::Pending as u8;
        rq.resched_ipi
            .store(ReschedIpi::Immediate as u8, Ordering::Relaxed);
        pending
    } else {
        false
    };
    // Publish the runnable task before waking a CPU that needs this lock.
    drop(guard);
    if notify {
        send_resched_ipi(target_cpu);
    }
}

// The caller holds the current task's PI lock and source runqueue lock.
fn mark_current_for_migration(pcb: &ProcessControlBlock, dest_cpu: ProcessorId) {
    pcb.sched_info().set_migrate_to(Some(dest_cpu));
    pcb.flags()
        .insert(ProcessFlags::NEED_MIGRATE | ProcessFlags::NEED_SCHEDULE);
}

pub(crate) fn request_task_migration(
    pcb: &Arc<ProcessControlBlock>,
    dest_cpu: ProcessorId,
    pi: &SpinLockGuard<'_, PiProtected>,
) -> Result<(), SystemError> {
    let Some(src_cpu) = pcb.sched_info().on_cpu() else {
        // A new task consumes its placement hint in wake_up_new_task(). An
        // existing off-rq task must keep its previous task_cpu until wakeup so
        // sleep/iowait accounting is charged back to the rq that dequeued it.
        return Ok(());
    };

    if src_cpu == dest_cpu {
        return Ok(());
    }

    let rq = cpu_rq(src_cpu.data() as usize);
    let mut rq_guard = rq.lock_under_pi(pi);
    let rq = &mut rq_guard.locked();

    rq.update_rq_clock();

    if rq.is_current(pcb) {
        mark_current_for_migration(pcb, dest_cpu);

        if src_cpu != smp_get_processor_id() {
            send_resched_ipi(src_cpu);
        }

        return Ok(());
    }

    if pcb.sched_info().on_rq() == OnRq::Queued {
        rq.deactivate_task(
            pcb,
            DequeueFlag::DEQUEUE_MOVE | DequeueFlag::DEQUEUE_NOCLOCK,
        );
        crate::process::rseq::Rseq::on_migrate(pcb);
        drop(rq_guard);

        pcb.sched_info().wait_until_not_running();
        enqueue_task_on_cpu(pcb, dest_cpu, WakeupFlags::WF_MIGRATED, pi);
        return Ok(());
    }

    // Linux does not set_task_cpu() for blocked tasks directly. DragonOS
    // wakeup() uses task_cpu as the previous rq for sleep/iowait accounting and
    // then selects a legal target from cpus_allowed, so keep off-rq tasks bound
    // to the rq that actually dequeued them.
    Ok(())
}

static CPU_PLACEMENT_WAIT: crate::libs::wait_queue::WaitQueue =
    crate::libs::wait_queue::WaitQueue::default();

/// Sleep until an affinity change cannot leave the task executing on an
/// excluded CPU. No accounting, pi or rq lock may be held by this caller.
pub(crate) fn wait_cpu_placement(pcb: &Arc<ProcessControlBlock>) {
    // An unpublished fork child has no executing CPU to drain. First wakeup
    // consumes the already-published mask under the scheduler's placement locks.
    if pcb.sched_info().is_new_task() {
        return;
    }
    // The caller pins the target Arc until completion, so its address is a
    // stable class even if PID identity changes. Unrelated switches must not
    // wake this waiter and turn a placement wait into scheduler polling.
    CPU_PLACEMENT_WAIT.wait_until_tagged(Arc::as_ptr(pcb) as usize, || {
        // Pairs with the producer fence before its advisory queue-empty test.
        fence(Ordering::SeqCst);
        let pi = pcb.sched_info().pi_lock_irqsave();
        let on_rq = pcb.sched_info().on_rq();
        if on_rq == OnRq::Migrating {
            return None;
        }
        let legal = pcb
            .sched_info()
            .on_cpu()
            .is_none_or(|cpu| pi.cpus_allowed.get(cpu).unwrap_or(false));
        if legal || (!pcb.sched_info().is_running() && on_rq == OnRq::None) {
            pcb.sched_info().set_migrate_to(None);
            pcb.flags().remove(ProcessFlags::NEED_MIGRATE);
            Some(())
        } else {
            None
        }
    });
}

/// Notify after placement or affinity-mask publication, with pi/rq locks released.
/// A mask change can make the current CPU legal without an actual switch.
pub(crate) fn notify_cpu_placement(pcb: &Arc<ProcessControlBlock>) {
    fence(Ordering::SeqCst);
    wake_cpu_placement_after_barrier(pcb);
}

/// The caller has executed a full barrier after the last placement change.
/// Pair it with the registered waiter before testing the queue for emptiness.
pub(crate) fn wake_cpu_placement_after_barrier(pcb: &Arc<ProcessControlBlock>) {
    if !CPU_PLACEMENT_WAIT.is_empty() {
        while CPU_PLACEMENT_WAIT.wake_one_tagged(Arc::as_ptr(pcb) as usize) {}
    }
}

pub fn take_current_migration_target(current: &Arc<ProcessControlBlock>) -> Option<ProcessorId> {
    if !current.flags().contains(ProcessFlags::NEED_MIGRATE) {
        return None;
    }

    let dest_cpu = current.sched_info().migrate_to();
    current.sched_info().set_migrate_to(None);
    current.flags().remove(ProcessFlags::NEED_MIGRATE);
    dest_cpu
}

#[inline(never)]
pub fn sched_init() {
    let mut cpu_runqueue = Vec::with_capacity(PerCpu::MAX_CPU_NUM as usize);
    for cpu in 0..PerCpu::MAX_CPU_NUM as usize {
        let rq = Arc::new(CpuRunQueue::new(ProcessorId::new(cpu as u32)));
        rq.cfs.init(Arc::downgrade(&rq), fair::CfsState::new());
        cpu_runqueue.push(rq);
    }

    CPU_RUNQUEUE.init(PerCpuVar::new(cpu_runqueue).unwrap());
}

#[inline]
fn send_resched_ipi(cpu: ProcessorId) {
    #[cfg(target_arch = "x86_64")]
    crate::arch::interrupt::ipi::send_reschedule(cpu);
    #[cfg(not(target_arch = "x86_64"))]
    crate::arch::interrupt::ipi::send_ipi(
        crate::exception::ipi::IpiKind::KickCpu,
        crate::exception::ipi::IpiTarget::Specified(cpu),
    );
}

pub fn sched_yield() {
    // 禁用中断
    let irq_guard = unsafe { CurrentIrqArch::save_and_disable_irq() };

    let pcb = ProcessManager::current_pcb();
    let rq = cpu_rq(pcb.sched_info().on_cpu().unwrap_or(current_cpu_id()).data() as usize);
    let mut guard = rq.self_lock();
    let rq = &mut guard.locked();

    // TODO: schedstat_inc(rq->yld_count);

    match pcb.sched_info().sched_class() {
        SchedClass::Realtime => RealtimeScheduler::yield_task(rq),
        SchedClass::Fair => CompletelyFairScheduler::yield_task(rq),
        SchedClass::Stop | SchedClass::Idle => {}
    }

    let preempt_guard = PreemptGuard::new();

    drop(guard);
    drop(irq_guard);

    drop(preempt_guard);

    schedule(SchedMode::SM_NONE);
}

/// Reschedule at a preemptible kernel boundary only when the scheduler has
/// already requested it. Unlike `sched_yield()`, this does not voluntarily
/// give up the CPU or alter scheduling-class yield state when no reschedule is
/// pending.
#[inline]
pub fn cond_resched() {
    if ProcessManager::current_pcb()
        .flags()
        .contains(ProcessFlags::NEED_SCHEDULE)
    {
        schedule(SchedMode::SM_PREEMPT);
    }
}

#[cfg(test)]
mod tests {
    use super::loadavg;
    use crate::sched::CpuRunQueue;
    use crate::smp::cpu::ProcessorId;

    #[test]
    fn rq_load_snapshot_does_not_wait_for_held_runqueue_lock() {
        let queue = CpuRunQueue::new(ProcessorId::new(0));
        let mut guard = queue.self_lock();
        let mut rq = guard.locked();
        // Balance the global accounting before returning from this test.
        rq.add_nr_running(2);
        assert_eq!(queue.nr_running(), 2);
        rq.sub_nr_running(2);
        assert_eq!(rq.nr_running(), 0);
    }

    #[test]
    fn rq_overload_clears_after_nr_running_drops_below_two() {
        let queue = CpuRunQueue::new(ProcessorId::new(0));
        let mut guard = queue.self_lock();
        let mut rq = guard.locked();
        let global_before = loadavg::nr_running();

        rq.add_nr_running(2);
        assert!(rq.state.overload);
        assert_eq!(rq.nr_running(), 2);

        rq.sub_nr_running(1);
        assert!(!rq.state.overload);
        assert_eq!(rq.nr_running(), 1);

        assert_eq!(loadavg::nr_running(), global_before + 1);

        rq.sub_nr_running(1);
        assert_eq!(rq.nr_running(), 0);
        assert_eq!(loadavg::nr_running(), global_before);
    }
}
