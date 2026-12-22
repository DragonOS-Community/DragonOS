//! A leaf per physical slot. Internal nodes share the slot allocation but
//! have no association with the socket stored alongside them.
use super::{Item, SocketHandle, SocketSet, SocketStorage};
use crate::time::Instant;

const NEVER: i64 = i64::MAX;
const RECHECK: i64 = i64::MIN;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Schedule {
    wake: i64,
    visit: i64,
}

impl Schedule {
    const EMPTY: Self = Self {
        wake: NEVER,
        visit: NEVER,
    };
    const DIRTY: Self = Self {
        wake: RECHECK,
        visit: RECHECK,
    };

    fn merge(self, other: Self) -> Self {
        Self {
            wake: self.wake.min(other.wake),
            visit: self.visit.min(other.visit),
        }
    }
}

#[derive(Debug)]
pub(super) struct Deadlines {
    leaf: Schedule,
    branch: Schedule,
}

impl Deadlines {
    pub(super) const EMPTY: Self = Self {
        leaf: Schedule::EMPTY,
        branch: Schedule::EMPTY,
    };
}

impl Default for Deadlines {
    fn default() -> Self {
        Self::EMPTY
    }
}

impl<'storage, 'a: 'storage> SocketSet<'storage, 'a> {
    // Borrow the backing slice once per operation. Integration-owned storage
    // otherwise requires dynamic dispatch for every length and index access.
    // Leaves occupy [n, 2n), branches [1, n). For one slot the root is a leaf.
    fn node_at(slots: &[SocketStorage<'_>], node: usize) -> Schedule {
        let n = slots.len();
        if node < n {
            slots[node].deadlines.branch
        } else {
            slots[node - n].deadlines.leaf
        }
    }

    pub(in crate::iface) fn rebuild_deadlines(&mut self, invalidate: bool) {
        if !self.indexed {
            return;
        }
        let slots = &mut self.sockets[..];
        if invalidate {
            for slot in slots.iter_mut() {
                slot.deadlines.leaf = if slot.inner.is_some() {
                    Schedule::DIRTY
                } else {
                    Schedule::EMPTY
                };
            }
        }
        for node in (1..slots.len()).rev() {
            slots[node].deadlines.branch =
                Self::node_at(slots, node * 2).merge(Self::node_at(slots, node * 2 + 1));
        }
    }

    fn update_deadline(slots: &mut [SocketStorage<'_>], index: usize, mut key: Schedule) {
        let leaf = &mut slots[index].deadlines.leaf;
        if *leaf == key {
            return;
        }
        *leaf = key;
        // Carry the updated subtree minimum up the tree. Only the sibling
        // needs to be read at each level.
        let mut node = slots.len() + index;
        while node > 1 {
            key = key.merge(Self::node_at(slots, node ^ 1));
            node /= 2;
            let entry = &mut slots[node].deadlines.branch;
            if *entry == key {
                break;
            }
            *entry = key;
        }
    }

    pub(in crate::iface) fn recheck_slot(&mut self, handle: SocketHandle) {
        if self.indexed {
            Self::mark_dirty(&mut self.sockets, handle);
        }
    }

    pub(super) fn mark_dirty(slots: &mut [SocketStorage<'_>], handle: SocketHandle) {
        Self::update_deadline(slots, handle.0, Schedule::DIRTY);
    }

    pub(super) fn clear_slot(slots: &mut [SocketStorage<'_>], handle: SocketHandle) {
        Self::update_deadline(slots, handle.0, Schedule::EMPTY);
    }

    pub(in crate::iface) fn has_deadlines(&self) -> bool {
        self.indexed
    }

    /// Enable per-slot deadlines only for the dedicated IP TCP transport set.
    pub fn enable_deadlines(&mut self) {
        self.indexed = true;
        self.rebuild_deadlines(true);
    }

    pub(in crate::iface) fn prepare_egress(&mut self, generation: Option<u64>) {
        if self.path_generation != generation {
            self.path_generation = generation;
            self.rebuild_deadlines(true);
        }
    }

    // Bound tree probes by the cost of one linear pass. Once the budget
    // is exhausted, walk the remaining leaves in physical order and rebuild
    // the internal nodes once. A sparse pass never pays for the whole set.
    pub(in crate::iface) fn probe_budget(&self) -> usize {
        let n = self.sockets.len();
        (n / (usize::BITS - n.leading_zeros()).max(1) as usize).max(8)
    }

    pub(in crate::iface) fn next_linear(&self, start: usize, now: Instant) -> Option<SocketHandle> {
        let cutoff = now.total_micros().min(NEVER - 1);
        self.sockets[start..]
            .iter()
            .position(|slot| slot.deadlines.leaf.visit <= cutoff)
            .map(|offset| SocketHandle(start + offset))
    }

    pub(in crate::iface) fn due_item(&mut self, handle: SocketHandle) -> (&mut Item<'a>, usize) {
        let slots = &mut self.sockets[..];
        self.lookup.dirty(slots, handle);
        let item = slots[handle.0].inner.as_mut().unwrap();
        item.invalidate_poll_idle();
        (item, handle.0 + 1)
    }

    pub(in crate::iface) fn record_schedule(
        &mut self,
        handle: SocketHandle,
        at: Option<Instant>,
        recheck: bool,
        linear: bool,
    ) {
        let slots = &mut self.sockets[..];
        debug_assert!(self.indexed && slots[handle.0].inner.is_some());
        let wake = at.map_or(NEVER, |t| t.total_micros());
        let schedule = if at.is_some() && matches!(wake, RECHECK | NEVER) {
            Schedule::DIRTY
        } else {
            Schedule {
                wake,
                visit: if recheck { RECHECK } else { wake },
            }
        };
        if linear {
            slots[handle.0].deadlines.leaf = schedule;
        } else {
            Self::update_deadline(slots, handle.0, schedule);
        }
    }

    #[cfg(test)]
    fn record_deadline(&mut self, handle: SocketHandle, at: Option<Instant>) {
        self.record_schedule(handle, at, false, false);
    }

    pub(in crate::iface) fn earliest_deadline(&self) -> Result<Option<Instant>, ()> {
        debug_assert!(self.indexed);
        let slots = &self.sockets[..];
        if slots.is_empty() {
            return Ok(None);
        }
        match Self::node_at(slots, 1).wake {
            RECHECK => Err(()),
            NEVER => Ok(None),
            key => Ok(Some(Instant::from_micros_const(key))),
        }
    }

    pub(crate) fn next_due(&self, start: usize, now: Instant) -> Option<SocketHandle> {
        let slots = &self.sockets[..];
        let n = slots.len();
        let cutoff = now.total_micros().min(NEVER - 1);
        if start >= n || Self::node_at(slots, 1).visit > cutoff {
            return None;
        }
        // The root wraps around for non-power-of-two sizes. Decompose the
        // requested range first so traversal preserves physical slot order.
        let mut left = n + start;
        let mut right = n * 2;
        let mut hit = None;
        while left < right {
            if left % 2 != 0 {
                if Self::node_at(slots, left).visit <= cutoff {
                    hit = Some(left);
                    break;
                }
                left += 1;
            }
            if right % 2 != 0 {
                right -= 1;
                if Self::node_at(slots, right).visit <= cutoff {
                    hit = Some(right);
                }
            }
            left /= 2;
            right /= 2;
        }
        let mut node = hit?;
        while node < n {
            node *= 2;
            if Self::node_at(slots, node).visit > cutoff {
                node += 1;
            }
        }
        Some(SocketHandle(node - n))
    }
}

#[cfg(test)]
mod tests {
    use super::super::SocketSetStorage;
    use super::*;
    use crate::{socket::tcp, storage::BufferStorage};
    use alloc::{vec, vec::Vec};

    fn tcp_socket() -> tcp::Socket<'static> {
        tcp::Socket::new(
            tcp::SocketBuffer::new(vec![0; 64]),
            tcp::SocketBuffer::new(vec![0; 64]),
        )
    }

    fn slots(count: usize) -> Vec<SocketStorage<'static>> {
        (0..count).map(|_| SocketStorage::EMPTY).collect()
    }

    fn prepared(count: usize) -> SocketSetStorage<'static, 'static> {
        SocketSetStorage {
            slots: BufferStorage::Managed(slots(count).into()),
        }
    }

    #[test]
    fn mutable_access_invalidates_only_the_selected_transport() {
        use crate::wire::IpEndpoint;
        use alloc::sync::Arc;
        use core::sync::atomic::{AtomicBool, Ordering::Relaxed};
        #[derive(Debug)]
        struct Observer(AtomicBool);
        impl tcp::LifecycleObserver for Observer {
            fn identity(&self) -> u64 {
                1
            }
            fn invalidate_poll_idle(&self) {
                self.0.store(false, Relaxed);
            }
            fn prepare_open(&self, _: IpEndpoint, _: IpEndpoint, _: u32, _: Option<u64>) -> bool {
                true
            }
            fn on_state_change(
                &self,
                _: tcp::State,
                _: Option<IpEndpoint>,
                _: Option<IpEndpoint>,
                _: u32,
            ) {
            }
        }
        let observer = Arc::new(Observer(AtomicBool::new(false)));
        let mut socket = tcp_socket();
        socket.set_lifecycle_observer(Some(observer.clone()));
        let mut set = SocketSet::new(slots(2));
        let first = set.add(socket);
        let second = set.add(tcp_socket());
        let idle = &observer.0;
        idle.store(true, Relaxed);
        set.get::<tcp::Socket>(first);
        set.get_mut::<tcp::Socket>(second);
        assert!(idle.load(Relaxed));
        set.get_mut::<tcp::Socket>(first);
        assert!(!idle.load(Relaxed));
        idle.store(true, Relaxed);
        set.due_item(first);
        assert!(!idle.load(Relaxed));
        idle.store(true, Relaxed);
        set.iter_mut().next().unwrap();
        assert!(!idle.load(Relaxed));
        idle.store(true, Relaxed);
        set.remove(first);
        assert!(!idle.load(Relaxed));
    }

    #[test]
    fn deadline_operations_borrow_owned_storage_once() {
        use alloc::{boxed::Box, sync::Arc};
        use core::sync::atomic::{AtomicUsize, Ordering::Relaxed};

        #[derive(Debug)]
        struct Counted(Vec<SocketStorage<'static>>, Arc<AtomicUsize>);

        impl AsRef<[SocketStorage<'static>]> for Counted {
            fn as_ref(&self) -> &[SocketStorage<'static>] {
                self.1.fetch_add(1, Relaxed);
                &self.0
            }
        }

        impl AsMut<[SocketStorage<'static>]> for Counted {
            fn as_mut(&mut self) -> &mut [SocketStorage<'static>] {
                self.1.fetch_add(1, Relaxed);
                &mut self.0
            }
        }

        for n in [128, 63, 1] {
            let calls = Arc::new(AtomicUsize::new(0));
            let mut set = SocketSet::new(slots(0));
            let owner = Counted(slots(n), calls.clone());
            set.replace_prepared_storage(SocketSetStorage::from_owned(Box::new(owner)))
                .unwrap();
            let handle = set.add(tcp_socket());
            calls.store(0, Relaxed);
            set.enable_deadlines();
            let rebuild = calls.swap(0, Relaxed);
            set.record_deadline(handle, None);
            let update = calls.swap(0, Relaxed);
            set.recheck_slot(handle);
            calls.store(0, Relaxed);
            assert_eq!(set.next_due(0, Instant::ZERO), Some(handle));
            let query = calls.swap(0, Relaxed);
            assert_eq!(set.earliest_deadline(), Err(()));
            let root = calls.swap(0, Relaxed);
            assert_eq!([rebuild, update, query, root], [1; 4]);

            set.record_deadline(handle, None);
            calls.store(0, Relaxed);
            assert!(set.select_mut::<tcp::Socket>(true, |_| None).is_none());
            assert_eq!(calls.swap(0, Relaxed), 1);
            assert_eq!(set.earliest_deadline(), Ok(None));
            calls.store(0, Relaxed);
            let (selected, _) = set
                .select_mut::<tcp::Socket>(true, |slots| {
                    SocketSet::tcp_sockets(slots).next().map(|(h, _)| h)
                })
                .unwrap();
            assert_eq!(selected, handle);
            assert_eq!(calls.swap(0, Relaxed), 1);
            assert_eq!(set.earliest_deadline(), Err(()));

            set.record_deadline(handle, None);
            calls.store(0, Relaxed);
            let _ = set.get_mut::<tcp::Socket>(handle);
            let edit = calls.swap(0, Relaxed);
            assert_eq!(set.earliest_deadline(), Err(()));
            calls.store(0, Relaxed);
            let socket = set.remove(handle);
            let remove = calls.swap(0, Relaxed);
            assert_eq!(set.earliest_deadline(), Ok(None));
            calls.store(0, Relaxed);
            assert_eq!(set.reserve_slot_no_grow(), Some(handle));
            let reserve = calls.swap(0, Relaxed);
            set.add_reserved_socket(handle, socket);
            let commit = calls.swap(0, Relaxed);
            assert_eq!(set.earliest_deadline(), Err(()));
            drop(set.remove(handle));
            calls.store(0, Relaxed);
            assert_eq!(set.try_add_no_grow(tcp_socket()).unwrap(), handle);
            let insert = calls.swap(0, Relaxed);
            drop(set.remove(handle));
            calls.store(0, Relaxed);
            assert_eq!(set.add(tcp_socket()), handle);
            let add = calls.swap(0, Relaxed);
            assert_eq!([edit, remove, reserve, commit, insert, add], [1; 6]);
        }
    }

    #[test]
    fn active_dirty_and_due_slots_share_one_pass() {
        let mut set = SocketSet::new(slots(11));
        set.enable_deadlines();
        let now = Instant::from_micros_const(100);
        let later = Instant::from_micros_const(200);
        for id in 0..11 {
            let h = set.add(tcp_socket());
            let wake = if id == 10 { now } else { later };
            set.record_schedule(h, Some(wake), true, false);
            if id == 9 {
                set.get_mut::<tcp::Socket>(h);
            }
        }
        assert_eq!(set.earliest_deadline(), Err(()));
        for i in 0..11 {
            let h = set.next_due(i, now).unwrap();
            assert_eq!(h, SocketHandle(i));
            assert_eq!(set.due_item(h).1, i + 1);
            if i == 10 {
                assert_eq!(set.earliest_deadline(), Ok(Some(now)));
            }
            set.record_schedule(h, Some(later), false, false);
        }
        assert_eq!(set.next_due(0, now), None);
        assert_eq!(set.earliest_deadline(), Ok(Some(later)));
    }

    #[test]
    fn deadlines_match_linear_search_in_physical_order() {
        for n in 0..=67 {
            let mut set = SocketSet::new(slots(n));
            set.enable_deadlines();
            let mut keys = vec![RECHECK; n];
            for _ in 0..n {
                set.add(tcp_socket());
            }
            for pass in 0..8 {
                for i in 0..n {
                    let key = match (i * 19 + pass * 7) % 11 {
                        0..=3 => NEVER,
                        4..=6 => 3,
                        k => k as i64,
                    };
                    keys[i] = key;
                    set.record_deadline(
                        SocketHandle(i),
                        (key != NEVER).then(|| Instant::from_micros_const(key)),
                    );
                    let min = keys.iter().copied().min().unwrap();
                    assert_eq!(
                        set.earliest_deadline()
                            .map(|at| at.map(|t| t.total_micros())),
                        if min == RECHECK {
                            Err(())
                        } else {
                            Ok((min != NEVER).then_some(min))
                        }
                    );
                }
                for now in [0, 3, 7, 10, i64::MAX] {
                    for start in 0..=n + 1 {
                        let expected = (start..n).find(|&i| keys[i] != NEVER && keys[i] <= now);
                        if start <= n {
                            assert_eq!(
                                set.next_linear(start, Instant::from_micros_const(now)),
                                expected.map(SocketHandle)
                            );
                        }
                        assert_eq!(
                            set.next_due(start, Instant::from_micros_const(now)),
                            expected.map(SocketHandle)
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn active_recheck_does_not_arm_or_advance_protocol_timer() {
        let mut set = SocketSet::new(slots(2));
        let a = set.add(tcp_socket());
        let b = set.add(tcp_socket());
        set.enable_deadlines();
        let now = Instant::from_micros_const(100);
        set.record_schedule(a, None, true, false);
        set.record_schedule(b, Some(now), false, false);
        assert_eq!(set.earliest_deadline(), Ok(Some(now)));
        assert_eq!(set.next_due(0, Instant::from_micros_const(50)), Some(a));
        set.remove(b);
        assert_eq!(set.earliest_deadline(), Ok(None));
        set.prepare_egress(Some(42));
        assert_eq!(set.earliest_deadline(), Err(()));
        set.record_deadline(a, Some(Instant::from_micros_const(i64::MAX)));
        assert_eq!(set.earliest_deadline(), Err(()));
    }

    #[test]
    fn deadline_follows_live_slot_through_reservation_reuse_and_growth() {
        let mut set = SocketSet::new(slots(3));
        let first = set.try_add_no_grow(tcp_socket()).unwrap();
        let second = set.add(tcp_socket());
        set.enable_deadlines();
        let now = Instant::from_micros_const(100);
        assert_eq!(set.next_due(0, now), Some(first));
        set.record_deadline(first, None);
        set.record_deadline(second, Some(now));
        set.reserve_existing(second);
        assert_eq!(set.earliest_deadline(), Ok(Some(now)));
        let socket = set.remove(second);
        assert_eq!(set.earliest_deadline(), Ok(None));
        assert_eq!(set.add_reserved_socket(second, socket), second);
        assert_eq!(set.next_due(0, now), Some(second));
        set.record_deadline(second, Some(now));
        assert!(set.replace_prepared_storage(prepared(2)).is_err());
        set.replace_prepared_storage(prepared(9)).unwrap();
        assert_eq!(set.earliest_deadline(), Ok(Some(now)));
        assert_eq!(set.next_due(0, now), Some(second));
        set.get_mut::<tcp::Socket>(first);
        assert_eq!(set.next_due(0, now), Some(first));
        set.remove(first);
        assert_eq!(set.earliest_deadline(), Ok(Some(now)));
        assert_eq!(set.add(tcp_socket()), first);
        set.record_deadline(first, None);
        set.record_deadline(second, None);
        let _ = set.iter_mut();
        assert_eq!(set.next_due(0, now), Some(first));
        assert_eq!(set.next_due(1, now), Some(second));
    }
}
