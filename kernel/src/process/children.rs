//! The caller holds PTRACE_RELATION_LOCK across each list operation. The
//! individual locks protect Rust field access and are never held together.
//! PID namespace mappings pin linked identities until release unlinks them.

use alloc::sync::{Arc, Weak};

use super::{pid::Pid, ProcessControlBlock};
use crate::ipc::process_signal::ProcessSignalState;

#[derive(Default)]
pub(crate) struct Children {
    first: Weak<Pid>,
    last: Weak<Pid>,
    len: usize,
}

/// The PID identity stays in place when exec replaces a group leader.
#[derive(Default)]
pub(super) struct Sibling {
    owner: Weak<ProcessSignalState>,
    prev: Weak<Pid>,
    next: Weak<Pid>,
}

impl Sibling {
    fn unlink(self) {
        let Some(owner) = self.owner.upgrade() else {
            return;
        };
        let prev = self.prev.upgrade();
        let next = self.next.upgrade();
        if let Some(task) = &prev {
            task.sibling.lock().next = self.next.clone();
        }
        if let Some(task) = &next {
            task.sibling.lock().prev = self.prev.clone();
        }
        let mut children = owner.children().lock();
        if prev.is_none() {
            children.first = self.next;
        }
        if next.is_none() {
            children.last = self.prev;
        }
        children.len -= 1;
    }
}

impl Pid {
    pub(super) fn unlink_child_locked(&self) {
        let old = core::mem::take(&mut *self.sibling.lock());
        old.unlink();
    }

    pub(super) fn link_child_locked(self: &Arc<Self>, parent: &ProcessControlBlock) {
        let owner = parent.process_signal();
        let old = {
            let mut link = self.sibling.lock();
            if link.owner.as_ptr() == Arc::as_ptr(&owner) {
                return;
            }
            core::mem::take(&mut *link)
        };
        old.unlink();

        let prev = {
            let mut children = owner.children().lock();
            if children.len == 0 {
                children.first = Arc::downgrade(self);
            }
            children.len += 1;
            core::mem::replace(&mut children.last, Arc::downgrade(self))
        };
        if let Some(last) = prev.upgrade() {
            last.sibling.lock().next = Arc::downgrade(self);
        }
        let mut link = self.sibling.lock();
        link.owner = Arc::downgrade(&owner);
        link.prev = prev;
    }
}

impl ProcessSignalState {
    pub(super) fn first_child_locked(&self) -> Option<Arc<Pid>> {
        self.children().lock().first.upgrade()
    }

    pub(super) fn child_count_locked(&self) -> usize {
        self.children().lock().len
    }

    /// A cursor retained across a lock drop may have left this group. Its
    /// successor then belongs to a different list and the scan must restart.
    pub(super) fn next_child_locked(&self, previous: &Pid) -> Result<Option<Arc<Pid>>, ()> {
        let link = previous.sibling.lock();
        if !core::ptr::eq(link.owner.as_ptr(), self) {
            return Err(());
        }
        Ok(link.next.upgrade())
    }

    pub(super) fn owns_child_locked(&self, pid: &Pid) -> bool {
        core::ptr::eq(pid.sibling.lock().owner.as_ptr(), self)
    }
}
