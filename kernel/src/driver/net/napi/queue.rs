//! A scheduled device owns exactly one place in the pending, active or
//! repoll list. MISSED keeps that ownership across completion. Unlink the
//! device before polling so completion can immediately schedule it again.

use super::NapiStruct;
use alloc::sync::Arc;

#[derive(Default)]
pub(super) struct PollList {
    head: Option<Arc<NapiStruct>>,
    // Only multi-device lists need a second pin. A single device moves
    // between the worker and the interrupt queue without touching its link.
    tail: Option<Arc<NapiStruct>>,
}

impl PollList {
    pub(super) const fn new() -> Self {
        Self {
            head: None,
            tail: None,
        }
    }

    pub(super) fn is_empty(&self) -> bool {
        self.head.is_none()
    }

    pub(super) fn push_back(&mut self, napi: Arc<NapiStruct>) {
        let mut one = Self {
            head: Some(napi),
            tail: None,
        };
        self.append(&mut one);
    }

    pub(super) fn append(&mut self, other: &mut Self) {
        let Some(first) = other.head.take() else {
            return;
        };
        let Some(last) = self.tail.as_ref().or(self.head.as_ref()) else {
            self.head = Some(first);
            self.tail = other.tail.take();
            return;
        };
        let tail = other.tail.take().unwrap_or_else(|| first.clone());
        {
            let mut next = last.next.lock_irqsave();
            debug_assert!(next.is_none());
            *next = Some(first);
        }
        self.tail = Some(tail);
    }

    pub(super) fn pop_front(&mut self) -> Option<Arc<NapiStruct>> {
        let first = self.head.take()?;
        if let Some(tail) = &self.tail {
            let next = first.next.lock_irqsave().take().expect("missing NAPI link");
            if Arc::ptr_eq(&next, tail) {
                self.tail = None;
            }
            self.head = Some(next);
        }
        Some(first)
    }
}

impl Drop for PollList {
    fn drop(&mut self) {
        while self.pop_front().is_some() {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::driver::net::loopback::LoopbackInterface;
    use crate::libs::spinlock::SpinLock;
    use alloc::sync::Weak;
    use core::sync::atomic::AtomicU32;

    fn device(id: usize) -> Arc<NapiStruct> {
        Arc::new(NapiStruct {
            state: AtomicU32::new(napi_state::SCHED),
            weight: 1,
            napi_id: id,
            net_device: Weak::<LoopbackInterface>::new(),
            next: SpinLock::new(None),
        })
    }

    #[test]
    fn budget_merge_preserves_order_and_detaches_before_reschedule() {
        let mut active = PollList::new();
        let mut arrivals = PollList::new();
        let mut repoll = PollList::new();
        for id in 0..3 {
            active.push_back(device(id));
        }
        let first = active.pop_front().unwrap();
        assert!(first.next.lock_irqsave().is_none());
        repoll.push_back(first);
        arrivals.push_back(device(3));
        arrivals.push_back(device(4));
        active.append(&mut arrivals);
        active.append(&mut repoll);
        assert!(arrivals.is_empty() && repoll.is_empty());
        for id in [1, 2, 3, 4, 0] {
            let item = active.pop_front().unwrap();
            assert_eq!(item.napi_id, id);
            assert!(item.next.lock_irqsave().is_none());
            assert_eq!(Arc::strong_count(&item), 1);
        }
        assert!(active.is_empty());
    }

    #[test]
    fn transfer_and_drop_release_every_pin() {
        let mut active = PollList::new();
        let mut pending = PollList::new();
        let first = device(0);
        let last = device(1);
        pending.push_back(first.clone());
        pending.push_back(last.clone());
        active.append(&mut pending);
        active.append(&mut pending);
        drop(active);
        assert!(first.next.lock_irqsave().is_none());
        assert_eq!(Arc::strong_count(&first), 1);
        assert_eq!(Arc::strong_count(&last), 1);
    }
}
