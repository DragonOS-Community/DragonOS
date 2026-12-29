//! CPU-local scheduler data is accessible only while the corresponding
//! queue is locked. A copied key cannot extend the guard borrow.
use super::{
    CpuRunQueue, CurrentIrqArch, InterruptArch, LockedRunQueue, RunQueueState, SpinLockGuard,
};
use crate::libs::lazy_init::Lazy;
use alloc::sync::{Arc, Weak};
use core::{
    cell::{Ref, RefCell, RefMut},
    fmt,
};

#[derive(Clone, Copy)]
pub(super) struct QueueKey<'a>(&'a CpuRunQueue);
impl !Send for QueueKey<'_> {}
impl !Sync for QueueKey<'_> {}

impl<'a> QueueKey<'a> {
    pub(super) fn queue(self) -> &'a CpuRunQueue {
        self.0
    }
}

/// Owns the lock until the queue transaction is complete.
pub struct RunQueueGuard<'a> {
    queue: &'a CpuRunQueue,
    state: SpinLockGuard<'a, RunQueueState>,
}

impl RunQueueGuard<'_> {
    #[inline]
    pub fn locked(&mut self) -> LockedRunQueue<'_> {
        LockedRunQueue {
            key: QueueKey(self.queue),
            state: &mut self.state,
        }
    }
}

impl CpuRunQueue {
    /// Mask local interrupts until the queue transaction ends.
    pub fn self_lock(&self) -> RunQueueGuard<'_> {
        RunQueueGuard {
            queue: self,
            state: self.lock.lock_irqsave(),
        }
    }

    pub(super) fn try_lock(&self) -> Option<RunQueueGuard<'_>> {
        Some(RunQueueGuard {
            queue: self,
            state: self.lock.try_lock_irqsave().ok()?,
        })
    }

    pub(super) fn lock_irq_disabled(&self) -> RunQueueGuard<'_> {
        debug_assert!(!CurrentIrqArch::is_irq_enabled());
        // SAFETY: Scheduler transactions release the rq before restoring IRQs.
        RunQueueGuard {
            queue: self,
            state: unsafe { self.lock.lock_irq_disabled() },
        }
    }
}

pub struct QueueLocal<T> {
    data: Lazy<Bound<T>>,
}

struct Bound<T> {
    owner: Weak<CpuRunQueue>,
    value: RefCell<T>,
}

// SAFETY: The one-time Weak binding pins the identity (including after
// teardown). Only a non-transferable key borrowed from that queue's spin
// guard can reach the cell. RefCell rejects overlapping borrows during
// nested parent/child walks on the same CPU. Debug never reads the payload.
unsafe impl<T: Send> Sync for QueueLocal<T> {}

impl<T> fmt::Debug for QueueLocal<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("QueueLocal").finish_non_exhaustive()
    }
}

impl<T> QueueLocal<T> {
    pub(super) fn new() -> Self {
        Self { data: Lazy::new() }
    }
    #[cfg(feature = "sched_selftest")]
    pub(super) fn owns_state(&self, state: &T) -> bool {
        core::ptr::eq(self.data.value.as_ptr(), state)
    }
    pub(super) fn init(&self, owner: Weak<CpuRunQueue>, value: T) {
        self.data.init(Bound {
            owner,
            value: RefCell::new(value),
        });
    }
    pub(crate) fn rq(&self) -> Arc<CpuRunQueue> {
        self.data.owner.upgrade().unwrap()
    }
    #[inline]
    fn checked(&self, key: QueueKey<'_>) -> &RefCell<T> {
        let data = self.data.get();
        assert!(
            core::ptr::eq(data.owner.as_ptr(), key.0),
            "wrong queue owner"
        );
        &data.value
    }
    #[inline]
    pub(super) fn read<'a>(&'a self, key: QueueKey<'a>) -> Ref<'a, T> {
        self.checked(key).borrow()
    }
    #[inline]
    pub(super) fn write<'a>(&'a self, key: QueueKey<'a>) -> RefMut<'a, T> {
        self.checked(key).borrow_mut()
    }
}
