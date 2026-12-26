//! Reusable waits for the permanent reclaimer and VFS flusher.
//!
//! The ordinary tick supplies deadlines; no Timer or waiter is allocated by
//! a pressure pass. Only the memory notifier wakes the pinned infrastructure
//! task, outside arbitrary page/filesystem resource locks.
use alloc::sync::Arc;
use core::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use crate::{
    filesystem::page_cache::{async_writeback_in_flight, async_writeback_progress_snapshot},
    libs::{
        spinlock::SpinLock,
        wait_queue::{Waiter, Waker},
    },
    time::timer::{clock, next_n_us_timer_jiffies},
};

static RECLAIMER: WaitSlot = WaitSlot::new();
static FLUSHER: WaitSlot = WaitSlot::new();

struct WaitSlot {
    deadline: AtomicU64,
    epoch: AtomicU64,
    writeback: AtomicBool,
    pending: AtomicBool,
    waker: SpinLock<Option<Arc<Waker>>>,
}

impl WaitSlot {
    const fn new() -> Self {
        Self {
            deadline: AtomicU64::new(0),
            epoch: AtomicU64::new(0),
            writeback: AtomicBool::new(false),
            pending: AtomicBool::new(false),
            waker: SpinLock::new(None),
        }
    }

    fn request(&self) {
        self.epoch.fetch_add(1, Ordering::Release);
        self.notify();
    }

    fn notify(&self) {
        self.pending.store(true, Ordering::Release);
        crate::mm::memory_notify::request_reclaim_deadline();
    }
}

pub(crate) fn pressure_epoch() -> u64 {
    RECLAIMER.epoch.load(Ordering::Acquire)
}

pub(crate) fn request_pressure() {
    RECLAIMER.request();
}

pub(crate) fn request_flush() {
    FLUSHER.request();
}

pub(crate) struct ReclaimWait {
    waiter: Waiter,
    slot: &'static WaitSlot,
}

struct ArmedWait(&'static WaitSlot);

impl Drop for ArmedWait {
    fn drop(&mut self) {
        self.0.writeback.store(false, Ordering::Release);
        self.0.deadline.store(0, Ordering::Release);
    }
}

impl ReclaimWait {
    pub(super) fn new() -> Self {
        Self::bind(&RECLAIMER)
    }

    pub(crate) fn flusher() -> Self {
        Self::bind(&FLUSHER)
    }

    fn bind(slot: &'static WaitSlot) -> Self {
        let (waiter, waker) = Waiter::try_new_pair().expect("background waiter bootstrap failed");
        let mut target = slot.waker.lock_irqsave();
        assert!(target.is_none(), "background waiter initialized twice");
        *target = Some(waker);
        Self { waiter, slot }
    }

    pub(crate) fn epoch(&self) -> u64 {
        self.slot.epoch.load(Ordering::Acquire)
    }

    fn arm(&self, microseconds: u64, writeback: bool) -> (ArmedWait, u64) {
        let deadline = next_n_us_timer_jiffies(microseconds).max(1);
        // Only this task arms/clears this slot. An old notification may wake a
        // new wait, but it cannot clear or complete the newly armed deadline.
        self.slot.deadline.store(deadline, Ordering::Release);
        self.slot.writeback.store(writeback, Ordering::Release);
        (ArmedWait(self.slot), deadline)
    }

    pub(crate) fn pause_us(&self, microseconds: u64, observed_epoch: u64) {
        let (_armed, deadline) = self.arm(microseconds, false);
        while clock() < deadline && self.epoch() == observed_epoch {
            self.waiter
                .wait(false)
                .expect("background reclaimer pause failed");
        }
    }

    /// False preserves the caller's short backoff when there was no writeback
    /// to wait for. A deadline limits waiting even if an I/O backend is stuck.
    pub(crate) fn wait_for_writeback_progress(&self, observed: u64) -> bool {
        if async_writeback_progress_snapshot() != observed || !async_writeback_in_flight() {
            return false;
        }
        let (_armed, deadline) = self.arm(10_000, true);
        let mut waited = false;
        while clock() < deadline
            && async_writeback_progress_snapshot() == observed
            && async_writeback_in_flight()
        {
            waited = true;
            self.waiter
                .wait(false)
                .expect("background writeback wait failed");
        }
        waited
    }
}

#[cfg(target_arch = "x86_64")]
pub(crate) fn next_deadline() -> Option<u64> {
    [&RECLAIMER, &FLUSHER]
        .iter()
        .map(|slot| slot.deadline.load(Ordering::Acquire))
        .filter(|&deadline| deadline != 0)
        .min()
}

pub(crate) fn tick(now: u64) {
    for slot in [&RECLAIMER, &FLUSHER] {
        let deadline = slot.deadline.load(Ordering::Acquire);
        if deadline != 0 && now >= deadline {
            slot.notify();
        }
    }
}

pub(crate) fn request_writeback_progress() {
    for slot in [&RECLAIMER, &FLUSHER] {
        if slot.writeback.load(Ordering::Acquire) {
            slot.notify();
        }
    }
}

/// The flusher and reclaimer share the notifier, not their wakeups.
pub(crate) fn notify_deadline() {
    for slot in [&RECLAIMER, &FLUSHER] {
        if !slot.pending.swap(false, Ordering::AcqRel) {
            continue;
        }
        let waker = slot.waker.lock_irqsave().as_ref().cloned();
        if let Some(waker) = waker {
            waker.wake();
        }
    }
}
