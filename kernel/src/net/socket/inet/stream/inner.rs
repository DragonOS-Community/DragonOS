use crate::mm::allocator::heap::{self, AllocationCharge};
use crate::net::socket::common::PendingError;
use crate::net::socket::inet::common::SocketDeviceBinding;
use alloc::sync::Arc;
use core::num::NonZeroU32;
use core::sync::atomic::{AtomicBool, AtomicU8, Ordering};
use smoltcp::phy::{RouteCookie, EMPTY_ROUTE_COOKIE};

use crate::filesystem::epoll::EPollEventType;
use crate::libs::rwsem::RwSem;
use crate::mm::allocation::MemoryAllocationError;
use crate::net::socket::buffer::{try_owned_bytes, SocketMemory};
use crate::net::socket::{
    self,
    inet::common::port::{PortScan, TcpBindDomain, TcpPortOwner, TcpPortReservation},
};
use crate::process::namespace::net_namespace::NetNamespace;
use alloc::vec::Vec;
use smoltcp;
use smoltcp::socket::tcp;
use system_error::SystemError;

use super::registration::{ActiveOpen, OpenState};
use super::stream_core::TcpSocketOptions;

// pub const DEFAULT_METADATA_BUF_SIZE: usize = 1024;
pub const DEFAULT_RX_BUF_SIZE: usize = 128 * 1024;
pub const DEFAULT_TX_BUF_SIZE: usize = 128 * 1024;

/// Actual listener handle-array storage. The protocol values themselves live
/// in SocketSet; this receipt covers only this retained allocation, not handles.
#[derive(Debug)]
pub(super) struct ListenerSlots {
    entries: Vec<super::bound::TcpBound>,
    _charge: Option<crate::cgroup::memory::object::ObjectCharge>,
}

impl ListenerSlots {
    pub(super) fn prepare(
        creator: &Arc<crate::cgroup::memory::object::ObjectAccount>,
        capacity: usize,
    ) -> Result<Self, MemoryAllocationError> {
        let (entries, charge) = heap::object_vec::<super::bound::TcpBound>(
            creator,
            crate::cgroup::memory::accounting::KernelByteKind::SlabUnreclaimable,
            capacity,
        )?;
        Ok(Self {
            entries,
            _charge: Some(charge),
        })
    }
}

impl Drop for ListenerSlots {
    fn drop(&mut self) {
        heap::drop_vec(
            core::mem::take(&mut self.entries),
            self._charge.take().map(AllocationCharge::Object),
        );
    }
}

impl core::ops::Deref for ListenerSlots {
    type Target = Vec<super::bound::TcpBound>;
    fn deref(&self) -> &Self::Target {
        &self.entries
    }
}
impl core::ops::DerefMut for ListenerSlots {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.entries
    }
}
impl<'a> IntoIterator for &'a ListenerSlots {
    type Item = &'a super::bound::TcpBound;
    type IntoIter = core::slice::Iter<'a, super::bound::TcpBound>;
    fn into_iter(self) -> Self::IntoIter {
        self.entries.iter()
    }
}
impl<'a> IntoIterator for &'a mut ListenerSlots {
    type Item = &'a mut super::bound::TcpBound;
    type IntoIter = core::slice::IterMut<'a, super::bound::TcpBound>;
    fn into_iter(self) -> Self::IntoIter {
        self.entries.iter_mut()
    }
}

pub(super) struct PreparedListenerStart {
    pub parent_id: u64,
    pub device: usize,
    pub observer: Arc<dyn tcp::LifecycleObserver>,
    pub slots: Option<ListenerSlots>,
}

pub(super) struct ListenerRefillSnapshot {
    pub generation: u64,
    pub listener_id: u64,
    pub owner: TcpPortOwner,
    pub port: u16,
    pub device: usize,
    pub domain: TcpBindDomain,
    pub listen_addr: smoltcp::wire::IpListenEndpoint,
    pub memory: SocketMemory,
    pub stack: Arc<crate::net::tcp_stack::TcpStack>,
    pub array_capacity: usize,
    pub pmtu_policies: [u8; 2],
    pub recv_error_policies: [bool; 2],
}

pub(super) struct PreparedListenerRefill {
    pub snapshot: ListenerRefillSnapshot,
    pub socket: Option<tcp::Socket<'static>>,
    pub slots: Option<ListenerSlots>,
}

impl PreparedListenerRefill {
    pub(super) fn prepare(
        snapshot: ListenerRefillSnapshot,
        rx: usize,
        tx: usize,
    ) -> Result<Self, MemoryAllocationError> {
        snapshot
            .stack
            .prepare_socket_capacity(&snapshot.memory.creator)?;
        let slots = if snapshot.array_capacity != 0 {
            Some(ListenerSlots::prepare(
                &snapshot.memory.creator,
                snapshot.array_capacity,
            )?)
        } else {
            None
        };
        let device = Arc::try_new(SocketDeviceBinding::from_ifindex(snapshot.device))
            .map_err(|_| SystemError::ENOMEM)?;
        let observer = snapshot.owner.prepare_child(snapshot.port, device)?;
        let mut socket = PreparedBuffers::new(rx, tx, &snapshot.memory)?.into_socket();
        socket
            .set_listen_pmtu_policies(snapshot.pmtu_policies)
            .expect("validated listener policy");
        socket.set_listen_recv_error_policies(snapshot.recv_error_policies);
        socket.set_listen_ip_version(snapshot.domain.ip_version);
        socket.set_listen_bound_device(NonZeroU32::new(snapshot.device as u32));
        socket.set_lifecycle_observer(Some(observer));
        socket
            .listen(snapshot.listen_addr)
            .map_err(|_| SystemError::EINVAL)?;
        Ok(Self {
            snapshot,
            socket: Some(socket),
            slots,
        })
    }
}

/// Translate an accepted reset using the transport state before the RST.
pub(super) fn reset_error(state: tcp::State) -> SystemError {
    match state {
        tcp::State::SynSent => SystemError::ECONNREFUSED,
        tcp::State::CloseWait => SystemError::EPIPE,
        _ => SystemError::ECONNRESET,
    }
}

pub(super) fn transport_error(error: tcp::PendingError) -> SystemError {
    use tcp::{ErrorReason, NetworkError as N};
    match error.reason {
        ErrorReason::Local(code) => {
            SystemError::from_posix_errno(-i32::from(code)).unwrap_or(SystemError::EIO)
        }
        ErrorReason::Reset => reset_error(error.state),
        ErrorReason::TimedOut => SystemError::ETIMEDOUT,
        ErrorReason::Network(reason) => match reason {
            N::NetworkUnreachable => SystemError::ENETUNREACH,
            N::HostUnreachable => SystemError::EHOSTUNREACH,
            N::ProtocolUnreachable => SystemError::ENOPROTOOPT,
            N::ConnectionRefused => SystemError::ECONNREFUSED,
            N::PermissionDenied => SystemError::EACCES,
            N::ProtocolError => SystemError::EPROTO,
            N::HostDown => SystemError::EHOSTDOWN,
            N::NoNetwork => SystemError::ENONET,
            N::OperationNotSupported => SystemError::EOPNOTSUPP_OR_ENOTSUP,
            N::MessageTooLarge => SystemError::EMSGSIZE,
        },
    }
}

/// 显式的“已关闭”状态：不再绑定/访问 smoltcp SocketSet 中的任何 handle。
///
/// 目的：
/// - 语义上表示 socket 已经 close；
/// - 并发上避免在 handle 已被 remove 后仍通过 update_events()/poll/notify 触达 SocketSet，
///   触发 smoltcp 的 "handle does not refer to a valid socket" panic。
#[derive(Debug, Clone, Copy)]
pub struct Closed {
    ver: smoltcp::wire::IpVersion,
}

impl Closed {
    #[inline]
    pub fn new(ver: smoltcp::wire::IpVersion) -> Self {
        Self { ver }
    }
}

/// Only buffer ownership crosses the allocation retry boundary.
pub(super) struct PreparedBuffers {
    rx: tcp::SocketBuffer<'static>,
    tx: tcp::SocketBuffer<'static>,
    rx_limit: usize,
    tx_limit: usize,
}

impl PreparedBuffers {
    pub(super) fn new(
        rx_limit: usize,
        tx_limit: usize,
        memory: &SocketMemory,
    ) -> Result<Self, MemoryAllocationError> {
        let buffer = |size| {
            try_owned_bytes(&memory.sock, &memory.creator, size).map(tcp::SocketBuffer::from_owned)
        };
        Ok(Self {
            rx: buffer(rx_limit)?,
            tx: buffer(tx_limit)?,
            rx_limit,
            tx_limit,
        })
    }

    pub(super) fn from_existing(
        rx: tcp::SocketBuffer<'static>,
        tx: tcp::SocketBuffer<'static>,
        rx_limit: usize,
        tx_limit: usize,
    ) -> Self {
        Self {
            rx,
            tx,
            rx_limit,
            tx_limit,
        }
    }

    pub(super) fn into_socket(self) -> tcp::Socket<'static> {
        let mut socket = tcp::Socket::new(self.rx, self.tx);
        socket.set_time_wait_duration(smoltcp::time::Duration::from_secs(60));
        socket.set_tsval_generator(Some(|| {
            let now: smoltcp::time::Instant = crate::time::Instant::now().into();
            now.total_millis() as u32
        }));
        assert!(socket.set_send_buffer_limit(self.tx_limit));
        assert!(socket.set_receive_buffer_limit(self.rx_limit));
        socket
    }
}

#[derive(Debug)]
#[expect(
    clippy::large_enum_variant,
    reason = "Unbound state owns the actual protocol socket; transitions must not introduce locked allocation"
)]
pub enum Init {
    Unbound(
        (
            smoltcp::socket::tcp::Socket<'static>,
            smoltcp::wire::IpEndpoint,
        ),
    ),
    Bound(
        (
            super::bound::TcpBound,
            smoltcp::wire::IpEndpoint,
            TcpPortReservation,
        ),
    ),
}

impl Init {
    fn unspecified(version: smoltcp::wire::IpVersion) -> smoltcp::wire::IpAddress {
        use smoltcp::wire::{IpAddress, IpVersion, Ipv4Address, Ipv6Address};
        match version {
            IpVersion::Ipv4 => IpAddress::Ipv4(Ipv4Address::UNSPECIFIED),
            IpVersion::Ipv6 => IpAddress::Ipv6(Ipv6Address::UNSPECIFIED),
        }
    }

    pub(super) fn new_unbound(
        socket: smoltcp::socket::tcp::Socket<'static>,
        version: smoltcp::wire::IpVersion,
    ) -> Self {
        Self::Unbound((
            socket,
            smoltcp::wire::IpEndpoint::new(Self::unspecified(version), 0),
        ))
    }

    pub(super) fn after_listener_shutdown(
        inner: super::bound::TcpBound,
        local: smoltcp::wire::IpEndpoint,
        reservation: TcpPortReservation,
        spare: Option<smoltcp::iface::SocketHandle>,
    ) -> Self {
        if reservation.locked_bind_domain.is_some() {
            inner.stop_bound(spare);
            reservation.stop_listening();
            return Self::Bound((inner, local, reservation));
        }
        drop(reservation);
        // inet_sport can remain visible through getsockname after inet_num
        // has been released. The next listen must obtain a fresh reservation.
        Self::Unbound((inner.stop_unbound(), local))
    }

    fn name_after_port_conflict(
        previous: smoltcp::wire::IpEndpoint,
        explicit_bind_family: Option<smoltcp::wire::IpVersion>,
    ) -> smoltcp::wire::IpEndpoint {
        // __inet_bind clears the address on get_port failure.
        // inet_csk_listen_start keeps the previous binding.
        smoltcp::wire::IpEndpoint::new(
            explicit_bind_family.map_or(previous.addr, Self::unspecified),
            previous.port,
        )
    }

    fn after_failed_connect(
        inner: super::bound::TcpBound,
        mut reservation: TcpPortReservation,
        ver: smoltcp::wire::IpVersion,
    ) -> Self {
        if let Some(domain) = reservation.locked_bind_domain {
            reservation.update_domain(domain);
            let local = smoltcp::wire::IpEndpoint::new(domain.addr, reservation.port);
            return Self::Bound((inner, local, reservation));
        }
        let addr = if reservation.address_locked {
            reservation.domain.addr
        } else {
            Self::unspecified(ver)
        };
        let name = smoltcp::wire::IpEndpoint::new(addr, reservation.port);
        drop(reservation);
        let smoltcp::socket::Socket::Tcp(socket) = inner.into_socket() else {
            unreachable!("TCP binding contains TCP");
        };
        Self::Unbound((socket, name))
    }

    #[expect(
        clippy::result_large_err,
        reason = "Failed bind restores the exact original protocol state without allocation"
    )]
    pub(super) fn bind(
        self,
        local_endpoint: smoltcp::wire::IpEndpoint,
        netns: Arc<NetNamespace>,
        v6_only: bool,
        explicit_bind_family: Option<smoltcp::wire::IpVersion>,
        device_binding: Arc<SocketDeviceBinding>,
        owner: &TcpPortOwner,
    ) -> Result<Self, (Self, SystemError)> {
        match self {
            Init::Unbound((mut socket, previous_name)) => {
                socket.set_bound_device(NonZeroU32::new(device_binding.ifindex() as u32));
                let bound = match super::bound::TcpBound::bind_recoverable(
                    socket,
                    &local_endpoint.addr,
                    netns.clone(),
                ) {
                    Ok(bound) => bound,
                    Err((socket, err)) => {
                        return Err((Init::Unbound((socket, previous_name)), err))
                    }
                };

                let reservation = match owner.reserve(
                    TcpBindDomain::new(local_endpoint.addr, v6_only),
                    local_endpoint.port,
                    netns.local_port_range(),
                ) {
                    Ok(reservation) => reservation,
                    Err(err) => {
                        let smoltcp::socket::Socket::Tcp(socket) = bound.into_socket() else {
                            unreachable!("TCP BoundInner should contain a TCP socket");
                        };
                        let reset_name =
                            Self::name_after_port_conflict(previous_name, explicit_bind_family);
                        return Err((Init::Unbound((socket, reset_name)), err));
                    }
                };

                // Create endpoint with actual assigned port
                let final_endpoint =
                    smoltcp::wire::IpEndpoint::new(local_endpoint.addr, reservation.port);
                Ok(Init::Bound((bound, final_endpoint, reservation)))
            }
            Init::Bound(_) => {
                log::debug!("Already Bound");
                Err((self, SystemError::EINVAL))
            }
        }
    }

    #[expect(
        clippy::result_large_err,
        reason = "Failure restores the original protocol state without allocation"
    )]
    pub(super) fn connect(
        self,
        remote_endpoint: smoltcp::wire::IpEndpoint,
        owner: &super::TcpSocket,
        registration: ActiveOpen,
    ) -> Result<Connecting, (Self, SystemError)> {
        let netns = &owner.netns;
        let device_binding = &owner.device_binding;
        let previous_name = match &self {
            Init::Unbound((_, name)) | Init::Bound((_, name, _)) => *name,
        };
        if let Err(err) = socket::inet::common::ensure_bound_dual_stack_remote_compatible(
            previous_name.addr,
            remote_endpoint.addr,
        ) {
            return Err((self, err));
        }
        let mut scan =
            matches!(self, Init::Unbound(_)).then(|| PortScan::new(netns.local_port_range()));
        let mut pending = self;
        loop {
            let (inner, original, mut reservation, cookie) = match pending {
                Init::Bound((inner, local, reservation)) => {
                    (inner, local, reservation, EMPTY_ROUTE_COOKIE)
                }
                Init::Unbound((mut socket, previous_name)) => {
                    let device = match device_binding.resolve_iface(netns) {
                        Ok(device) => device,
                        Err(err) => return Err((Self::Unbound((socket, previous_name)), err)),
                    };
                    socket.set_bound_device(NonZeroU32::new(device_binding.ifindex() as u32));
                    let (source, cookie) = match socket::inet::common::tcp_connect_target(
                        remote_endpoint.addr,
                        netns,
                        device,
                        previous_name.addr,
                    ) {
                        Ok(target) => target,
                        Err(err) => return Err((Self::Unbound((socket, previous_name)), err)),
                    };
                    let bound = match super::bound::TcpBound::new(socket, netns.clone()) {
                        Ok(bound) => bound,
                        Err((socket, err)) => {
                            return Err((Self::Unbound((socket, previous_name)), err))
                        }
                    };
                    let mut reservation = match owner.port_owner.reserve_connect(
                        TcpBindDomain::new(source, false),
                        remote_endpoint,
                        scan.as_mut().expect("unbound connect has a port scan"),
                    ) {
                        Ok(reservation) => reservation,
                        Err(err) => {
                            let smoltcp::socket::Socket::Tcp(socket) = bound.into_socket() else {
                                unreachable!("TCP connection candidate");
                            };
                            return Err((Self::Unbound((socket, previous_name)), err));
                        }
                    };
                    reservation.address_locked = !previous_name.addr.is_unspecified();
                    let local = smoltcp::wire::IpEndpoint::new(source, reservation.port);
                    (bound, local, reservation, cookie)
                }
            };
            match Self::connect_bound(
                owner,
                &inner,
                &reservation,
                original,
                remote_endpoint,
                cookie,
                scan.is_some(),
            ) {
                Ok(local) => {
                    // Narrow only after the last fallible step. Widening on rollback
                    // could overlap a bind admitted while the domain was narrower.
                    if original.addr.is_unspecified() {
                        reservation.update_domain(TcpBindDomain::new(local.addr, false));
                    }
                    return Ok(Connecting::new(
                        inner,
                        registration,
                        local,
                        remote_endpoint,
                        reservation,
                        owner.ip_version,
                    ));
                }
                Err(SystemError::EADDRNOTAVAIL) if scan.is_some() => {
                    // Only an automatic candidate can retry a protected TIME_WAIT collision.
                    let smoltcp::socket::Socket::Tcp(mut socket) = inner.into_socket() else {
                        unreachable!("TCP connection candidate");
                    };
                    socket.set_lifecycle_observer(None);
                    drop(reservation);
                    pending = Init::Unbound((socket, previous_name));
                    if scan.as_ref().is_some_and(PortScan::exhausted) {
                        return Err((pending, SystemError::EADDRNOTAVAIL));
                    }
                }
                Err(err) => return Err((Init::Bound((inner, original, reservation)), err)),
            }
        }
    }

    /// Borrow the candidate through the SYN transaction. Only the caller
    /// owns the transport and decides whether to retry or restore the bind.
    fn connect_bound(
        owner: &super::TcpSocket,
        inner: &super::bound::TcpBound,
        reservation: &TcpPortReservation,
        mut local: smoltcp::wire::IpEndpoint,
        remote_endpoint: smoltcp::wire::IpEndpoint,
        mut route_cookie: RouteCookie,
        automatic: bool,
    ) -> Result<smoltcp::wire::IpEndpoint, SystemError> {
        let netns = &owner.netns;
        let device_binding = &owner.device_binding;
        if local.addr.is_unspecified() {
            let device = device_binding.resolve_iface(netns)?;
            (local.addr, route_cookie) = socket::inet::common::tcp_connect_target(
                remote_endpoint.addr,
                netns,
                device,
                local.addr,
            )?;
        }
        // The notification slot is already published. Keep the port
        // observer and the first visible SYN in the same transaction.
        {
            let mut sockets = inner.stack().sockets().lock();
            let socket = sockets.get_mut::<tcp::Socket>(inner.handle());
            socket.set_bound_device(NonZeroU32::new(device_binding.ifindex() as u32));
            socket.set_lifecycle_observer(Some(reservation.lifecycle_observer()));
            let is_loopback = |addr: smoltcp::wire::IpAddress| match addr {
                smoltcp::wire::IpAddress::Ipv4(addr) => addr.is_loopback(),
                smoltcp::wire::IpAddress::Ipv6(addr) => addr.is_loopback(),
            };
            let loopback = is_loopback(local.addr)
                || is_loopback(remote_endpoint.addr)
                || netns.loopback_iface().is_some_and(|iface| {
                    use crate::driver::net::Iface;
                    device_binding.ifindex() == iface.nic_id()
                });
            let policy = if automatic {
                tcp::TimeWaitReuse::Automatic { loopback }
            } else {
                tcp::TimeWaitReuse::Explicit
            };
            let mut interface = inner.stack().smol_iface().lock();
            let context = interface.context();
            // A rejected reuse attempt emits no packet and need not cause a
            // poll. Its safety deadline must use this transaction's time, not
            // the last received packet's time. Sample after both locks.
            context.now = crate::time::Instant::now().into();
            sockets
                .connect_tcp(inner.handle(), context, remote_endpoint, local, policy)
                .map(|()| {
                    sockets
                        .get_mut::<tcp::Socket>(inner.handle())
                        .set_tx_route_cookie(route_cookie);
                })
                .map_err(|err| match err {
                    tcp::ConnectError::AddressInUse => SystemError::EADDRNOTAVAIL,
                    tcp::ConnectError::InvalidState => SystemError::EINVAL,
                    tcp::ConnectError::Unaddressable => SystemError::ECONNREFUSED,
                })?;
        }
        Ok(local)
    }

    /// # `listen`
    ///
    /// Linux semantics: calling `listen()` on an unbound TCP socket auto-binds
    /// to `INADDR_ANY` (or `::`) with an ephemeral port, just like an implicit
    /// `bind(0.0.0.0:0)` before `listen()`.
    #[expect(
        clippy::result_large_err,
        reason = "Failed listen restores the exact unpublished protocol state"
    )]
    pub(super) fn listen(
        self,
        backlog: usize,
        device_binding: Arc<SocketDeviceBinding>,
        pmtu_policies: [u8; 2],
        prepared: &mut PreparedListenerStart,
        memory: SocketMemory,
    ) -> Result<Listening, (Self, SystemError)> {
        // Auto-bind and physical preparation are complete in the task outer.
        let (inner, local, reservation) = match self {
            Init::Bound(inner) => inner,
            unbound @ Init::Unbound(_) => return Err((unbound, SystemError::EINVAL)),
        };
        if reservation.id != prepared.parent_id || device_binding.ifindex() != prepared.device {
            return Err((
                Init::Bound((inner, local, reservation)),
                SystemError::EAGAIN_OR_EWOULDBLOCK,
            ));
        }
        let domain = reservation.domain;
        let listen_addr = domain.listen_endpoint(local.port);
        if listen_addr.port == 0 {
            // Invalid port number
            return Err((
                Init::Bound((inner, local, reservation)),
                SystemError::EINVAL,
            ));
        }
        let promotion = match reservation.promote_listener() {
            Ok(promotion) => promotion,
            Err(err) => return Err((Init::Bound((inner, local, reservation)), err)),
        };
        // log::debug!("listen at {:?}, backlog {}", listen_addr, backlog);
        //
        // Linux semantics: listen(backlog=0) is valid. In practice it still allows
        // one pending connection in the accept queue (see sk_acceptq_is_full logic).
        // DragonOS uses multiple smoltcp TCP sockets to emulate accept queue slots.
        // Backlog emulation:
        // - backlog==0 => emulate a single accept slot
        // Keep logical capacity separate from allocated transport slots.
        let backlog = Listening::slot_capacity(backlog);

        let stack = inner.stack().clone();
        let (recv_error_policies, keepalive) = inner.with::<tcp::Socket, _, _>(|socket| {
            (socket.recv_error_policies(), socket.keep_alive())
        });
        let mut inner = inner;
        inner.accept_notified = false;
        inner.pmtu_policies = pmtu_policies;
        let mut inners = prepared
            .slots
            .take()
            .expect("prepared initial listener array");
        let primary_index = inners.len();
        assert!(inners.len() < inners.capacity());
        inners.push(inner);

        if let Err(err) =
            inners[primary_index].with_mut::<smoltcp::socket::tcp::Socket, _, _>(|socket| {
                socket
                    .set_pmtu_discover(
                        pmtu_policies
                            [usize::from(local.addr.version() == smoltcp::wire::IpVersion::Ipv6)],
                    )
                    .expect("validated PMTU policy");
                socket.set_listen_ip_version(domain.ip_version);
                socket
                    .set_listen_pmtu_policies(pmtu_policies)
                    .expect("validated listener policies");
                socket.set_listen_recv_error_policies(recv_error_policies);
                socket.set_listen_bound_device(NonZeroU32::new(device_binding.ifindex() as u32));
                socket.set_lifecycle_observer(Some(prepared.observer.clone()));
                socket.listen(listen_addr).map_err(|err| match err {
                    tcp::ListenError::InvalidState => SystemError::EINVAL,
                    tcp::ListenError::Unaddressable => SystemError::EINVAL,
                })
            })
        {
            let inner = inners.remove(primary_index);
            prepared.slots = Some(inners);
            return Err((Init::Bound((inner, local, reservation)), err));
        }

        promotion.commit();
        return Ok(Listening {
            inners,
            stack,
            memory,
            refill_requested: false,
            refill_retry_at: 0,
            refill_generation: 0,
            listener_id: prepared.observer.identity(),
            empty_at: u64::MAX,
            target_slots: backlog,
            listen_addr,
            local,
            domain,
            reservation: Some(reservation),
            device_binding,
            pmtu_policies,
            recv_error_policies,
            keepalive,
        });
    }

    pub(super) fn close(self) -> Closed {
        match self {
            Init::Unbound((_, name)) => Closed::new(name.addr.version()),
            Init::Bound((inner, endpoint, reservation)) => {
                Self::close_bound(inner, endpoint.addr, reservation)
            }
        }
    }

    fn close_bound(
        inner: super::bound::TcpBound,
        addr: smoltcp::wire::IpAddress,
        reservation: TcpPortReservation,
    ) -> Closed {
        drop(reservation);
        let version = match addr {
            smoltcp::wire::IpAddress::Ipv4(_) => smoltcp::wire::IpVersion::Ipv4,
            smoltcp::wire::IpAddress::Ipv6(_) => smoltcp::wire::IpVersion::Ipv6,
        };
        inner.release();
        Closed::new(version)
    }
}

pub(super) enum ConnectingClose {
    Closed(Closed),
    Abort(Established),
}

#[derive(Debug, Default, Clone)]
enum ConnectResult {
    Connected,
    #[default]
    Connecting,
    Failed {
        error: Option<SystemError>,
        // Reading SO_ERROR does not discharge the wakeup owed to other waiters.
        broadcast_pending: bool,
    },
}

impl ConnectResult {
    fn failed(error: SystemError) -> Self {
        Self::Failed {
            error: Some(error),
            broadcast_pending: true,
        }
    }
}

#[derive(Debug)]
pub struct Connecting {
    inner: super::bound::TcpBound,
    reservation: TcpPortReservation,
    ver: smoltcp::wire::IpVersion,
    registration: ActiveOpen,
    result: RwSem<ConnectResult>,
    local: smoltcp::wire::IpEndpoint,
    remote: smoltcp::wire::IpEndpoint,
}

impl Connecting {
    pub(super) fn active_open_id(&self) -> u64 {
        self.registration.id()
    }
    fn new(
        inner: super::bound::TcpBound,
        registration: ActiveOpen,
        local: smoltcp::wire::IpEndpoint,
        remote: smoltcp::wire::IpEndpoint,
        reservation: TcpPortReservation,
        ver: smoltcp::wire::IpVersion,
    ) -> Self {
        Connecting {
            inner,
            reservation,
            ver,
            registration,
            result: RwSem::new(ConnectResult::Connecting),
            local,
            remote,
        }
    }

    pub fn with_mut<R, F: FnMut(&mut smoltcp::socket::tcp::Socket<'static>) -> R>(
        &self,
        f: F,
    ) -> R {
        self.inner.with_mut(f)
    }

    pub fn with<R, F: Fn(&smoltcp::socket::tcp::Socket<'static>) -> R>(&self, f: F) -> R {
        self.inner.with(f)
    }

    pub fn stack(&self) -> &Arc<crate::net::tcp_stack::TcpStack> {
        self.inner.stack()
    }

    /// Observe completion once under the transport lock. Only a connect
    /// caller may consume failure by replacing this state with Init.
    pub(super) fn completion(&self) -> Option<Result<(), SystemError>> {
        self.with_observed_result(|_, result, _| match result {
            ConnectResult::Connecting => None,
            ConnectResult::Connected => Some(Ok(())),
            ConnectResult::Failed { error, .. } => {
                Some(Err(error.clone().unwrap_or(SystemError::ECONNABORTED)))
            }
        })
    }

    pub(super) fn into_failed_init(self) -> Init {
        Init::after_failed_connect(self.inner, self.reservation, self.ver)
    }

    pub fn is_connected(&self) -> bool {
        matches!(*self.result.read(), ConnectResult::Connected)
    }

    /// The socket writer excludes error consumers. Test and abort under
    /// one transport lock so a reset cannot be overwritten in between.
    pub(super) fn prepare_shutdown(&mut self, abort_pending: bool) -> tcp::State {
        let result = self.result.get_mut();
        let open = &mut self.registration;
        self.inner.with_mut(|socket: &mut tcp::Socket| {
            let state = socket.state();
            Self::refresh_result(socket, result);
            match state {
                tcp::State::Closed if open.state == OpenState::Pending => {
                    open.state = OpenState::Disconnecting;
                }
                tcp::State::SynSent | tcp::State::SynReceived
                    if abort_pending && matches!(result, ConnectResult::Connecting) =>
                {
                    open.state = OpenState::Aborted;
                    *result = ConnectResult::failed(SystemError::ECONNRESET);
                    socket.abort();
                }
                _ => {}
            }
            state
        })
    }

    /// Transmutes the Connecting state to Established state.
    ///
    /// # Safety
    ///
    /// This function is unsafe because it forces a state transition without verifying
    /// that the underlying socket is actually in the ESTABLISHED state.
    /// The caller must ensure that the socket handshake has completed successfully.
    pub unsafe fn into_established(self) -> Established {
        Established::new_with_connecting_registration(
            self.inner,
            Some(self.reservation),
            self.registration,
            self.local,
            self.remote,
        )
    }

    /// Called under the socket writer. No retry is possible after close.
    pub(super) fn close(mut self, owner: &super::TcpSocket) -> ConnectingClose {
        let _ = self.update_io_events(owner, false);
        if !matches!(self.result.get_mut(), ConnectResult::Failed { .. }) {
            drop(self.registration);
            return ConnectingClose::Abort(Established::new(self.inner, Some(self.reservation)));
        }

        let closed = if let Some(domain) = self.reservation.locked_bind_domain {
            // Restore the original binding before retiring the notification slot.
            self.reservation.update_domain(domain);
            drop(self.registration);
            Init::close_bound(self.inner, domain.addr, self.reservation)
        } else {
            drop(self.reservation);
            let socket = self.inner.into_socket();
            drop(self.registration);
            drop(socket);
            Closed::new(self.ver)
        };
        ConnectingClose::Closed(closed)
    }

    /// Resolve the handshake before an error consumer can remove the reset.
    /// Both the transport and result are locked by the caller, in that order.
    fn refresh_result(socket: &mut tcp::Socket, result: &mut ConnectResult) {
        if Self::observe_result(socket, result) {
            socket.take_error();
        }
    }

    /// Return true only when the caller must clear a transferred error
    /// before releasing either lock. A reset after establishment belongs
    /// to the stream and must stay on the transport.
    #[must_use]
    fn observe_result(socket: &tcp::Socket, result: &mut ConnectResult) -> bool {
        if !matches!(result, ConnectResult::Connecting) {
            return false;
        }
        let state = socket.state();
        // A deferred receive error describes the syscall, not the handshake.
        // Its saved state can also predate a successful retransmission.
        let transport_failure = socket
            .pending_error()
            .filter(|error| !matches!(error.reason, tcp::ErrorReason::Local(_)));
        let completed = matches!(
            transport_failure.map_or(state, |error| error.state),
            tcp::State::Established
                | tcp::State::CloseWait
                | tcp::State::FinWait1
                | tcp::State::FinWait2
                | tcp::State::Closing
                | tcp::State::LastAck
                | tcp::State::TimeWait
        );
        if completed {
            *result = ConnectResult::Connected;
        } else if let Some(error) = transport_failure {
            *result = ConnectResult::failed(transport_error(error));
            return true;
        } else if !socket.is_open() {
            // Preserve the pre-existing non-RST connection failure behavior.
            *result = ConnectResult::failed(SystemError::ECONNREFUSED);
        }
        false
    }

    /// SocketSet::get_mut invalidates the transport deadline. Keep a
    /// readiness probe read-only unless it transfers a handshake error.
    fn with_observed_result<R>(
        &self,
        f: impl FnOnce(&tcp::Socket, &mut ConnectResult, bool) -> R,
    ) -> R {
        let mut sockets = self.stack().sockets().lock();
        let handle = self.inner.handle();
        let socket = sockets.get::<tcp::Socket>(handle);
        let mut result = self.result.write();
        let pending = matches!(*result, ConnectResult::Connecting);
        let socket = if Self::observe_result(socket, &mut result) {
            let socket = sockets.get_mut::<tcp::Socket>(handle);
            socket.take_error();
            &*socket
        } else {
            socket
        };
        f(socket, &mut result, pending)
    }

    /// Decide promotion and notification from the same handshake result.
    #[must_use]
    pub(super) fn update_io_events(
        &self,
        owner: &super::TcpSocket,
        broadcast: bool,
    ) -> (bool, super::events::Refresh) {
        self.with_observed_result(|socket, result, pending| {
            let mut events = EPollEventType::empty();
            match &*result {
                ConnectResult::Connected => {
                    // The owner promotes this to Established before returning
                    // readiness; Established then publishes the transport state.
                    events = EPollEventType::EPOLLOUT | EPollEventType::EPOLLWRNORM;
                }
                ConnectResult::Failed { error, .. } => {
                    events = EPollEventType::EPOLLIN
                        | EPollEventType::EPOLLRDNORM
                        | EPollEventType::EPOLLOUT
                        | EPollEventType::EPOLLWRNORM
                        | EPollEventType::EPOLLHUP
                        | EPollEventType::EPOLLRDHUP;
                    if error.is_some() {
                        events |= EPollEventType::EPOLLERR;
                    }
                }
                ConnectResult::Connecting => {
                    if socket.pending_error().is_some() {
                        events |= EPollEventType::EPOLLERR;
                    }
                }
            }
            // A local readiness query may discover the failure before the
            // poller. Only a broadcast claims the terminal notification.
            use super::TcpPoll;
            // Capture the full wake key while the result and transport agree.
            // Epoll checks current readiness again when delivering an event.
            let published = owner.publish_events(events);
            let action = match &mut *result {
                ConnectResult::Connecting => TcpPoll::Idle,
                ConnectResult::Failed {
                    broadcast_pending, ..
                } if broadcast => {
                    if !core::mem::take(broadcast_pending) {
                        TcpPoll::Idle
                    } else if pending {
                        TcpPoll::ConnectFailed(published)
                    } else {
                        TcpPoll::Events(published)
                    }
                }
                _ => TcpPoll::Notify,
            };
            (
                matches!(*result, ConnectResult::Connected),
                super::events::Refresh::transport(action, socket),
            )
        })
    }

    pub fn get_name(&self) -> smoltcp::wire::IpEndpoint {
        self.local
    }

    pub fn get_peer_name(&self) -> smoltcp::wire::IpEndpoint {
        self.remote
    }

    /// Serialize a Linux error-queue dequeue with transport ingress and the
    /// handshake's transferred error. No second error owner is introduced.
    pub(super) fn consume_error_queue<R>(
        &self,
        mut consume: impl FnMut(Option<SystemError>) -> Option<(Option<SystemError>, R)>,
    ) -> Option<R> {
        self.with_mut(|socket| {
            let mut result = self.result.write();
            Self::refresh_result(socket, &mut result);
            let previous = match &*result {
                ConnectResult::Failed { error, .. } => error.clone(),
                _ => socket.pending_error().map(transport_error),
            };
            let (next, value) = consume(previous)?;
            socket.take_error();
            match &mut *result {
                ConnectResult::Failed { error, .. } => *error = next,
                _ => {
                    if let Some(error) = next {
                        socket.set_reported_network_error(super::icmp_error::network_reason(error));
                    }
                }
            }
            Some(value)
        })
    }

    pub fn is_refused_consumed(&self) -> bool {
        matches!(
            *self.result.read(),
            ConnectResult::Failed { error: None, .. }
        )
    }
}

#[derive(Debug)]
pub struct Listening {
    pub(super) inners: ListenerSlots,
    pub(super) stack: Arc<crate::net::tcp_stack::TcpStack>,
    memory: SocketMemory,
    refill_requested: bool,
    refill_retry_at: u64,
    refill_generation: u64,
    // A relisten reuses the parent binding but creates a new first child.
    // Keep its identity even after that child has been accepted.
    pub(super) listener_id: u64,
    empty_at: u64,
    // Pending connections may temporarily keep the vector above this target.
    target_slots: usize,
    listen_addr: smoltcp::wire::IpListenEndpoint,
    local: smoltcp::wire::IpEndpoint,
    pub domain: TcpBindDomain,
    pub reservation: Option<TcpPortReservation>,
    device_binding: Arc<SocketDeviceBinding>,
    /// Future passive opens inherit the family-specific listener setting.
    /// Already-created children retain their own snapshot until accepted.
    pmtu_policies: [u8; 2],
    recv_error_policies: [bool; 2],
    pub(super) keepalive: Option<smoltcp::time::Duration>,
}

#[derive(Default)]
struct ListenerState {
    all_listening: bool,
    listening: bool,
    acceptable: bool,
    new_accept: bool,
}

impl Listening {
    pub(super) fn set_keepalive(&mut self, interval: Option<smoltcp::time::Duration>) {
        self.keepalive = interval;
        let mut sockets = self.stack.sockets().lock();
        for bound in &self.inners {
            let socket = sockets.get_mut::<tcp::Socket>(bound.handle());
            socket.set_listen_keep_alive(interval);
        }
    }

    pub(super) fn set_recv_error_policy(
        &mut self,
        version: smoltcp::wire::IpVersion,
        enabled: bool,
    ) {
        self.recv_error_policies[usize::from(version == smoltcp::wire::IpVersion::Ipv6)] = enabled;
        let mut sockets = self.stack.sockets().lock();
        for bound in &self.inners {
            let socket = sockets.get_mut::<tcp::Socket>(bound.handle());
            // The next passive open snapshots these values under protocol
            // serialization; current children keep their inherited options.
            socket.set_listen_recv_error_policies(self.recv_error_policies);
        }
    }

    pub(super) fn defer_refill_retry(&mut self, generation: u64) {
        // A competing refill may have succeeded and its slot may already
        // have accepted another SYN. Never delay that next request.
        if generation != self.refill_generation || self.refill_requested || !self.needs_refill() {
            return;
        }
        self.refill_retry_at =
            (crate::time::Instant::now().total_micros() as u64).saturating_add(1_000);
    }
    pub(super) fn take_refill_snapshot(&mut self) -> Option<ListenerRefillSnapshot> {
        if !self.refill_requested {
            return None;
        }
        self.refill_requested = false;
        self.refill_snapshot()
    }

    pub(super) fn refill_snapshot(&self) -> Option<ListenerRefillSnapshot> {
        if !self.needs_refill() {
            return None;
        }
        self.snapshot_for_empty_slot()
    }

    fn snapshot_for_empty_slot(&self) -> Option<ListenerRefillSnapshot> {
        let reservation = self.reservation.as_ref()?;
        let array_capacity = if self.inners.len() == self.inners.capacity() {
            self.inners
                .capacity()
                .checked_mul(2)
                .filter(|n| *n > self.inners.len())?
        } else {
            0
        };
        Some(ListenerRefillSnapshot {
            generation: self.refill_generation,
            listener_id: self.listener_id,
            owner: reservation.owner(),
            port: self.local.port,
            device: self.device_binding.ifindex(),
            domain: self.domain,
            listen_addr: self.listen_addr,
            memory: self.memory.clone(),
            stack: self.stack.clone(),
            array_capacity,
            pmtu_policies: self.pmtu_policies,
            recv_error_policies: self.recv_error_policies,
        })
    }

    /// All physical storage is already born. Leave losers in `prepared` so
    /// their last storage/observer references retire after the caller's guard.
    pub(super) fn commit_refill(&mut self, prepared: &mut PreparedListenerRefill) -> bool {
        if !self.needs_refill()
            || self.listener_id != prepared.snapshot.listener_id
            || !Arc::ptr_eq(&self.stack, &prepared.snapshot.stack)
            || self.device_binding.ifindex() != prepared.snapshot.device
        {
            return false;
        }
        if self.inners.len() == self.inners.capacity()
            && prepared
                .slots
                .as_ref()
                .is_none_or(|slots| slots.capacity() <= self.inners.len())
        {
            return false;
        }
        prepared
            .socket
            .as_mut()
            .expect("prepared refill protocol")
            .set_listen_pmtu_policies(self.pmtu_policies)
            .expect("validated listener policies");
        prepared
            .socket
            .as_mut()
            .expect("prepared refill protocol")
            .set_listen_recv_error_policies(self.recv_error_policies);
        let mut socket = prepared.socket.take().expect("one pre-born refill socket");
        socket.set_listen_keep_alive(self.keepalive);
        let mut bound = match super::bound::TcpBound::new(
            socket,
            self.stack
                .net_namespace()
                .expect("listener holds namespace"),
        ) {
            Ok(bound) => bound,
            Err((socket, _)) => {
                prepared.socket = Some(socket);
                return false;
            }
        };
        bound.pmtu_policies = self.pmtu_policies;
        if self.inners.len() == self.inners.capacity() {
            let mut slots = prepared
                .slots
                .take()
                .expect("prepared listener array covers live handles");
            slots.entries.append(&mut self.inners.entries);
            let retired = core::mem::replace(&mut self.inners, slots);
            prepared.slots = Some(retired);
        }
        assert!(self.inners.len() < self.inners.capacity());
        self.empty_at = u64::MAX;
        self.inners.push(bound);
        self.refill_generation = self.refill_generation.wrapping_add(1);
        self.refill_retry_at = 0;
        true
    }

    pub(super) fn set_pmtu_discover(&mut self, version: smoltcp::wire::IpVersion, value: u8) {
        self.pmtu_policies[usize::from(version == smoltcp::wire::IpVersion::Ipv6)] = value;
        let Some(stack) = self.inners.first().map(|bound| bound.stack().clone()) else {
            return;
        };
        let mut sockets = stack.sockets().lock();
        for bound in &mut self.inners {
            let socket = sockets.get_mut::<tcp::Socket>(bound.handle());
            let idle = matches!(socket.state(), tcp::State::Listen | tcp::State::Closed);
            if idle {
                socket
                    .set_listen_pmtu_policies(self.pmtu_policies)
                    .expect("validated listener policies");
            }
            if idle {
                bound.pmtu_policies = self.pmtu_policies;
            }
        }
    }

    /// Update idle slots and the overflow lookup under the same SocketSet lock.
    /// Handshake/accepted snapshots remain owned by each TCP socket.
    pub(super) fn set_bound_device(
        &mut self,
        device: Option<NonZeroU32>,
        options: crate::net::tcp_listener::TcpListenerOptions,
    ) {
        {
            let mut sockets = self.stack.sockets().lock();
            for slot in &self.inners {
                sockets
                    .get_mut::<tcp::Socket>(slot.handle())
                    .set_listen_bound_device(device);
            }
            if let Some(reservation) = &self.reservation {
                self.stack.register_tcp_listener(
                    reservation.id,
                    self.domain,
                    self.local.port,
                    device.map_or(0, NonZeroU32::get),
                    options,
                );
            }
        }
    }

    pub(super) fn accept_queue_len(&self) -> usize {
        if self.still_empty() {
            return 0;
        }
        let sockets = self.stack.sockets().lock();
        self.inners
            .iter()
            .filter(|slot| {
                Self::accept_endpoints(sockets.get::<tcp::Socket>(slot.handle())).is_some()
            })
            .count()
    }

    /// Ordinary passive opens become acceptable only after the final ACK.
    /// A peer may already have sent FIN, so CLOSE_WAIT remains acceptable.
    /// Snapshot both endpoints under the caller's SocketSet lock: a later RST
    /// can clear the tuple before the accepted socket is constructed.
    fn accept_endpoints(
        socket: &tcp::Socket,
    ) -> Option<(smoltcp::wire::IpEndpoint, smoltcp::wire::IpEndpoint)> {
        if matches!(
            socket.state(),
            tcp::State::Established | tcp::State::CloseWait
        ) {
            Some((socket.local_endpoint()?, socket.remote_endpoint()?))
        } else {
            None
        }
    }

    fn slot_capacity(backlog: usize) -> usize {
        // Linux admits one extra pending child (acceptq length > backlog).
        // sys_listen has already bounded backlog by somaxconn.
        backlog.saturating_add(1)
    }

    pub(super) fn prepare_syn(
        &mut self,
        options: &TcpSocketOptions,
        local: smoltcp::wire::IpEndpoint,
        device: u32,
    ) -> Option<ListenerRefillSnapshot> {
        if local.port != self.local.port
            || !self.domain.matches(local.addr)
            || (self.device_binding.ifindex() != 0
                && self.device_binding.ifindex() != device as usize)
        {
            return None;
        }
        let slots = self.refresh_slots(options, false);
        if !self.can_refill() || slots.listening || !self.refill_due() {
            return None;
        }
        // Claim the work under the listener writer. Publishing a request
        // here would let the worker steal it before this SYN is dispatched.
        self.refill_requested = false;
        self.snapshot_for_empty_slot()
    }

    fn trim_excess(&mut self) {
        // Pending children survive a shrink. Retire dead slots before listeners.
        for state in [tcp::State::Closed, tcp::State::Listen] {
            let mut index = 0;
            while self.inners.len() > self.target_slots && index < self.inners.len() {
                let removed = self.inners[index]
                    .update_if(|socket| socket.state() == state, tcp::Socket::close)
                    .is_some();
                if removed {
                    // Removing the handle reacquires the socket table.
                    self.inners.remove(index).release();
                } else {
                    index += 1;
                }
            }
        }
    }

    /// The listener writer pins all handles. Bound each table critical section
    /// even when a large backlog holds many completed handshakes.
    fn refresh_slots(&mut self, options: &TcpSocketOptions, broadcast: bool) -> ListenerState {
        if self.inners.len() > self.target_slots {
            self.trim_excess();
        }
        let mut state = ListenerState {
            all_listening: !self.inners.is_empty(),
            ..Default::default()
        };
        const SLOTS_PER_BATCH: usize = 32;
        for batch in self.inners.chunks_mut(SLOTS_PER_BATCH) {
            let mut sockets = self.stack.sockets().lock();
            for bound in batch {
                let handle = bound.handle();
                let socket = sockets.get::<tcp::Socket>(handle);
                state.all_listening &= socket.state() == tcp::State::Listen;
                // Readiness queries must not consume a handshake notification.
                // Track each child separately even while the queue stays readable.
                if Self::accept_endpoints(socket).is_some() {
                    state.acceptable = true;
                    if broadcast && !bound.accept_notified {
                        bound.accept_notified = true;
                        state.new_accept = true;
                    }
                    continue;
                }
                bound.accept_notified = false;
                match socket.state() {
                    tcp::State::Closed => {
                        // Only a reset slot needs a mutable borrow. Merely
                        // observing a child must preserve its cached deadline.
                        let socket = sockets.get_mut::<tcp::Socket>(handle);
                        options.apply_child_defaults(socket);
                        socket.set_listen_keep_alive(self.keepalive);
                        socket
                            .set_listen_pmtu_policies(self.pmtu_policies)
                            .expect("validated PMTU policy");
                        socket.set_listen_bound_device(NonZeroU32::new(
                            self.device_binding.ifindex() as u32,
                        ));
                        socket
                            .listen(self.listen_addr)
                            .expect("valid listener endpoint");
                        bound.pmtu_policies = self.pmtu_policies;
                        self.refill_generation = self.refill_generation.wrapping_add(1);
                        self.refill_retry_at = 0;
                        state.listening = true;
                    }
                    tcp::State::Listen => state.listening = true,
                    _ => {}
                }
            }
        }
        state
    }

    fn can_refill(&self) -> bool {
        self.reservation.is_some() && self.inners.len() < self.target_slots
    }

    fn needs_refill(&self) -> bool {
        self.can_refill()
            && !self.inners.iter().any(|bound| {
                bound.with::<tcp::Socket, _, _>(|socket| socket.state() == tcp::State::Listen)
            })
    }

    fn refill_due(&self) -> bool {
        self.refill_retry_at == 0
            || crate::time::Instant::now().total_micros() as u64 >= self.refill_retry_at
    }

    fn request_refill(&mut self) {
        if !self.refill_requested && self.refill_due() {
            self.refill_requested = true;
            self.stack.request_listener_refill();
        }
    }

    pub(super) fn set_backlog(
        &mut self,
        options: &TcpSocketOptions,
        backlog: usize,
    ) -> Result<(), SystemError> {
        self.empty_at = u64::MAX;
        self.target_slots = Self::slot_capacity(backlog);
        self.refresh_slots(options, false);
        Ok(())
    }

    pub(super) fn peek_accept(&self) -> Option<(smoltcp::iface::SocketHandle, u64)> {
        self.inners.iter().find_map(|bound| {
            bound.with::<tcp::Socket, _, _>(|socket| {
                Self::accept_endpoints(socket)?;
                Some((bound.handle(), socket.lifecycle_observer()?.identity()))
            })
        })
    }

    pub(super) fn accept_prepared(
        &mut self,
        handle: smoltcp::iface::SocketHandle,
        binding: &crate::net::socket::inet::common::port::PreparedTcpAcceptBinding,
        inode_uid: usize,
        target: &Arc<crate::cgroup::memory::socket::SockAccount>,
    ) -> Result<
        (
            Established,
            smoltcp::wire::IpEndpoint,
            Arc<SocketDeviceBinding>,
        ),
        MemoryAllocationError,
    > {
        let index = self
            .inners
            .iter()
            .position(|bound| bound.handle() == handle)
            .ok_or(SystemError::EAGAIN_OR_EWOULDBLOCK)?;
        let bound = &self.inners[index];
        let (reservation, local, remote, retired_device) = {
            let mut sockets = self.stack.sockets().lock();
            let socket = sockets.get_mut::<tcp::Socket>(handle);
            let (local, remote) =
                Self::accept_endpoints(socket).ok_or(SystemError::EAGAIN_OR_EWOULDBLOCK)?;
            if socket
                .lifecycle_observer()
                .map(|observer| observer.identity())
                != Some(binding.id)
            {
                return Err(SystemError::EAGAIN_OR_EWOULDBLOCK.into());
            }
            let (rx, tx) = socket.owned_buffer_storage_mut();
            let rx = rx
                .and_then(socket::buffer::byte_charge)
                .ok_or(SystemError::EINVAL)?;
            let tx = tx
                .and_then(socket::buffer::byte_charge)
                .ok_or(SystemError::EINVAL)?;
            let (reservation, retired) =
                bound
                    .netns()
                    .tcp_ports()
                    .claim_fd_prepared(binding, inode_uid, || {
                        crate::cgroup::memory::socket::SockAccount::transfer_birth_receipts(
                            &mut [rx, tx],
                            target,
                        )
                    })?;
            (reservation, local, remote, retired)
        };
        self.empty_at = u64::MAX;
        let connected = self.inners.remove(index);
        if self.needs_refill() {
            self.request_refill();
        }
        Ok((
            Established::with_endpoints(connected, Some(reservation), local, remote),
            remote,
            retired_device,
        ))
    }

    /// Every passive slot has a port observer. Only a new passive open
    /// can advance a listening slot while the listener is read locked.
    /// A saturated counter permanently disables reuse.
    pub(super) fn still_empty(&self) -> bool {
        self.empty_at != u64::MAX
            && self
                .reservation
                .as_ref()
                .is_some_and(|r| r.passive_opens() == self.empty_at)
    }

    pub(super) fn update_io_events(
        &mut self,
        owner: &super::TcpSocket,
        broadcast: bool,
    ) -> super::TcpPoll {
        // Sample before the first batch. A SYN racing any later batch
        // must invalidate the observation even if its slot was visited.
        let before = self
            .reservation
            .as_ref()
            .map_or(u64::MAX, TcpPortReservation::passive_opens);
        let slots = self.refresh_slots(&owner.options, broadcast);
        self.empty_at = if slots.all_listening {
            before
        } else {
            u64::MAX
        };
        if self.can_refill() && !slots.listening {
            self.request_refill();
        }
        // Replace the entire mask. LISTEN only reports accept readiness.
        let events = if slots.acceptable {
            EPollEventType::EPOLL_LISTEN_CAN_ACCEPT
        } else {
            EPollEventType::empty()
        };
        owner
            .pollee
            .store(events.bits() as usize, Ordering::Release);
        if !slots.acceptable {
            super::TcpPoll::Idle
        } else if broadcast && !slots.new_accept {
            super::TcpPoll::WaitersOnly
        } else {
            super::TcpPoll::Notify
        }
    }

    pub fn get_name(&self) -> smoltcp::wire::IpEndpoint {
        self.local
    }

    pub(super) fn restore_transport_options(
        &self,
        socket: &mut tcp::Socket<'_>,
        options: &TcpSocketOptions,
    ) {
        options.apply_child_defaults(socket);
        socket.set_listen_keep_alive(self.keepalive);
        let family = usize::from(self.local.addr.version() == smoltcp::wire::IpVersion::Ipv6);
        socket
            .set_pmtu_discover(self.pmtu_policies[family])
            .expect("validated listener policy");
        socket.set_bound_device(NonZeroU32::new(self.device_binding.ifindex() as u32));
        for (index, family) in [
            smoltcp::wire::IpVersion::Ipv4,
            smoltcp::wire::IpVersion::Ipv6,
        ]
        .into_iter()
        .enumerate()
        {
            socket.set_recv_error_policy(family, self.recv_error_policies[index]);
        }
    }

    /// Choose a retained transport. A full, explicitly bound listener needs
    /// one spare protocol handle. A free passive slot can be reused in place.
    pub(super) fn shutdown_slot(
        &self,
        growth_failed: bool,
    ) -> Result<Option<(usize, Option<smoltcp::iface::SocketHandle>)>, ()> {
        let Some(last) = self.inners.len().checked_sub(1) else {
            return Ok(None);
        };
        if self
            .reservation
            .as_ref()
            .unwrap()
            .locked_bind_domain
            .is_none()
        {
            return Ok(Some((last, None)));
        }
        let mut sockets = self.stack.sockets().lock();
        if let Some(index) = self.inners.iter().rposition(|bound| {
            sockets
                .get::<tcp::Socket>(bound.handle())
                .remote_endpoint()
                .is_none()
        }) {
            // Prevent a new passive open between selection and unregister.
            sockets
                .get_mut::<tcp::Socket>(self.inners[index].handle())
                .abort();
            return Ok(Some((index, None)));
        }
        let spare = sockets.reserve_slot_no_grow();
        if spare.is_none() && !growth_failed {
            return Err(());
        }
        Ok(Some((last, spare)))
    }

    pub(super) fn stop_children(&mut self) {
        for child in self.inners.drain(..) {
            child.stop_listener();
        }
    }
}

#[derive(Debug)]
pub struct Established {
    inner: super::bound::TcpBound,
    local: smoltcp::wire::IpEndpoint,
    peer: smoltcp::wire::IpEndpoint,
    reservation: Option<TcpPortReservation>,
    connecting_registration: Option<ActiveOpen>,
    // Serialized by the transport lock or an exclusive inner guard.
    // A readiness query may arm a write wakeup but must not consume it.
    write_pending: AtomicBool,
    // Only a broadcast may claim peer shutdown and subsequent full hangup.
    reported_close: AtomicU8,
}

impl Established {
    pub(super) fn pmtu_policies(&self) -> [u8; 2] {
        self.inner.pmtu_policies
    }
    pub fn new(inner: super::bound::TcpBound, reservation: Option<TcpPortReservation>) -> Self {
        let local = inner
            .with::<smoltcp::socket::tcp::Socket, _, _>(|socket| socket.local_endpoint())
            .unwrap_or(smoltcp::wire::IpEndpoint::new(
                smoltcp::wire::IpAddress::Ipv4(smoltcp::wire::Ipv4Address::UNSPECIFIED),
                0,
            ));
        let peer = inner
            .with::<smoltcp::socket::tcp::Socket, _, _>(|socket| socket.remote_endpoint())
            .unwrap_or(smoltcp::wire::IpEndpoint::new(
                smoltcp::wire::IpAddress::Ipv4(smoltcp::wire::Ipv4Address::UNSPECIFIED),
                0,
            ));
        Self::with_endpoints(inner, reservation, local, peer)
    }

    fn with_endpoints(
        inner: super::bound::TcpBound,
        reservation: Option<TcpPortReservation>,
        local: smoltcp::wire::IpEndpoint,
        peer: smoltcp::wire::IpEndpoint,
    ) -> Self {
        Self {
            inner,
            local,
            peer,
            reservation,
            connecting_registration: None,
            write_pending: AtomicBool::new(false),
            reported_close: AtomicU8::new(0),
        }
    }

    fn new_with_connecting_registration(
        inner: super::bound::TcpBound,
        reservation: Option<TcpPortReservation>,
        registration: ActiveOpen,
        local: smoltcp::wire::IpEndpoint,
        peer: smoltcp::wire::IpEndpoint,
    ) -> Self {
        let mut established = Self::with_endpoints(inner, reservation, local, peer);
        established.connecting_registration = Some(registration);
        established.arm_write_wakeup();
        established
    }

    pub fn connect_confirmed(&self) -> bool {
        self.connecting_registration
            .as_ref()
            .is_none_or(|open| open.state == OpenState::Confirmed)
    }

    pub fn confirm_connect(&mut self) {
        if let Some(open) = &mut self.connecting_registration {
            open.state = OpenState::Confirmed;
        }
    }

    pub(super) fn mark_closed_open(&mut self) -> bool {
        if let Some(open) = &mut self.connecting_registration {
            if open.state != OpenState::Confirmed {
                open.state = OpenState::Disconnecting;
                return true;
            }
        }
        false
    }

    pub(super) fn finish_connect(&mut self) -> Result<(), SystemError> {
        if !self.connect_confirmed() {
            if let Some(error) = self.inner.update_if(
                |socket| socket.state() == tcp::State::Closed,
                |socket| {
                    socket
                        .take_error()
                        .map(transport_error)
                        .unwrap_or(SystemError::ECONNABORTED)
                },
            ) {
                return Err(error);
            }
            self.confirm_connect();
        }
        Ok(())
    }

    pub(super) fn into_failed_init(mut self, ver: smoltcp::wire::IpVersion) -> Init {
        drop(self.connecting_registration.take());
        let reservation = self
            .reservation
            .take()
            .expect("live connecting FD owns binding");
        Init::after_failed_connect(self.inner, reservation, ver)
    }

    /// Accepted sockets use the passive publication path instead.
    pub(super) fn unregister(&mut self, owner: &super::TcpSocket) {
        if self.connecting_registration.take().is_none() {
            self.stack()
                .unbind_socket(owner.self_ref.upgrade().unwrap());
        }
    }

    /// An empty read on a live stream cannot affect the transport deadline.
    /// Check the raw queue under the same lock as the receive operation:
    /// even a lone urgent byte can advance the receive head.
    pub(super) fn with_recv<R>(
        &self,
        owner: &super::TcpSocket,
        receive: impl FnOnce(&mut tcp::Socket<'static>) -> Result<R, SystemError>,
    ) -> Result<R, SystemError> {
        self.inner
            .update_if(
                |socket| {
                    socket.recv_queue() != 0
                        || !socket.may_recv()
                        || socket.pending_error().is_some()
                        || owner.is_recv_shutdown()
                },
                receive,
            )
            .unwrap_or(Err(SystemError::EAGAIN_OR_EWOULDBLOCK))
    }

    pub fn with_mut<R, F: FnMut(&mut smoltcp::socket::tcp::Socket<'static>) -> R>(
        &self,
        f: F,
    ) -> R {
        self.inner.with_mut(f)
    }

    pub fn with<R, F: Fn(&smoltcp::socket::tcp::Socket<'static>) -> R>(&self, f: F) -> R {
        self.inner.with(f)
    }

    pub fn stack(&self) -> &Arc<crate::net::tcp_stack::TcpStack> {
        self.inner.stack()
    }

    pub fn handle(&self) -> smoltcp::iface::SocketHandle {
        self.inner.handle()
    }

    pub fn release_port(&mut self) {
        self.reservation.take();
    }

    pub fn get_name(&self) -> smoltcp::wire::IpEndpoint {
        // smoltcp may clear endpoints in TIME_WAIT/CLOSED; keep a cached copy.
        self.inner
            .with::<smoltcp::socket::tcp::Socket, _, _>(|socket| socket.local_endpoint())
            .unwrap_or(self.local)
    }

    pub fn get_peer_name(&self) -> smoltcp::wire::IpEndpoint {
        // smoltcp may clear endpoints in TIME_WAIT/CLOSED; keep a cached copy.
        self.inner
            .with::<smoltcp::socket::tcp::Socket, _, _>(|socket| socket.remote_endpoint())
            .unwrap_or(self.peer)
    }

    pub(super) fn record_send_resize(&mut self, writable: bool) {
        // A successful resize notifies immediately if space is available.
        *self.write_pending.get_mut() = !writable;
    }

    pub(super) fn arm_write_wakeup(&self) {
        self.write_pending.store(true, Ordering::Relaxed);
    }

    pub fn send_slice(&self, buf: &[u8], urgent_end: Option<usize>) -> Result<usize, SystemError> {
        self.inner
            .with_mut::<smoltcp::socket::tcp::Socket, _, _>(|socket| {
                // Background cork flushes also use this method. Return the
                // terminal send condition without consuming the reset; the
                // user-facing boundary atomically substitutes a pending error.
                if socket.can_send() {
                    let sent = socket
                        .send_slice_with_urgent(buf, urgent_end)
                        .map_err(|_| SystemError::ECONNABORTED);
                    if !socket.can_send() {
                        self.arm_write_wakeup();
                    }
                    sent
                } else {
                    self.arm_write_wakeup();
                    match socket.state() {
                        smoltcp::socket::tcp::State::Closed => Err(SystemError::EPIPE),
                        smoltcp::socket::tcp::State::TimeWait
                        | smoltcp::socket::tcp::State::Closing
                        | smoltcp::socket::tcp::State::LastAck => Err(SystemError::EPIPE),
                        _ => Err(SystemError::EAGAIN_OR_EWOULDBLOCK),
                    }
                }
            })
    }

    // The transport lock serializes broadcasts. A local SHUT_RD alone
    // must not consume the later peer FIN.
    fn claim_close(&self, full: bool) -> bool {
        let stage = if full { 2 } else { 1 };
        if self.reported_close.load(Ordering::Relaxed) >= stage {
            return false;
        }
        self.reported_close.store(stage, Ordering::Relaxed);
        true
    }

    pub(super) fn update_io_events(
        &self,
        owner: &super::TcpSocket,
        shutdown: crate::net::socket::common::ShutdownBit,
        broadcast: bool,
    ) -> super::events::Refresh {
        self.inner
            .with::<smoltcp::socket::tcp::Socket, _, _>(|socket| {
                let state = socket.state();
                // FIN received states: peer has closed their side
                let fin_received = matches!(
                    state,
                    smoltcp::socket::tcp::State::CloseWait
                        | smoltcp::socket::tcp::State::LastAck
                        | smoltcp::socket::tcp::State::Closing
                        | smoltcp::socket::tcp::State::TimeWait
                        | smoltcp::socket::tcp::State::Closed
                );

                // Socket closed (no more I/O possible)
                let is_closed = matches!(
                    state,
                    smoltcp::socket::tcp::State::TimeWait | smoltcp::socket::tcp::State::Closed
                );

                use crate::net::socket::common::ShutdownBit;
                let read_closed = fin_received || shutdown.contains(ShutdownBit::SHUT_RD);
                let write_closed = is_closed || shutdown.contains(ShutdownBit::SHUT_WR);
                let mut events = EPollEventType::empty();
                if socket.can_send() || write_closed {
                    events |= EPollEventType::EPOLLOUT | EPollEventType::EPOLLWRNORM;
                }
                let readable = socket.ordinary_can_recv();
                if readable || read_closed {
                    events |= EPollEventType::EPOLLIN | EPollEventType::EPOLLRDNORM;
                }
                if read_closed {
                    events |= EPollEventType::EPOLLRDHUP;
                }
                // Linux tcp_fin records receive shutdown immediately. A local
                // SHUT_WR plus peer FIN is a full hangup even in CLOSING.
                if is_closed || (read_closed && write_closed) {
                    events |= EPollEventType::EPOLLHUP;
                }
                if matches!(socket.urgent_state(), Some(tcp::UrgentState::Valid(_))) {
                    events |= EPollEventType::EPOLLPRI;
                }
                if socket.pending_error().is_some() {
                    events |= EPollEventType::EPOLLERR;
                }
                let writable = events.contains(EPollEventType::EPOLLOUT);
                if !writable {
                    self.arm_write_wakeup();
                }
                let mut action = super::TcpPoll::Notify;
                if broadcast {
                    use tcp::Notifications;
                    // Claim under the transport lock, even when a concurrent
                    // close or error requires a full notification.
                    let changed = socket.take_notifications(Notifications::all());
                    let new_close = fin_received && self.claim_close(write_closed);
                    let write_ready =
                        !write_closed && writable && self.write_pending.load(Ordering::Relaxed);
                    if write_ready {
                        self.write_pending.store(false, Ordering::Relaxed);
                    }
                    if !new_close && !changed.contains(Notifications::ERROR) {
                        // Write space and input can arrive together. Only add
                        // the directions that produced an edge in this pass.
                        let mut raised = EPollEventType::empty();
                        if write_ready {
                            raised |= EPollEventType::EPOLLOUT | EPollEventType::EPOLLWRNORM;
                        }
                        if readable && changed.contains(Notifications::READ) {
                            raised |= EPollEventType::EPOLLIN | EPollEventType::EPOLLRDNORM;
                        }
                        if changed.contains(Notifications::PRIORITY) {
                            raised |= events & EPollEventType::EPOLLPRI;
                        }
                        action = if !raised.is_empty() {
                            super::TcpPoll::Events(raised)
                        } else if changed.is_empty()
                            && state == tcp::State::Established
                            && self.connect_confirmed()
                            && shutdown.is_empty()
                            && writable
                            && socket.recv_queue() == 0
                            && socket.urgent_state().is_none()
                            && !events.contains(EPollEventType::EPOLLERR)
                            && owner.error_queue.get().is_none()
                        {
                            // An unrelated connection made progress. Writers arm
                            // write_pending before sleeping, and a competing read
                            // wakes peekers directly when it advances the head.
                            super::TcpPoll::Idle
                        } else {
                            super::TcpPoll::WaitersOnly
                        };
                    }
                }
                let published = owner.publish_events(events);
                // A new close or transport error wakes every interested
                // direction. Preserve narrower keys for ordinary progress.
                if broadcast && matches!(action, super::TcpPoll::Notify) {
                    action = super::TcpPoll::Events(published);
                }
                // Claim notifications and publish the cache under the same
                // SocketSet lock. Only the transport's current owner may skip.
                if broadcast
                    && matches!(action, super::TcpPoll::Idle)
                    && !socket.has_urgent_notification()
                    && socket
                        .lifecycle_observer()
                        .is_some_and(|o| o.identity() == owner.port_owner.poll_id())
                    && !owner.needs_cork_flush()
                {
                    self.stack().mark_poll_idle(owner);
                }
                super::events::Refresh::transport(action, socket)
            })
    }
}

#[derive(Debug)]
#[expect(
    clippy::large_enum_variant,
    reason = "Keep the protocol owner inline within the already allocated socket body"
)]
pub enum Inner {
    Init(Init),
    Connecting(Connecting),
    Listening(Listening),
    Established(Established),
    Closed(Closed),
}

pub(super) enum ErrorConsumer {
    SocketOption,
    BatchEntry,
    Receive,
}

impl Inner {
    /// Match the owner used by take_error and readiness after a failed handshake.
    pub(super) fn set_hard_error(&self, error: SystemError, disconnected: &PendingError) {
        let store = |socket: &mut tcp::Socket<'static>| {
            socket.set_local_error((-error.to_posix_errno()) as u16);
        };
        if let Self::Connecting(conn) = self {
            conn.with_mut(|socket| {
                let mut result = conn.result.write();
                Connecting::refresh_result(socket, &mut result);
                if let ConnectResult::Failed { error: slot, .. } = &mut *result {
                    *slot = Some(error.clone());
                } else {
                    store(socket);
                }
            });
        } else if let Self::Established(stream) = self {
            stream.with_mut(store);
        } else {
            disconnected.set(error);
        }
    }

    /// Consume a hard error first. Only SO_ERROR can consume a soft error.
    /// Keep the transport locked across both checks. A mutable borrow marks
    /// the slot due for output, so avoid it on an empty read.
    pub(super) fn take_error(
        &self,
        consumer: ErrorConsumer,
        disconnected: &PendingError,
    ) -> Option<SystemError> {
        let (bound, handshake) = match self {
            Self::Connecting(conn) => (&conn.inner, Some(&conn.result)),
            Self::Established(stream) => (&stream.inner, None),
            _ => return disconnected.take(),
        };
        let mut sockets = bound.stack().sockets().lock();
        let handle = bound.handle();
        let mut result = handshake.map(|result| result.write());
        let socket = sockets.get::<tcp::Socket>(handle);
        if let Some(result) = result.as_deref_mut() {
            let transferred = Connecting::observe_result(socket, result);
            // Promotion can race a receive. Once connected, deliver queued
            // data and FIN before allowing the stream to consume a reset.
            if matches!(consumer, ErrorConsumer::Receive)
                && matches!(result, ConnectResult::Connected)
            {
                return None;
            }
            if let ConnectResult::Failed { error, .. } = result {
                if error.is_some() {
                    if transferred {
                        sockets.get_mut::<tcp::Socket>(handle).take_error();
                    }
                    return error.take();
                }
            }
        }
        // A failed handshake owns its error. Otherwise the transport slot
        // remains consumable even while the handshake is still pending.
        if !matches!(result.as_deref(), Some(ConnectResult::Failed { .. }))
            && socket.pending_error().is_some()
        {
            return sockets
                .get_mut::<tcp::Socket>(handle)
                .take_error()
                .map(transport_error);
        }
        if !matches!(consumer, ErrorConsumer::SocketOption) || socket.soft_error().is_none() {
            return None;
        }
        let socket = sockets.get_mut::<tcp::Socket>(handle);
        socket.take_soft_error().map(|reason| {
            transport_error(tcp::PendingError {
                reason: tcp::ErrorReason::Network(reason),
                state: socket.state(),
            })
        })
    }

    fn active_open(&self) -> Option<&ActiveOpen> {
        match self {
            Self::Connecting(conn) => Some(&conn.registration),
            Self::Established(es) => es.connecting_registration.as_ref(),
            _ => None,
        }
    }

    pub(super) fn active_open_id(&self) -> Option<u64> {
        self.active_open().map(ActiveOpen::id)
    }

    pub(super) fn disconnecting(&self) -> bool {
        self.active_open()
            .is_some_and(|open| open.state == OpenState::Disconnecting)
    }

    /// The caller observed a successful handshake under this same writer.
    pub(super) fn promote_connected(state: &mut Option<Self>) {
        let Some(Self::Connecting(conn)) = state.take() else {
            unreachable!();
        };
        // SAFETY: the committed handshake result is stable under the writer.
        *state = Some(Self::Established(unsafe { conn.into_established() }));
    }

    /// A listener's accepted children have independent storage and limits.
    /// Changes to listener options apply to future slots, not existing children.
    pub(super) fn with_data_socket_mut<R>(
        &mut self,
        mut f: impl FnMut(&mut tcp::Socket<'static>) -> R,
    ) -> Option<R> {
        match self {
            Inner::Init(Init::Unbound((socket, _))) => Some(f(socket)),
            Inner::Init(Init::Bound((bound, _, _))) => Some(bound.with_mut(&mut f)),
            Inner::Connecting(connecting) => Some(connecting.with_mut(&mut f)),
            Inner::Established(established) => Some(established.with_mut(&mut f)),
            Inner::Listening(_) | Inner::Closed(_) => None,
        }
    }

    pub fn with_socket<R, F>(&self, f: F) -> Option<R>
    where
        F: Fn(&smoltcp::socket::tcp::Socket<'static>) -> R,
    {
        match self {
            Inner::Init(init) => match init {
                Init::Unbound((socket, _)) => Some(f(socket)),
                Init::Bound((inner, _, _)) => Some(inner.with(f)),
            },
            Inner::Connecting(conn) => Some(conn.with(f)),
            Inner::Listening(listen) => listen.inners.first().map(|bound| bound.with(f)),
            Inner::Established(est) => Some(est.with(f)),
            Inner::Closed(_) => None,
        }
    }

    /// A completed passive open has its own options even before accept.
    /// Check and update under the same transport lock as handshake completion.
    pub(super) fn apply_inherited_option(
        &mut self,
        mut update: impl FnMut(&mut tcp::Socket<'static>),
    ) {
        if let Inner::Listening(listener) = self {
            for bound in &listener.inners {
                bound.update_if(
                    |socket| {
                        matches!(
                            socket.state(),
                            tcp::State::Closed | tcp::State::Listen | tcp::State::SynReceived
                        )
                    },
                    &mut update,
                );
            }
        } else {
            self.for_each_socket_mut(update);
        }
    }

    pub fn for_each_socket_mut<F>(&mut self, mut f: F)
    where
        F: FnMut(&mut smoltcp::socket::tcp::Socket<'static>),
    {
        match self {
            Inner::Init(init) => match init {
                Init::Unbound((socket, _)) => f(socket),
                Init::Bound((inner, _, _)) => inner.with_mut(f),
            },
            Inner::Connecting(conn) => conn.with_mut(f),
            Inner::Listening(listen) => {
                for inner in &listen.inners {
                    inner.with_mut(&mut f);
                }
            }
            Inner::Established(est) => est.with_mut(f),
            Inner::Closed(_) => {}
        }
    }

    pub(super) fn take_urgent_notification(&self) -> bool {
        let bound = match self {
            Inner::Connecting(conn) => &conn.inner,
            Inner::Established(est) => &est.inner,
            _ => return false,
        };
        bound
            .update_if(
                tcp::Socket::has_urgent_notification,
                tcp::Socket::take_urgent_notification,
            )
            .unwrap_or(false)
    }

    pub fn stack(&self) -> Option<&alloc::sync::Arc<crate::net::tcp_stack::TcpStack>> {
        match self {
            Inner::Init(Init::Bound((inner, _, _))) => Some(inner.stack()),
            Inner::Init(Init::Unbound(_)) => None,
            Inner::Connecting(conn) => Some(conn.inner.stack()),
            Inner::Listening(listen) => Some(&listen.stack),
            Inner::Established(est) => Some(est.inner.stack()),
            Inner::Closed(_) => None,
        }
    }

    pub fn local_endpoint(&self) -> smoltcp::wire::IpEndpoint {
        match self {
            Inner::Init(init) => match init {
                Init::Unbound((_, name)) => *name,
                Init::Bound((_, local, _)) => *local,
            },
            Inner::Connecting(conn) => conn.get_name(),
            Inner::Listening(listen) => listen.get_name(),
            Inner::Established(est) => est.get_name(),
            Inner::Closed(closed) => match closed.ver {
                smoltcp::wire::IpVersion::Ipv4 => smoltcp::wire::IpEndpoint::new(
                    smoltcp::wire::IpAddress::Ipv4(smoltcp::wire::Ipv4Address::UNSPECIFIED),
                    0,
                ),
                smoltcp::wire::IpVersion::Ipv6 => smoltcp::wire::IpEndpoint::new(
                    smoltcp::wire::IpAddress::Ipv6(smoltcp::wire::Ipv6Address::UNSPECIFIED),
                    0,
                ),
            },
        }
    }

    /// The output path has a destination even while SYN_SENT has no public
    /// peer. Keep this identity query independent of getpeername semantics.
    pub(super) fn transport_remote_endpoint(&self) -> Option<smoltcp::wire::IpEndpoint> {
        match self {
            Inner::Init(_) => None,
            Inner::Listening(_) => None,
            Inner::Connecting(conn) => Some(conn.get_peer_name()),
            Inner::Established(est) => Some(est.get_peer_name()),
            Inner::Closed(_) => None,
        }
    }

    /// Observe the live transport without completing connect or consuming an
    /// error. The cached tuple alone does not establish a public peer.
    pub(super) fn peer_endpoint(&self) -> Option<smoltcp::wire::IpEndpoint> {
        let peer = |socket: &tcp::Socket, endpoint: smoltcp::wire::IpEndpoint| {
            // Linux detaches an inet_timewait_sock and closes the user socket;
            // smoltcp retains TIME_WAIT in the same handle instead.
            (endpoint.port != 0
                && !matches!(
                    socket.state(),
                    tcp::State::Closed
                        | tcp::State::Listen
                        | tcp::State::SynSent
                        | tcp::State::TimeWait
                ))
            .then_some(endpoint)
        };
        match self {
            Inner::Connecting(conn) => conn.with(|socket| peer(socket, conn.remote)),
            Inner::Established(est) => est.with(|socket| peer(socket, est.peer)),
            Inner::Init(_) | Inner::Listening(_) | Inner::Closed(_) => None,
        }
    }
}

#[cfg(test)]
mod bind_name_tests {
    use super::Init;
    use smoltcp::wire::{IpAddress, IpEndpoint, IpVersion, Ipv4Address};

    #[test]
    fn port_conflict_preserves_a_listeners_local_name() {
        let previous = IpEndpoint::new(IpAddress::Ipv4(Ipv4Address::LOCALHOST), 41000);
        assert_eq!(Init::name_after_port_conflict(previous, None), previous);
        let cleared = IpEndpoint::new(IpAddress::Ipv4(Ipv4Address::UNSPECIFIED), previous.port);
        assert_eq!(
            Init::name_after_port_conflict(previous, Some(IpVersion::Ipv4)),
            cleared
        );
    }
}
