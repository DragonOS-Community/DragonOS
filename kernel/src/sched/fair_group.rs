//! CFS task-group ownership and scheduler-side attachment.
//!
//! Cgroup topology/configuration is serialized by cgroup::UPDATE_LOCK; this
//! module changes CPU-local scheduling state only while holding the owner rq.
use alloc::sync::Arc;
use alloc::vec::Vec;
use core::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use system_error::SystemError;

use crate::mm::percpu::PerCpu;
use crate::process::ProcessControlBlock;
use crate::smp::cpu::ProcessorId;

use super::fair::{CfsRunQueue, CompletelyFairScheduler, FairSchedEntity};
use super::{
    cpu_is_online, cpu_rq, DequeueFlag, EnqueueFlag, LoadWeight, OnRq, SchedClass, TaskGroup,
};

/// The only group state needed for PELT publication and reweighting.
/// Each leaf holds a reference, with no edge back to the group or its queues.
#[derive(Debug)]
pub(super) struct GroupLoad {
    pub(super) shares: AtomicU64,
    pub(super) load_avg: AtomicU64,
}

impl TaskGroup {
    /// Allocate an unpublished non-root group. Parent None denotes root.
    pub(crate) fn try_new(parent: Option<Arc<TaskGroup>>) -> Result<Arc<Self>, SystemError> {
        Self::try_new_with(parent, cpu_rq)
    }
    pub(super) fn try_new_with(
        parent: Option<Arc<TaskGroup>>,
        queue: impl Fn(usize) -> Arc<super::CpuRunQueue>,
    ) -> Result<Arc<Self>, SystemError> {
        let cpus = PerCpu::MAX_CPU_NUM as usize;
        let mut entities = Vec::new();
        let mut cfs = Vec::new();
        entities
            .try_reserve_exact(cpus)
            .map_err(|_| SystemError::ENOMEM)?;
        cfs.try_reserve_exact(cpus)
            .map_err(|_| SystemError::ENOMEM)?;
        for cpu in 0..cpus {
            let rq = queue(cpu);
            let leaf = Arc::try_new(CfsRunQueue::new()).map_err(|_| SystemError::ENOMEM)?;
            let mut entity = FairSchedEntity::try_new().map_err(|_| SystemError::ENOMEM)?;
            let parent_entity = parent.as_ref().map(|tg| tg.entities[cpu].clone());
            let parent_cfs = parent
                .as_ref()
                .map_or_else(|| rq.cfs_rq(), |tg| tg.cfs[cpu].clone());
            Arc::get_mut(&mut entity).unwrap().init_group(
                leaf.clone(),
                &parent_cfs,
                parent_entity.as_ref(),
            );
            entities.push(entity);
            cfs.push(leaf);
        }
        let group = Arc::try_new(Self {
            entities,
            cfs,
            parent,
            load: Arc::try_new(GroupLoad {
                shares: AtomicU64::new(LoadWeight::NICE_0_LOAD),
                load_avg: AtomicU64::new(0),
            })
            .map_err(|_| SystemError::ENOMEM)?,
            idle: AtomicBool::new(false),
            children: core::array::from_fn(|_| crate::libs::spinlock::SpinLock::new(Vec::new())),
            bandwidth: crate::libs::lazy_init::Lazy::new(),
            retired: AtomicBool::new(false),
        })
        .map_err(|_| SystemError::ENOMEM)?;
        let weak = Arc::downgrade(&group);
        let bandwidth = super::cfs_bandwidth::CfsBandwidth::try_new(weak.clone())
            .map_err(|_| SystemError::ENOMEM)?;
        group.bandwidth.init(bandwidth);
        // Publish the complete binding once. No remote rq lock is needed
        // while the group and its leaves are still private.
        for (cpu, leaf) in group.cfs.iter().enumerate() {
            let mut state = super::fair::CfsState::try_new().map_err(|_| SystemError::ENOMEM)?;
            state.set_task_group(&group);
            leaf.init(Arc::downgrade(&queue(cpu)), state);
        }
        // Parent registries are deliberately untouched until the entire
        // controller transaction has prepared all groups and reserved capacity.
        Ok(group)
    }

    pub(crate) fn reserve_parent_children(
        parent: &Option<Arc<Self>>,
        additional: usize,
    ) -> Result<(), SystemError> {
        if let Some(parent) = parent {
            for children in &parent.children {
                let proposed_capacity = {
                    let children = children.lock_irqsave();
                    let needed = children
                        .len()
                        .checked_add(additional)
                        .ok_or(SystemError::ENOMEM)?;
                    if needed <= children.capacity() {
                        continue;
                    }
                    needed.max(children.len().checked_mul(2).ok_or(SystemError::ENOMEM)?)
                };
                // Kernel allocation may wake the reclaimer/scheduler. Never
                // refill the registry while holding its IRQ lock (rq readers
                // take rq -> children). UPDATE is the sole publisher; Drop
                // only removes entries and never shrinks the backing storage.
                let mut prepared = Vec::new();
                if prepared.try_reserve_exact(proposed_capacity).is_err() {
                    let children = children.lock_irqsave();
                    if children
                        .len()
                        .checked_add(additional)
                        .is_some_and(|needed| needed <= children.capacity())
                    {
                        continue;
                    }
                    return Err(SystemError::ENOMEM);
                }
                {
                    let mut children = children.lock_irqsave();
                    if children.len() + additional > children.capacity() {
                        // No concurrent growth is possible under UPDATE, so
                        // the proposal still fits even if Drop removed a child.
                        for child in children.drain(..) {
                            prepared.push(child);
                        }
                        core::mem::swap(&mut *children, &mut prepared);
                    }
                }
                // The old empty backing (or unused proposal) is freed only
                // after releasing the registry lock.
                drop(prepared);
            }
        }
        Ok(())
    }

    /// UPDATE is the only registry growth owner. Prior batch reservation is
    /// retained across remove/Drop (neither shrinks capacity), so publication
    /// only moves preallocated references and cannot fail or allocate.
    pub(crate) fn publish_parent(self: &Arc<Self>) {
        let group = self;
        if let Some(parent) = &group.parent {
            for cpu in 0..PerCpu::MAX_CPU_NUM as usize {
                let binding = cpu_rq(cpu);
                let mut rq_guard = binding.self_lock();
                let rq = &mut rq_guard.locked();
                let mut leaf = group.cfs[cpu].write(rq.key);
                leaf.throttled_count = parent.cfs[cpu].read(rq.key).throttled_count;
                if leaf.throttled_count != 0 {
                    leaf.throttled_clock_pelt = rq.rq_clock_pelt();
                }
                parent.children[cpu]
                    .lock_irqsave()
                    .push(Arc::downgrade(group));
            }
        }
    }

    pub(crate) fn cfs_rq(&self, cpu: ProcessorId) -> Arc<CfsRunQueue> {
        self.cfs[cpu.data() as usize].clone()
    }

    pub(crate) fn entity(&self, cpu: ProcessorId) -> Arc<FairSchedEntity> {
        self.entity_ref(cpu).clone()
    }

    pub(super) fn entity_ref(&self, cpu: ProcessorId) -> &Arc<FairSchedEntity> {
        &self.entities[cpu.data() as usize]
    }

    pub(crate) fn parent(&self) -> Option<Arc<TaskGroup>> {
        self.parent.clone()
    }

    #[cfg(feature = "sched_selftest")]
    pub(crate) fn shares(&self) -> u64 {
        self.load.shares.load(Ordering::Relaxed)
    }

    pub(crate) fn is_idle(&self) -> bool {
        self.idle.load(Ordering::Relaxed)
    }

    /// Caller serializes configuration updates. rq locks protect reweighting.
    pub(crate) fn set_shares(&self, shares: u64) -> Result<(), SystemError> {
        if self.is_idle() {
            return Err(SystemError::EINVAL);
        }
        self.apply_shares(shares);
        Ok(())
    }

    fn apply_shares(&self, shares: u64) {
        // Linux MIN_SHARES/MAX_SHARES, in internal scaled units.
        self.load.shares.store(
            shares.clamp(LoadWeight::scale_load(2), LoadWeight::scale_load(262144)),
            Ordering::Relaxed,
        );
        for cpu in 0..PerCpu::MAX_CPU_NUM as usize {
            if !cpu_is_online(ProcessorId::new(cpu as u32)) {
                continue;
            }
            let binding = cpu_rq(cpu);
            let mut rq_guard = binding.self_lock();
            let rq = &mut rq_guard.locked();
            rq.update_rq_clock();
            FairSchedEntity::for_each_in_group(&self.entities[cpu], |se| {
                se.cfs_rq().write(rq.key).refresh_group_entity(rq, se);
                true
            });
            rq.resched_current();
        }
    }

    pub(crate) fn set_idle(&self, idle: bool) {
        if self.idle.swap(idle, Ordering::Relaxed) == idle {
            return;
        }
        for cpu in 0..PerCpu::MAX_CPU_NUM as usize {
            if !cpu_is_online(ProcessorId::new(cpu as u32)) {
                continue;
            }
            let binding = cpu_rq(cpu);
            let mut rq_guard = binding.self_lock();
            let rq = &mut rq_guard.locked();
            rq.update_rq_clock();
            self.cfs[cpu]
                .write(rq.key)
                .set_group_idle(rq, &self.entities[cpu], idle);
            rq.resched_current();
        }
        // Linux intentionally resets shares when leaving idle mode.
        self.apply_shares(if idle {
            LoadWeight::scale_load(3)
        } else {
            LoadWeight::NICE_0_LOAD
        });
    }

    /// All member tasks (sleeping included) must have left before retirement.
    pub(crate) fn retire(&self) {
        self.retired.store(true, Ordering::Release);
        self.bandwidth.retire();
        for cpu in 0..PerCpu::MAX_CPU_NUM as usize {
            let binding = cpu_rq(cpu);
            let mut rq_guard = binding.self_lock();
            let rq = &mut rq_guard.locked();
            rq.update_rq_clock();
            let mut leaf = self.cfs[cpu].write(rq.key);
            leaf.runtime_enabled = false;
            leaf.runtime_remaining = 0;
            let resume = leaf.throttled;
            drop(leaf);
            if resume {
                self.cfs[cpu].unthrottle_bandwidth(rq);
            }
            self.cfs[cpu].retire_group(rq, &self.entities[cpu]);
        }
    }
}

impl Drop for TaskGroup {
    fn drop(&mut self) {
        // Retired exit tails still participate in ancestor PELT/throttle
        // propagation. Remove the weak topology entry only after the last
        // task/child reference is gone; never acquire an rq from Drop.
        if let Some(parent) = &self.parent {
            for children in &parent.children {
                children
                    .lock_irqsave()
                    .retain(|child| !core::ptr::eq(child.as_ptr(), self));
            }
        }
    }
}

/// Bind a detached/new entity to its effective group and target CPU.
/// The task is unpublished, or its pi lock plus appropriate rq protects it.
pub(crate) fn bind_task_group_cpu(task: &Arc<ProcessControlBlock>, cpu: ProcessorId) {
    let entity = task.sched_info().sched_entity();
    let group = task.sched_info().cpu_group();
    let (leaf, parent) = match group {
        Some(group) => (group.cfs_rq(cpu), Some(group.entity(cpu))),
        None => (cpu_rq(cpu.data() as usize).cfs_rq(), None),
    };
    entity.bind_task(&leaf, parent.as_ref());
}

/// Move a task between CPU css instances, preserving its lag and PELT.
/// Caller holds the cgroup topology transaction; this acquires pi -> rq.
pub(crate) fn attach_cpu_group(task: &Arc<ProcessControlBlock>, group: Option<Arc<TaskGroup>>) {
    let accounting = task.task_cgroup_node().cpu_accounting();
    loop {
        let _pi = task.sched_info().pi_lock_irqsave();
        let old = task.sched_info().cpu_group();
        let unchanged = match (&old, &group) {
            (None, None) => true,
            (Some(old), Some(new)) => Arc::ptr_eq(old, new),
            _ => false,
        };
        let Some(cpu) = task.sched_info().on_cpu() else {
            task.sched_info().set_cpu_group_locked(group);
            task.replace_cpu_accounting_locked(accounting);
            return;
        };
        let binding = cpu_rq(cpu.data() as usize);
        let mut rq_guard = binding.self_lock();
        let rq = &mut rq_guard.locked();
        let migrating = task.sched_info().on_rq() == OnRq::Migrating;
        if migrating || task.sched_info().on_cpu() != Some(cpu) {
            // The switch tail owns the detached entity while Migrating. It needs
            // pi_lock to publish destination placement, so release both locks
            // before waiting; never attach PELT to the obsolete source rq.
            drop(rq_guard);
            drop(_pi);
            if migrating {
                super::wait_cpu_placement(task);
            }
            continue;
        }
        rq.update_rq_clock();
        let class = task.sched_info().sched_class();
        let fair = class == SchedClass::Fair;
        let queued = task.sched_info().on_rq() == OnRq::Queued;
        let current = rq.is_current(task);
        if current {
            match class {
                SchedClass::Stop => rq.account_stop_runtime(task),
                SchedClass::Realtime => {
                    super::realtime::RealtimeScheduler::update_bandwidth(rq, class)
                }
                SchedClass::Fair | SchedClass::Idle => {}
            }
        }
        if unchanged {
            if current && fair {
                CompletelyFairScheduler::update_current_chain(rq, task);
            }
            task.replace_cpu_accounting_locked(accounting);
            return;
        }
        let was_idle = fair && queued && super::rq_is_idle_cpu(rq);
        if fair {
            if queued {
                CompletelyFairScheduler::dequeue(
                    rq,
                    task,
                    DequeueFlag::DEQUEUE_SAVE | DequeueFlag::DEQUEUE_MOVE,
                );
            }
            if current {
                CompletelyFairScheduler::put_prev_task(rq, task);
            }
            CompletelyFairScheduler::switched_from_fair(rq, task);
            task.sched_info()
                .sched_entity()
                .avg
                .borrow_mut()
                .last_update_time = 0;
        }
        task.replace_cpu_accounting_locked(accounting);
        task.sched_info().set_cpu_group_locked(group);
        bind_task_group_cpu(task, cpu);
        if fair {
            CompletelyFairScheduler::switched_to_fair(rq, task);
            if queued {
                CompletelyFairScheduler::enqueue(rq, task, EnqueueFlag::ENQUEUE_WAKEUP);
            }
            if current {
                CompletelyFairScheduler::set_next_task(rq, task);
                rq.resched_current();
            } else if was_idle && rq.nr_running() != 0 {
                // Moving out of a throttled subtree can expose the first
                // runnable task without a wakeup. The idle CPU may be halted.
                rq.resched_current();
            }
        }
        return;
    }
}

use super::Scheduler;
