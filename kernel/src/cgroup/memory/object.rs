//! Shared byte budgets for kernel objects, with objcg-style ancestor reparent.
//! Physical owners release their ObjectCharge only after returning memory.

use super::accounting::{
    ChargeFailure, ChargeFailureReason, KernelByteKind, MemoryAccount, MemoryCharge, MemoryKind,
    KERNEL_BYTE_KIND_COUNT,
};
use crate::{arch::MMArch, libs::spinlock::SpinLock, mm::MemoryManagementArch};
use alloc::{
    boxed::Box,
    sync::{Arc, Weak},
};
use system_error::SystemError;

const PAGE_BYTES: u64 = MMArch::PAGE_SIZE as u64;
const KINDS: [KernelByteKind; KERNEL_BYTE_KIND_COUNT] = [
    KernelByteKind::Stack,
    KernelByteKind::PageTables,
    KernelByteKind::SlabReclaimable,
    KernelByteKind::SlabUnreclaimable,
    KernelByteKind::KernelOther,
    KernelByteKind::Vmalloc,
];

#[derive(Debug)]
struct ObjectState {
    budget: MemoryCharge,
    bytes: u64,
    kinds: [u64; KERNEL_BYTE_KIND_COUNT],
}

#[derive(Debug)]
pub struct ObjectAccount {
    state: SpinLock<ObjectState>,
}

#[derive(Debug)]
#[must_use]
pub(crate) struct ObjectCharge {
    owner: Arc<ObjectAccount>,
    kind: KernelByteKind,
    bytes: u64,
}

impl ObjectCharge {
    /// Retire receipts after freeing their storage. Keep the aggregate
    /// charged until the end, without holding the account lock while the
    /// iterator releases nodes. Detached nodes keep independent receipts.
    pub(crate) fn release_batch(charges: impl Iterator<Item = Self>) {
        drop(charges.reduce(|mut sum, mut next| {
            if sum.kind == next.kind && Arc::ptr_eq(&sum.owner, &next.owner) {
                // Both receipts are included in the same live byte total.
                sum.bytes += next.bytes;
                next.bytes = 0;
            }
            sum
        }));
    }

    /// Borrow the stable owner without creating a separate objcg budget.
    pub(crate) fn owner(&self) -> &Arc<ObjectAccount> {
        &self.owner
    }

    pub(crate) fn bytes(&self) -> u64 {
        self.bytes
    }

    /// Finalize an unpublished allocation without another admission. Shared
    /// objcg tail pages are refunded from the aggregate, not per allocation.
    pub(crate) fn shrink_to(&mut self, kind: KernelByteKind, bytes: u64) {
        assert!(bytes <= self.bytes, "allocation exceeded its admitted plan");
        if kind == self.kind && bytes == self.bytes {
            return;
        }
        let mut state = self.owner.state.lock_irqsave();
        state
            .budget
            .account()
            .adjust_kernel_bytes(self.kind, self.bytes, false);
        state.kinds[self.kind as usize] -= self.bytes;
        state.bytes -= self.bytes - bytes;
        state
            .budget
            .account()
            .adjust_kernel_bytes(kind, bytes, true);
        state.kinds[kind as usize] += bytes;
        self.kind = kind;
        self.bytes = bytes;
        let excess = state.budget.pages() - pages(state.bytes);
        drop(
            state
                .budget
                .split_off(excess)
                .expect("object budget covers live bytes"),
        );
    }
}

struct ObjectLink {
    owner: Weak<ObjectAccount>,
    next: Option<Box<Self>>,
}

struct ObjectRegistry {
    head: SpinLock<Option<Box<ObjectLink>>>,
}

/// Fallible topology preparation is separate from registry publication. A
/// cancelled controller transaction leaves no weak node in the registry.
pub(crate) struct PreparedObjectAccount {
    owner: Arc<ObjectAccount>,
    link: Box<ObjectLink>,
}

impl PreparedObjectAccount {
    pub fn object_account(&self) -> &Arc<ObjectAccount> {
        &self.owner
    }

    /// Consumes preallocated metadata; cannot fail or allocate.
    pub fn publish(self) -> Arc<ObjectAccount> {
        self.publish_in(&OBJECTS)
    }

    fn publish_in(self, registry: &ObjectRegistry) -> Arc<ObjectAccount> {
        let Self { owner, mut link } = self;
        {
            let mut head = registry.head.lock_irqsave();
            // Serializes registration against the offline mark/list detach.
            owner.state.lock_irqsave().route_online();
            link.next = head.take();
            *head = Some(link);
        }
        owner
    }
}

static OBJECTS: ObjectRegistry = ObjectRegistry::new();

fn pages(bytes: u64) -> u64 {
    bytes / PAGE_BYTES + u64::from(!bytes.is_multiple_of(PAGE_BYTES))
}

impl ObjectAccount {
    /// Topology setup is fallible; neither charge nor free allocates metadata.
    pub fn new(account: &Arc<MemoryAccount>) -> Result<Arc<Self>, SystemError> {
        Ok(Self::prepare(account)?.publish())
    }

    /// Only for private selftest hierarchies that never go offline. Keep the
    /// real budget without publishing a weak link for a controller to prune.
    pub(crate) fn new_for_selftest(account: &Arc<MemoryAccount>) -> Result<Arc<Self>, SystemError> {
        Ok(Self::prepare(account)?.owner)
    }

    #[cfg(test)]
    fn new_in(
        account: &Arc<MemoryAccount>,
        registry: &ObjectRegistry,
    ) -> Result<Arc<Self>, SystemError> {
        Ok(Self::prepare(account)?.publish_in(registry))
    }

    pub(crate) fn prepare(
        account: &Arc<MemoryAccount>,
    ) -> Result<PreparedObjectAccount, SystemError> {
        let budget = account
            .try_charge(MemoryKind::KernelObject, 0)
            .map_err(|_| SystemError::ENOMEM)?;
        let owner = Arc::try_new(Self {
            state: SpinLock::new(ObjectState {
                budget,
                bytes: 0,
                kinds: [0; KERNEL_BYTE_KIND_COUNT],
            }),
        })
        .map_err(|_| SystemError::ENOMEM)?;
        let link = Box::try_new(ObjectLink {
            owner: Arc::downgrade(&owner),
            next: None,
        })
        .map_err(|_| SystemError::ENOMEM)?;
        Ok(PreparedObjectAccount { owner, link })
    }

    /// Classify the actual allocation using the allocator's own route. Large
    /// kmalloc-equivalent storage is kernel memory, but not slab memory.
    pub(crate) fn try_charge_allocation(
        self: &Arc<Self>,
        kind: KernelByteKind,
        layout: core::alloc::Layout,
    ) -> Result<ObjectCharge, ChargeFailure> {
        let kind = kind.for_allocation(layout);
        self.try_charge(
            kind,
            crate::mm::allocator::kernel_allocator::allocation_footprint(layout),
        )
    }

    /// Charge equal slots together, classifying each by its own layout.
    /// Detached nodes retain independent receipts and may retire in any order.
    pub(crate) fn try_charge_allocations<const N: usize>(
        self: &Arc<Self>,
        kind: KernelByteKind,
        layout: core::alloc::Layout,
    ) -> Result<[ObjectCharge; N], ChargeFailure> {
        const { assert!(N > 0) }
        let kind = kind.for_allocation(layout);
        let bytes = crate::mm::allocator::kernel_allocator::allocation_footprint(layout);
        let total = bytes.checked_mul(N as u64).ok_or_else(|| ChargeFailure {
            account: self.state.lock_irqsave().budget.account().clone(),
            reason: ChargeFailureReason::CounterOverflow,
            #[cfg(test)]
            request_kind: MemoryKind::KernelObject,
            requested_pages: pages(u64::MAX),
        })?;
        let mut remaining = Some(self.try_charge(kind, total)?);
        Ok(core::array::from_fn(|i| {
            if i == N - 1 {
                return remaining.take().unwrap();
            }
            remaining.as_mut().unwrap().bytes -= bytes;
            ObjectCharge {
                owner: self.clone(),
                kind,
                bytes,
            }
        }))
    }

    /// Nonblocking admission only. Reclaim/OOM retry belongs outside this lock.
    pub(crate) fn try_charge(
        self: &Arc<Self>,
        kind: KernelByteKind,
        bytes: u64,
    ) -> Result<ObjectCharge, ChargeFailure> {
        let mut state = self.state.lock_irqsave();
        state.route_online();
        let total = state
            .bytes
            .checked_add(bytes)
            .ok_or_else(|| ChargeFailure {
                account: state.budget.account().clone(),
                reason: ChargeFailureReason::CounterOverflow,
                #[cfg(test)]
                request_kind: MemoryKind::KernelObject,
                requested_pages: pages(bytes),
            })?;
        let extra = pages(total) - state.budget.pages();
        let reservation = state
            .budget
            .account()
            .try_charge(MemoryKind::KernelObject, extra)?;
        // Same owner/kind is established under this unique state lock. If this
        // invariant ever changes, the returned reservation safely rolls back.
        state
            .budget
            .merge(reservation)
            .expect("object budget owner changed under lock");
        state
            .budget
            .account()
            .adjust_kernel_bytes(kind, bytes, true);
        state.bytes = total;
        state.kinds[kind as usize] += bytes;
        Ok(ObjectCharge {
            owner: self.clone(),
            kind,
            bytes,
        })
    }
}

impl ObjectState {
    fn route_online(&mut self) {
        if self.budget.account().is_online() {
            return;
        }
        let mut target = self.budget.account().clone();
        while !target.is_online() {
            target = target
                .parent()
                .expect("root memory account remains online")
                .clone();
        }
        self.reparent(&target);
    }

    fn reparent(&mut self, target: &Arc<MemoryAccount>) {
        let old = self.budget.account().clone();
        self.budget
            .reparent_to_ancestor(target)
            .expect("object target must be an ancestor");
        for kind in KINDS {
            old.reparent_kernel_bytes(target, kind, self.kinds[kind as usize]);
        }
    }
}

impl ObjectRegistry {
    const fn new() -> Self {
        Self {
            head: SpinLock::new(None),
        }
    }

    /// Caller holds cgroup UPDATE_LOCK, serializing topology offline operations.
    /// Detach under the registry lock, then upgrade/destroy metadata outside it.
    fn offline(&self, account: &Arc<MemoryAccount>) -> Result<(), SystemError> {
        if account.parent().is_none() {
            return Err(SystemError::EINVAL);
        }
        let mut pending = {
            let mut head = self.head.lock_irqsave();
            account.offline();
            head.take()
        };
        let mut live = None;
        while let Some(mut link) = pending {
            pending = link.next.take();
            if let Some(owner) = link.owner.upgrade() {
                {
                    let mut state = owner.state.lock_irqsave();
                    if Arc::ptr_eq(state.budget.account(), account) {
                        state.route_online();
                    }
                }
                // Last strong object owner may destroy an account chain; do
                // not do that under the registry IRQ lock.
                drop(owner);
                link.next = live;
                live = Some(link);
            }
            // A dead weak link is likewise destroyed outside registry locks.
        }
        if let Some(mut live) = live {
            let mut tail = &mut live;
            while tail.next.is_some() {
                tail = tail.next.as_mut().unwrap();
            }
            let mut head = self.head.lock_irqsave();
            tail.next = head.take();
            *head = Some(live);
        }
        Ok(())
    }
}

/// Must be called from the serialized cgroup topology transaction, not IRQ/free.
pub(crate) fn offline_memory_account(account: &Arc<MemoryAccount>) -> Result<(), SystemError> {
    OBJECTS.offline(account)
}

impl Drop for ObjectCharge {
    fn drop(&mut self) {
        if self.bytes == 0 {
            return;
        }
        let mut state = self.owner.state.lock_irqsave();
        state
            .budget
            .account()
            .adjust_kernel_bytes(self.kind, self.bytes, false);
        state.bytes -= self.bytes;
        state.kinds[self.kind as usize] -= self.bytes;
        let excess = state.budget.pages() - pages(state.bytes);
        drop(
            state
                .budget
                .split_off(excess)
                .expect("object budget covers live bytes"),
        );
    }
}

#[cfg(test)]
mod tests {
    extern crate std;

    use super::super::accounting::MemoryPolicy;
    use super::*;
    use std::{
        sync::Barrier,
        thread,
        time::{Duration, Instant},
    };

    fn wait_for_offline(account: &MemoryAccount) -> bool {
        let deadline = Instant::now() + Duration::from_secs(5);
        while account.is_online() {
            if Instant::now() >= deadline {
                return false;
            }
            thread::yield_now();
        }
        true
    }

    fn assert_empty(account: &MemoryAccount) {
        let snapshot = account.snapshot();
        assert_eq!(snapshot.current, 0);
        assert_eq!(snapshot.local_current, 0);
        assert_eq!(
            snapshot.kernel_bytes,
            [0; crate::cgroup::memory::accounting::KERNEL_BYTE_KIND_COUNT]
        );
    }

    #[test]
    fn finalized_receipt_keeps_reparented_account_and_class() {
        let registry = ObjectRegistry::new();
        let root = MemoryAccount::new(0x29911, None).unwrap();
        let leaf = MemoryAccount::new(0x29912, Some(root.clone())).unwrap();
        let owner = ObjectAccount::new_in(&leaf, &registry).unwrap();
        let mut receipt = owner
            .try_charge(KernelByteKind::Vmalloc, 2 * PAGE_BYTES + 1)
            .unwrap();
        registry.offline(&leaf).unwrap();
        receipt.shrink_to(KernelByteKind::Vmalloc, 2 * PAGE_BYTES + 1);
        assert_eq!(root.current_pages(), 3);
        assert_eq!(
            root.snapshot().kernel_bytes[KernelByteKind::Vmalloc as usize],
            2 * PAGE_BYTES + 1
        );
        receipt.shrink_to(KernelByteKind::KernelOther, 2 * PAGE_BYTES + 1);
        assert_eq!(root.current_pages(), 3);
        assert_eq!(
            root.snapshot().kernel_bytes[KernelByteKind::KernelOther as usize],
            2 * PAGE_BYTES + 1
        );
        receipt.shrink_to(KernelByteKind::KernelOther, PAGE_BYTES);
        assert_eq!(leaf.current_pages(), 0);
        assert_eq!(leaf.snapshot().kernel_bytes, [0; KERNEL_BYTE_KIND_COUNT]);
        assert_eq!(root.current_pages(), 1);
        assert_eq!(
            root.snapshot().kernel_bytes[KernelByteKind::KernelOther as usize],
            PAGE_BYTES
        );
        assert_eq!(
            root.snapshot().kernel_bytes[KernelByteKind::Vmalloc as usize],
            0
        );
        drop(receipt);
        assert_eq!(root.current_pages(), 0);
    }

    #[test]
    fn shrink_reclassifies_bytes_and_refunds_only_aggregate_tail() {
        let root = MemoryAccount::new(0x29901, None).unwrap();
        let owner = ObjectAccount::new(&root).unwrap();
        let mut first = owner
            .try_charge(KernelByteKind::SlabUnreclaimable, PAGE_BYTES + 1)
            .unwrap();
        let tail = owner
            .try_charge(KernelByteKind::SlabUnreclaimable, 1)
            .unwrap();
        first.shrink_to(KernelByteKind::Vmalloc, PAGE_BYTES);
        assert_eq!(root.current_pages(), 2);
        first.shrink_to(KernelByteKind::Vmalloc, PAGE_BYTES - 1);
        let snapshot = root.snapshot();
        assert_eq!(snapshot.current, 1);
        assert_eq!(
            snapshot.kernel_bytes[KernelByteKind::Vmalloc as usize],
            PAGE_BYTES - 1
        );
        assert_eq!(
            snapshot.kernel_bytes[KernelByteKind::SlabUnreclaimable as usize],
            1
        );
        drop(first);
        assert_eq!(root.current_pages(), 1);
        drop(tail);
        assert_eq!(root.current_pages(), 0);
    }

    #[test]
    fn concurrent_mixed_byte_charges_share_and_release_the_same_budget() {
        let registry = ObjectRegistry::new();
        let root = MemoryAccount::new(1, None).unwrap();
        let parent = MemoryAccount::new(2, Some(root.clone())).unwrap();
        let leaf = MemoryAccount::new(3, Some(parent.clone())).unwrap();
        let object = ObjectAccount::new_in(&leaf, &registry).unwrap();
        let barrier = Barrier::new(8);
        thread::scope(|scope| {
            for worker in 0..8_u64 {
                let object = &object;
                let barrier = &barrier;
                scope.spawn(move || {
                    let mut random = worker + 1;
                    barrier.wait();
                    for _ in 0..2000 {
                        let mut tokens: [Option<ObjectCharge>; 4] = core::array::from_fn(|_| None);
                        for slot in &mut tokens {
                            random ^= random << 13;
                            random ^= random >> 7;
                            random ^= random << 17;
                            let size = [0, 1, PAGE_BYTES - 1, PAGE_BYTES, PAGE_BYTES + 1]
                                [(random % 5) as usize];
                            *slot = Some(
                                object
                                    .try_charge(KINDS[(random % 4) as usize], size)
                                    .unwrap(),
                            );
                        }
                        // Keep several differently sized live tokens while other threads
                        // merge/split the one rounded budget; vary the free order too.
                        if random & 7 == 0 {
                            thread::yield_now();
                        }
                        for index in 0..4 {
                            drop(tokens[((random as usize & 3) + index) % 4].take());
                        }
                    }
                });
            }
        });
        // Snapshots are checked only after joining: their separate atomic fields
        // deliberately do not promise a consistent snapshot during mutations.
        for account in [&root, &parent, &leaf] {
            assert_empty(account);
        }
        let state = object.state.lock_irqsave();
        assert_eq!(state.bytes, 0);
        assert_eq!(
            state.kinds,
            [0; crate::cgroup::memory::accounting::KERNEL_BYTE_KIND_COUNT]
        );
        assert_eq!(state.budget.pages(), 0);
    }

    #[test]
    fn registration_while_offline_list_is_detached_survives_ancestor_offline() {
        let registry = ObjectRegistry::new();
        let root = MemoryAccount::new(1, None).unwrap();
        let parent = MemoryAccount::new(2, Some(root.clone())).unwrap();
        let leaf = MemoryAccount::new(3, Some(parent.clone())).unwrap();
        let old = ObjectAccount::new_in(&leaf, &registry).unwrap();
        let old_charge = old
            .try_charge(KernelByteKind::Stack, PAGE_BYTES + 1)
            .unwrap();
        let held = old.state.lock_irqsave();
        let fresh = thread::scope(|scope| {
            let offliner = scope.spawn(|| registry.offline(&leaf).unwrap());
            let detached = wait_for_offline(&leaf);
            let (sender, receiver) = std::sync::mpsc::channel();
            let registry_ref = &registry;
            let leaf_ref = &leaf;
            let registrar = scope.spawn(move || {
                let object = ObjectAccount::new_in(leaf_ref, registry_ref).unwrap();
                sender.send(object).unwrap();
            });
            let result = receiver.recv_timeout(Duration::from_secs(5));
            // Release the state lock before reporting timeout/joining, so a
            // registry-lock regression cannot leave this test's cleanup blocked.
            drop(held);
            offliner.join().unwrap();
            registrar.join().unwrap();
            assert!(detached, "offline did not reach its detached-list phase");
            result.expect("publication must not wait for an unrelated object's state lock")
        });
        let fresh_charge = fresh
            .try_charge(KernelByteKind::PageTables, PAGE_BYTES - 1)
            .unwrap();
        assert!(Arc::ptr_eq(
            fresh.state.lock_irqsave().budget.account(),
            &parent
        ));
        registry.offline(&parent).unwrap();
        // Do not charge again before checking: lazy rerouting would conceal a
        // newly registered link lost by the detached-list splice.
        assert!(Arc::ptr_eq(
            fresh.state.lock_irqsave().budget.account(),
            &root
        ));
        assert!(Arc::ptr_eq(
            old.state.lock_irqsave().budget.account(),
            &root
        ));
        assert_empty(&leaf);
        assert_empty(&parent);
        assert_eq!(root.snapshot().current, 3);
        assert_eq!(
            root.snapshot().kernel_bytes,
            [PAGE_BYTES + 1, PAGE_BYTES - 1, 0, 0, 0, 0]
        );
        drop(old_charge);
        drop(fresh_charge);
        assert_empty(&root);
    }

    #[test]
    fn grouped_slots_retire_individually_across_reparent() {
        let registry = ObjectRegistry::new();
        let root = MemoryAccount::new(1, None).unwrap();
        let leaf = MemoryAccount::new(2, Some(root.clone())).unwrap();
        let object = ObjectAccount::new_in(&leaf, &registry).unwrap();
        let kind = KernelByteKind::SlabUnreclaimable;
        let layout = core::alloc::Layout::new::<[u8; 1024]>();
        leaf.set_policy(MemoryPolicy {
            max: Some(1),
            ..Default::default()
        });
        assert!(object.try_charge_allocations::<5>(kind, layout).is_err());
        assert_empty(&leaf);

        let [a, b, c] = object.try_charge_allocations(kind, layout).unwrap();
        assert_eq!(leaf.snapshot().kernel_bytes[kind as usize], 3072);
        drop(b);
        registry.offline(&leaf).unwrap();
        assert_empty(&leaf);
        assert_eq!(root.snapshot().kernel_bytes[kind as usize], 2048);
        drop(c);
        assert_eq!(root.snapshot().kernel_bytes[kind as usize], 1024);
        drop(a);
        assert_empty(&root);

        // A failed second allocation drops its receipt and all unused slots.
        let mut slots = object
            .try_charge_allocations::<3>(kind, layout)
            .unwrap()
            .into_iter();
        let first = slots.next().unwrap();
        drop(slots.next());
        drop(slots);
        assert_eq!(root.snapshot().kernel_bytes[kind as usize], 1024);
        drop(first);
        assert_empty(&root);
    }

    #[test]
    fn batched_retirement_preserves_detached_and_unrelated_charges() {
        let registry = ObjectRegistry::new();
        let root = MemoryAccount::new(1, None).unwrap();
        let leaf = MemoryAccount::new(2, Some(root.clone())).unwrap();
        let owner = ObjectAccount::new_in(&leaf, &registry).unwrap();
        let peer = ObjectAccount::new_in(&root, &registry).unwrap();
        let kind = KernelByteKind::SlabUnreclaimable;
        let layout = core::alloc::Layout::new::<[u8; 2048]>();
        let [a, b, c, detached] = owner.try_charge_allocations(kind, layout).unwrap();
        let other_kind = owner.try_charge(KernelByteKind::Stack, 42).unwrap();
        let other_owner = peer.try_charge(kind, 128).unwrap();
        registry.offline(&leaf).unwrap();
        assert_empty(&leaf);
        ObjectCharge::release_batch([a, other_kind, b, other_owner, c].into_iter());
        assert_eq!(root.snapshot().current, 1);
        assert_eq!(root.snapshot().kernel_bytes[kind as usize], 2048);
        ObjectCharge::release_batch(core::iter::once(detached));
        ObjectCharge::release_batch(core::iter::empty());
        assert_empty(&root);
    }

    #[test]
    fn buddy_bytes_reparent_without_becoming_slab() {
        let registry = ObjectRegistry::new();
        let root = MemoryAccount::new(1, None).unwrap();
        let parent = MemoryAccount::new(2, Some(root.clone())).unwrap();
        let leaf = MemoryAccount::new(3, Some(parent.clone())).unwrap();
        let object = ObjectAccount::new_in(&leaf, &registry).unwrap();
        let charge = object
            .try_charge_allocation(
                KernelByteKind::SlabUnreclaimable,
                core::alloc::Layout::new::<[u8; 2064]>(),
            )
            .unwrap();
        let other = KernelByteKind::KernelOther as usize;
        assert_eq!(leaf.snapshot().kernel_bytes[other], PAGE_BYTES);
        registry.offline(&leaf).unwrap();
        assert_empty(&leaf);
        assert_eq!(parent.snapshot().kernel_bytes[other], PAGE_BYTES);
        registry.offline(&parent).unwrap();
        assert_empty(&parent);
        assert_eq!(root.snapshot().kernel_bytes[other], PAGE_BYTES);
        assert_eq!(
            root.snapshot().kernel_bytes[KernelByteKind::SlabUnreclaimable as usize],
            0
        );
        assert_eq!(root.current_pages(), 1);
        drop(charge);
        assert_empty(&root);
    }

    #[test]
    fn last_object_owner_dropped_during_detached_walk_is_pruned() {
        let registry = ObjectRegistry::new();
        let root = MemoryAccount::new(1, None).unwrap();
        let parent = MemoryAccount::new(2, Some(root.clone())).unwrap();
        let leaf = MemoryAccount::new(3, Some(parent.clone())).unwrap();
        // Registry prepends: the blocked live object is visited before doomed.
        let doomed = ObjectAccount::new_in(&leaf, &registry).unwrap();
        let weak = Arc::downgrade(&doomed);
        let doomed_charge = doomed
            .try_charge(KernelByteKind::SlabUnreclaimable, 1)
            .unwrap();
        let blocker = ObjectAccount::new_in(&leaf, &registry).unwrap();
        let charge = blocker
            .try_charge(KernelByteKind::PageTables, PAGE_BYTES)
            .unwrap();
        let held = blocker.state.lock_irqsave();
        thread::scope(|scope| {
            let offliner = scope.spawn(|| registry.offline(&leaf).unwrap());
            let detached = wait_for_offline(&leaf);
            drop(doomed_charge);
            drop(doomed);
            let destroyed = weak.upgrade().is_none();
            drop(held);
            offliner.join().unwrap();
            assert!(detached);
            assert!(destroyed);
        });
        {
            let head = registry.head.lock_irqsave();
            assert!(head.is_some());
            assert!(head.as_ref().unwrap().next.is_none());
        }
        registry.offline(&parent).unwrap();
        assert!(Arc::ptr_eq(
            blocker.state.lock_irqsave().budget.account(),
            &root
        ));
        assert_empty(&leaf);
        assert_empty(&parent);
        drop(charge);
        assert_empty(&root);
    }

    #[test]
    fn private_selftest_owner_charges_ancestors_without_a_registry_link() {
        let root = MemoryAccount::new(1, None).unwrap();
        let leaf = MemoryAccount::new(2, Some(root.clone())).unwrap();
        let object = ObjectAccount::new_for_selftest(&leaf).unwrap();
        assert_eq!(Arc::weak_count(&object), 0);
        let charge = object
            .try_charge(KernelByteKind::SlabReclaimable, 1)
            .unwrap();
        assert_eq!(leaf.current_pages(), 1);
        assert_eq!(root.current_pages(), 1);
        drop(object);
        assert_eq!(leaf.current_pages(), 1);
        drop(charge);
        assert_empty(&leaf);
        assert_empty(&root);
    }

    #[test]
    fn cancelled_preparation_does_not_publish_a_weak_registry_node() {
        let root = MemoryAccount::new(1, None).unwrap();
        let prepared = ObjectAccount::prepare(&root).unwrap();
        let object = prepared.object_account().clone();
        assert_eq!(Arc::weak_count(&object), 1);
        drop(prepared);
        assert_eq!(Arc::weak_count(&object), 0);
        let weak = Arc::downgrade(&object);
        drop(object);
        assert!(weak.upgrade().is_none());
        assert_empty(&root);
    }

    #[test]
    fn prepared_object_published_after_offline_routes_to_live_ancestor() {
        let registry = ObjectRegistry::new();
        let root = MemoryAccount::new(1, None).unwrap();
        let parent = MemoryAccount::new(2, Some(root.clone())).unwrap();
        let leaf = MemoryAccount::new(3, Some(parent.clone())).unwrap();
        let prepared = ObjectAccount::prepare(&leaf).unwrap();
        registry.offline(&leaf).unwrap();
        registry.offline(&parent).unwrap();
        let object = prepared.publish_in(&registry);
        assert_eq!(Arc::weak_count(&object), 1);
        assert!(Arc::ptr_eq(
            object.state.lock_irqsave().budget.account(),
            &root
        ));
        let charge = object
            .try_charge(KernelByteKind::SlabReclaimable, PAGE_BYTES + 1)
            .unwrap();
        assert_empty(&leaf);
        assert_empty(&parent);
        assert_eq!(root.snapshot().current, 2);
        assert_eq!(
            root.snapshot().kernel_bytes,
            [0, 0, PAGE_BYTES + 1, 0, 0, 0]
        );
        drop(charge);
        assert_empty(&root);
    }

    #[test]
    fn aggregate_byte_statistics_are_bounded_by_root_budget() {
        use super::super::accounting::PAGE_COUNTER_MAX;
        let registry = ObjectRegistry::new();
        let root = MemoryAccount::new(1, None).unwrap();
        let first = ObjectAccount::new_in(&root, &registry).unwrap();
        let second = ObjectAccount::new_in(&root, &registry).unwrap();
        let failure = first
            .try_charge(KernelByteKind::SlabUnreclaimable, u64::MAX)
            .unwrap_err();
        assert_eq!(failure.reason, ChargeFailureReason::CounterOverflow);
        assert_eq!(root.snapshot().current, 0);
        assert_eq!(
            root.snapshot().kernel_bytes,
            [0; crate::cgroup::memory::accounting::KERNEL_BYTE_KIND_COUNT]
        );

        let a_bytes = (PAGE_COUNTER_MAX - 1) * PAGE_BYTES;
        let a = first
            .try_charge(KernelByteKind::SlabUnreclaimable, a_bytes)
            .unwrap();
        let b = second
            .try_charge(KernelByteKind::PageTables, PAGE_BYTES)
            .unwrap();
        assert_eq!(root.snapshot().current, PAGE_COUNTER_MAX);
        assert_eq!(
            root.snapshot().kernel_bytes,
            [0, PAGE_BYTES, 0, a_bytes, 0, 0]
        );
        assert_eq!(
            second
                .try_charge(KernelByteKind::Stack, 1)
                .unwrap_err()
                .reason,
            ChargeFailureReason::CounterOverflow
        );
        assert_eq!(
            root.snapshot().kernel_bytes,
            [0, PAGE_BYTES, 0, a_bytes, 0, 0]
        );
        assert_eq!(second.state.lock_irqsave().bytes, PAGE_BYTES);
        drop(b);
        let replacement = second
            .try_charge(KernelByteKind::Stack, PAGE_BYTES)
            .unwrap();
        drop(a);
        drop(replacement);
        assert_eq!(root.snapshot().current, 0);
        assert_eq!(
            root.snapshot().kernel_bytes,
            [0; crate::cgroup::memory::accounting::KERNEL_BYTE_KIND_COUNT]
        );
    }

    #[test]
    fn kinds_share_one_tail_and_roll_back_failed_growth() {
        let registry = ObjectRegistry::new();
        let root = MemoryAccount::new(1, None).unwrap();
        let leaf = MemoryAccount::new(2, Some(root.clone())).unwrap();
        leaf.set_policy(MemoryPolicy {
            max: Some(1),
            ..Default::default()
        });
        let object = ObjectAccount::new_in(&leaf, &registry).unwrap();
        let a = object
            .try_charge(KernelByteKind::SlabUnreclaimable, 64)
            .unwrap();
        let b = object
            .try_charge(KernelByteKind::SlabReclaimable, PAGE_BYTES - 64)
            .unwrap();
        assert_eq!(leaf.snapshot().current, 1);
        assert!(object.try_charge(KernelByteKind::Stack, 1).is_err());
        assert_eq!(
            leaf.snapshot().kernel_bytes,
            [0, 0, PAGE_BYTES - 64, 64, 0, 0]
        );
        drop(a);
        assert_eq!(leaf.snapshot().current, 1);
        drop(b);
        assert_eq!(root.snapshot().current, 0);
    }

    #[test]
    fn whole_pages_and_multigeneration_reparent() {
        let registry = ObjectRegistry::new();
        let root = MemoryAccount::new(1, None).unwrap();
        let parent = MemoryAccount::new(2, Some(root.clone())).unwrap();
        let leaf = MemoryAccount::new(3, Some(parent.clone())).unwrap();
        let object = ObjectAccount::new_in(&leaf, &registry).unwrap();
        let stack = object
            .try_charge(KernelByteKind::Stack, 2 * PAGE_BYTES)
            .unwrap();
        let table = object
            .try_charge(KernelByteKind::PageTables, PAGE_BYTES)
            .unwrap();
        registry.offline(&leaf).unwrap();
        assert_eq!(leaf.snapshot().current, 0);
        assert_eq!(
            leaf.snapshot().kernel_bytes,
            [0; crate::cgroup::memory::accounting::KERNEL_BYTE_KIND_COUNT]
        );
        assert_eq!(parent.snapshot().local_current, 3);
        registry.offline(&parent).unwrap();
        assert_eq!(parent.snapshot().current, 0);
        assert_eq!(root.snapshot().current, 3);
        assert_eq!(
            root.snapshot().kernel_bytes,
            [2 * PAGE_BYTES, PAGE_BYTES, 0, 0, 0, 0]
        );
        drop(stack);
        drop(table);
        assert_eq!(root.snapshot().current, 0);
        assert_eq!(
            root.snapshot().kernel_bytes,
            [0; crate::cgroup::memory::accounting::KERNEL_BYTE_KIND_COUNT]
        );
    }

    #[test]
    fn newly_registered_account_routes_past_offline_owner() {
        let registry = ObjectRegistry::new();
        let root = MemoryAccount::new(1, None).unwrap();
        let leaf = MemoryAccount::new(2, Some(root.clone())).unwrap();
        registry.offline(&leaf).unwrap();
        let object = ObjectAccount::new_in(&leaf, &registry).unwrap();
        let token = object
            .try_charge(KernelByteKind::SlabUnreclaimable, 1)
            .unwrap();
        assert_eq!(leaf.snapshot().current, 0);
        assert_eq!(root.snapshot().local_current, 1);
        drop(token);
        assert_eq!(root.snapshot().current, 0);
    }

    #[test]
    fn physical_owner_returns_storage_before_uncharge() {
        struct Owner {
            storage: Option<Box<[u8; 4096]>>,
            account: Arc<MemoryAccount>,
            charge: Option<ObjectCharge>,
        }
        impl Drop for Owner {
            fn drop(&mut self) {
                assert_eq!(self.account.snapshot().current, 1);
                drop(self.storage.take());
                assert_eq!(self.account.snapshot().current, 1);
                drop(self.charge.take());
                assert_eq!(self.account.snapshot().current, 0);
            }
        }
        let registry = ObjectRegistry::new();
        let root = MemoryAccount::new(1, None).unwrap();
        let object = ObjectAccount::new_in(&root, &registry).unwrap();
        let owner = Owner {
            storage: Some(Box::try_new([0; 4096]).unwrap()),
            account: root.clone(),
            charge: Some(
                object
                    .try_charge(KernelByteKind::PageTables, PAGE_BYTES)
                    .unwrap(),
            ),
        };
        assert_eq!(root.snapshot().current, 1);
        drop(owner);
        assert_eq!(root.snapshot().current, 0);
    }
}
