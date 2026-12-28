//! Transfer ownership out of FUSE registries without allocating a second
//! collection or running final destructors under a registry lock.
use super::{Arc, FusePendingState, FuseRequest, SpinLock, VecDeque};

pub(in crate::filesystem::fuse) trait RetireLink: Sized {
    fn retire_link(&self) -> &SpinLock<Option<Arc<Self>>>;
}

impl RetireLink for FuseRequest {
    fn retire_link(&self) -> &SpinLock<Option<Arc<Self>>> {
        &self.retired_next
    }
}

impl RetireLink for FusePendingState {
    fn retire_link(&self) -> &SpinLock<Option<Arc<Self>>> {
        &self.retired_next
    }
}

pub(in crate::filesystem::fuse) struct Retired<T: RetireLink> {
    head: Option<Arc<T>>,
}

impl<T: RetireLink> Retired<T> {
    pub(in crate::filesystem::fuse) fn new() -> Self {
        Self { head: None }
    }

    /// The caller exclusively removes this owner from its registry.
    /// No object may be present in two retirement batches at once.
    pub(in crate::filesystem::fuse) fn push(&mut self, owner: Arc<T>) {
        let mut next = owner.retire_link().lock();
        debug_assert!(next.is_none());
        *next = self.head.take();
        drop(next);
        self.head = Some(owner);
    }

    pub(in crate::filesystem::fuse) fn iter(&self) -> impl Iterator<Item = Arc<T>> + '_ {
        core::iter::successors(self.head.clone(), |node| node.retire_link().lock().clone())
    }

    pub(super) fn pop(&mut self) -> Option<Arc<T>> {
        let owner = self.head.take()?;
        self.head = owner.retire_link().lock().take();
        Some(owner)
    }
}

impl<T: RetireLink> Drop for Retired<T> {
    fn drop(&mut self) {
        // Also iterative on early returns: a long batch must not recurse through
        // Arc -> next -> Arc destructors on the small kernel stack.
        while let Some(owner) = self.pop() {
            drop(owner);
        }
    }
}

/// Stable partition in the original allocation: every retained push follows a
/// pop, so capacity and relative order are preserved without reserve/growth.
pub(super) fn remove_requests(
    queue: &mut VecDeque<Arc<FuseRequest>>,
    retired: &mut Retired<FuseRequest>,
    mut remove: impl FnMut(&FuseRequest) -> bool,
) -> usize {
    let mut count = 0;
    for _ in 0..queue.len() {
        let request = queue.pop_front().expect("initial queue length");
        if remove(&request) {
            retired.push(request);
            count += 1;
        } else {
            queue.push_back(request);
        }
    }
    count
}

// Inline FORGETs survive both unmount and page-cache cancellation.
pub(super) fn remove_ordinary(
    queue: &mut VecDeque<super::QueueEntry>,
    retired: &mut Retired<FuseRequest>,
    mut remove: impl FnMut(&FuseRequest) -> bool,
) -> usize {
    let before = queue.len();
    for _ in 0..before {
        let entry = queue.pop_front().expect("initial queue length");
        match entry {
            super::QueueEntry::Request(req) if remove(&req) => retired.push(req),
            keep => queue.push_back(keep),
        }
    }
    before - queue.len()
}
