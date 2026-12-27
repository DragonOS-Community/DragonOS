//! Thread-group child notifications using the waiter's embedded resource link.

use core::sync::atomic::{AtomicUsize, Ordering};
use system_error::SystemError;

use crate::libs::resource_wait::{ResourceWaitQueue, WaitMode};

pub(crate) struct ChildWaitQueue {
    generation: AtomicUsize,
    queue: ResourceWaitQueue,
}

impl ChildWaitQueue {
    pub(super) const fn new() -> Self {
        Self {
            generation: AtomicUsize::new(0),
            queue: ResourceWaitQueue::new(),
        }
    }

    /// Sample before scanning children. An event between the scan and
    /// registration must trigger another scan even if nobody was queued.
    pub(crate) fn generation(&self) -> usize {
        self.generation.load(Ordering::Acquire)
    }

    pub(crate) fn wake_all(&self) {
        self.generation.fetch_add(1, Ordering::Release);
        self.queue.notify_all();
    }

    pub(crate) fn wait_for_change(
        &self,
        seen: usize,
        uninterruptible: bool,
    ) -> Result<(), SystemError> {
        let mode = if uninterruptible {
            WaitMode::Uninterruptible
        } else {
            WaitMode::Interruptible
        };
        // The queue rechecks this after publishing the sleep state. Reaping
        // can itself wait on resources, so keep it outside the registration.
        self.queue
            .wait(mode, || (self.generation() != seen).then_some(()))
    }
}
