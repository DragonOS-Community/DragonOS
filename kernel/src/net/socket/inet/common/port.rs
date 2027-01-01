use alloc::{
    boxed::Box,
    sync::{Arc, Weak},
    vec::Vec,
};
use core::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use hashbrown::{hash_map::Entry, HashMap, HashSet};
use smoltcp::socket::tcp::{LifecycleObserver, State};
use smoltcp::wire::{IpAddress, IpEndpoint, IpListenEndpoint, IpVersion};
use system_error::SystemError;

use super::device_binding::SocketDeviceBinding;
use crate::{arch::rand::rand, libs::mutex::Mutex};

/// A normalized TCP receive domain. Mapped IPv6 addresses are normalized to
/// IPv4 before construction; only the IPv6 wildcard may cover both families.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TcpBindDomain {
    pub addr: IpAddress,
    pub ip_version: Option<IpVersion>,
}

impl TcpBindDomain {
    pub fn new(addr: IpAddress, v6_only: bool) -> Self {
        let ip_version = if addr.version() == IpVersion::Ipv6 && addr.is_unspecified() && !v6_only {
            None
        } else {
            Some(addr.version())
        };
        Self { addr, ip_version }
    }

    pub fn matches(&self, addr: IpAddress) -> bool {
        self.ip_version
            .is_none_or(|version| version == addr.version())
            && (self.addr.is_unspecified() || self.addr == addr)
    }

    fn overlaps(&self, other: Self) -> bool {
        if let (Some(a), Some(b)) = (self.ip_version, other.ip_version) {
            if a != b {
                return false;
            }
        }
        self.addr.is_unspecified() || other.addr.is_unspecified() || self.addr == other.addr
    }

    pub fn listen_endpoint(&self, port: u16) -> IpListenEndpoint {
        if self.addr.is_unspecified() {
            port.into()
        } else {
            IpEndpoint::new(self.addr, port).into()
        }
    }
}

#[derive(Debug, Default, Clone, Copy)]
struct TcpReuse {
    addr: bool,
    port: bool,
}

#[derive(Debug)]
struct Binding {
    identity: Weak<Identity>,
    observer: Weak<PortObserver>,
    port: u16,
    domain: Option<TcpBindDomain>,
    device: Arc<SocketDeviceBinding>,
    reuse: TcpReuse,
    uid: usize,
    fd_bound: bool,
    port_locked: bool,
    address_locked: bool,
    listening: bool,
    parent: Option<u64>,
    protocol: Option<State>,
    tuple: Option<(IpEndpoint, IpEndpoint)>,
    protocol_device: u32,
    time_wait_reuse: Option<TcpReuse>,
}

impl Binding {
    // A live tuple publishes the descriptor and protocol device together
    // under the bindings lock. TIME_WAIT has an independent device.
    fn fd_device(&self) -> u32 {
        if self.tuple.is_some() && self.protocol != Some(State::TimeWait) {
            self.protocol_device
        } else {
            self.device.ifindex() as u32
        }
    }
}

/// Keep the common exclusive owner in the index itself. Listeners may have
/// many children, while a tuple can be shared across device domains.
#[derive(Debug)]
enum OwnerBucket<T> {
    One(u64),
    Many(T),
}

impl<T> OwnerBucket<T> {
    fn any<'a>(&'a self, mut predicate: impl FnMut(&'a u64) -> bool) -> bool
    where
        &'a T: IntoIterator<Item = &'a u64>,
    {
        match self {
            Self::One(id) => predicate(id),
            Self::Many(ids) => ids.into_iter().any(predicate),
        }
    }
}

type TupleIndex = HashMap<(IpEndpoint, IpEndpoint), OwnerBucket<Vec<u64>>>;

/// Bind-bucket state shared by bind and listen. Linux updates this admission
/// history on successful port acquisition, not on a later setsockopt.
#[derive(Debug, Clone, Copy)]
struct ReusePortAdmission {
    uid: usize,
    device: u32,
    domain: TcpBindDomain,
    enabled: bool,
    any_address: bool,
}

impl ReusePortAdmission {
    fn matches(&self, candidate: &Self) -> bool {
        self.enabled
            && candidate.enabled
            && self.uid == candidate.uid
            && self.device == candidate.device
            && (self.any_address
                || self.domain.addr == candidate.domain.addr
                || (self.domain.addr.is_unspecified() && self.domain.overlaps(candidate.domain)))
    }
}

#[derive(Debug)]
struct PendingAdmission {
    policy: ReusePortAdmission,
    storage: Option<Box<ReusePortAdmission>>,
}

#[derive(Debug)]
struct PortBucket {
    owners: OwnerBucket<HashSet<u64>>,
    // Ordinary TCP ports allocate no admission history.
    reuseport: Option<Box<ReusePortAdmission>>,
}

impl PortBucket {
    fn admits(&self, candidate: &ReusePortAdmission) -> bool {
        self.reuseport
            .as_ref()
            .is_some_and(|cached| cached.matches(candidate))
    }

    fn prepare_admission(
        bucket: Option<&Self>,
        candidate: ReusePortAdmission,
    ) -> Result<Option<PendingAdmission>, SystemError> {
        let has_storage = bucket.is_some_and(|bucket| bucket.reuseport.is_some());
        if !candidate.enabled && !has_storage {
            return Ok(None);
        }
        let storage = if !has_storage {
            Some(Box::try_new(candidate).map_err(|_| SystemError::ENOMEM)?)
        } else {
            None
        };
        Ok(Some(PendingAdmission {
            policy: candidate,
            storage,
        }))
    }

    fn record_admission(&mut self, pending: PendingAdmission) {
        if let Some(current) = self.reuseport.as_mut() {
            if !current.matches(&pending.policy) {
                **current = pending.policy;
            }
        } else {
            self.reuseport = pending.storage;
        }
    }
}

#[derive(Debug, Default)]
struct Bindings {
    next_ephemeral: u16,
    owners: HashMap<u64, Binding>,
    ports: HashMap<u16, PortBucket>,
    tuples: TupleIndex,
}

impl Bindings {
    fn add_port(&mut self, port: u16, id: u64) -> Result<(), SystemError> {
        match self.ports.entry(port) {
            Entry::Vacant(entry) => {
                entry.insert(PortBucket {
                    owners: OwnerBucket::One(id),
                    reuseport: None,
                });
            }
            Entry::Occupied(mut entry) => match &mut entry.get_mut().owners {
                OwnerBucket::One(old) => {
                    if *old != id {
                        let mut ids = HashSet::new();
                        ids.try_reserve(2).map_err(|_| SystemError::ENOMEM)?;
                        ids.insert(*old);
                        ids.insert(id);
                        entry.get_mut().owners = OwnerBucket::Many(ids);
                    }
                }
                OwnerBucket::Many(ids) => {
                    ids.try_reserve(1).map_err(|_| SystemError::ENOMEM)?;
                    ids.insert(id);
                }
            },
        }
        Ok(())
    }

    fn remove_port(&mut self, port: u16, id: u64) {
        let Entry::Occupied(mut entry) = self.ports.entry(port) else {
            return;
        };
        let empty = match &mut entry.get_mut().owners {
            OwnerBucket::One(old) => *old == id,
            OwnerBucket::Many(ids) => {
                // Keep the set while a listener cycles through children.
                ids.remove(&id);
                ids.is_empty()
            }
        };
        if empty {
            entry.remove();
        }
    }

    /// A validated TIME_WAIT handoff changes one identity in place. Adding
    /// the successor first would allocate a temporary shared bucket.
    fn replace_tuple_owner(&mut self, tuple: (IpEndpoint, IpEndpoint), old: u64, new: u64) {
        let slot = match self.tuples.get_mut(&tuple).unwrap() {
            OwnerBucket::One(id) => id,
            OwnerBucket::Many(ids) => ids.iter_mut().find(|id| **id == old).unwrap(),
        };
        debug_assert_eq!(*slot, old);
        *slot = new;
        self.owners.get_mut(&old).unwrap().tuple = None;
        self.owners.get_mut(&new).unwrap().tuple = Some(tuple);
    }
}

impl Binding {
    /// Maintain the lookup index under the same lock as the authoritative
    /// identity. A tuple bucket normally has one entry; distinct bound devices
    /// may legitimately own the same endpoints.
    fn set_tuple(
        &mut self,
        index: &mut TupleIndex,
        id: u64,
        tuple: Option<(IpEndpoint, IpEndpoint)>,
    ) {
        let old = self.tuple;
        if old == tuple {
            return;
        }
        if let Some(old) = old {
            let Entry::Occupied(mut entry) = index.entry(old) else {
                unreachable!();
            };
            match entry.get_mut() {
                OwnerBucket::One(owner) => {
                    debug_assert_eq!(*owner, id);
                    entry.remove();
                }
                OwnerBucket::Many(ids) => {
                    ids.retain(|owner| *owner != id);
                    if let [last] = ids.as_slice() {
                        let last = *last;
                        entry.insert(OwnerBucket::One(last));
                    }
                }
            }
        }
        if let Some(tuple) = tuple {
            match index.entry(tuple) {
                Entry::Vacant(entry) => {
                    entry.insert(OwnerBucket::One(id));
                }
                Entry::Occupied(mut entry) => match entry.get_mut() {
                    OwnerBucket::One(old) => {
                        let ids = alloc::vec![*old, id];
                        entry.insert(OwnerBucket::Many(ids));
                    }
                    OwnerBucket::Many(ids) => ids.push(id),
                },
            }
        }
        self.tuple = tuple;
    }
}

/// One bounded search per operation. A transport-level TIME_WAIT rejection
/// resumes this search, independent of other callers advancing the hint.
pub(crate) struct PortScan {
    low: u16,
    high: u16,
    next: u16,
    alternate: u16,
    remaining: u32,
    fallback: u32,
}

impl PortScan {
    pub(crate) fn new((low, high): (u16, u16)) -> Self {
        Self {
            low,
            high,
            next: low,
            alternate: low,
            fallback: 0,
            remaining: u32::from(high - low) + 1,
        }
    }

    pub(crate) fn exhausted(&self) -> bool {
        self.remaining == 0
    }

    fn start(&mut self, hint: u16, connect: bool) {
        let count = u32::from(self.high - self.low) + 1;
        if self.remaining != count || count == 1 {
            return;
        }
        // Connect prefers the low endpoint's parity. Bind prefers the other
        // half. Keep the final port of odd-sized ranges available as well.
        let parity = u16::from(!connect);
        self.fallback = (count + u32::from(parity)) / 2;
        let seed = if (self.low..=self.high).contains(&hint) {
            hint
        } else {
            self.low + (rand() % count as usize) as u16
        };
        let same = self.low + ((seed - self.low) & !1);
        let opposite = if same < self.high {
            same + 1
        } else {
            self.low + 1
        };
        (self.next, self.alternate) = if connect {
            (same, opposite)
        } else {
            (opposite, same)
        };
    }
}

impl Iterator for PortScan {
    type Item = u16;

    fn next(&mut self) -> Option<u16> {
        if self.exhausted() {
            return None;
        }
        let current = self.next;
        self.remaining -= 1;
        let parity = (current - self.low) & 1;
        self.next = if self.remaining != 0 && self.remaining == self.fallback {
            self.alternate
        } else if self.high - current >= 2 {
            current + 2
        } else {
            self.low + parity
        };
        Some(current)
    }
}

/// Namespace-wide binding and tuple identities. This table never takes socket
/// locks and does not own a namespace, interface, or identity handle.
#[derive(Debug)]
pub struct PortManager {
    pub(crate) poll_map: crate::net::tcp_bounds::PollMap,
    bindings: Mutex<Bindings>,
    next_id: AtomicU64,
    passive_opens: AtomicU64,
}

impl Default for PortManager {
    fn default() -> Self {
        Self {
            poll_map: Default::default(),
            bindings: Mutex::new(Bindings::default()),
            next_id: AtomicU64::new(1),
            passive_opens: AtomicU64::new(0),
        }
    }
}

pub const DEFAULT_LOCAL_PORT_RANGE: u32 = (32768u32 << 16) | 60999u32;

#[derive(Debug)]
struct Identity {
    poll_slot: AtomicUsize,
    manager: Arc<PortManager>,
    id: u64,
}

impl Identity {
    fn activate(&self) {
        self.manager
            .poll_map
            .activate(self.poll_slot.load(Ordering::Acquire));
    }

    fn observer(self: &Arc<Self>) -> Arc<dyn LifecycleObserver> {
        let mut table = self.manager.bindings.lock();
        let binding = table.owners.get_mut(&self.id).unwrap();
        if let Some(observer) = binding.observer.upgrade() {
            return observer;
        }
        let observer = Arc::new(PortObserver {
            identity: self.clone(),
            listener_id: binding.parent.unwrap_or(self.id),
        });
        binding.observer = Arc::downgrade(&observer);
        observer
    }
}

impl Drop for Identity {
    fn drop(&mut self) {
        let mut table = self.manager.bindings.lock();
        if let Some(mut binding) = table.owners.remove(&self.id) {
            binding.set_tuple(&mut table.tuples, self.id, None);
            table.remove_port(binding.port, self.id);
        }
    }
}

/// Socket option owner, including before bind. Cloning this handle does not
/// acquire another FD binding or protocol lifetime.
#[derive(Debug, Clone)]
pub struct TcpPortOwner(Arc<Identity>);

/// A passive child identity and its final FD device metadata, physically
/// prepared before the listener's accept transaction. This does not claim the
/// child or change its listener/protocol membership.
#[derive(Debug)]
pub(crate) struct PreparedTcpAcceptBinding {
    pub owner: TcpPortOwner,
    pub device: Arc<SocketDeviceBinding>,
    pub id: u64,
}

impl TcpPortOwner {
    pub(crate) fn poll_id(&self) -> u64 {
        self.0.id
    }

    pub(crate) fn poll_slot(&self, manager: &PortManager) -> Option<usize> {
        core::ptr::eq(manager, self.0.manager.as_ref())
            .then(|| self.0.poll_slot.load(Ordering::Acquire))
    }

    pub(crate) fn bind_poll_slot(&self, index: usize) {
        self.0.poll_slot.store(index, Ordering::Release);
    }

    pub(crate) fn activate_poll(&self) {
        self.0.activate();
    }

    /// Prepare one private passive-open child in task context. The caller must
    /// revalidate this parent identity before publishing its protocol slot.
    pub(crate) fn prepare_child(
        &self,
        port: u16,
        device: Arc<SocketDeviceBinding>,
    ) -> Result<Arc<dyn LifecycleObserver>, SystemError> {
        let manager = &self.0.manager;
        let owner = manager.new_owner(device);
        {
            let mut table = manager.bindings.lock();
            table.add_port(port, owner.0.id)?;
            let binding = table.owners.get_mut(&owner.0.id).unwrap();
            binding.port = port;
            binding.parent = Some(self.0.id);
        }
        Ok(owner.0.observer())
    }
    #[cfg(test)]
    pub fn device_binding(&self) -> Arc<SocketDeviceBinding> {
        self.0.manager.bindings.lock().owners[&self.0.id]
            .device
            .clone()
    }
    pub fn reuse_addr(&self) -> bool {
        self.0.manager.bindings.lock().owners[&self.0.id].reuse.addr
    }

    pub fn set_reuse_addr(&self, reuse: bool) {
        self.0
            .manager
            .bindings
            .lock()
            .owners
            .get_mut(&self.0.id)
            .unwrap()
            .reuse
            .addr = reuse;
    }

    pub fn reuse_port(&self) -> bool {
        self.0.manager.bindings.lock().owners[&self.0.id].reuse.port
    }

    pub fn set_reuse_port(&self, value: bool) {
        self.0
            .manager
            .bindings
            .lock()
            .owners
            .get_mut(&self.0.id)
            .unwrap()
            .reuse
            .port = value;
    }

    pub fn set_inode_uid(&self, uid: usize) {
        self.0
            .manager
            .bindings
            .lock()
            .owners
            .get_mut(&self.0.id)
            .unwrap()
            .uid = uid;
    }

    pub fn reserve(
        &self,
        domain: TcpBindDomain,
        port: u16,
        range: (u16, u16),
    ) -> Result<TcpPortReservation, SystemError> {
        self.0.manager.reserve_owner(
            self,
            domain,
            port,
            &mut PortScan::new(if port == 0 { range } else { (port, port) }),
            None,
        )
    }

    /// Implicit connect allocates by full tuple, unlike explicit bind. A
    /// same-tuple TIME_WAIT candidate still requires the protocol's safe-reuse
    /// transaction; a rejected candidate can be released and allocation retried.
    pub(crate) fn reserve_connect(
        &self,
        domain: TcpBindDomain,
        remote: IpEndpoint,
        scan: &mut PortScan,
    ) -> Result<TcpPortReservation, SystemError> {
        self.0
            .manager
            .reserve_owner(self, domain, 0, scan, Some(remote))
    }
}

/// The unique FD-side binding reference. Protocol observers independently keep
/// the same identity alive after close; TIME_WAIT can outlive the original FD.
#[derive(Debug)]
pub struct TcpPortReservation {
    identity: Arc<Identity>,
    pub id: u64,
    pub port: u16,
    pub domain: TcpBindDomain,
    pub(crate) locked_bind_domain: Option<TcpBindDomain>,
    pub(crate) address_locked: bool,
}

impl Drop for TcpPortReservation {
    fn drop(&mut self) {
        let mut table = self.identity.manager.bindings.lock();
        let binding = table.owners.get_mut(&self.id).unwrap();
        binding.fd_bound = false;
        binding.listening = false;
    }
}

impl TcpPortReservation {
    pub(crate) fn passive_opens(&self) -> u64 {
        self.identity.manager.passive_opens.load(Ordering::Acquire)
    }

    /// A successful implicit source selection narrows a wildcard reservation
    /// without allocating a new port or repeating bind-time conflict checks.
    pub(crate) fn update_domain(&mut self, domain: TcpBindDomain) {
        let mut bindings = self.identity.manager.bindings.lock();
        bindings.owners.get_mut(&self.id).unwrap().domain = Some(domain);
        self.domain = domain;
    }

    pub fn owner(&self) -> TcpPortOwner {
        TcpPortOwner(self.identity.clone())
    }

    pub fn lifecycle_observer(&self) -> Arc<dyn LifecycleObserver> {
        self.identity.observer()
    }

    #[cfg(test)]
    pub fn prepare_child(
        &self,
        device: Arc<SocketDeviceBinding>,
    ) -> Result<Arc<dyn LifecycleObserver>, SystemError> {
        self.owner().prepare_child(self.port, device)
    }

    pub(crate) fn stop_listening(&self) {
        self.identity
            .manager
            .bindings
            .lock()
            .owners
            .get_mut(&self.id)
            .unwrap()
            .listening = false;
    }

    pub fn promote_listener(&self) -> Result<ListenPromotion, SystemError> {
        let mut table = self.identity.manager.bindings.lock();
        let mine = &table.owners[&self.id];
        let admission = ReusePortAdmission {
            uid: mine.uid,
            device: mine.fd_device(),
            domain: mine.domain.unwrap(),
            enabled: mine.reuse.port,
            any_address: false,
        };
        let bucket = table.ports.get(&self.port).ok_or(SystemError::EINVAL)?;
        let cached = bucket.admits(&admission);
        if bucket.owners.any(|id| {
            *id != self.id
                && bind_conflicts(
                    admission.domain,
                    admission.device,
                    mine.reuse,
                    mine.uid,
                    cached,
                    &table.owners[id],
                )
        }) {
            return Err(SystemError::EADDRINUSE);
        }
        let prepared = PortBucket::prepare_admission(Some(bucket), admission)?;
        let previous = table.owners.get_mut(&self.id).unwrap().listening;
        table.owners.get_mut(&self.id).unwrap().listening = true;
        Ok(ListenPromotion {
            identity: self.identity.clone(),
            previous,
            port: self.port,
            prepared,
            committed: false,
        })
    }
}

#[derive(Debug)]
pub struct ListenPromotion {
    identity: Arc<Identity>,
    previous: bool,
    port: u16,
    prepared: Option<PendingAdmission>,
    committed: bool,
}

impl ListenPromotion {
    pub fn commit(mut self) {
        if let Some(prepared) = self.prepared.take() {
            self.identity
                .manager
                .bindings
                .lock()
                .ports
                .get_mut(&self.port)
                .unwrap()
                .record_admission(prepared);
        }
        self.committed = true;
    }
}

impl Drop for ListenPromotion {
    fn drop(&mut self) {
        if !self.committed {
            self.identity
                .manager
                .bindings
                .lock()
                .owners
                .get_mut(&self.identity.id)
                .unwrap()
                .listening = self.previous;
        }
    }
}

fn devices_overlap(a: u32, b: u32) -> bool {
    a == 0 || b == 0 || a == b
}

fn bind_conflicts(
    domain: TcpBindDomain,
    device: u32,
    reuse: TcpReuse,
    uid: usize,
    cached: bool,
    existing: &Binding,
) -> bool {
    // A matching listener group owns the admission. A passive child
    // may have no inode yet or be accepted by a different worker UID.
    if cached && existing.parent.is_some() {
        return false;
    }
    if existing.fd_bound
        && devices_overlap(device, existing.fd_device())
        && domain.overlaps(existing.domain.unwrap())
        && !(reuse.addr && existing.reuse.addr && !existing.listening)
        && !(reuse.port
            && uid == existing.uid
            && (existing.reuse.port
                || (cached && existing.tuple.is_none() && device == existing.fd_device())))
    {
        return true;
    }
    if matches!(
        existing.protocol,
        Some(
            State::Established
                | State::FinWait1
                | State::FinWait2
                | State::Closing
                | State::CloseWait
                | State::LastAck
                | State::TimeWait
        )
    ) {
        if let Some((local, _)) = existing.tuple {
            let old_reuse = existing.time_wait_reuse.unwrap_or(existing.reuse);
            return devices_overlap(device, existing.protocol_device)
                && domain.matches(local.addr)
                && !(reuse.addr && old_reuse.addr)
                && !(reuse.port
                    && old_reuse.port
                    && (existing.protocol == Some(State::TimeWait)
                        || uid == if existing.fd_bound { existing.uid } else { 0 }));
        }
    }
    false
}

#[derive(Debug)]
struct PortObserver {
    identity: Arc<Identity>,
    listener_id: u64,
}

impl Drop for PortObserver {
    fn drop(&mut self) {
        let table = &mut *self.identity.manager.bindings.lock();
        if let Some(binding) = table.owners.get_mut(&self.identity.id) {
            // The weak reference keeps the allocation address unique while an
            // old destructor races with publication of a successor.
            if !core::ptr::eq(binding.observer.as_ptr(), self) {
                return;
            }
            binding.protocol = None;
            binding.time_wait_reuse = None;
            binding.set_tuple(&mut table.tuples, self.identity.id, None);
        }
    }
}

impl LifecycleObserver for PortObserver {
    fn invalidate_poll_idle(&self) {
        self.identity.activate();
    }

    fn identity(&self) -> u64 {
        self.identity.id
    }

    fn listener_identity(&self) -> u64 {
        self.listener_id
    }

    fn prepare_open(
        &self,
        local: IpEndpoint,
        remote: IpEndpoint,
        device: u32,
        replacing: Option<u64>,
    ) -> bool {
        let table = &mut *self.identity.manager.bindings.lock();
        if replacing == Some(self.identity.id) {
            return false;
        }
        if let Some(id) = replacing {
            let Some(old) = table.owners.get(&id) else {
                return false;
            };
            if old.protocol != Some(State::TimeWait)
                || old.tuple != Some((local, remote))
                || !devices_overlap(device, old.protocol_device)
            {
                return false;
            }
        }
        if table.tuples.get(&(local, remote)).is_some_and(|ids| {
            ids.any(|id| {
                if *id == self.identity.id || Some(*id) == replacing {
                    return false;
                }
                let other = &table.owners[id];
                devices_overlap(device, other.protocol_device)
            })
        }) {
            return false;
        }
        let mine = table.owners.get_mut(&self.identity.id).unwrap();
        if mine.port != local.port || mine.tuple.is_some() {
            return false;
        }
        mine.protocol_device = device;
        mine.protocol = Some(if mine.parent.is_some() {
            State::SynReceived
        } else {
            State::SynSent
        });
        if mine.parent.is_some() {
            // Invalidate empty listener snapshots before the transport can
            // leave LISTEN. The bindings lock serializes all writers.
            let opens = &self.identity.manager.passive_opens;
            opens.store(
                opens.load(Ordering::Relaxed).saturating_add(1),
                Ordering::Release,
            );
            mine.domain = Some(TcpBindDomain::new(local.addr, true));
        }
        mine.time_wait_reuse = None;
        if let Some(old) = replacing {
            table.replace_tuple_owner((local, remote), old, self.identity.id);
        } else {
            mine.set_tuple(&mut table.tuples, self.identity.id, Some((local, remote)));
        }
        true
    }

    fn on_state_change(
        &self,
        state: State,
        local: Option<IpEndpoint>,
        remote: Option<IpEndpoint>,
        device: u32,
    ) {
        let table = &mut *self.identity.manager.bindings.lock();
        let mut mine = table.owners.get_mut(&self.identity.id).unwrap();
        let previous = mine.protocol;
        if previous == Some(State::SynReceived)
            && matches!(state, State::Established | State::CloseWait)
        {
            if let Some(parent) = mine.parent {
                let inherited = table
                    .owners
                    .get(&parent)
                    .map(|p| (p.reuse, p.port_locked, p.address_locked));
                mine = table.owners.get_mut(&self.identity.id).unwrap();
                if let Some((reuse, port_locked, address_locked)) = inherited {
                    mine.reuse = reuse;
                    mine.port_locked = port_locked;
                    mine.address_locked = address_locked;
                }
            }
        }
        mine.protocol = Some(state);
        mine.protocol_device = device;
        // Linux tcp_done releases an automatically selected local port even
        // while the descriptor survives. Explicit nonzero bind owns it until
        // close; protocol/TIME_WAIT ownership remains independent either way.
        if !mine.port_locked
            && (state == State::TimeWait
                || (state == State::Closed
                    && previous.is_some_and(|previous| {
                        !matches!(previous, State::Closed | State::Listen)
                    })))
        {
            mine.fd_bound = false;
        }
        if matches!(state, State::Closed | State::Listen) {
            mine.time_wait_reuse = None;
            mine.set_tuple(&mut table.tuples, self.identity.id, None);
        } else {
            if state == State::TimeWait && mine.time_wait_reuse.is_none() {
                mine.time_wait_reuse = Some(mine.reuse);
            }
            if let (Some(local), Some(remote)) = (local, remote) {
                mine.set_tuple(&mut table.tuples, self.identity.id, Some((local, remote)));
            }
        }
    }
}

impl PortManager {
    pub(crate) fn prepare_accept_binding(
        &self,
        id: u64,
    ) -> Result<PreparedTcpAcceptBinding, SystemError> {
        let (owner, device) = {
            let table = self.bindings.lock();
            let entry = table.owners.get(&id).ok_or(SystemError::EINVAL)?;
            if entry.fd_bound
                || entry.parent.is_none()
                || !matches!(entry.protocol, Some(State::Established | State::CloseWait))
            {
                return Err(SystemError::EAGAIN_OR_EWOULDBLOCK);
            }
            (
                TcpPortOwner(entry.identity.upgrade().ok_or(SystemError::EINVAL)?),
                entry.protocol_device,
            )
        };
        let device = Arc::try_new(SocketDeviceBinding::from_ifindex(device as usize))
            .map_err(|_| SystemError::ENOMEM)?;
        Ok(PreparedTcpAcceptBinding { owner, device, id })
    }

    /// Claim the same prepared child without allocating device metadata.
    /// Return the replaced device reference for retirement after resource
    /// guards; a failed claim leaves both the preparation and binding intact.
    pub(crate) fn claim_fd_prepared<F>(
        &self,
        prepared: &PreparedTcpAcceptBinding,
        inode_uid: usize,
        transfer_stock: F,
    ) -> Result<
        (TcpPortReservation, Arc<SocketDeviceBinding>),
        crate::mm::allocation::MemoryAllocationError,
    >
    where
        F: FnOnce() -> Result<(), crate::cgroup::memory::ChargeFailure>,
    {
        let mut table = self.bindings.lock();
        let entry = table
            .owners
            .get_mut(&prepared.id)
            .ok_or(SystemError::EINVAL)?;
        if entry.fd_bound
            || entry.parent.is_none()
            || entry.protocol_device as usize != prepared.device.ifindex()
            || !matches!(entry.protocol, Some(State::Established | State::CloseWait))
            || !core::ptr::eq(entry.identity.as_ptr(), Arc::as_ptr(&prepared.owner.0))
        {
            return Err(SystemError::EAGAIN_OR_EWOULDBLOCK.into());
        }
        // The sole production operation here is the fixed receipt batch's
        // fast SockAccount::transfer_birth_receipts. It must not allocate,
        // recover, or look up any port/observer: SocketSet -> bindings ->
        // pointer-ordered SockState -> short account policy locks. Admission
        // rejection leaves the FD identity and device entirely unchanged.
        transfer_stock()?;
        let retired_device = core::mem::replace(&mut entry.device, prepared.device.clone());
        entry.fd_bound = true;
        entry.uid = inode_uid;
        Ok((
            TcpPortReservation {
                identity: prepared.owner.0.clone(),
                id: prepared.id,
                port: entry.port,
                domain: entry.domain.unwrap(),
                locked_bind_domain: entry.port_locked.then_some(entry.domain.unwrap()),
                address_locked: entry.address_locked,
            },
            retired_device,
        ))
    }

    pub fn new_owner(self: &Arc<Self>, device: Arc<SocketDeviceBinding>) -> TcpPortOwner {
        self.new_owner_with_uid(device, 0)
    }

    pub fn new_owner_with_uid(
        self: &Arc<Self>,
        device: Arc<SocketDeviceBinding>,
        uid: usize,
    ) -> TcpPortOwner {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let identity = Arc::new(Identity {
            poll_slot: AtomicUsize::new(usize::MAX),
            manager: self.clone(),
            id,
        });
        self.bindings.lock().owners.insert(
            id,
            Binding {
                identity: Arc::downgrade(&identity),
                observer: Weak::new(),
                port: 0,
                domain: None,
                device,
                reuse: TcpReuse::default(),
                uid,
                fd_bound: false,
                port_locked: false,
                address_locked: false,
                listening: false,
                parent: None,
                protocol: None,
                tuple: None,
                protocol_device: 0,
                time_wait_reuse: None,
            },
        );
        TcpPortOwner(identity)
    }

    #[cfg(test)]
    pub fn claim_fd(&self, id: u64) -> Result<TcpPortReservation, SystemError> {
        let mut table = self.bindings.lock();
        let entry = table.owners.get_mut(&id).ok_or(SystemError::EINVAL)?;
        if entry.fd_bound
            || entry.parent.is_none()
            || !matches!(entry.protocol, Some(State::Established | State::CloseWait))
        {
            return Err(SystemError::EINVAL);
        }
        let identity = entry.identity.upgrade().ok_or(SystemError::EINVAL)?;
        entry.device = Arc::new(SocketDeviceBinding::from_ifindex(
            entry.protocol_device as usize,
        ));
        entry.fd_bound = true;
        Ok(TcpPortReservation {
            identity,
            id,
            port: entry.port,
            domain: entry.domain.unwrap(),
            locked_bind_domain: entry.port_locked.then_some(entry.domain.unwrap()),
            address_locked: entry.address_locked,
        })
    }

    fn reserve_owner(
        &self,
        owner: &TcpPortOwner,
        domain: TcpBindDomain,
        port: u16,
        scan: &mut PortScan,
        connect_remote: Option<IpEndpoint>,
    ) -> Result<TcpPortReservation, SystemError> {
        let manager = self;
        let mut bindings = manager.bindings.lock();
        let mine = &bindings.owners[&owner.0.id];
        if mine.fd_bound || mine.tuple.is_some() {
            return Err(SystemError::EINVAL);
        }
        // Linux scans ephemeral ports with reuseport_ok=false. Publish
        // the real socket option only after selecting a free port.
        let reuse = TcpReuse {
            port: port != 0 && mine.reuse.port,
            ..mine.reuse
        };
        let advertise_reuseport = mine.reuse.port && connect_remote.is_none();
        let uid = mine.uid;
        let device = mine.fd_device();
        let old_port = mine.port;
        scan.start(bindings.next_ephemeral, connect_remote.is_some());
        for candidate in scan.by_ref() {
            let bucket = bindings.ports.get(&candidate);
            let admission = ReusePortAdmission {
                uid,
                device,
                domain,
                enabled: advertise_reuseport,
                any_address: bucket.is_none(),
            };
            if !bucket.is_some_and(|bucket| {
                let cached = reuse.port && bucket.admits(&admission);
                bucket.owners.any(|id| {
                    if *id == owner.0.id {
                        return false;
                    }
                    let other = &bindings.owners[id];
                    if let Some(remote) = connect_remote {
                        if other.fd_bound
                            && devices_overlap(device, other.fd_device())
                            && domain.overlaps(other.domain.unwrap())
                            && (other.listening || other.tuple.is_none())
                        {
                            return true;
                        }
                        if let Some((local, peer)) = other.tuple {
                            return devices_overlap(device, other.protocol_device)
                                && domain.matches(local.addr)
                                && peer == remote
                                && other.protocol != Some(State::TimeWait);
                        }
                        false
                    } else {
                        bind_conflicts(domain, device, reuse, uid, cached, other)
                    }
                })
            }) {
                let id = owner.0.id;
                let prepared = PortBucket::prepare_admission(bucket, admission)?;
                bindings.add_port(candidate, id)?;
                if let Some(prepared) = prepared {
                    bindings
                        .ports
                        .get_mut(&candidate)
                        .unwrap()
                        .record_admission(prepared);
                }
                if old_port != 0 && old_port != candidate {
                    bindings.remove_port(old_port, id);
                }
                let binding = bindings.owners.get_mut(&id).unwrap();
                binding.port = candidate;
                binding.domain = Some(domain);
                binding.fd_bound = true;
                binding.port_locked = port != 0 && connect_remote.is_none();
                binding.address_locked = connect_remote.is_none() && !domain.addr.is_unspecified();
                if port == 0 {
                    bindings.next_ephemeral = candidate.checked_add(2).unwrap_or(0);
                }
                drop(bindings);
                return Ok(TcpPortReservation {
                    identity: owner.0.clone(),
                    id,
                    port: candidate,
                    domain,
                    locked_bind_domain: (port != 0 && connect_remote.is_none()).then_some(domain),
                    address_locked: connect_remote.is_none() && !domain.addr.is_unspecified(),
                });
            }
        }
        Err(if connect_remote.is_some() {
            SystemError::EADDRNOTAVAIL
        } else {
            SystemError::EADDRINUSE
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn port_index_tracks_exclusive_and_shared_owners() {
        let mut table = Bindings::default();
        table.add_port(80, 1).unwrap();
        table.add_port(80, 1).unwrap();
        table.remove_port(80, 2);
        assert!(matches!(table.ports[&80].owners, OwnerBucket::One(1)));
        for id in 2..=32 {
            table.add_port(80, id).unwrap();
        }
        for id in 2..=32 {
            table.remove_port(80, id);
        }
        assert!(
            matches!(&table.ports[&80].owners, OwnerBucket::Many(ids) if ids.len() == 1 && ids.contains(&1))
        );
        table.remove_port(80, 1);
        assert!(table.ports.is_empty());
    }

    #[test]
    fn ephemeral_scan_partitions_the_whole_range_once() {
        let mut scan = PortScan::new((1000, 1005));
        scan.start(1004, true);
        assert!(scan.eq([1004, 1000, 1002, 1005, 1001, 1003]));

        for high in [1000, 1001, u16::MAX] {
            for width in 0..=15 {
                let low = high - width;
                for hint in low..=high {
                    for connect in [true, false] {
                        let mut scan = PortScan::new((low, high));
                        scan.start(hint, connect);
                        let mut seen = Vec::new();
                        while let Some(port) = scan.next() {
                            seen.push(port);
                            // Other operations may advance the shared hint
                            // during a transport-level retry.
                            scan.start(high, connect);
                        }
                        let split = if connect {
                            width / 2 + 1
                        } else {
                            width.div_ceil(2)
                        };
                        for (i, &port) in seen.iter().enumerate() {
                            assert_eq!((port - low) % 2 == 0, (i < usize::from(split)) == connect);
                        }
                        seen.sort_unstable();
                        assert!(seen.into_iter().eq(low..=high));
                    }
                }
            }
        }
    }

    fn manager() -> Arc<PortManager> {
        Arc::new(PortManager::default())
    }
    fn owner(manager: &Arc<PortManager>, reuse: bool) -> TcpPortOwner {
        let owner = manager.new_owner(Arc::new(SocketDeviceBinding::default()));
        owner.set_reuse_addr(reuse);
        owner
    }
    fn local(port: u16) -> IpEndpoint {
        IpEndpoint::new(IpAddress::v4(127, 0, 0, 1), port)
    }
    fn domain() -> TcpBindDomain {
        TcpBindDomain::new(local(0).addr, true)
    }
    fn reserve(owner: &TcpPortOwner) -> Result<TcpPortReservation, SystemError> {
        owner.reserve(domain(), 40000, (40000, 40010))
    }

    #[test]
    fn reused_bind_has_atomic_single_listener_promotion() {
        let manager = manager();
        let a = reserve(&owner(&manager, true)).unwrap();
        let b = reserve(&owner(&manager, true)).unwrap();
        let promotion = a.promote_listener().unwrap();
        assert!(matches!(b.promote_listener(), Err(SystemError::EADDRINUSE)));
        drop(promotion);
        b.promote_listener().unwrap().commit();
        assert!(matches!(a.promote_listener(), Err(SystemError::EADDRINUSE)));
    }

    #[test]
    fn child_inherits_at_handshake_not_accept() {
        let manager = manager();
        let parent = owner(&manager, false);
        let listener = reserve(&parent).unwrap();
        listener.promote_listener().unwrap().commit();
        let child = listener
            .prepare_child(Arc::new(SocketDeviceBinding::default()))
            .unwrap();
        assert_eq!(child.listener_identity(), listener.id);
        assert_ne!(child.identity(), listener.id);
        assert!(child.prepare_open(local(40000), local(41000), 2, None));
        parent.set_reuse_addr(true);
        child.on_state_change(
            State::Established,
            Some(local(40000)),
            Some(local(41000)),
            2,
        );
        parent.set_reuse_addr(false);
        let accepted = manager.claim_fd(child.identity()).unwrap();
        assert!(accepted.owner().reuse_addr());
        assert_eq!(accepted.owner().device_binding().ifindex(), 2);
        drop(listener);
        assert!(matches!(
            reserve(&owner(&manager, false)),
            Err(SystemError::EADDRINUSE)
        ));
        assert!(reserve(&owner(&manager, true)).is_ok());
    }

    #[test]
    fn child_close_wait_keeps_tuple_after_listener_release() {
        let manager = manager();
        let parent = owner(&manager, false);
        let listener = reserve(&parent).unwrap();
        listener.promote_listener().unwrap().commit();
        let child = listener
            .prepare_child(Arc::new(SocketDeviceBinding::default()))
            .unwrap();
        let tuple = (local(40000), local(41000));
        assert!(child.prepare_open(tuple.0, tuple.1, 2, None));
        drop(listener);
        drop(parent);
        child.on_state_change(State::CloseWait, Some(tuple.0), Some(tuple.1), 2);
        assert!(
            matches!(manager.bindings.lock().tuples[&tuple], OwnerBucket::One(id) if id == child.identity())
        );
        drop(child);
        assert!(manager.bindings.lock().tuples.is_empty());
    }

    #[test]
    fn prepared_accept_quota_rejection_keeps_binding_and_stock_unchanged() {
        use crate::cgroup::memory::socket::SockAccount;
        use crate::cgroup::memory::{MemoryAccount, MemoryPolicy};
        let manager = manager();
        let parent = owner(&manager, false);
        let listener = reserve(&parent).unwrap();
        listener.promote_listener().unwrap().commit();
        let child = listener
            .prepare_child(Arc::new(SocketDeviceBinding::default()))
            .unwrap();
        assert!(child.prepare_open(local(40000), local(41000), 2, None));
        child.on_state_change(
            State::Established,
            Some(local(40000)),
            Some(local(41000)),
            2,
        );
        let prepared = manager.prepare_accept_binding(child.identity()).unwrap();
        let original_device = prepared.owner.device_binding();
        let root = MemoryAccount::new(1, None).unwrap();
        let old_account = MemoryAccount::new(2, Some(root.clone())).unwrap();
        let target_account = MemoryAccount::new(3, Some(root.clone())).unwrap();
        let old = Arc::new(SockAccount::prepare(&old_account).unwrap());
        let target = Arc::new(SockAccount::prepare(&target_account).unwrap());
        let mut receipt = old.try_charge(4096).unwrap();
        target_account.set_policy(MemoryPolicy {
            max: Some(0),
            ..Default::default()
        });
        assert!(manager
            .claim_fd_prepared(&prepared, 0, || {
                SockAccount::transfer_birth_receipts(&mut [&mut receipt], &target)
            })
            .is_err());
        assert!(Arc::ptr_eq(
            &original_device,
            &prepared.owner.device_binding()
        ));
        assert!(!manager.bindings.lock().owners[&prepared.id].fd_bound);
        assert_eq!(old_account.snapshot().sock, 1);
        assert_eq!(target_account.snapshot().sock, 0);
        assert_eq!(root.snapshot().sock, 1);
        target_account.set_policy(MemoryPolicy::default());
        let (accepted, retired_device) = manager
            .claim_fd_prepared(&prepared, 0, || {
                SockAccount::transfer_birth_receipts(&mut [&mut receipt], &target)
            })
            .unwrap();
        assert!(Arc::ptr_eq(&retired_device, &original_device));
        assert_eq!(accepted.owner().device_binding().ifindex(), 2);
        assert_eq!(old_account.snapshot().sock, 0);
        assert_eq!(target_account.snapshot().sock, 1);
        assert_eq!(root.snapshot().sock, 1);
        drop(retired_device);
        drop(receipt);
        assert_eq!(root.snapshot().sock, 0);
    }

    #[test]
    fn protocol_close_preserves_fd_bind_and_protocol_drop_preserves_options() {
        let manager = manager();
        let original = owner(&manager, false);
        let fd = reserve(&original).unwrap();
        let protocol = fd.lifecycle_observer();
        assert!(protocol.prepare_open(local(40000), local(41000), 0, None));
        protocol.on_state_change(State::Closed, None, None, 0);
        drop(protocol);
        assert!(matches!(
            reserve(&owner(&manager, false)),
            Err(SystemError::EADDRINUSE)
        ));
        drop(fd);
        assert!(reserve(&owner(&manager, false)).is_ok());
        original.set_reuse_addr(true);
        assert!(original.reuse_addr());
    }

    #[test]
    fn time_wait_reuse_is_frozen_and_replacement_drop_is_by_identity() {
        let manager = manager();
        let original = owner(&manager, false);
        let fd = reserve(&original).unwrap();
        let old = fd.lifecycle_observer();
        assert!(old.prepare_open(local(40000), local(41000), 0, None));
        old.on_state_change(State::TimeWait, Some(local(40000)), Some(local(41000)), 0);
        original.set_reuse_addr(true);
        drop(fd);
        assert!(matches!(
            reserve(&owner(&manager, true)),
            Err(SystemError::EADDRINUSE)
        ));
        let next_owner = owner(&manager, false);
        let next = next_owner
            .reserve_connect(domain(), local(41000), &mut PortScan::new((40000, 40000)))
            .unwrap();
        let next_protocol = next.lifecycle_observer();
        assert!(next_protocol.prepare_open(local(40000), local(41000), 0, Some(old.identity())));
        drop(old);
        assert!(matches!(
            owner(&manager, false).reserve_connect(
                domain(),
                local(41000),
                &mut PortScan::new((40000, 40000))
            ),
            Err(SystemError::EADDRNOTAVAIL)
        ));
    }

    #[test]
    fn live_tuple_rebind_precedes_descriptor_commit() {
        let manager = manager();
        let owner = manager.new_owner(Arc::new(SocketDeviceBinding::from_ifindex(2)));
        let fd = reserve(&owner).unwrap();
        let observer = fd.lifecycle_observer();
        let local_ep = local(40000);
        let remote = local(41000);
        assert!(observer.prepare_open(local_ep, remote, 2, None));
        observer.on_state_change(State::Established, Some(local_ep), Some(remote), 3);

        // Stop between the protocol callback and descriptor commit.
        let table = manager.bindings.lock();
        let entry = &table.owners[&observer.identity()];
        assert_eq!(entry.device.ifindex(), 2);
        assert!(!bind_conflicts(
            domain(),
            2,
            TcpReuse::default(),
            0,
            false,
            entry
        ));
        assert!(bind_conflicts(
            domain(),
            3,
            TcpReuse::default(),
            0,
            false,
            entry
        ));
        assert!(bind_conflicts(
            domain(),
            0,
            TcpReuse::default(),
            0,
            false,
            entry
        ));
    }

    #[test]
    fn cross_interface_tuple_conflict_uses_device_overlap() {
        let manager = manager();
        let first = reserve(&owner(&manager, true)).unwrap();
        let second = reserve(&owner(&manager, true)).unwrap();
        let a = first.lifecycle_observer();
        let b = second.lifecycle_observer();
        assert!(a.prepare_open(local(40000), local(41000), 2, None));
        assert!(!b.prepare_open(local(40000), local(41000), 0, None));
        assert!(b.prepare_open(local(40000), local(41000), 3, None));
    }

    #[test]
    fn one_identity_has_one_protocol_observer() {
        let manager = manager();
        let fd = reserve(&owner(&manager, false)).unwrap();
        let a = fd.lifecycle_observer();
        let b = fd.lifecycle_observer();
        assert!(a.prepare_open(local(40000), local(41000), 0, None));
        drop(a);
        assert!(matches!(
            owner(&manager, false).reserve_connect(
                domain(),
                local(41000),
                &mut PortScan::new((40000, 40000))
            ),
            Err(SystemError::EADDRNOTAVAIL)
        ));
        drop(b);
        drop(fd);
        assert!(reserve(&owner(&manager, false)).is_ok());
    }

    #[test]
    fn late_observer_drop_preserves_successor_tuple() {
        let manager = manager();
        let fd = reserve(&owner(&manager, false)).unwrap();
        let first = fd.lifecycle_observer();
        let old = manager.bindings.lock().owners[&fd.id]
            .observer
            .upgrade()
            .unwrap();
        drop(first);
        // Let the weak reference expire before the old destructor runs.
        let delayed = Arc::try_unwrap(old).unwrap();
        let next = fd.lifecycle_observer();
        let tuple = (local(40000), local(41000));
        assert!(next.prepare_open(tuple.0, tuple.1, 2, None));
        drop(delayed);
        assert!(
            matches!(manager.bindings.lock().tuples[&tuple], OwnerBucket::One(id) if id == next.identity())
        );
        drop(next);
        assert!(manager.bindings.lock().tuples.is_empty());
    }

    #[test]
    fn tuple_index_tracks_device_domains_and_observer_release() {
        let manager = manager();
        let first = reserve(&owner(&manager, true)).unwrap();
        let second = reserve(&owner(&manager, true)).unwrap();
        let a = first.lifecycle_observer();
        let b = second.lifecycle_observer();
        let tuple = (local(40000), local(41000));
        assert!(a.prepare_open(tuple.0, tuple.1, 2, None));
        assert!(b.prepare_open(tuple.0, tuple.1, 3, None));
        assert!(
            matches!(&manager.bindings.lock().tuples[&tuple], OwnerBucket::Many(ids) if ids.len() == 2)
        );
        a.on_state_change(State::Closed, None, None, 2);
        assert!(
            matches!(manager.bindings.lock().tuples[&tuple], OwnerBucket::One(id) if id == b.identity())
        );
        drop(b);
        assert!(!manager.bindings.lock().tuples.contains_key(&tuple));
        drop(a);
        drop(first);
        drop(second);
        let table = manager.bindings.lock();
        assert!(table.ports.is_empty());
        assert!(table.owners.is_empty());
    }

    #[test]
    fn time_wait_handoff_preserves_other_devices() {
        let manager = manager();
        let peer = reserve(&owner(&manager, true)).unwrap();
        let other = peer.lifecycle_observer();
        let tuple = (local(40000), local(41000));
        assert!(other.prepare_open(tuple.0, tuple.1, 3, None));
        let first = reserve(&owner(&manager, true)).unwrap();
        let mut current = first.lifecycle_observer();
        assert!(current.prepare_open(tuple.0, tuple.1, 2, None));
        for _ in 0..3 {
            current.on_state_change(State::TimeWait, Some(tuple.0), Some(tuple.1), 2);
            let next = reserve(&owner(&manager, true)).unwrap();
            let successor = next.lifecycle_observer();
            assert!(successor.prepare_open(tuple.0, tuple.1, 2, Some(current.identity())));
            current.on_state_change(State::Closed, None, None, 2);
            current = successor;
            let table = manager.bindings.lock();
            let bucket = &table.tuples[&tuple];
            assert!(bucket.any(|id| *id == other.identity()));
            assert!(bucket.any(|id| *id == current.identity()));
        }
    }

    #[test]
    fn retired_time_wait_cannot_remove_replacement_tuple_index() {
        let manager = manager();
        let first = reserve(&owner(&manager, true)).unwrap();
        let second = reserve(&owner(&manager, true)).unwrap();
        let old = first.lifecycle_observer();
        let new = second.lifecycle_observer();
        let tuple = (local(40000), local(41000));
        assert!(old.prepare_open(tuple.0, tuple.1, 0, None));
        old.on_state_change(State::TimeWait, Some(tuple.0), Some(tuple.1), 0);
        assert!(new.prepare_open(tuple.0, tuple.1, 0, Some(old.identity())));
        old.on_state_change(State::Closed, None, None, 0);
        drop(old);
        drop(first);
        assert!(
            matches!(manager.bindings.lock().tuples[&tuple], OwnerBucket::One(id) if id == new.identity())
        );
        drop(new);
        drop(second);
        let table = manager.bindings.lock();
        assert!(table.tuples.is_empty());
        assert!(table.ports.is_empty());
    }
}
