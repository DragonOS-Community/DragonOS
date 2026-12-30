//! Owner-rq PELT list. Each CFS queue prepares and reuses exactly one node.
use alloc::{
    boxed::Box,
    sync::{Arc, Weak},
};

use super::fair::CfsRunQueue;

#[derive(Debug)]
pub(super) struct PeltNode {
    pub(super) queue: Weak<CfsRunQueue>,
    pub(super) next: Option<Box<PeltNode>>,
}

impl PeltNode {
    pub(super) fn try_new() -> Result<Box<Self>, core::alloc::AllocError> {
        Box::try_new(Self {
            queue: Weak::new(),
            next: None,
        })
    }
}

impl Drop for PeltNode {
    fn drop(&mut self) {
        let mut next = self.next.take();
        while let Some(mut node) = next {
            next = node.next.take();
        }
    }
}

#[derive(Debug, Default)]
pub(super) struct PeltList {
    head: Option<Box<PeltNode>>,
}

pub(super) enum PeltDisposition {
    Keep,
    Recycle(Arc<CfsRunQueue>),
    Retire,
}

impl PeltList {
    pub(super) fn contains_only(&self, queue: &Arc<CfsRunQueue>) -> bool {
        self.head
            .as_ref()
            .is_some_and(|node| node.next.is_none() && node.queue.as_ptr() == Arc::as_ptr(queue))
    }

    /// Splice the missing branch in postorder, immediately before its first
    /// listed ancestor. A branch reaching the root goes at the end.
    pub(super) fn register(&mut self, leaf: &Arc<CfsRunQueue>, key: super::QueueKey<'_>) {
        let Some(mut branch) = leaf.take_pelt_node(key) else {
            return;
        };
        let parent_of = |queue: &CfsRunQueue| {
            queue
                .read(key)
                .task_group_optional()
                .map(|group| group.entity(key.queue().cpu()).cfs_rq())
        };
        let mut tail = &mut branch;
        let mut parent = parent_of(leaf);
        while let Some(queue) = &parent {
            let Some(node) = queue.take_pelt_node(key) else {
                break;
            };
            tail = tail.next.insert(node);
            parent = parent_of(queue);
        }

        let before = parent.as_ref().map(Arc::as_ptr);
        let mut link = &mut self.head;
        while link
            .as_ref()
            .is_some_and(|entry| Some(entry.queue.as_ptr()) != before)
        {
            link = &mut link.as_mut().unwrap().next;
        }
        debug_assert!(before.is_none() || link.is_some());
        tail.next = link.take();
        *link = Some(branch);
    }

    pub(super) fn remove(&mut self, queue: *const CfsRunQueue) -> Option<Box<PeltNode>> {
        let mut link = &mut self.head;
        while let Some(entry) = link.as_ref() {
            if entry.queue.as_ptr() == queue {
                let mut node = link.take().unwrap();
                *link = node.next.take();
                return Some(node);
            }
            link = &mut link.as_mut().unwrap().next;
        }
        None
    }

    /// The visitor must not reenter or mutate this list. Live nodes return to
    /// their original queue; expired weak nodes are returned for lock-outside
    /// retirement, since their Weak may own the last allocation reference.
    pub(super) fn sweep(
        &mut self,
        key: super::QueueKey<'_>,
        mut visit: impl FnMut(&Weak<CfsRunQueue>) -> PeltDisposition,
    ) -> Option<Box<PeltNode>> {
        let mut retired = None;
        let mut link = &mut self.head;
        while let Some(entry) = link.as_ref() {
            match visit(&entry.queue) {
                PeltDisposition::Keep => link = &mut link.as_mut().unwrap().next,
                action => {
                    let mut node = link.take().unwrap();
                    *link = node.next.take();
                    match action {
                        PeltDisposition::Recycle(queue) => queue.write(key).return_pelt_node(node),
                        PeltDisposition::Retire => {
                            node.next = retired;
                            retired = Some(node);
                        }
                        PeltDisposition::Keep => unreachable!(),
                    }
                }
            }
        }
        retired
    }
}
