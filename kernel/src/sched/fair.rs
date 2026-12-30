use super::ownership::{QueueKey, QueueLocal};
use atomic_refcell::AtomicRefCell;
use core::intrinsics::unlikely;
use core::sync::atomic::{AtomicBool, AtomicI64, AtomicU32, AtomicU64, Ordering};
use spin::Once;

use crate::process::ProcessControlBlock;
use crate::process::ProcessFlags;
use crate::sched::clock::ClockUpdataFlag;
use crate::sched::fair_tree::{virtual_delta, FairTimeline, SpareNode};
use crate::sched::{SchedFeature, SCHED_FEATURES};
use crate::time::jiffies::TICK_NESC;
use alloc::{
    borrow::Cow,
    boxed::Box,
    sync::{Arc, Weak},
};

use super::pelt::{sub_positive, SchedulerAvg, UpdateAvgFlags, PELT_MIN_DIVIDER};
use super::pelt_list::{PeltDisposition, PeltNode};
use super::{
    DequeueFlag, EnqueueFlag, LoadWeight, LockedRunQueue, OnRq, Scheduler, TaskGroup, WakeupFlags,
    SCHED_CAPACITY_SHIFT,
};

/// 用于设置 CPU-bound 任务的最小抢占粒度的参数。
/// 默认值为 0.75 毫秒乘以（1 加上 CPU 数量的二进制对数），单位为纳秒。
/// 这个值影响到任务在 CPU-bound 情况下的抢占行为。
static SYSCTL_SHCED_MIN_GRANULARITY: AtomicU64 = AtomicU64::new(750000);
/// 规范化最小抢占粒度参数
#[allow(dead_code)]
static NORMALIZED_SYSCTL_SCHED_MIN_GRANULARITY: AtomicU64 = AtomicU64::new(750000);

static SYSCTL_SHCED_BASE_SLICE: AtomicU64 = AtomicU64::new(750000);
#[allow(dead_code)]
static NORMALIZED_SYSCTL_SHCED_BASE_SLICE: AtomicU64 = AtomicU64::new(750000);

fn add_signed(value: u64, delta: isize) -> u64 {
    if delta >= 0 {
        value.saturating_add(delta as u64)
    } else {
        value.saturating_sub(delta.unsigned_abs() as u64)
    }
}

/// Replaced as a unit when a detached task changes CPU or group. The
/// pi/rq protocol still serializes migration with scheduling. Checked
/// borrows keep weak references alive until upgrade has completed.
#[derive(Debug, Default)]
struct EntityBinding {
    parent: Weak<FairSchedEntity>,
    cfs_rq: Weak<CfsRunQueue>,
    depth: u32,
}

pub struct FairSchedEntity {
    weight: AtomicU64,
    inv_weight: AtomicU32,
    // The rq lock serializes placement and timeline changes. Shared entity
    // handles need interior mutability even under that lock. Relaxed accesses
    // do not provide a consistent multi-field snapshot outside the lock.
    deadline: AtomicU64,

    /// 是否在运行队列中
    pub(super) queued: AtomicBool,
    /// 当前调度实体的开始执行时间
    exec_start: AtomicU64,
    /// 总运行时长
    sum_exec_runtime: AtomicU64,
    /// 虚拟运行时间
    vruntime: AtomicU64,
    /// 进程的调度延迟 它等于进程的权重（weight）乘以（V - v_i），其中V是系统当前的时间，v_i是进程的运行时间
    vlag: AtomicI64,
    // 运行时间片
    slice: AtomicU64,
    /// 上一个调度实体运行总时间
    prev_sum_exec_runtime: AtomicU64,

    pub(super) avg: AtomicRefCell<SchedulerAvg>,
    binding: AtomicRefCell<EntityBinding>,

    /// group持有的私有cfs队列
    my_cfs_rq: Option<Arc<CfsRunQueue>>,

    runnable_weight: AtomicU64,

    pcb: Once<Weak<ProcessControlBlock>>,

    /// Unique preallocated timeline node. Current and sleeping entities own
    /// the empty node here; a queued timeline owns it instead. The spare never
    /// holds an Arc back to this entity.
    pub(super) timeline_node: SpareNode,
}

// Diagnostics may run inside an active PELT or migration transaction.
impl core::fmt::Debug for FairSchedEntity {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("FairSchedEntity")
            .field("queued", &self.on_rq())
            .field("vruntime", &self.vruntime())
            .field("weight", &self.weight())
            .finish_non_exhaustive()
    }
}

impl FairSchedEntity {
    /// Legacy/bootstrap wrapper. Normal unpublished task/group construction
    /// will propagate try_new's error in its separately reviewed birth batch.
    pub fn new() -> Arc<Self> {
        Self::try_new().unwrap_or_else(|_| {
            alloc::alloc::handle_alloc_error(core::alloc::Layout::new::<Self>())
        })
    }

    /// Prepare both allocations before publishing the entity or attaching it
    /// to a runqueue. Failure drops any already prepared node normally.
    pub fn try_new() -> Result<Arc<Self>, core::alloc::AllocError> {
        let timeline_node = SpareNode::try_new()?;
        Arc::try_new(Self {
            binding: AtomicRefCell::default(),
            pcb: Once::new(),
            my_cfs_rq: None,
            queued: AtomicBool::new(false),
            slice: AtomicU64::new(SYSCTL_SHCED_BASE_SLICE.load(Ordering::SeqCst)),
            weight: AtomicU64::new(LoadWeight::NICE_0_LOAD),
            inv_weight: AtomicU32::new(0),
            deadline: Default::default(),
            exec_start: Default::default(),
            sum_exec_runtime: Default::default(),
            vruntime: Default::default(),
            vlag: Default::default(),
            prev_sum_exec_runtime: Default::default(),
            avg: Default::default(),
            runnable_weight: Default::default(),
            timeline_node,
        })
    }

    #[inline]
    pub fn on_rq(&self) -> bool {
        self.queued.load(Ordering::Relaxed)
    }

    pub fn pcb(&self) -> Arc<ProcessControlBlock> {
        self.pcb.get().expect("unbound task").upgrade().unwrap()
    }

    pub(crate) fn set_pcb(&self, pcb: Weak<ProcessControlBlock>) {
        assert!(self.pcb.get().is_none());
        self.pcb.call_once(|| pcb);
    }

    #[inline]
    pub fn cfs_rq(&self) -> Arc<CfsRunQueue> {
        self.binding.borrow().cfs_rq.upgrade().unwrap()
    }

    /// The locked CPU pins its root for the entire transaction. A group
    /// leaf still needs a strong reference while we walk its ancestors.
    #[inline]
    fn local_cfs<'a>(&self, key: QueueKey<'a>) -> Cow<'a, Arc<CfsRunQueue>> {
        let root = &key.queue().cfs;
        let binding = self.binding.borrow();
        if core::ptr::eq(binding.cfs_rq.as_ptr(), Arc::as_ptr(root)) {
            Cow::Borrowed(root)
        } else {
            Cow::Owned(binding.cfs_rq.upgrade().unwrap())
        }
    }

    pub(crate) fn set_cfs(&self, cfs: Weak<CfsRunQueue>) {
        self.binding.borrow_mut().cfs_rq = cfs;
    }

    pub(super) fn init_group(
        &mut self,
        leaf: Arc<CfsRunQueue>,
        parent_rq: &Arc<CfsRunQueue>,
        parent: Option<&Arc<FairSchedEntity>>,
    ) {
        self.bind_task(parent_rq, parent);
        self.my_cfs_rq = Some(leaf);
    }

    pub(super) fn bind_task(&self, leaf: &Arc<CfsRunQueue>, parent: Option<&Arc<FairSchedEntity>>) {
        debug_assert!(self.is_task());
        *self.binding.borrow_mut() = EntityBinding {
            cfs_rq: Arc::downgrade(leaf),
            parent: parent.map_or_else(Weak::new, Arc::downgrade),
            depth: parent.map_or(0, |p| p.binding.borrow().depth + 1),
        };
    }

    pub fn parent(&self) -> Option<Arc<FairSchedEntity>> {
        self.binding.borrow().parent.upgrade()
    }

    #[inline]
    pub(super) fn weight(&self) -> u64 {
        self.weight.load(Ordering::Relaxed)
    }

    pub(super) fn set_weight(&self, weight: u64) {
        self.weight.store(weight, Ordering::Relaxed);
        self.inv_weight.store(0, Ordering::Relaxed);
    }

    pub(crate) fn set_load_weight_from_prio(&self, prio: i32) {
        self.set_weight(LoadWeight::weight_from_prio(prio));
    }

    pub(crate) fn reweight_detached(&self, weight: u64) {
        self.rescale_lag(weight);
        self.set_weight_and_update_avg(weight, &mut self.avg.borrow_mut());
    }

    fn set_weight_and_update_avg(&self, weight: u64, avg: &mut SchedulerAvg) {
        self.set_weight(weight);
        avg.load_avg = LoadWeight::scale_load_down(weight) as usize * avg.load_sum as usize
            / avg.get_pelt_divider();
    }

    fn rescale_lag(&self, weight: u64) {
        self.vlag.store(
            self.vlag.load(Ordering::Relaxed) * self.weight() as i64 / weight as i64,
            Ordering::Relaxed,
        );
    }

    pub(crate) fn exec_start(&self) -> u64 {
        self.exec_start.load(Ordering::Relaxed)
    }

    pub(super) fn current_slice_runtime(&self) -> u64 {
        self.sum_exec_runtime()
            .saturating_sub(self.prev_sum_exec_runtime.load(Ordering::Relaxed))
    }

    #[inline]
    pub(crate) fn sum_exec_runtime(&self) -> u64 {
        self.sum_exec_runtime.load(Ordering::Relaxed)
    }
    pub(super) fn set_exec_start(&self, start: u64) {
        self.exec_start.store(start, Ordering::Relaxed);
    }

    pub(super) fn charge_runtime(&self, now: u64, delta: u64) {
        self.set_exec_start(now);
        self.sum_exec_runtime.store(
            self.sum_exec_runtime.load(Ordering::Relaxed) + delta,
            Ordering::Relaxed,
        );
    }

    /// 判断是否是进程持有的调度实体
    #[inline]
    pub fn is_task(&self) -> bool {
        self.my_cfs_rq.is_none()
    }

    #[inline]
    fn is_idle(&self, key: QueueKey<'_>) -> bool {
        if self.is_task() {
            // SCHED_IDLE is not a supported task policy yet. Group idle is
            // independent and represented by its parent scheduling entity.
            return false;
        }

        self.my_cfs_rq
            .as_ref()
            .is_some_and(|rq| rq.read(key).is_idle())
    }

    #[inline]
    pub(crate) fn vruntime(&self) -> u64 {
        self.vruntime.load(Ordering::Relaxed)
    }

    #[inline]
    pub(super) fn deadline(&self) -> u64 {
        self.deadline.load(Ordering::Relaxed)
    }

    pub(super) fn set_position(&self, start: u64, deadline: u64) {
        self.vruntime.store(start, Ordering::Relaxed);
        self.deadline.store(deadline, Ordering::Relaxed);
    }

    pub fn calculate_delta_fair(&self, delta: u64) -> u64 {
        let weight = self.weight();
        if weight == LoadWeight::NICE_0_LOAD {
            return delta;
        }
        let inv_weight = self.inv_weight.load(Ordering::Relaxed);
        let mut load = LoadWeight { weight, inv_weight };
        let scaled = load.calculate_delta(delta, LoadWeight::NICE_0_LOAD);
        if inv_weight == 0 {
            self.inv_weight.store(load.inv_weight, Ordering::Relaxed);
        }
        scaled
    }

    fn scale_delta(load: &mut LoadWeight, delta: u64) -> u64 {
        if unlikely(load.weight != LoadWeight::NICE_0_LOAD) {
            return load.calculate_delta(delta, LoadWeight::NICE_0_LOAD);
        };

        delta
    }

    /// Borrow the starting entity from its owner. Upgrade each parent
    /// only after the visitor chooses to continue under the runqueue lock.
    pub(super) fn for_each_in_group(se: &Arc<Self>, mut visit: impl FnMut(&Arc<Self>) -> bool) {
        if !visit(se) {
            return;
        }
        let mut parent = se.parent();
        while let Some(entity) = parent {
            if !visit(&entity) {
                break;
            }
            parent = entity.parent();
        }
    }

    // Express this task's PELT load in the root queue's units. At each
    // level the group entity contributes only its share of the child load.
    pub(super) fn hierarchical_load(&self, key: QueueKey<'_>) -> usize {
        let mut load = self.avg.borrow().load_avg;
        let mut parent = self.parent();
        while let Some(group) = parent {
            let child = group.my_cfs_rq.as_ref().unwrap().read(key);
            load = (load as u128 * group.avg.borrow().load_avg as u128
                / (child.avg.load_avg as u128 + 1)) as usize;
            parent = group.parent();
        }
        load
    }

    pub fn runnable(&self) -> u64 {
        if self.is_task() {
            return self.on_rq() as u64;
        } else {
            self.runnable_weight.load(Ordering::Relaxed)
        }
    }

    fn propagate_entity_load_avg(
        &self,
        avg: &mut SchedulerAvg,
        key: QueueKey<'_>,
        parent: &mut CfsState,
    ) {
        let Some(child) = &self.my_cfs_rq else { return };
        let child = &mut *child.write(key);
        if child.propagate == 0 {
            return;
        }

        child.propagate = 0;
        parent.add_task_group_propagate(child.prop_runnable_sum);
        parent.update_task_group_util(avg, child);
        parent.update_task_group_runnable(avg, child);
        parent.update_task_group_load(avg, self.weight(), child);
    }

    /// 更新runnable_weight
    fn update_runnable(&self, key: QueueKey<'_>) {
        if let Some(child) = &self.my_cfs_rq {
            self.runnable_weight
                .store(child.read(key).h_nr_running, Ordering::Relaxed);
        }
    }

    /// 初始化实体运行均值
    pub fn init_entity_runnable_average(&self) {
        let mut avg = self.avg.borrow_mut();
        *avg = SchedulerAvg::default();

        if self.is_task() {
            avg.load_avg = LoadWeight::scale_load_down(self.weight()) as usize;
        }
    }
}

/// CFS的运行队列，这个队列需确保是percpu的
#[allow(dead_code)]
#[derive(Debug)]
pub struct CfsState {
    load: LoadWeight,

    /// 全局运行的调度实体计数器，用于负载均衡
    nr_running: u64,
    /// 针对特定 CPU 核心的任务计数器
    pub h_nr_running: u64,
    /// 运行时间
    exec_clock: u64,
    /// 最少虚拟运行时间
    min_vruntime: u64,
    /// remain runtime
    pub(crate) runtime_remaining: i64,
    pub(crate) runtime_enabled: bool,

    /// 按 vruntime 排序并维护子树最小 deadline 的 EEVDF timeline。
    pub(super) entities: FairTimeline,

    /// IDLE
    idle: usize,

    idle_nr_running: u64,

    pub idle_h_nr_running: u64,

    /// 当前运行的调度实体
    current: Weak<FairSchedEntity>,

    avg_load: i64,
    avg_vruntime: i64,

    pub avg: SchedulerAvg,

    /// 拥有此队列的taskgroup
    task_group: Weak<TaskGroup>,
    group_load: Option<Arc<super::fair_group::GroupLoad>>,
    tg_load_avg_contrib: u64,
    /// Empty while this queue's unique prepared node is owned by its rq list.
    pelt_node: Option<Box<PeltNode>>,
    /// Next pending group during an owner-locked bandwidth walk.
    throttle_next: Option<Arc<TaskGroup>>,

    pub throttled_clock: u64,
    pub throttled_clock_pelt: u64,
    pub throttled_clock_pelt_time: u64,
    pub throttled_pelt_idle: u64,

    pub throttled: bool,
    pub throttled_count: u64,

    pub propagate: isize,
    pub prop_runnable_sum: isize,
}

/// One runqueue decision includes the runnable current entity exactly once.
struct VruntimeSnapshot {
    base: u64,
    weighted: i64,
    load: i64,
}

impl VruntimeSnapshot {
    fn average(&self) -> u64 {
        let offset = if self.load > 0 {
            self.weighted.div_euclid(self.load)
        } else {
            self.weighted
        };
        self.base.wrapping_add(offset as u64)
    }

    fn eligible(&self, se: &FairSchedEntity) -> bool {
        self.weighted >= virtual_delta(se.vruntime(), self.base) * self.load
    }
}

pub type CfsRunQueue = QueueLocal<CfsState>;

impl CfsRunQueue {
    pub(crate) fn reweight(&self, rq: &LockedRunQueue<'_>, se: &Arc<FairSchedEntity>, weight: u64) {
        self.write(rq.key).reweight_entity(rq, se, weight);
    }
}

impl CfsState {
    pub fn new() -> Self {
        Self::try_new().expect("bootstrap CFS PELT preparation failed")
    }

    pub fn try_new() -> Result<Self, core::alloc::AllocError> {
        let pelt_node = PeltNode::try_new()?;
        Ok(Self {
            load: LoadWeight::default(),
            nr_running: 0,
            h_nr_running: 0,
            exec_clock: 0,
            min_vruntime: 1 << 20,
            entities: FairTimeline::default(),
            idle: 0,
            idle_nr_running: 0,
            idle_h_nr_running: 0,
            current: Weak::new(),
            avg_load: 0,
            avg_vruntime: 0,
            avg: SchedulerAvg::default(),

            task_group: Weak::new(),
            group_load: None,
            tg_load_avg_contrib: 0,
            pelt_node: Some(pelt_node),
            throttle_next: None,
            throttled_clock: 0,
            throttled_clock_pelt: 0,
            throttled_clock_pelt_time: 0,
            throttled_pelt_idle: 0,
            throttled: false,
            throttled_count: 0,
            propagate: 0,
            prop_runnable_sum: 0,
            runtime_remaining: 0,
            runtime_enabled: false,
        })
    }
}

impl CfsRunQueue {
    pub(super) fn take_pelt_node(self: &Arc<Self>, key: QueueKey<'_>) -> Option<Box<PeltNode>> {
        let mut node = self.write(key).pelt_node.take()?;
        node.queue = Arc::downgrade(self);
        Some(node)
    }
}

impl CfsState {
    pub(super) fn return_pelt_node(&mut self, mut node: Box<PeltNode>) {
        assert!(self.pelt_node.is_none(), "duplicate CFS PELT spare node");
        debug_assert!(node.next.is_none());
        // The caller pins this live queue; clearing its Weak cannot free the
        // queue's Arc control block under rq. A detached spare has no payload.
        node.queue = Weak::new();
        self.pelt_node = Some(node);
    }

    /// Number of runnable fair tasks on this runqueue, the currently running
    /// one included. Linux spells this `cfs_rq->nr_running`.
    ///
    /// This is the counter that tells a priority change whether there is any
    /// other fair task it could hand the CPU to; `h_nr_running` adds the
    /// children of a task group, which DragonOS does not implement.
    #[inline]
    pub fn nr_running(&self) -> u64 {
        self.nr_running
    }

    pub(crate) fn set_task_group(&mut self, group: &Arc<TaskGroup>) {
        self.task_group = Arc::downgrade(group);
        self.group_load = Some(group.load.clone());
    }

    fn pelt_is_decayed(&self) -> bool {
        self.nr_running == 0
            && self.load.weight == 0
            && self.avg.load_sum == 0
            && self.avg.load_avg == 0
            && self.avg.util_sum == 0
            && self.avg.util_avg == 0
            && self.avg.runnable_sum == 0
            && self.avg.runnable_avg == 0
    }

    fn update_task_group_load_avg(&mut self) {
        let Some(group) = &self.group_load else {
            return;
        };
        let load = self.avg.load_avg as u64;
        let old = self.tg_load_avg_contrib;
        if load.abs_diff(old) <= old / 64 {
            return;
        }
        if load >= old {
            group.load_avg.fetch_add(load - old, Ordering::Relaxed);
        } else {
            group.load_avg.fetch_sub(old - load, Ordering::Relaxed);
        }
        self.tg_load_avg_contrib = load;
    }

    fn group_shares(&self) -> u64 {
        let group = self.group_load.as_ref().expect("group entity has no load");
        let shares = group.shares.load(Ordering::Relaxed);
        let load = LoadWeight::scale_load_down(self.load.weight).max(self.avg.load_avg as u64);
        let total = group
            .load_avg
            .load(Ordering::Relaxed)
            .saturating_sub(self.tg_load_avg_contrib)
            .saturating_add(load);
        let local = if total != 0 {
            (shares as u128 * load as u128 / total as u128) as u64
        } else {
            shares
        };
        local.clamp(2, shares)
    }

    // The caller already has exclusive access to the parent queue. Only
    // borrow the child to compute shares before changing the parent timeline.
    fn update_cfs_group(&mut self, rq: &LockedRunQueue<'_>, se: &Arc<FairSchedEntity>) {
        let Some(child) = &se.my_cfs_rq else { return };
        if child.read(rq.key).throttled_count > 0 {
            return;
        }
        let shares = child.read(rq.key).group_shares();
        if unlikely(se.weight() != shares) {
            self.reweight_entity(rq, se, shares);
        }
    }

    pub(crate) fn refresh_group_entity(
        &mut self,
        rq: &LockedRunQueue<'_>,
        se: &Arc<FairSchedEntity>,
    ) {
        self.update_load_avg(rq, se, UpdateAvgFlags::UPDATE_TG);
        se.update_runnable(rq.key);
        self.update_cfs_group(rq, se);
    }

    pub(crate) fn set_group_idle(
        &mut self,
        rq: &LockedRunQueue<'_>,
        entity: &Arc<FairSchedEntity>,
        idle: bool,
    ) {
        self.idle = usize::from(idle);
        if entity.on_rq() {
            let parent = entity.cfs_rq();
            if idle {
                parent.write(rq.key).idle_nr_running += 1;
            } else {
                parent.write(rq.key).idle_nr_running -= 1;
            }
        }
        let delta = self.h_nr_running - self.idle_h_nr_running;
        FairSchedEntity::for_each_in_group(entity, |se| {
            if !se.on_rq() {
                return false;
            }
            let binding = se.cfs_rq();
            let parent = &mut *binding.write(rq.key);
            if idle {
                parent.idle_h_nr_running += delta;
            } else {
                parent.idle_h_nr_running -= delta;
            }
            !parent.is_idle()
        });
    }
}

impl CfsRunQueue {
    pub(super) fn retire_group(
        self: &Arc<Self>,
        rq: &mut LockedRunQueue<'_>,
        entity: &Arc<FairSchedEntity>,
    ) {
        // Membership can disappear before the exiting task's terminal dequeue.
        // Its stable css reference keeps this queue alive until task_dead_fair.
        if self.read(rq.key).h_nr_running != 0 || entity.on_rq() {
            return;
        }
        if entity.avg.borrow().last_update_time != 0 {
            let parent = entity.cfs_rq();
            {
                let parent = &mut *parent.write(rq.key);
                parent.update_load_avg(rq, entity, UpdateAvgFlags::empty());
                parent.detach_entity_load_avg(entity, &mut entity.avg.borrow_mut());
            }
            entity.avg.borrow_mut().last_update_time = 0;
            let mut next = entity.parent();
            while let Some(se) = next {
                se.cfs_rq().write(rq.key).refresh_group_entity(rq, &se);
                next = se.parent();
            }
        }
        // Updating the parent can propagate back into this child. Borrow
        // it exclusively only after the entire ancestor walk has finished.
        let leaf = &mut *self.write(rq.key);
        if let Some(group) = &leaf.group_load {
            group
                .load_avg
                .fetch_sub(leaf.tg_load_avg_contrib, Ordering::Relaxed);
        }
        leaf.tg_load_avg_contrib = 0;
        if leaf.pelt_node.is_none() {
            let node = rq
                .state
                .cfs_pelt_queues
                .remove(Arc::as_ptr(self))
                .expect("listed CFS queue missing PELT node");
            leaf.return_pelt_node(node);
        }
    }
}

impl CfsState {
    #[inline]
    pub fn is_idle(&self) -> bool {
        self.idle > 0
    }

    #[inline]
    pub fn current(&self) -> Option<Arc<FairSchedEntity>> {
        self.current.upgrade()
    }

    #[inline]
    pub fn set_current(&mut self, curr: Weak<FairSchedEntity>) {
        self.current = curr
    }

    pub fn task_group(&self) -> Arc<TaskGroup> {
        self.task_group.upgrade().unwrap()
    }

    pub(crate) fn task_group_optional(&self) -> Option<Arc<TaskGroup>> {
        self.task_group.upgrade()
    }
}
impl CfsRunQueue {
    /// A failed last-credit check removes the group from its parent.
    /// Keep only the queue handle across propagation back into this child.
    fn throttle_bandwidth(
        self: &Arc<Self>,
        rq: &mut LockedRunQueue<'_>,
        group: &Arc<TaskGroup>,
    ) -> bool {
        let cpu = rq.cpu();
        let now = crate::time::deadline::now_ns();
        if !group
            .bandwidth
            .try_throttle(cpu, &mut self.write(rq.key).runtime_remaining, now)
        {
            return false;
        }
        self.write(rq.key).throttled = true;
        rq.resched_current();
        group.walk_throttle_tree(rq, |descendant, leaf| {
            if leaf.throttled_count == 0 {
                leaf.throttled_clock_pelt = rq.rq_clock_pelt();
                if leaf.nr_running != 0 {
                    descendant.bandwidth.freeze_local(cpu, now);
                }
            }
            leaf.throttled_count += 1;
        });

        let tasks = self.read(rq.key).h_nr_running;
        let mut idle_tasks = self.read(rq.key).idle_h_nr_running;
        let mut cursor = Some(group.entity(cpu));
        while let Some(entity) = cursor {
            if !entity.on_rq() {
                return true;
            }
            let parent = entity.cfs_rq();
            let parent = &mut *parent.write(rq.key);
            parent.dequeue_entity(rq, &entity, DequeueFlag::DEQUEUE_SLEEP);
            if entity
                .my_cfs_rq
                .as_ref()
                .is_some_and(|leaf| leaf.read(rq.key).is_idle())
            {
                idle_tasks = tasks;
            }
            parent.h_nr_running -= tasks;
            parent.idle_h_nr_running -= idle_tasks;
            cursor = entity.parent();
            if parent.load.weight != 0 {
                break;
            }
        }
        while let Some(entity) = cursor {
            if !entity.on_rq() {
                return true;
            }
            let parent = entity.cfs_rq();
            let parent = &mut *parent.write(rq.key);
            parent.refresh_group_entity(rq, &entity);
            if entity
                .my_cfs_rq
                .as_ref()
                .is_some_and(|leaf| leaf.read(rq.key).is_idle())
            {
                idle_tasks = tasks;
            }
            parent.h_nr_running -= tasks;
            parent.idle_h_nr_running -= idle_tasks;
            cursor = entity.parent();
        }
        rq.sub_nr_running(tasks as usize);
        true
    }

    /// Restore a refilled group's representation, stopping at throttled parents.
    pub(crate) fn unthrottle_bandwidth(self: &Arc<Self>, rq: &mut LockedRunQueue<'_>) {
        if !self.read(rq.key).throttled {
            return;
        }
        let Some(group) = self.read(rq.key).task_group_optional() else {
            return;
        };
        let cpu = rq.cpu();
        let now = crate::time::deadline::now_ns();
        self.write(rq.key).throttled = false;
        group.bandwidth.mark_unthrottled(cpu, now);
        group.walk_throttle_tree(rq, |descendant, leaf| {
            assert!(
                leaf.throttled_count != 0,
                "CFS inherited throttle underflow"
            );
            leaf.throttled_count -= 1;
            if leaf.throttled_count == 0 {
                leaf.throttled_clock_pelt_time +=
                    rq.rq_clock_pelt().saturating_sub(leaf.throttled_clock_pelt);
                descendant.bandwidth.thaw_local(cpu, now);
            }
        });
        if self.read(rq.key).load.weight == 0 {
            return;
        }
        let tasks = self.read(rq.key).h_nr_running;
        let mut idle_tasks = self.read(rq.key).idle_h_nr_running;
        let mut cursor = Some(group.entity(cpu));
        while let Some(entity) = &cursor {
            if entity.on_rq() {
                break;
            }
            let parent = entity.cfs_rq();
            rq.register_cfs_pelt_queue(&parent);
            let parent = &mut *parent.write(rq.key);
            parent.enqueue_entity(rq, entity, EnqueueFlag::ENQUEUE_WAKEUP);
            if entity
                .my_cfs_rq
                .as_ref()
                .is_some_and(|leaf| leaf.read(rq.key).is_idle())
            {
                idle_tasks = tasks;
            }
            parent.h_nr_running += tasks;
            parent.idle_h_nr_running += idle_tasks;
            if parent.throttled {
                return;
            }
            cursor = entity.parent();
        }
        while let Some(entity) = cursor {
            let parent = entity.cfs_rq();
            let parent = &mut *parent.write(rq.key);
            parent.refresh_group_entity(rq, &entity);
            if entity
                .my_cfs_rq
                .as_ref()
                .is_some_and(|leaf| leaf.read(rq.key).is_idle())
            {
                idle_tasks = tasks;
            }
            parent.h_nr_running += tasks;
            parent.idle_h_nr_running += idle_tasks;
            if parent.throttled {
                return;
            }
            cursor = entity.parent();
        }
        rq.add_nr_running(tasks as usize);
        rq.resched_current();
    }
}
impl CfsState {
    #[allow(dead_code)]
    #[inline]
    pub const fn bandwidth_used() -> bool {
        false
    }

    pub fn check_preempt_tick(&mut self, rq: &LockedRunQueue<'_>, curr: &Arc<FairSchedEntity>) {
        let delta_exec = curr.current_slice_runtime();

        if delta_exec < SYSCTL_SHCED_MIN_GRANULARITY.load(Ordering::SeqCst) {
            return;
        }

        if self.nr_running <= 1 {
            // A lone task still needs a bounded rseq abort. Publish it
            // directly without scheduling the same task back in. A sibling
            // group may be runnable even when this leaf has no competition.
            if curr.is_task() {
                let task = curr.pcb();
                if rq.nr_running() == 1 {
                    crate::process::rseq::Rseq::on_preempt(&task);
                } else if task.rseq_state().is_registered() {
                    rq.resched_current();
                }
            }
            return;
        }

        let Some(next) = self.pick_eevdf_entity(Some(curr)) else {
            return;
        };

        if !Arc::ptr_eq(next, curr) {
            rq.resched_current();
        }
    }

    /// 处理调度实体的时间片到期事件
    pub fn entity_tick(
        &mut self,
        rq: &LockedRunQueue<'_>,
        curr: &Arc<FairSchedEntity>,
        queued: bool,
    ) {
        // 更新当前调度实体的运行时间统计信息
        self.update_current(rq);

        self.update_load_avg(rq, curr, UpdateAvgFlags::UPDATE_TG);

        // 更新组调度相关
        self.update_cfs_group(rq, curr);

        if queued {
            rq.resched_current();
            return;
        }

        self.check_preempt_tick(rq, curr);
    }

    /// 更新当前调度实体的运行时间统计信息
    pub fn update_current(&mut self, rq: &LockedRunQueue<'_>) {
        self.account_current(rq, self.current().as_ref());
    }

    // Keep the owner local to one operation under the rq lock. The identity
    // stays fixed, but the entity's weight, position and on-rq state can change.
    fn account_current(&mut self, rq: &LockedRunQueue<'_>, curr: Option<&Arc<FairSchedEntity>>) {
        if let Some(delta) = self.commit_execution(rq, curr) {
            self.account_cfs_rq_runtime(rq, delta);
        }
    }

    /// Close the old execution interval before installing new local credit.
    /// The group pool has already been replaced, so this interval must not
    /// request a grant from it. CPU usage and virtual time still advance.
    pub(super) fn reset_bandwidth(&mut self, rq: &LockedRunQueue<'_>, enabled: bool) {
        self.commit_execution(rq, self.current().as_ref());
        self.runtime_enabled = enabled;
        self.runtime_remaining = 0;
    }

    fn commit_execution(
        &mut self,
        rq: &LockedRunQueue<'_>,
        curr: Option<&Arc<FairSchedEntity>>,
    ) -> Option<u64> {
        let curr = curr?;
        let now = rq.clock_task();
        let start = curr.exec_start();
        if unlikely(now <= start) {
            return None;
        }

        let delta_exec = now - start;
        let entity = curr;
        entity.charge_runtime(now, delta_exec);
        if entity.is_task() {
            let task = entity.pcb();
            task.add_sum_exec_runtime(delta_exec);
            task.account_cgroup_runtime(delta_exec);
        }

        let next = entity
            .vruntime()
            .wrapping_add(entity.calculate_delta_fair(delta_exec));
        entity.vruntime.store(next, Ordering::Relaxed);
        self.update_deadline(rq, curr);
        self.update_min_vruntime_with_current(Some(curr));
        Some(delta_exec)
    }

    /// 计算当前cfs队列的运行时间是否到期
    fn account_cfs_rq_runtime(&mut self, rq: &LockedRunQueue<'_>, delta_exec: u64) {
        if !self.runtime_enabled {
            return;
        }
        self.runtime_remaining = self
            .runtime_remaining
            .saturating_sub(delta_exec.min(i64::MAX as u64) as i64);
        if self.throttled {
            return;
        }
        if self.runtime_remaining <= 0
            && !self
                .task_group()
                .bandwidth
                .assign_slice(&mut self.runtime_remaining)
        {
            if self.current().is_some() {
                rq.resched_current();
            }
            return;
        }
        self.check_short_grant(rq);
    }

    #[inline]
    fn check_short_grant(&self, rq: &LockedRunQueue<'_>) {
        if self.runtime_enabled {
            crate::time::deadline::check_runtime_after(
                rq.cpu(),
                self.runtime_remaining,
                rq.clock_task(),
            );
        }
    }
}
impl CfsRunQueue {
    fn check_runtime(self: &Arc<Self>, rq: &mut LockedRunQueue<'_>) -> bool {
        let group = {
            let mut state = self.write(rq.key);
            debug_assert!(state.needs_runtime_check());
            if state.throttled {
                return false;
            }
            let group = state.task_group();
            if group.bandwidth.assign_slice(&mut state.runtime_remaining) {
                state.check_short_grant(rq);
                return true;
            }
            group
        };
        !self.throttle_bandwidth(rq, &group)
    }
}
impl CfsState {
    #[inline]
    fn needs_runtime_check(&self) -> bool {
        self.runtime_enabled && (self.throttled || self.runtime_remaining <= 0)
    }

    /// 计算deadline，如果vruntime到期会重调度
    pub fn update_deadline(&mut self, rq: &LockedRunQueue<'_>, se: &Arc<FairSchedEntity>) {
        if virtual_delta(se.vruntime(), se.deadline()) < 0 {
            return;
        }

        let slice = SYSCTL_SHCED_BASE_SLICE.load(Ordering::SeqCst);
        let deadline = se.vruntime().wrapping_add(se.calculate_delta_fair(slice));
        se.slice.store(slice, Ordering::Relaxed);
        se.deadline.store(deadline, Ordering::Relaxed);

        if self.nr_running > 1 {
            rq.resched_current();
        }
    }

    /// ## 更新最小虚拟运行时间
    pub fn update_min_vruntime(&mut self) {
        self.update_min_vruntime_with_current(self.current().as_deref());
    }

    fn update_min_vruntime_with_current(&mut self, curr: Option<&FairSchedEntity>) {
        let running = curr.filter(|se| se.on_rq()).map(|se| se.vruntime());
        let queued = self.entities.first_vruntime();
        if let Some(vruntime) =
            running
                .into_iter()
                .chain(queued)
                .reduce(|a, b| if virtual_delta(a, b) < 0 { a } else { b })
        {
            self.min_vruntime = self.__update_min_vruntime(vruntime);
        }
    }

    fn __update_min_vruntime(&mut self, vruntime: u64) -> u64 {
        let mut min_vruntime = self.min_vruntime;

        let delta = virtual_delta(vruntime, min_vruntime);
        if delta > 0 {
            self.avg_vruntime -= self.avg_load * delta;
            min_vruntime = vruntime;
        }

        return min_vruntime;
    }

    /// The caller keeps the entity alive and the weak reference retains
    /// its allocation. Comparing identities needs no temporary owner.
    pub fn is_curr(&self, se: &FairSchedEntity) -> bool {
        core::ptr::eq(self.current.as_ptr(), se)
    }

    pub fn reweight_entity(
        &mut self,
        rq: &LockedRunQueue<'_>,
        se: &Arc<FairSchedEntity>,
        weight: u64,
    ) {
        // 判断是否为当前任务
        let is_curr = self.is_curr(se);
        let curr = self.current();
        let mut avruntime = 0;

        // 如果se在队列中
        if se.on_rq() {
            // 如果是当前任务
            self.account_current(rq, curr.as_ref());
            avruntime = self.snapshot_with_current(curr.as_ref()).average();
            if !is_curr {
                // 否则，出队
                self.inner_dequeue_entity(se);
            }

            // 减去该权重
            self.load.update_load_sub(se.weight());
        }

        let mut avg = se.avg.borrow_mut();
        self.dequeue_load_avg(se, &avg);

        if !se.on_rq() {
            se.rescale_lag(weight);
        } else {
            self.reweight_eevdf(se, avruntime, weight);
        }
        se.set_weight_and_update_avg(weight, &mut avg);
        self.enqueue_load_avg(se, &avg);
        drop(avg);

        if se.on_rq() {
            self.load.update_load_add(se.weight());
            if !is_curr {
                self.inner_enqueue_entity(se);
            }

            self.update_min_vruntime_with_current(curr.as_deref());
        }
    }

    /// 用于重新计算调度实体（sched_entity）的权重（weight）和虚拟运行时间（vruntime）
    fn reweight_eevdf(&mut self, se: &Arc<FairSchedEntity>, avg_vruntime: u64, weight: u64) {
        let old_weight = se.weight();
        let mut vlag;
        if avg_vruntime != se.vruntime() {
            vlag = virtual_delta(avg_vruntime, se.vruntime());
            vlag = vlag * old_weight as i64 / weight as i64;
            se.vruntime
                .store(avg_vruntime.wrapping_sub(vlag as u64), Ordering::Relaxed);
        }

        let mut vslice = virtual_delta(se.deadline(), avg_vruntime);
        vslice = vslice * old_weight as i64 / weight as i64;
        se.deadline
            .store(avg_vruntime.wrapping_add(vslice as u64), Ordering::Relaxed);
    }

    fn vruntime_snapshot(&self) -> VruntimeSnapshot {
        self.snapshot_with_current(self.current().as_ref())
    }

    fn snapshot_with_current(&self, curr: Option<&Arc<FairSchedEntity>>) -> VruntimeSnapshot {
        let mut avg = self.avg_vruntime;
        let mut load = self.avg_load;

        if let Some(curr) = curr {
            if curr.on_rq() {
                let weight = LoadWeight::scale_load_down(curr.weight());
                avg += self.entity_key(curr) * weight as i64;
                load += weight as i64;
            }
        }

        VruntimeSnapshot {
            base: self.min_vruntime,
            weighted: avg,
            load,
        }
    }

    #[inline]
    pub fn entity_key(&self, se: &Arc<FairSchedEntity>) -> i64 {
        return virtual_delta(se.vruntime(), self.min_vruntime);
    }

    pub fn avg_vruntime_add(&mut self, se: &Arc<FairSchedEntity>) {
        let weight = LoadWeight::scale_load_down(se.weight());

        let key = self.entity_key(se);

        let avg_vruntime = self.avg_vruntime + key * weight as i64;

        self.avg_vruntime = avg_vruntime;
        self.avg_load += weight as i64;
    }

    pub fn avg_vruntime_sub(&mut self, se: &Arc<FairSchedEntity>) {
        let weight = LoadWeight::scale_load_down(se.weight());

        let key = self.entity_key(se);

        let avg_vruntime = self.avg_vruntime - key * weight as i64;

        self.avg_vruntime = avg_vruntime;
        self.avg_load -= weight as i64;
    }

    /// 为调度实体计算初始vruntime等信息
    fn place_entity(&self, se: &FairSchedEntity, flags: EnqueueFlag) {
        self.place_with_current(se, flags, self.current().as_ref());
    }

    fn place_with_current(
        &self,
        se: &FairSchedEntity,
        flags: EnqueueFlag,
        curr: Option<&Arc<FairSchedEntity>>,
    ) {
        let snapshot = self.snapshot_with_current(curr);
        let vruntime = snapshot.average();
        let mut lag = 0;

        let slice = SYSCTL_SHCED_BASE_SLICE.load(Ordering::SeqCst);
        // Scaling can populate the reciprocal cache. Keep that scratch write
        // local while placing an entity through a shared handle.
        let mut load_weight = LoadWeight {
            weight: se.weight(),
            inv_weight: se.inv_weight.load(Ordering::Relaxed),
        };
        let mut vslice = FairSchedEntity::scale_delta(&mut load_weight, slice);

        if SCHED_FEATURES.contains(SchedFeature::PLACE_LAG) && self.nr_running > 0 {
            lag = se.vlag.load(Ordering::Relaxed);

            let mut load = snapshot.load;

            lag *= load + LoadWeight::scale_load_down(se.weight()) as i64;

            if load == 0 {
                load = 1;
            }

            lag /= load;
        }

        let start = vruntime.wrapping_sub(lag as u64);

        if SCHED_FEATURES.contains(SchedFeature::PLACE_DEADLINE_INITIAL)
            && flags.contains(EnqueueFlag::ENQUEUE_INITIAL)
        {
            vslice /= 2;
        }

        se.slice.store(slice, Ordering::Relaxed);
        se.set_position(start, start.wrapping_add(vslice));
    }

    /// 更新负载均值
    fn update_load_avg(
        &mut self,
        rq: &LockedRunQueue<'_>,
        se: &Arc<FairSchedEntity>,
        flags: UpdateAvgFlags,
    ) {
        self.update_load_avg_at(
            rq.key,
            se,
            flags,
            self.pelt_clock_with(|| rq.rq_clock_pelt()),
        );
    }

    fn update_load_avg_at(
        &mut self,
        key: QueueKey<'_>,
        se: &Arc<FairSchedEntity>,
        flags: UpdateAvgFlags,
        now: u64,
    ) {
        let mut avg = se.avg.borrow_mut();
        if avg.last_update_time > 0 && !flags.contains(UpdateAvgFlags::SKIP_AGE_LOAD) {
            se.update_load_avg(&mut avg, self, now);
        }

        self.update_self_load_avg(now);
        se.propagate_entity_load_avg(&mut avg, key, self);

        if avg.last_update_time == 0 && flags.contains(UpdateAvgFlags::DO_ATTACH) {
            self.attach_entity_load_avg(se, &mut avg);
        } else if flags.contains(UpdateAvgFlags::DO_DETACH) {
            self.detach_entity_load_avg(se, &mut avg);
        }
        if flags.contains(UpdateAvgFlags::UPDATE_TG) {
            self.update_task_group_load_avg();
        }
    }

    /// Attach an entity's PELT contribution to this CFS runqueue.
    ///
    /// The CFS rq average must be current before this method is called.
    fn attach_entity_load_avg(&mut self, se: &Arc<FairSchedEntity>, avg: &mut SchedulerAvg) {
        debug_assert!(self.pelt_node.is_none());
        let divider = self.avg.get_pelt_divider();
        let scaled_weight = LoadWeight::scale_load_down(se.weight());

        avg.last_update_time = self.avg.last_update_time;
        avg.period_contrib = self.avg.period_contrib;
        avg.util_sum = (avg.util_avg * divider) as u64;
        avg.runnable_sum = (avg.runnable_avg * divider) as u64;
        avg.load_sum = (avg.load_avg * divider) as u64;
        avg.load_sum = if scaled_weight < avg.load_sum {
            avg.load_sum / scaled_weight
        } else {
            1
        };

        self.enqueue_load_avg(se, avg);
        self.avg.util_avg += avg.util_avg;
        self.avg.util_sum += avg.util_sum;
        self.avg.runnable_avg += avg.runnable_avg;
        self.avg.runnable_sum += avg.runnable_sum;
        self.propagate = 1;
        self.prop_runnable_sum += avg.load_sum as isize;
    }

    /// 将实体的负载均值与对应cfs分离
    fn detach_entity_load_avg(&mut self, se: &Arc<FairSchedEntity>, avg: &mut SchedulerAvg) {
        self.dequeue_load_avg(se, avg);

        sub_positive(&mut self.avg.util_avg, avg.util_avg);
        self.avg.util_sum = self.avg.util_sum.saturating_sub(avg.util_sum);
        self.avg.util_sum = self
            .avg
            .util_sum
            .max((self.avg.util_avg * PELT_MIN_DIVIDER) as u64);

        sub_positive(&mut self.avg.runnable_avg, avg.runnable_avg);
        self.avg.runnable_sum = self.avg.runnable_sum.saturating_sub(avg.runnable_sum);
        self.avg.runnable_sum = self
            .avg
            .runnable_sum
            .max((self.avg.runnable_avg * PELT_MIN_DIVIDER) as u64);

        self.propagate = 1;
        self.prop_runnable_sum -= avg.load_sum as isize;
    }

    // Migration and exit detach contributions synchronously under the
    // source rq lock, so there is no deferred removal list to drain.
    fn update_self_load_avg(&mut self, now: u64) -> u32 {
        let decayed = self.avg.update_load_sum(
            now,
            LoadWeight::scale_load_down(self.load.weight),
            self.h_nr_running,
            (self.current.strong_count() != 0) as u32,
        );
        if decayed {
            self.avg.update_load_avg(1);
        }
        decayed as u32
    }

    fn add_task_group_propagate(&mut self, runnable_sum: isize) {
        self.propagate = 1;
        self.prop_runnable_sum += runnable_sum;
    }

    /// 将实体加入队列
    fn enqueue_entity(
        &mut self,
        rq: &LockedRunQueue<'_>,
        se: &Arc<FairSchedEntity>,
        flags: EnqueueFlag,
    ) {
        #[cfg(any(debug_assertions, feature = "fifo_demo"))]
        if flags.contains(EnqueueFlag::ENQUEUE_MIGRATED) {
            assert_eq!(
                se.avg.borrow().last_update_time,
                0,
                "a migrated Fair entity must be detached before destination enqueue"
            );
        }

        let is_curr = self.is_curr(se);

        let curr = self.current();
        if is_curr {
            self.place_with_current(se, flags, curr.as_ref());
        }

        self.account_current(rq, curr.as_ref());

        self.update_load_avg(
            rq,
            se,
            UpdateAvgFlags::UPDATE_TG | UpdateAvgFlags::DO_ATTACH,
        );

        se.update_runnable(rq.key);

        self.update_cfs_group(rq, se);

        if !is_curr {
            self.place_with_current(se, flags, curr.as_ref());
        }

        self.account_entity_enqueue(rq, se);

        if flags.contains(EnqueueFlag::ENQUEUE_MIGRATED) {
            se.set_exec_start(0);
        }

        if !is_curr {
            self.inner_enqueue_entity(se);
        }

        se.queued.store(true, Ordering::Relaxed);

        if self.nr_running == 1 {
            // 只有上面加入的
            // TODO: throttle
        }
    }

    pub fn dequeue_entity(
        &mut self,
        rq: &LockedRunQueue<'_>,
        se: &Arc<FairSchedEntity>,
        flags: DequeueFlag,
    ) {
        let mut action = UpdateAvgFlags::UPDATE_TG;

        if se.is_task() && se.pcb().sched_info().on_rq() == OnRq::Migrating {
            action |= UpdateAvgFlags::DO_DETACH;
        }

        let is_curr = self.is_curr(se);
        let other = if is_curr { None } else { self.current() };
        let curr = if is_curr { Some(se) } else { other.as_ref() };
        self.account_current(rq, curr);
        self.update_load_avg(rq, se, action);
        se.update_runnable(rq.key);

        self.update_entity_lag(se, curr);
        if !is_curr {
            self.inner_dequeue_entity(se);
        }

        se.queued.store(false, Ordering::Relaxed);

        self.account_entity_dequeue(rq, se);

        // return_cfs_rq_runtime

        self.update_cfs_group(rq, se);

        if flags & (DequeueFlag::DEQUEUE_SAVE | DequeueFlag::DEQUEUE_MOVE)
            != DequeueFlag::DEQUEUE_SAVE
        {
            // The removed current no longer contributes to the floor.
            self.update_min_vruntime_with_current(other.as_deref());
        }

        if self.nr_running == 0 {
            self.update_idle_clock_pelt()
        }
    }
}
impl CfsRunQueue {
    fn put_prev_entity(self: &Arc<Self>, rq: &mut LockedRunQueue<'_>, prev: &Arc<FairSchedEntity>) {
        let mut queue = self.write(rq.key);
        if prev.on_rq() {
            queue.update_current(rq);
        }

        // The slow path can revisit this leaf via its parent.
        if queue.needs_runtime_check() {
            drop(queue);
            self.check_runtime(rq);
            queue = self.write(rq.key);
        }
        if prev.on_rq() {
            queue.inner_enqueue_entity(prev);
        }
        queue.set_current(Weak::default());
    }
}
impl CfsState {
    /// 将下一个运行的task设置为current
    pub fn set_next_entity(&mut self, rq: &LockedRunQueue<'_>, se: &Arc<FairSchedEntity>) {
        if se.on_rq() {
            self.inner_dequeue_entity(se);
            self.update_load_avg(rq, se, UpdateAvgFlags::UPDATE_TG);
            // Match Linux EEVDF: stash the picked deadline in vlag so
            // RUN_TO_PARITY can keep the selected entity running until it
            // becomes ineligible or receives a new slice.
            se.vlag.store(se.deadline() as i64, Ordering::Relaxed);
        }

        self.check_short_grant(rq);
        se.set_exec_start(rq.clock_task());
        self.set_current(Arc::downgrade(se));

        se.prev_sum_exec_runtime.store(
            se.sum_exec_runtime.load(Ordering::Relaxed),
            Ordering::Relaxed,
        );
    }

    fn update_idle_clock_pelt(&mut self) {
        let throttled = if unlikely(self.throttled_count > 0) {
            u64::MAX
        } else {
            self.throttled_clock_pelt_time
        };

        self.throttled_pelt_idle = throttled;
    }

    fn update_entity_lag(
        &mut self,
        se: &Arc<FairSchedEntity>,
        curr: Option<&Arc<FairSchedEntity>>,
    ) {
        let lag = virtual_delta(self.snapshot_with_current(curr).average(), se.vruntime());

        let limit = se
            .calculate_delta_fair((TICK_NESC as u64).max(2 * se.slice.load(Ordering::Relaxed)))
            as i64;

        se.vlag.store(lag.clamp(-limit, limit), Ordering::Relaxed);
    }

    fn account_entity_enqueue(&mut self, rq: &LockedRunQueue<'_>, se: &Arc<FairSchedEntity>) {
        debug_assert!(self.pelt_node.is_none());
        self.load.update_load_add(se.weight());

        // FairTimeline owns queued entities. Do not add a second owning task
        // list here: unlike Linux's SMP/NUMA list, it has no consumer in DragonOS.
        self.nr_running += 1;
        if self.nr_running == 1 && self.throttled_count != 0 {
            if let Some(group) = self.task_group_optional() {
                group
                    .bandwidth
                    .freeze_local(rq.cpu(), crate::time::deadline::now_ns());
            }
        }
        if se.is_idle(rq.key) {
            self.idle_nr_running += 1;
        }
    }

    fn account_entity_dequeue(&mut self, rq: &LockedRunQueue<'_>, se: &Arc<FairSchedEntity>) {
        self.load.update_load_sub(se.weight());

        self.nr_running -= 1;
        if self.nr_running == 0 && self.runtime_enabled {
            self.task_group()
                .bandwidth
                .return_slack(&mut self.runtime_remaining);
        }
        if self.nr_running == 0 && self.throttled_count != 0 {
            if let Some(group) = self.task_group_optional() {
                group
                    .bandwidth
                    .thaw_local(rq.cpu(), crate::time::deadline::now_ns());
            }
        }
        debug_assert!(
            self.nr_running < i64::MAX as u64,
            "cfs_rq nr_running underflow"
        );
        if se.is_idle(rq.key) {
            self.idle_nr_running -= 1;
        }
    }

    pub fn inner_enqueue_entity(&mut self, se: &Arc<FairSchedEntity>) {
        self.avg_vruntime_add(se);
        self.entities.insert(se.clone());
    }

    fn inner_dequeue_entity(&mut self, se: &Arc<FairSchedEntity>) {
        if self.entities.remove(se).is_none() {
            panic!("dequeue entity that is not present in CFS timeline");
        }
        self.avg_vruntime_sub(se);
    }

    fn enqueue_load_avg(&mut self, se: &FairSchedEntity, avg: &SchedulerAvg) {
        self.avg.load_avg += avg.load_avg;
        self.avg.load_sum += LoadWeight::scale_load_down(se.weight()) * avg.load_sum;
    }

    pub fn dequeue_load_avg(&mut self, se: &Arc<FairSchedEntity>, avg: &SchedulerAvg) {
        if self.avg.load_avg > avg.load_avg {
            self.avg.load_avg -= avg.load_avg;
        } else {
            self.avg.load_avg = 0;
        };

        let se_load = LoadWeight::scale_load_down(se.weight()) * avg.load_sum;

        if self.avg.load_sum > se_load {
            self.avg.load_sum -= se_load;
        } else {
            self.avg.load_sum = 0;
        }

        self.avg.load_sum = self
            .avg
            .load_sum
            .max((self.avg.load_avg * PELT_MIN_DIVIDER) as u64)
    }

    fn update_task_group_util(&mut self, avg: &mut SchedulerAvg, gcfs_rq: &CfsState) {
        let mut delta_sum = gcfs_rq.avg.util_avg as isize - avg.util_avg as isize;
        let delta_avg = delta_sum;

        if delta_avg == 0 {
            return;
        }

        let divider = self.avg.get_pelt_divider();

        avg.util_avg = gcfs_rq.avg.util_avg;
        let new_sum = avg.util_avg * divider;
        delta_sum = new_sum as isize - avg.util_sum as isize;

        avg.util_sum = new_sum as u64;

        self.avg.util_avg = add_signed(self.avg.util_avg as u64, delta_avg) as usize;
        self.avg.util_sum = add_signed(self.avg.util_sum, delta_sum);

        self.avg.util_sum = self
            .avg
            .util_sum
            .max((self.avg.util_avg * PELT_MIN_DIVIDER) as u64);
    }

    fn update_task_group_runnable(&mut self, avg: &mut SchedulerAvg, gcfs_rq: &CfsState) {
        let mut delta_sum = gcfs_rq.avg.runnable_avg as isize - avg.runnable_avg as isize;
        let delta_avg = delta_sum;

        if delta_avg == 0 {
            return;
        }

        let divider = self.avg.get_pelt_divider();

        avg.runnable_avg = gcfs_rq.avg.runnable_avg;
        let new_sum = avg.runnable_avg as u64 * divider as u64;
        delta_sum = new_sum as isize - avg.runnable_sum as isize;

        avg.runnable_sum = new_sum;

        self.avg.runnable_avg = add_signed(self.avg.runnable_avg as u64, delta_avg) as usize;
        self.avg.runnable_sum = add_signed(self.avg.runnable_sum, delta_sum);

        self.avg.runnable_sum = self
            .avg
            .runnable_sum
            .max((self.avg.runnable_avg * PELT_MIN_DIVIDER) as u64);
    }

    fn update_task_group_load(
        &mut self,
        avg: &mut SchedulerAvg,
        weight: u64,
        gcfs_rq: &mut CfsState,
    ) {
        let mut runnable_sum = gcfs_rq.prop_runnable_sum;

        let mut load_sum = 0;

        if runnable_sum == 0 {
            return;
        }

        gcfs_rq.prop_runnable_sum = 0;

        let divider = self.avg.get_pelt_divider();

        if runnable_sum >= 0 {
            runnable_sum += avg.load_sum as isize;
            runnable_sum = runnable_sum.min(divider as isize);
        } else {
            if LoadWeight::scale_load_down(gcfs_rq.load.weight) > 0 {
                load_sum = gcfs_rq.avg.load_sum / LoadWeight::scale_load_down(gcfs_rq.load.weight);
            }

            runnable_sum = avg.load_sum.min(load_sum) as isize;
        }

        let running_sum = avg.util_sum as isize >> SCHED_CAPACITY_SHIFT;
        runnable_sum = runnable_sum.max(running_sum);

        load_sum = LoadWeight::scale_load_down(weight) * runnable_sum as u64;
        let load_avg = load_sum / divider as u64;

        let delta_avg = load_avg as isize - avg.load_avg as isize;
        if delta_avg == 0 {
            return;
        }

        let delta_sum = load_sum as isize
            - LoadWeight::scale_load_down(weight) as isize * avg.load_sum as isize;

        avg.load_sum = runnable_sum as u64;
        avg.load_avg = load_avg as usize;

        self.avg.load_avg = add_signed(self.avg.load_avg as u64, delta_avg) as usize;
        self.avg.load_sum = add_signed(self.avg.load_sum, delta_sum);

        self.avg.load_sum = self
            .avg
            .load_sum
            .max((self.avg.load_avg * PELT_MIN_DIVIDER) as u64);
    }

    fn pick_eevdf_entity<'a>(
        &'a self,
        curr: Option<&'a Arc<FairSchedEntity>>,
    ) -> Option<&'a Arc<FairSchedEntity>> {
        let snapshot = self.vruntime_snapshot();
        if SCHED_FEATURES.contains(SchedFeature::RUN_TO_PARITY) {
            if let Some(curr) = curr.filter(|se| se.on_rq() && snapshot.eligible(se)) {
                if curr.vlag.load(Ordering::Relaxed) == curr.deadline() as i64 {
                    return Some(curr);
                }
            }
        }

        self.entities
            .pick_eevdf(curr.filter(|se| se.on_rq()), |se| snapshot.eligible(se))
    }

    fn pick_next_entity_with_curr<'a>(
        &'a self,
        curr: Option<&'a Arc<FairSchedEntity>>,
    ) -> Option<&'a Arc<FairSchedEntity>> {
        // Only selection has a leftmost fallback. Preemption still requires
        // eligibility even when the timeline has a single candidate.
        let curr = curr.filter(|se| se.on_rq());
        if self.entities.is_empty() {
            return curr;
        }
        if curr.is_none() {
            if let Some(only) = self.entities.single_entity() {
                return Some(only);
            }
        }
        self.pick_eevdf_entity(curr)
            .or_else(|| self.entities.first_entity())
            .or(curr)
    }

    /// pick下一个运行的task
    pub fn pick_next_entity(&self) -> Option<Arc<FairSchedEntity>> {
        let curr = self.current();
        self.pick_next_entity_with_curr(curr.as_ref()).cloned()
    }

    pub fn entity_eligible(&self, se: &Arc<FairSchedEntity>) -> bool {
        self.vruntime_snapshot().eligible(se)
    }
}

impl TaskGroup {
    /// Visit this group and its descendants in reverse sibling order. The
    /// owner rq lock serializes walks on this CPU. The visitor must not
    /// reenter the walk or change the topology.
    fn walk_throttle_tree(
        self: &Arc<Self>,
        rq: &LockedRunQueue<'_>,
        mut visit: impl FnMut(&TaskGroup, &mut CfsState),
    ) {
        let index = rq.cpu().data() as usize;
        let mut pending = Some(self.clone());
        while let Some(group) = pending.take() {
            let queue = &mut *group.cfs[index].write(rq.key);
            pending = queue.throttle_next.take();
            visit(&group, queue);

            // Pin children without allocating under the registry lock. Each
            // pending child links to a sibling or an ancestor's sibling.
            // Drop the guard before releasing the group or visiting a child.
            let children = group.children[index].lock_irqsave();
            for child in children.iter().filter_map(Weak::upgrade) {
                let mut queue = child.cfs[index].write(rq.key);
                debug_assert!(queue.throttle_next.is_none());
                queue.throttle_next = pending.take();
                drop(queue);
                pending = Some(child);
            }
            drop(children);
        }
    }
}

impl Default for CfsRunQueue {
    fn default() -> Self {
        Self::new()
    }
}
impl LockedRunQueue<'_> {
    // Register before borrowing the leaf for enqueue or load attachment.
    fn register_cfs_pelt_queue(&mut self, leaf: &Arc<CfsRunQueue>) {
        self.state.cfs_pelt_queues.register(leaf, self.key);
    }
}

pub struct CompletelyFairScheduler;

impl CompletelyFairScheduler {
    /// Ordinary tick service, including idle CPUs. Only the owner rq is
    /// touched: blocked history must keep decaying after tasks leave a CPU.
    pub(super) fn update_blocked_averages(rq: &mut LockedRunQueue<'_>) -> Option<Box<PeltNode>> {
        // The sweep borrows the PELT list exclusively. Snapshot its owner's
        // stable clock here so the visitor never needs to reborrow the rq.
        let rq_now = rq.rq_clock_pelt();
        let cpu = rq.cpu();
        // The locked postorder list cannot gain nodes during the sweep.
        // Compare identities only, without pinning a possibly retired parent.
        let mut previous_parent = None;
        rq.state.cfs_pelt_queues.sweep(rq.key, |entry| {
            let Some(binding) = entry.upgrade() else {
                return PeltDisposition::Retire;
            };
            let group = binding.read(rq.key).task_group_optional();
            let entity = group.as_ref().map(|group| group.entity_ref(cpu));
            if binding.read(rq.key).throttled_count == 0 {
                {
                    let leaf = &mut *binding.write(rq.key);
                    leaf.update_self_load_avg(leaf.pelt_clock_with(|| rq_now));
                    if group.is_some() {
                        leaf.update_task_group_load_avg();
                    }
                    if leaf.nr_running == 0 {
                        leaf.update_idle_clock_pelt();
                    }
                }
                // Updating the parent may propagate back into this child.
                // End the leaf borrow before touching the parent.
                if let Some(entity) = entity {
                    let parent = entity.cfs_rq();
                    let now = parent.read(rq.key).pelt_clock_with(|| rq_now);
                    parent.write(rq.key).update_load_avg_at(
                        rq.key,
                        entity,
                        UpdateAvgFlags::UPDATE_TG,
                        now,
                    );
                }
            }
            // A retained direct child immediately precedes its parent.
            // Retired and recycled nodes do not replace that predecessor.
            if binding.read(rq.key).throttled_count == 0
                && binding.read(rq.key).pelt_is_decayed()
                && previous_parent != Some(entry.as_ptr())
            {
                return PeltDisposition::Recycle(binding);
            }
            previous_parent = entity.map(|se| se.binding.borrow().cfs_rq.as_ptr());
            PeltDisposition::Keep
        })
    }

    pub(crate) fn update_current_chain(rq: &LockedRunQueue<'_>, task: &Arc<ProcessControlBlock>) {
        FairSchedEntity::for_each_in_group(&task.sched_info().sched_entity, |entity| {
            entity.local_cfs(rq.key).write(rq.key).update_current(rq);
            true
        });
    }

    pub(crate) fn task_throttled(rq: &LockedRunQueue<'_>, task: &Arc<ProcessControlBlock>) -> bool {
        task.sched_info()
            .sched_entity
            .local_cfs(rq.key)
            .read(rq.key)
            .throttled_count
            > 0
    }
    fn detach_task_load_avg(rq: &mut LockedRunQueue<'_>, pcb: &Arc<ProcessControlBlock>) {
        let se = pcb.sched_info().sched_entity();
        if se.avg.borrow().last_update_time == 0 {
            return;
        }

        let cfs = se.cfs_rq();
        {
            let cfs = &mut *cfs.write(rq.key);
            cfs.update_load_avg(rq, &se, UpdateAvgFlags::empty());
            cfs.detach_entity_load_avg(&se, &mut se.avg.borrow_mut());
            cfs.update_task_group_load_avg();
        }
        se.avg.borrow_mut().last_update_time = 0;
        let mut parent = se.parent();
        while let Some(entity) = parent {
            entity
                .cfs_rq()
                .write(rq.key)
                .refresh_group_entity(rq, &entity);
            parent = entity.parent();
        }
    }

    /// Remove a task's PELT contribution when it leaves the fair class.
    pub fn switched_from_fair(rq: &mut LockedRunQueue<'_>, pcb: &Arc<ProcessControlBlock>) {
        Self::detach_task_load_avg(rq, pcb);
    }

    fn attach_task_load_avg(rq: &mut LockedRunQueue<'_>, pcb: &Arc<ProcessControlBlock>) {
        let se = pcb.sched_info().sched_entity();
        let cfs = se.cfs_rq();
        rq.register_cfs_pelt_queue(&cfs);
        {
            let cfs = &mut *cfs.write(rq.key);
            // Linux enables ATTACH_AGE_LOAD by default: age a detached entity to
            // the destination rq clock before restoring its contribution.
            cfs.update_load_avg(rq, &se, UpdateAvgFlags::empty());
            cfs.attach_entity_load_avg(&se, &mut se.avg.borrow_mut());
            cfs.update_task_group_load_avg();
        }
        let mut parent = se.parent();
        while let Some(entity) = parent {
            entity
                .cfs_rq()
                .write(rq.key)
                .refresh_group_entity(rq, &entity);
            parent = entity.parent();
        }
    }

    /// Attach a task's PELT contribution before it enters the fair class.
    pub fn switched_to_fair(rq: &mut LockedRunQueue<'_>, pcb: &Arc<ProcessControlBlock>) {
        Self::attach_task_load_avg(rq, pcb);
    }

    /// Prepare a Fair entity before changing its CPU/CFS runqueue binding.
    ///
    /// A runnable migration has already detached under the source rq lock.
    /// Sleeping tasks remain attached on Linux, so a wakeup migration must
    /// synchronize and detach that contribution from the retained source rq.
    pub(crate) fn prepare_task_rq_migration(pcb: &Arc<ProcessControlBlock>) {
        let se = pcb.sched_info().sched_entity();
        if se.avg.borrow().last_update_time == 0 {
            return;
        }

        if pcb.sched_info().on_rq() != OnRq::Migrating {
            let old_rq = se.cfs_rq().rq();
            let mut rq_guard = old_rq.self_lock();
            let old_rq = &mut rq_guard.locked();
            old_rq.update_rq_clock();
            Self::detach_task_load_avg(old_rq, pcb);
        }

        // A zero timestamp tells destination enqueue_entity() to attach the
        // migrated entity to its new CFS runqueue.
        se.avg.borrow_mut().last_update_time = 0;
    }

    /// Restore the source PELT attachment when an asynchronous stop cancels
    /// a current-task migration after source dequeue.
    pub(crate) fn cancel_task_rq_migration(
        rq: &mut LockedRunQueue<'_>,
        pcb: &Arc<ProcessControlBlock>,
    ) {
        Self::attach_task_load_avg(rq, pcb);
    }

    /// Remove the final PELT contribution after a Fair task exits and leaves
    /// its runqueue. Sleeping tasks deliberately remain attached.
    pub(crate) fn task_dead_fair(rq: &mut LockedRunQueue<'_>, pcb: &Arc<ProcessControlBlock>) {
        Self::detach_task_load_avg(rq, pcb);
        Self::retire_ancestors(rq, pcb.sched_info().cpu_group());
    }

    fn retire_ancestors(rq: &mut LockedRunQueue<'_>, mut cursor: Option<Arc<TaskGroup>>) {
        let cpu = rq.cpu();
        while let Some(group) = cursor {
            if group.retired.load(Ordering::Acquire) {
                group.cfs_rq(cpu).retire_group(rq, &group.entity(cpu));
            }
            cursor = group.parent();
        }
    }

    pub fn set_next_task(rq: &mut LockedRunQueue<'_>, next: &Arc<ProcessControlBlock>) {
        FairSchedEntity::for_each_in_group(&next.sched_info().sched_entity, |se| {
            let cfs = se.local_cfs(rq.key);
            cfs.write(rq.key).set_next_entity(rq, se);
            true
        });
    }

    /// The owner rq is locked with IRQs disabled. Fair-to-Fair switches only
    /// replace the diverging entity chains: a shared ancestor stays current,
    /// preserving its request's RUN_TO_PARITY token and PELT/tree position.
    pub(super) fn switch_task(
        rq: &mut LockedRunQueue<'_>,
        prev: &Arc<ProcessControlBlock>,
        next: &Arc<ProcessControlBlock>,
    ) {
        let (previous, selected) = Self::matching_entities(
            &prev.sched_info().sched_entity,
            &next.sched_info().sched_entity,
            Some(rq),
        );
        let common = previous.local_cfs(rq.key);
        common.put_prev_entity(rq, &previous);
        common.write(rq.key).set_next_entity(rq, &selected);
    }

    /// Walk to sibling entities under the owner rq lock. A switch updates
    /// the divergent queues on the way up. A wakeup only compares peers.
    /// The PCBs pin the leaves, but each parent needs its own strong ref.
    #[inline]
    fn matching_entities<'a>(
        previous: &'a Arc<FairSchedEntity>,
        selected: &'a Arc<FairSchedEntity>,
        mut switching: Option<&mut LockedRunQueue<'_>>,
    ) -> (Cow<'a, Arc<FairSchedEntity>>, Cow<'a, Arc<FairSchedEntity>>) {
        let mut previous = Cow::Borrowed(previous);
        let mut selected = Cow::Borrowed(selected);
        // Membership is stable under the rq lock. Upgrade only queues
        // that we actually access, never just to compare their identity.
        while !Weak::ptr_eq(
            &previous.binding.borrow().cfs_rq,
            &selected.binding.borrow().cfs_rq,
        ) {
            // Both decisions must use the depths before either side moves.
            let previous_depth = previous.binding.borrow().depth;
            let selected_depth = selected.binding.borrow().depth;
            if previous_depth >= selected_depth {
                let parent = previous.parent().expect("disjoint Fair entity roots");
                if let Some(rq) = switching.as_deref_mut() {
                    previous.local_cfs(rq.key).put_prev_entity(rq, &previous);
                }
                previous = Cow::Owned(parent);
            }
            if selected_depth >= previous_depth {
                if let Some(rq) = switching.as_deref_mut() {
                    selected
                        .local_cfs(rq.key)
                        .write(rq.key)
                        .set_next_entity(rq, &selected);
                }
                selected = Cow::Owned(selected.parent().expect("disjoint Fair entity roots"));
            }
        }
        (previous, selected)
    }
}

impl Scheduler for CompletelyFairScheduler {
    fn enqueue(
        rq: &mut LockedRunQueue<'_>,
        pcb: &Arc<crate::process::ProcessControlBlock>,
        mut flags: EnqueueFlag,
    ) {
        let se = &pcb.sched_info().sched_entity;
        let mut idle_h_nr_running = se.is_idle(rq.key);
        let mut cursor = Some(Cow::Borrowed(se));
        // First attach only missing representative entities.
        while let Some(entity) = &cursor {
            if entity.on_rq() {
                break;
            }
            let binding = entity.local_cfs(rq.key);
            rq.register_cfs_pelt_queue(&binding);
            let cfs = &mut *binding.write(rq.key);
            cfs.enqueue_entity(rq, entity, flags);
            cfs.h_nr_running += 1;
            cfs.idle_h_nr_running += idle_h_nr_running as u64;
            idle_h_nr_running |= cfs.is_idle();
            if cfs.throttled {
                return;
            }
            cursor = entity.parent().map(Cow::Owned);
            flags = EnqueueFlag::ENQUEUE_WAKEUP;
        }
        // Already queued ancestors receive counts/PELT, not a second insert.
        while let Some(entity) = cursor {
            let binding = entity.local_cfs(rq.key);
            let cfs = &mut *binding.write(rq.key);
            cfs.refresh_group_entity(rq, &entity);
            cfs.h_nr_running += 1;
            cfs.idle_h_nr_running += idle_h_nr_running as u64;
            idle_h_nr_running |= cfs.is_idle();
            if cfs.throttled {
                return;
            }
            cursor = entity.parent().map(Cow::Owned);
        }
        rq.add_nr_running(1);
    }

    fn dequeue(
        rq: &mut LockedRunQueue<'_>,
        pcb: &Arc<crate::process::ProcessControlBlock>,
        mut flags: DequeueFlag,
    ) {
        let se = &pcb.sched_info().sched_entity;
        let mut idle_h_nr_running = se.is_idle(rq.key);

        let mut cursor = Some(Cow::Borrowed(se));
        while let Some(entity) = cursor {
            let binding = entity.local_cfs(rq.key);
            let cfs = &mut *binding.write(rq.key);
            cfs.dequeue_entity(rq, &entity, flags);
            cfs.h_nr_running -= 1;
            cfs.idle_h_nr_running -= idle_h_nr_running as u64;
            idle_h_nr_running |= cfs.is_idle();
            if cfs.throttled {
                return;
            }
            cursor = entity.parent().map(Cow::Owned);
            if cfs.load.weight > 0 {
                break;
            }
            flags |= DequeueFlag::DEQUEUE_SLEEP;
        }
        while let Some(entity) = cursor {
            let binding = entity.local_cfs(rq.key);
            let cfs = &mut *binding.write(rq.key);
            cfs.refresh_group_entity(rq, &entity);
            cfs.h_nr_running -= 1;
            cfs.idle_h_nr_running -= idle_h_nr_running as u64;
            idle_h_nr_running |= cfs.is_idle();
            if cfs.throttled {
                return;
            }
            cursor = entity.parent().map(Cow::Owned);
        }
        rq.sub_nr_running(1);
    }

    fn yield_task(rq: &mut LockedRunQueue<'_>) {
        let curr = rq.current();
        let se = curr.sched_info().sched_entity();
        let binding = se.local_cfs(rq.key);
        let cfs_rq = &mut *binding.write(rq.key);

        if unlikely(rq.nr_running() == 1) {
            return;
        }

        rq.update_rq_clock();

        cfs_rq.update_current(rq);

        rq.state.clock_updata_flags |= ClockUpdataFlag::RQCF_REQ_SKIP;

        if cfs_rq.entity_eligible(&se) {
            let start = se.deadline();
            let delta = se.calculate_delta_fair(se.slice.load(Ordering::Relaxed));
            se.set_position(start, start.wrapping_add(delta));
            cfs_rq.update_min_vruntime();
        }
    }

    fn check_preempt_current(
        rq: &mut LockedRunQueue<'_>,
        pcb: &Arc<crate::process::ProcessControlBlock>,
        _wake_flags: WakeupFlags,
    ) {
        if Self::task_throttled(rq, pcb) {
            return;
        }
        let curr = rq.current();
        let se = &curr.sched_info().sched_entity;
        let pse = &pcb.sched_info().sched_entity;

        if unlikely(Arc::ptr_eq(se, pse)) {
            return;
        }

        if curr.flags().contains(ProcessFlags::NEED_SCHEDULE) {
            return;
        }

        if !SCHED_FEATURES.contains(SchedFeature::WAKEUP_PREEMPTION) {
            return;
        }

        let (se, pse) = Self::matching_entities(se, pse, None);

        let cse_is_idle = se.is_idle(rq.key);
        let pse_is_idle = pse.is_idle(rq.key);

        if cse_is_idle && !pse_is_idle {
            rq.resched_current();
            return;
        }

        if cse_is_idle != pse_is_idle {
            return;
        }

        let cfs_rq = se.local_cfs(rq.key);
        let cfs_rq = &mut *cfs_rq.write(rq.key);
        cfs_rq.update_current(rq);

        if let Some(pick_se) = cfs_rq.pick_eevdf_entity(Some(&se)) {
            if Arc::ptr_eq(pick_se, &pse) {
                rq.resched_current();
                return;
            }
        }
    }

    fn pick_task(rq: &mut LockedRunQueue<'_>) -> Option<Arc<crate::process::ProcessControlBlock>> {
        let mut cfs_rq = Cow::Borrowed(&rq.key.queue().cfs);
        loop {
            let mut cfs = cfs_rq.write(rq.key);
            if cfs.nr_running() == 0 || cfs.throttled {
                return None;
            }
            let curr = cfs.current();
            let curr = if let Some(curr) = curr {
                if curr.on_rq() {
                    cfs.account_current(rq, Some(&curr));
                    Some(curr)
                } else {
                    None
                }
            } else {
                None
            };

            let winner = cfs.pick_next_entity_with_curr(curr.as_ref())?;
            match &winner.my_cfs_rq {
                Some(child) => {
                    let next = child.clone();
                    drop(cfs);
                    cfs_rq = Cow::Owned(next);
                }
                None => return Some(winner.pcb()),
            }
        }
    }

    fn tick(
        rq: &mut LockedRunQueue<'_>,
        pcb: &Arc<crate::process::ProcessControlBlock>,
        queued: bool,
    ) {
        FairSchedEntity::for_each_in_group(&pcb.sched_info().sched_entity, |se| {
            let binding = se.local_cfs(rq.key);
            let cfs_rq = &mut *binding.write(rq.key);

            cfs_rq.entity_tick(rq, se, queued);
            true
        });
    }

    fn task_fork(pcb: Arc<ProcessControlBlock>) {
        let se = pcb.sched_info().sched_entity();
        let cfs_rq = se.cfs_rq();
        let rq = cfs_rq.rq();

        let mut rq_guard = rq.self_lock();
        let rq = &mut rq_guard.locked();

        rq.update_rq_clock();

        let cfs_rq = &mut *cfs_rq.write(rq.key);

        if cfs_rq.current().is_some() {
            cfs_rq.update_current(rq);
        }

        cfs_rq.place_entity(&se, EnqueueFlag::ENQUEUE_INITIAL);
    }

    fn pick_next_task(rq: &mut LockedRunQueue<'_>) -> Option<Arc<ProcessControlBlock>> {
        'retry: loop {
            let mut cfs_rq = Cow::Borrowed(&rq.key.queue().cfs);
            loop {
                let mut view = cfs_rq.write(rq.key);
                if view.nr_running() == 0 {
                    return None;
                }
                let curr = view.current().filter(|se| se.on_rq());
                if let Some(running) = curr.as_ref() {
                    view.account_current(rq, Some(running));
                }
                if view.needs_runtime_check() {
                    drop(view);
                    // Throttling can change the parent timeline.
                    if !cfs_rq.check_runtime(rq) {
                        continue 'retry;
                    }
                    view = cfs_rq.write(rq.key);
                }
                let winner = view.pick_next_entity_with_curr(curr.as_ref())?;
                if winner.is_task() {
                    return Some(winner.pcb());
                }
                let next = winner.my_cfs_rq.clone().unwrap();
                drop(view);
                cfs_rq = Cow::Owned(next);
            }
        }
    }

    fn put_prev_task(rq: &mut LockedRunQueue<'_>, prev: &Arc<ProcessControlBlock>) {
        FairSchedEntity::for_each_in_group(&prev.sched_info().sched_entity, |se| {
            let cfs = se.local_cfs(rq.key);
            cfs.put_prev_entity(rq, se);

            true
        });
    }
}

#[cfg(feature = "sched_selftest")]
mod group_switch_selftest;
#[cfg(feature = "sched_selftest")]
pub(crate) use group_switch_selftest::run as run_group_switch_selftest;
