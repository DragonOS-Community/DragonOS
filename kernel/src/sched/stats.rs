//! Runqueue wait accounting. All updates are serialized by the owning rq
//! lock. Migration closes the source interval before opening a destination
//! interval, so no subtraction crosses clock domains.

use core::sync::atomic::{AtomicU64, Ordering::Relaxed};

/// Atomics allow shared task references and diagnostic reads. Individual
/// fields are snapshots and do not publish scheduler state.
#[derive(Debug, Default)]
pub(crate) struct TaskStats {
    last_queued: AtomicU64,
    run_delay: AtomicU64,
    last_arrival: AtomicU64,
    pcount: AtomicU64,
}

#[derive(Debug, Default)]
pub(super) struct RunQueueStats {
    run_delay: u64,
    pcount: u64,
}

impl TaskStats {
    /// Preserve the start of an existing wait. Zero denotes no pending wait.
    pub(super) fn enqueue(&self, now: u64) {
        if self.last_queued.load(Relaxed) == 0 {
            self.last_queued.store(now, Relaxed);
        }
    }

    /// A queued task can leave without running, for example during migration.
    pub(super) fn dequeue(&self, rq: &mut RunQueueStats, now: u64) -> bool {
        let start = self.last_queued.load(Relaxed);
        if start == 0 {
            return false;
        }
        let elapsed = now - start;
        self.last_queued.store(0, Relaxed);
        self.run_delay
            .store(self.run_delay.load(Relaxed).wrapping_add(elapsed), Relaxed);
        rq.run_delay = rq.run_delay.wrapping_add(elapsed);
        true
    }

    pub(super) fn arrive(&self, rq: &mut RunQueueStats, now: u64) {
        if self.dequeue(rq, now) {
            self.last_arrival.store(now, Relaxed);
            self.pcount
                .store(self.pcount.load(Relaxed).wrapping_add(1), Relaxed);
            rq.pcount = rq.pcount.wrapping_add(1);
        }
    }
}

/// Exercise production accounting with isolated clocks and no live tasks.
pub(super) fn wait_accounting_selftest() -> bool {
    let task = TaskStats::default();
    let mut src = RunQueueStats::default();
    task.enqueue(0);
    task.arrive(&mut src, 1);
    task.enqueue(10);
    task.enqueue(12);
    task.arrive(&mut src, 15);
    task.arrive(&mut src, 19);
    // Blocking after execution must not charge the running interval.
    if task.dequeue(&mut src, 100)
        || src.run_delay != 5
        || src.pcount != 1
        || task.last_arrival.load(Relaxed) != 15
    {
        return false;
    }

    // Preemption opens a new wait. A subsequent migration splits the wait
    // across two runqueues, only counting an arrival on the destination.
    task.enqueue(120);
    task.arrive(&mut src, 123);
    task.enqueue(150);
    task.dequeue(&mut src, 154);
    let mut dst = RunQueueStats::default();
    task.enqueue(20);
    task.arrive(&mut dst, 26);
    src.run_delay == 12
        && src.pcount == 2
        && dst.run_delay == 6
        && dst.pcount == 1
        && task.run_delay.load(Relaxed) == 18
        && task.pcount.load(Relaxed) == 3
        && task.last_arrival.load(Relaxed) == 26
        && task.last_queued.load(Relaxed) == 0
}
