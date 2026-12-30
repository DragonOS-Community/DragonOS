//! Tick-driven migration of a running fair task.
use alloc::sync::Arc;

use super::{
    cpu_is_online, cpu_rq_ref, mark_current_for_migration, pelt, CompletelyFairScheduler,
    CpuRunQueue, LockedRunQueue, OnRq, SchedClass, IDLE_CPUS, SCHED_CAPACITY_SCALE,
};
use crate::process::{ProcessControlBlock, ProcessFlags};

/// Exclusive upper bounds for a busy destination. Idle queues always qualify.
pub(super) struct Limits {
    least: usize,
    load: usize,
}

/// Sample PELT while the tick still owns the source. No PI or remote lock here.
pub(super) fn plan(rq: &mut LockedRunQueue<'_>, current: &ProcessControlBlock) -> Option<Limits> {
    let info = current.sched_info();
    let allowed = info.balance_mask_hint();
    if allowed.weight() < 2
        || current.flags().contains(ProcessFlags::KTHREAD)
        || info.migrate_to().is_some()
    {
        return None;
    }

    // A pair moving to a busy queue can only reverse the imbalance.
    if rq.nr_running() >= 3 && rq.state.clock >= rq.state.next_busy_balance {
        rq.state.next_busy_balance = rq.state.clock + (pelt::LOAD_AVG_PERIOD << 20);
        let cfs = rq.cfs.read(rq.key);
        let supply = (cfs.h_nr_running as usize).min(runnable_demand(cfs.avg.runnable_avg));
        if supply >= 3 {
            // Moving weight w narrows the gap only when the difference exceeds w.
            let task = info.sched_entity.hierarchical_load(rq.key).max(1);
            return Some(Limits {
                least: supply - 1,
                load: cfs.avg.load_avg.saturating_sub(task),
            });
        }
    }
    IDLE_CPUS
        .intersects(&allowed)
        .then_some(Limits { least: 0, load: 0 })
}

// Local IRQs still pin the interrupted task. Never wait for pi_lock or
// acquire it under the rq lock. An affinity change takes precedence.
#[cold]
pub(super) fn balance_current(
    source: &CpuRunQueue,
    current: &Arc<ProcessControlBlock>,
    limits: Limits,
) {
    let info = current.sched_info();
    let Some(pi) = info.try_pi_lock_irqsave() else {
        return;
    };
    let allowed = info.cpus_allowed_locked(&pi);
    if allowed.weight() < 2
        || info.migrate_to().is_some()
        || info.sched_class() != SchedClass::Fair
        || info.on_rq() != OnRq::Queued
    {
        return;
    }

    let group = info.cpu_group();
    let Limits { mut least, load } = limits;

    // Look at each allowed queue once. Prefer idle CPUs even if a busy
    // candidate was seen earlier, and skip throttled groups on either path.
    let mut best = None;
    for cpu in allowed.iter_cpu() {
        let idle = IDLE_CPUS.get(cpu);
        if cpu == source.cpu || (least == 0 && !idle) || !cpu_is_online(cpu) {
            continue;
        }
        let target = cpu_rq_ref(cpu).as_ref();
        let count = target.nr_running();
        if count == 0 {
            if !idle {
                continue;
            }
        } else if count >= least {
            continue;
        }
        if count != 0 || group.is_some() {
            let Some(mut guard) = target.try_lock() else {
                continue;
            };
            let remote = guard.locked();
            if group
                .as_ref()
                .is_some_and(|g| g.cfs_rq(cpu).read(remote.key).throttled_count != 0)
            {
                continue;
            }
            if count != 0 {
                let cfs = remote.cfs.read(remote.key);
                let occupancy = count.max(runnable_demand(cfs.avg.runnable_avg));
                if cfs.h_nr_running != count as u64
                    || occupancy >= least
                    || cfs.avg.load_avg >= load
                {
                    continue;
                }
                least = occupancy;
            }
        }
        best = Some((target, count));
        if count == 0 {
            break;
        }
    }
    let Some((dest, count)) = best else {
        return;
    };

    // Drop the remote guard before rechecking the source. The PI lock
    // serializes affinity changes and local IRQs pin the interrupted task.
    let Some(mut guard) = source.try_lock() else {
        return;
    };
    let rq = guard.locked();
    debug_assert!(rq.is_current(current));
    let can_spare = if count == 0 {
        rq.state.overload
    } else {
        rq.cfs.read(rq.key).h_nr_running >= count as u64 + 2
    };
    if can_spare
        && dest.nr_running() == count
        && !CompletelyFairScheduler::task_throttled(&rq, current)
    {
        mark_current_for_migration(current, dest.cpu);
    }
}

// Round sustained PELT demand to the nearest whole runnable task.
fn runnable_demand(avg: usize) -> usize {
    const SCALE: usize = SCHED_CAPACITY_SCALE as usize;
    (avg + SCALE / 2) / SCALE
}
