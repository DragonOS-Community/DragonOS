use super::{LockedRunQueue, Scheduler, IDLE_CPUS};
use crate::smp::cpu::ProcessorId;

/// Sample the acknowledged AP under the same lock as the first enqueue.
/// Subsequent queue changes maintain the hint even before Online is visible.
pub(crate) fn prepare_cpu_online(cpu: ProcessorId) {
    let queue = super::cpu_rq(cpu.data() as usize);
    let mut guard = queue.self_lock();
    if super::rq_is_idle_cpu(&guard.locked()) {
        IDLE_CPUS.set(cpu);
    } else {
        IDLE_CPUS.clear(cpu);
    }
}

/// Fold load and snapshot the next RT budget check under the same rq lock.
/// Release it before taking the clockevent lock, as the scheduler can arm timers.
#[cfg(target_arch = "x86_64")]
pub(crate) fn prepare_idle(cpu: usize) -> Option<u64> {
    let queue = super::cpu_rq(cpu);
    let mut rq_guard = queue.lock_irq_disabled();
    let rq = &mut rq_guard.locked();
    super::loadavg::fold_active(rq);
    rq.state.rt.replenishment_deadline()
}

pub struct IdleScheduler;

impl Scheduler for IdleScheduler {
    fn enqueue(
        _rq: &mut LockedRunQueue<'_>,
        _pcb: &alloc::sync::Arc<crate::process::ProcessControlBlock>,
        _flags: super::EnqueueFlag,
    ) {
        // idle已经被设置，无需入队
    }

    fn dequeue(
        _rq: &mut LockedRunQueue<'_>,
        _pcb: &alloc::sync::Arc<crate::process::ProcessControlBlock>,
        _flags: super::DequeueFlag,
    ) {
    }

    fn yield_task(_rq: &mut LockedRunQueue<'_>) {}

    fn check_preempt_current(
        rq: &mut LockedRunQueue<'_>,
        _pcb: &alloc::sync::Arc<crate::process::ProcessControlBlock>,
        _flags: super::WakeupFlags,
    ) {
        rq.resched_current();
    }

    fn pick_task(
        _rq: &mut LockedRunQueue<'_>,
    ) -> Option<alloc::sync::Arc<crate::process::ProcessControlBlock>> {
        panic!()
    }

    /// ### 表示idle被选中
    ///
    /// 主要做一些统计工作
    fn pick_next_task(
        _rq: &mut LockedRunQueue<'_>,
    ) -> Option<alloc::sync::Arc<crate::process::ProcessControlBlock>> {
        // TODO: Fixme
        // 做一些统计工作
        None
    }

    fn tick(
        _rq: &mut LockedRunQueue<'_>,
        _pcb: &alloc::sync::Arc<crate::process::ProcessControlBlock>,
        _queued: bool,
    ) {
        // Nothing to do
    }

    fn task_fork(_pcb: alloc::sync::Arc<crate::process::ProcessControlBlock>) {
        todo!()
    }

    fn put_prev_task(
        _rq: &mut LockedRunQueue<'_>,
        _prev: &alloc::sync::Arc<crate::process::ProcessControlBlock>,
    ) {
        // Nothing todo
    }
}
