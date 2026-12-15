//! Strong notification ownership with pre-reserved, physically accounted slots.
use crate::mm::allocator::heap::{self, AllocationCharge};
use alloc::{sync::Arc, vec::Vec};
use core::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use system_error::SystemError;

use crate::{
    cgroup::memory::{
        accounting::KernelByteKind,
        object::{ObjectAccount, ObjectCharge},
    },
    libs::rwlock::RwLock,
    mm::allocation::MemoryAllocationError,
    net::socket::inet::InetSocket,
};

pub(crate) const BOUND_BATCH: usize = 32;

/// Protocol polling cannot acknowledge task-only listener stock work. One
/// namespace task walks a captured finite range, sixteen slots per iteration.
pub(crate) struct RefillRequests {
    requested: AtomicU64,
    completed: AtomicU64,
}

/// The namespace poller owns the cursor across both of its polling paths.
#[derive(Default)]
pub(crate) struct RefillSweep {
    epoch: u64,
    end: usize,
    cursor: usize,
}

impl RefillRequests {
    pub(crate) fn new() -> Self {
        Self {
            requested: AtomicU64::new(0),
            completed: AtomicU64::new(0),
        }
    }

    pub(crate) fn request(&self) {
        self.requested.fetch_add(1, Ordering::Release);
    }

    pub(crate) fn pending(&self) -> bool {
        self.requested.load(Ordering::Acquire) != self.completed.load(Ordering::Acquire)
    }

    pub(crate) fn run_batch(
        &self,
        sweep: &mut RefillSweep,
        current_end: impl FnOnce() -> usize,
        visit: impl FnOnce(usize, usize),
    ) {
        if sweep.cursor == sweep.end {
            let epoch = self.requested.load(Ordering::Acquire);
            if epoch == self.completed.load(Ordering::Acquire) {
                return;
            }
            // Capture the range after acquiring the request. Otherwise a
            // listener published beyond an old end can be acknowledged unseen.
            sweep.epoch = epoch;
            sweep.end = current_end();
            sweep.cursor = 0;
        }

        if sweep.cursor < sweep.end {
            let end = sweep.cursor.saturating_add(16).min(sweep.end);
            visit(sweep.cursor, end);
            sweep.cursor = end;
        }
        if sweep.cursor == sweep.end {
            // A request made during the scan belongs to the next sweep.
            self.completed.store(sweep.epoch, Ordering::Release);
        }
    }
}

#[cfg(test)]
mod refill_tests {
    use super::*;

    #[test]
    fn request_during_empty_snapshot_is_not_acknowledged() {
        let requests = RefillRequests::new();
        let mut sweep = RefillSweep::default();
        requests.run_batch(&mut sweep, || panic!("idle scan"), |_, _| unreachable!());
        requests.request();
        requests.run_batch(
            &mut sweep,
            || {
                requests.request();
                0
            },
            |_, _| unreachable!(),
        );
        assert!(requests.pending());
        requests.run_batch(
            &mut sweep,
            || 1,
            |start, end| assert_eq!((start, end), (0, 1)),
        );
        assert!(!requests.pending());
    }

    #[test]
    fn last_batch_only_completes_its_captured_epoch() {
        let requests = RefillRequests::new();
        let mut sweep = RefillSweep::default();
        requests.request();
        requests.run_batch(
            &mut sweep,
            || 17,
            |start, end| assert_eq!((start, end), (0, 16)),
        );
        assert!(requests.pending());
        requests.run_batch(
            &mut sweep,
            || panic!("resampled range"),
            |start, end| {
                assert_eq!((start, end), (16, 17));
                requests.request();
            },
        );
        assert!(requests.pending());
        requests.run_batch(
            &mut sweep,
            || 2,
            |start, end| assert_eq!((start, end), (0, 2)),
        );
        assert!(!requests.pending());
    }
}

enum Slot {
    Vacant,
    Reserved(u64),
    Bound(u64, Arc<dyn InetSocket>),
}

struct Storage {
    // The array physically dies before its receipt. Vacancies retain capacity.
    slots: Vec<Slot>,
    _charge: Option<ObjectCharge>,
}

impl Storage {
    fn contains(&self, socket: &dyn InetSocket) -> bool {
        self.slots
            .iter()
            .any(|slot| matches!(slot, Slot::Bound(_, bound) if core::ptr::addr_eq(bound.as_ref(), socket)))
    }

    fn prepare(
        creator: &Arc<ObjectAccount>,
        capacity: usize,
    ) -> Result<Self, MemoryAllocationError> {
        let (mut slots, charge) =
            heap::object_vec::<Slot>(creator, KernelByteKind::SlabUnreclaimable, capacity)?;
        for _ in 0..capacity {
            slots.push(Slot::Vacant);
        }
        Ok(Self {
            slots,
            _charge: Some(charge),
        })
    }
}

impl Drop for Storage {
    fn drop(&mut self) {
        heap::drop_vec(
            core::mem::take(&mut self.slots),
            self._charge.take().map(AllocationCharge::Object),
        );
    }
}

pub(crate) struct BoundRegistry {
    storage: RwLock<Storage>,
    next_id: AtomicU64,
    bound_count: AtomicUsize,
}

impl BoundRegistry {
    pub(crate) fn new() -> Self {
        Self {
            storage: RwLock::new(Storage {
                slots: Vec::new(),
                _charge: None,
            }),
            next_id: AtomicU64::new(1),
            bound_count: AtomicUsize::new(0),
        }
    }

    fn next_id(&self) -> Result<u64, SystemError> {
        self.next_id
            .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |id| id.checked_add(1))
            .map_err(|_| SystemError::EOVERFLOW)
    }

    pub(crate) fn reserve(
        self: &Arc<Self>,
        creator: &Arc<ObjectAccount>,
    ) -> Result<BoundSlotReservation, MemoryAllocationError> {
        let id = self.next_id()?;
        loop {
            let old_len = {
                let mut storage = self.storage.write();
                if let Some(index) = storage
                    .slots
                    .iter()
                    .position(|slot| matches!(slot, Slot::Vacant))
                {
                    storage.slots[index] = Slot::Reserved(id);
                    return Ok(BoundSlotReservation {
                        registry: self.clone(),
                        index,
                        id,
                        active: true,
                    });
                }
                storage.slots.len()
            };
            let capacity = if old_len == 0 {
                4
            } else {
                old_len.checked_mul(2).ok_or(SystemError::EOVERFLOW)?
            };
            let prepared = Storage::prepare(creator, capacity);
            let mut storage = self.storage.write();
            // A competitor may have closed a socket while preparation failed.
            if let Some(index) = storage
                .slots
                .iter()
                .position(|slot| matches!(slot, Slot::Vacant))
            {
                storage.slots[index] = Slot::Reserved(id);
                drop(storage);
                drop(prepared);
                return Ok(BoundSlotReservation {
                    registry: self.clone(),
                    index,
                    id,
                    active: true,
                });
            }
            let mut prepared = match prepared {
                Ok(prepared) => prepared,
                Err(error) => {
                    drop(storage);
                    return Err(error);
                }
            };
            if storage.slots.len() > capacity {
                drop(storage);
                drop(prepared);
                continue;
            }
            let index = storage.slots.len();
            for (old, new) in storage.slots.iter_mut().zip(prepared.slots.iter_mut()) {
                *new = core::mem::replace(old, Slot::Vacant);
            }
            // Equal capacity can occur only after another grow. Its full table
            // needs a larger candidate, never an out-of-bounds reservation.
            if index == capacity {
                for (old, new) in storage.slots.iter_mut().zip(prepared.slots.iter_mut()) {
                    *old = core::mem::replace(new, Slot::Vacant);
                }
                drop(storage);
                drop(prepared);
                continue;
            }
            prepared.slots[index] = Slot::Reserved(id);
            let retired = core::mem::replace(&mut *storage, prepared);
            drop(storage);
            drop(retired);
            return Ok(BoundSlotReservation {
                registry: self.clone(),
                index,
                id,
                active: true,
            });
        }
    }

    pub(crate) fn contains(&self, socket: &dyn InetSocket) -> bool {
        self.storage.read().contains(socket)
    }

    pub(crate) fn publish(&self, index: usize, id: u64, socket: Arc<dyn InetSocket>) -> bool {
        let mut storage = self.storage.write();
        assert!(matches!(storage.slots.get(index), Some(Slot::Reserved(actual)) if *actual == id));
        let already_bound = storage.contains(socket.as_ref());
        if already_bound {
            storage.slots[index] = Slot::Vacant;
        } else {
            storage.slots[index] = Slot::Bound(id, socket.clone());
            self.bound_count.fetch_add(1, Ordering::Release);
        }
        // The input pin is retired after the registry guard, including the
        // idempotent case where this is its last otherwise-live reference.
        drop(storage);
        drop(socket);
        !already_bound
    }

    pub(crate) fn cancel(&self, index: usize, id: u64) {
        let mut storage = self.storage.write();
        if matches!(storage.slots.get(index), Some(Slot::Reserved(actual)) if *actual == id) {
            storage.slots[index] = Slot::Vacant;
        }
    }

    pub(crate) fn unpublish(&self, index: usize, id: u64) {
        let retired = {
            let mut storage = self.storage.write();
            if matches!(storage.slots.get(index), Some(Slot::Bound(actual, _)) if *actual == id) {
                self.bound_count.fetch_sub(1, Ordering::Release);
                Some(core::mem::replace(&mut storage.slots[index], Slot::Vacant))
            } else {
                None
            }
        };
        drop(retired);
    }

    pub(crate) fn take_bound(&self, socket: &Arc<dyn InetSocket>) -> Option<Arc<dyn InetSocket>> {
        let retired = {
            let mut storage = self.storage.write();
            storage
                .slots
                .iter()
                .position(
                    |slot| matches!(slot, Slot::Bound(_, bound) if Arc::ptr_eq(bound, socket)),
                )
                .map(|index| {
                    self.bound_count.fetch_sub(1, Ordering::Release);
                    core::mem::replace(&mut storage.slots[index], Slot::Vacant)
                })
        };
        match retired {
            Some(Slot::Bound(_, socket)) => Some(socket),
            None => None,
            _ => unreachable!("only a published bound slot is removed"),
        }
    }

    /// Keep the original notification slot reserved until the caller releases its locks.
    pub(crate) fn take_bound_reserved(
        self: &Arc<Self>,
        socket: &Arc<dyn InetSocket>,
    ) -> Option<(BoundSlotReservation, Arc<dyn InetSocket>)> {
        let mut storage = self.storage.write();
        let index = storage
            .slots
            .iter()
            .position(|slot| matches!(slot, Slot::Bound(_, bound) if Arc::ptr_eq(bound, socket)))?;
        let Slot::Bound(id, strong) = core::mem::replace(&mut storage.slots[index], Slot::Vacant)
        else {
            unreachable!()
        };
        storage.slots[index] = Slot::Reserved(id);
        self.bound_count.fetch_sub(1, Ordering::Release);
        Some((
            BoundSlotReservation {
                registry: self.clone(),
                index,
                id,
                active: true,
            },
            strong,
        ))
    }

    pub(crate) fn unbind(&self, socket: &Arc<dyn InetSocket>) {
        drop(self.take_bound(socket));
    }

    pub(crate) fn count(&self) -> usize {
        self.bound_count.load(Ordering::Acquire)
    }

    pub(crate) fn count_atomic(&self) -> &AtomicUsize {
        &self.bound_count
    }

    pub(crate) fn end(&self) -> usize {
        self.storage.read().slots.len()
    }

    /// Freeze the physical range with the first pins. Later batches see
    /// replacements in that range, but growth cannot extend a running walk.
    pub(crate) fn for_each(&self, mut visit: impl FnMut(&Arc<dyn InetSocket>)) {
        let mut start = 0;
        let mut end = usize::MAX;
        while start < end {
            let mut pins = [const { None }; BOUND_BATCH];
            end = self.pin_batch(start, end, &mut pins);
            for socket in pins.iter().flatten() {
                visit(socket);
            }
            start = start.saturating_add(BOUND_BATCH);
        }
    }

    pub(crate) fn snapshot(
        &self,
        start: usize,
        end: usize,
    ) -> [Option<Arc<dyn InetSocket>>; BOUND_BATCH] {
        let mut pins = [const { None }; BOUND_BATCH];
        self.pin_batch(start, end, &mut pins);
        pins
    }

    /// The caller provides fresh empty slots. Keep all pins until the
    /// batch finishes and never invoke callbacks under the registry lock.
    fn pin_batch(
        &self,
        start: usize,
        end: usize,
        pins: &mut [Option<Arc<dyn InetSocket>>],
    ) -> usize {
        let storage = self.storage.read_irqsave();
        let end = end.min(storage.slots.len());
        for (pin, slot) in pins.iter_mut().zip(&storage.slots[start.min(end)..end]) {
            if let Slot::Bound(_, socket) = slot {
                debug_assert!(pin.is_none());
                *pin = Some(socket.clone());
            }
        }
        end
    }
}

pub(crate) struct BoundSlotReservation {
    registry: Arc<BoundRegistry>,
    index: usize,
    id: u64,
    active: bool,
}

impl core::fmt::Debug for BoundSlotReservation {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("BoundSlotReservation")
            .field("index", &self.index)
            .field("id", &self.id)
            .finish()
    }
}

impl BoundSlotReservation {
    pub(crate) fn publish(mut self, socket: Arc<dyn InetSocket>) -> Option<PublishedBoundSlot> {
        let created = self.registry.publish(self.index, self.id, socket);
        self.active = false;
        created.then(|| PublishedBoundSlot {
            registry: self.registry.clone(),
            index: self.index,
            id: self.id,
        })
    }
}

pub(crate) struct PublishedBoundSlot {
    registry: Arc<BoundRegistry>,
    index: usize,
    id: u64,
}
impl PublishedBoundSlot {
    pub(crate) fn cancel(self) {
        self.registry.unpublish(self.index, self.id);
    }
}

impl Drop for BoundSlotReservation {
    fn drop(&mut self) {
        if self.active {
            self.registry.cancel(self.index, self.id);
        }
    }
}

impl core::fmt::Debug for PublishedBoundSlot {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("PublishedBoundSlot")
            .field("index", &self.index)
            .field("id", &self.id)
            .finish()
    }
}
