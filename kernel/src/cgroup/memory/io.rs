//! Stable allocation ownership for stacked I/O and asynchronous writeback.
//!
//! This changes allocation lookup, never task membership. A scoped NOIO flag
//! restricts recovery while a stacked caller may still hold FS/MM resources.

use alloc::sync::Arc;
use core::{
    marker::PhantomData,
    sync::atomic::{AtomicU8, Ordering},
};

use crate::{
    libs::spinlock::SpinLock,
    process::{ProcessControlBlock, ProcessManager},
};

use super::{object::ObjectAccount, MemoryAccount};

#[derive(Clone, Debug)]
pub(crate) struct MemoryIoSource {
    account: Arc<MemoryAccount>,
    objects: Arc<ObjectAccount>,
}

impl MemoryIoSource {
    /// Capture both allocation owners from one controller generation. Nested
    /// I/O inherits the already captured source, even after task migration.
    pub(crate) fn current() -> Self {
        let task = ProcessManager::current_pcb();
        if let Some(source) = source_for_task(&task) {
            return source;
        }
        Self::from_task_generation(&task)
    }

    fn from_task_generation(task: &ProcessControlBlock) -> Self {
        let generation = task
            .task_cgroup_node()
            .resource_domain()
            .effective_memory_generation();
        Self {
            account: generation.account,
            objects: generation.object_account,
        }
    }

    /// Capture socket budget and object owners together on each attempt.
    /// Inherited I/O follows its usual offline routing. For a fresh task
    /// lookup, let budget admission reject a generation that went offline
    /// so the caller can retry against the task's new membership.
    pub(crate) fn current_socket_owners() -> (Arc<MemoryAccount>, Arc<ObjectAccount>) {
        let task = ProcessManager::current_pcb();
        if let Some(source) = source_for_task(&task) {
            return source.into_allocation_owners();
        }
        let source = Self::from_task_generation(&task);
        (source.account, source.objects)
    }

    /// Resolve both owners for a new allocation from the same I/O source.
    /// Only the page owner follows offline ancestors here.
    pub(crate) fn current_allocation_owners() -> (Arc<MemoryAccount>, Arc<ObjectAccount>) {
        Self::current().into_allocation_owners()
    }

    fn into_allocation_owners(self) -> (Arc<MemoryAccount>, Arc<ObjectAccount>) {
        (Self::online_page_account(self.account), self.objects)
    }

    /// Writeback uses the first page's existing memory receipt and entry's
    /// object receipt, analogous to Linux loop's first-bio memcg source.
    pub(crate) fn from_owners(account: &Arc<MemoryAccount>, objects: &Arc<ObjectAccount>) -> Self {
        Self {
            account: account.clone(),
            objects: objects.clone(),
        }
    }

    /// Existing pages remain charged to their old generation. Only new pages
    /// route through its nearest online ancestor; ObjectAccount already has
    /// its own serialized offline reparenting protocol.
    pub(super) fn page_account(&self) -> Arc<MemoryAccount> {
        Self::online_page_account(self.account.clone())
    }

    fn online_page_account(mut account: Arc<MemoryAccount>) -> Arc<MemoryAccount> {
        while !account.is_online() {
            let Some(parent) = account.parent() else {
                break;
            };
            account = parent.clone();
        }
        account
    }

    pub(super) fn object_account(&self) -> Arc<ObjectAccount> {
        self.objects.clone()
    }

    pub(crate) fn enter(&self) -> MemoryIoScope {
        MemoryIoScope::install(self.clone(), false)
    }
}

const INACTIVE: u8 = 0;
const ACTIVE: u8 = 1;
const NOIO: u8 = 2;

#[derive(Debug)]
pub(crate) struct MemoryIoContext {
    source: SpinLock<Option<MemoryIoSource>>,
    mode: AtomicU8,
}

impl MemoryIoContext {
    pub(crate) fn new() -> Self {
        Self {
            source: SpinLock::new(None),
            mode: AtomicU8::new(INACTIVE),
        }
    }
}

pub(super) fn source_for_task(task: &ProcessControlBlock) -> Option<MemoryIoSource> {
    let context = &task.memory_io_context;
    if context.mode.load(Ordering::Acquire) == INACTIVE {
        return None;
    }
    // A remote task may have changed or retired its source since the load.
    context.source.lock_irqsave().clone()
}

pub(crate) fn noio_active() -> bool {
    ProcessManager::current_pcb()
        .memory_io_context
        .mode
        .load(Ordering::Acquire)
        == NOIO
}

/// Scoped task-local state must retire on the entering task, in nesting order.
/// The guard deliberately cannot move to another executor or thread.
#[must_use]
pub(crate) struct MemoryIoScope {
    task: Arc<ProcessControlBlock>,
    previous: Option<MemoryIoSource>,
    previous_mode: u8,
    _task_local: PhantomData<*mut ()>,
}

impl MemoryIoScope {
    pub(crate) fn enter_noio() -> Self {
        Self::install(MemoryIoSource::current(), true)
    }

    fn install(source: MemoryIoSource, noio: bool) -> Self {
        let task = ProcessManager::current_pcb();
        let context = &task.memory_io_context;
        let (previous, previous_mode) = {
            let mut slot = context.source.lock_irqsave();
            let previous_mode = context.mode.load(Ordering::Relaxed);
            let previous = slot.replace(source);
            let mode = if noio || previous_mode == NOIO {
                NOIO
            } else {
                ACTIVE
            };
            context.mode.store(mode, Ordering::Release);
            (previous, previous_mode)
        };
        Self {
            task,
            previous,
            previous_mode,
            _task_local: PhantomData,
        }
    }
}

impl Drop for MemoryIoScope {
    fn drop(&mut self) {
        let retired = {
            let context = &self.task.memory_io_context;
            let mut slot = context.source.lock_irqsave();
            let retired = core::mem::replace(&mut *slot, self.previous.take());
            context.mode.store(self.previous_mode, Ordering::Release);
            retired
        };
        // Last owner destruction must not occur under the task state lock.
        drop(retired);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cgroup::memory::MemoryKind;

    #[test]
    fn source_reuses_object_owner_and_routes_only_new_pages_after_offline() {
        let root = MemoryAccount::new(90001, None).unwrap();
        let parent = MemoryAccount::new(90002, Some(root.clone())).unwrap();
        let leaf = MemoryAccount::new(90003, Some(parent.clone())).unwrap();
        let objects = ObjectAccount::new(&leaf).unwrap();
        let source = MemoryIoSource::from_owners(&leaf, &objects);
        let old_page = leaf.try_charge(MemoryKind::File, 1).unwrap();
        assert!(Arc::ptr_eq(&source.page_account(), &leaf));
        assert!(Arc::ptr_eq(&source.object_account(), &objects));
        leaf.offline();
        let (page_owner, object_owner) = source.clone().into_allocation_owners();
        assert!(Arc::ptr_eq(&page_owner, &parent));
        assert!(Arc::ptr_eq(&object_owner, &objects));
        assert!(Arc::ptr_eq(old_page.account(), &leaf));
        parent.offline();
        assert!(Arc::ptr_eq(&source.page_account(), &root));
        assert!(Arc::ptr_eq(&source.clone().object_account(), &objects));
    }
}
