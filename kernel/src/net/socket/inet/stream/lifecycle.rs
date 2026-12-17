use crate::net::socket::common::ShutdownBit;
use crate::net::socket::inet::InetSocket;
use crate::net::tcp_close_defer::{
    DeferredTcpCloseKind, DeferredTcpCloseReason, DeferredTcpCloseRequest,
};
use crate::net::tcp_stack::TcpStack;
use alloc::sync::Arc;
use system_error::SystemError;

use super::inner;
use super::TcpSocket;

/// Run after dropping the socket and cork guards. A poll can notify this
/// socket again, and every pass already publishes retries and deadlines.
enum PostPoll {
    Shutdown(Arc<TcpStack>),
    Close(Arc<TcpStack>),
    Abort(Arc<TcpStack>),
    Listener(Arc<TcpStack>),
}

impl PostPoll {
    fn run(self) {
        use super::poll_util::{poll_stack_batch, poll_stack_up_to};

        match self {
            Self::Shutdown(stack) => poll_stack_up_to(&stack, 8),
            Self::Close(stack) => poll_stack_up_to(&stack, 1),
            Self::Abort(stack) => poll_stack_batch(&stack),
            Self::Listener(stack) => {
                poll_stack_batch(&stack);
                // A shared endpoint has stopped listening. Refresh accept
                // and connect waiters even if no further packet arrives.
                stack.notify_all_bound_sockets();
            }
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct CloseAction {
    kind: DeferredTcpCloseKind,
    reason: DeferredTcpCloseReason,
    abort_on_post_close_data: bool,
}

enum ConnectProgress {
    Pending(u64),
    Complete,
}

impl TcpSocket {
    pub(super) fn refill_listener_once(&self) {
        let snapshot = {
            let mut writer = self.inner.write();
            match writer.as_mut() {
                Some(inner::Inner::Listening(listener)) => listener.take_refill_snapshot(),
                _ => None,
            }
        };
        let Some(snapshot) = snapshot else {
            return;
        };
        self.refill_listener(snapshot, true);
    }

    // Keep the prepared protocol and its buffers off the ordinary shutdown path.
    #[inline(never)]
    fn refill_listener(&self, snapshot: inner::ListenerRefillSnapshot, consumed_request: bool) {
        use core::sync::atomic::Ordering;
        let parent_id = snapshot.parent_id;
        let rx = self.options.recv_buf_size.load(Ordering::Relaxed);
        let tx = self.options.send_buf_size.load(Ordering::Relaxed);
        // TryOnly: insufficient listener stock applies TCP backpressure, never
        // kills an unrelated namespace worker or the accepting task.
        let mut prepared = inner::PreparedListenerRefill::prepare(snapshot, rx, tx).ok();
        {
            let mut writer = self.inner.write();
            let Some(inner::Inner::Listening(listener)) = writer.as_mut() else {
                return;
            };
            if listener.reservation.as_ref().map(|r| r.id) != Some(parent_id) {
                return;
            }
            let installed = prepared.as_mut().is_some_and(|slot| {
                let socket = slot.socket.as_mut().expect("prepared refill protocol");
                let rx = self.options.recv_buf_size.load(Ordering::Relaxed);
                let tx = self.options.send_buf_size.load(Ordering::Relaxed);
                if !socket.set_receive_buffer_limit(rx) || !socket.set_send_buffer_limit(tx) {
                    return false;
                }
                socket.set_nagle_enabled(self.options.nagle_enabled.load(Ordering::Relaxed));
                socket.set_urgent_inline(self.options.so_oobinline.load(Ordering::Relaxed));
                socket.set_congestion_control(*self.options.congestion_control.lock_irqsave());
                listener.commit_refill(slot)
            });
            if !installed && consumed_request {
                listener.defer_refill_retry();
            }
        }
        // Original or losing protocol storage and replaced handle-array
        // storage physically retire only after inner and SocketSet guards.
        drop(prepared);
    }

    /// Normalize mapped sockaddr input while holding `inner`, so a concurrent
    /// IPV6_V6ONLY update cannot change the domain between validation and bind.
    fn normalize_endpoint(
        &self,
        mut endpoint: smoltcp::wire::IpEndpoint,
        connecting: bool,
    ) -> Result<smoltcp::wire::IpEndpoint, SystemError> {
        use smoltcp::wire::{IpAddress, IpVersion};
        if endpoint.addr.version() != self.ip_version {
            return Err(SystemError::EAFNOSUPPORT);
        }
        if let IpAddress::Ipv6(addr) = endpoint.addr {
            if let Some(mapped) = addr.to_ipv4_mapped() {
                if self
                    .options
                    .ipv6_only
                    .load(core::sync::atomic::Ordering::Relaxed)
                {
                    return Err(if connecting {
                        SystemError::ENETUNREACH
                    } else {
                        SystemError::EINVAL
                    });
                }
                endpoint.addr = IpAddress::Ipv4(mapped);
            } else if !connecting && addr.is_multicast() && self.ip_version == IpVersion::Ipv6 {
                return Err(SystemError::EINVAL);
            }
        }
        Ok(endpoint)
    }

    fn decide_established_close(&self, socket: &smoltcp::socket::tcp::Socket) -> CloseAction {
        let state = socket.state();
        if socket.recv_queue() > 0 {
            return CloseAction {
                kind: DeferredTcpCloseKind::Reset,
                reason: DeferredTcpCloseReason::UnreadDataOnClose,
                abort_on_post_close_data: false,
            };
        }

        if self.should_abort_established_zero_linger(state) {
            return CloseAction {
                kind: DeferredTcpCloseKind::Reset,
                reason: DeferredTcpCloseReason::ZeroLinger,
                abort_on_post_close_data: false,
            };
        }

        let abort_on_post_close_data = matches!(
            state,
            smoltcp::socket::tcp::State::Established | smoltcp::socket::tcp::State::SynReceived
        );

        CloseAction {
            kind: DeferredTcpCloseKind::GracefulFin,
            reason: DeferredTcpCloseReason::NormalClose,
            abort_on_post_close_data,
        }
    }

    #[inline]
    fn is_zero_linger_close(&self) -> bool {
        self.linger_onoff()
            .load(core::sync::atomic::Ordering::Relaxed)
            != 0
            && self
                .linger_linger()
                .load(core::sync::atomic::Ordering::Relaxed)
                == 0
    }

    #[inline]
    fn should_abort_established_zero_linger(&self, state: smoltcp::socket::tcp::State) -> bool {
        if !self.is_zero_linger_close() {
            return false;
        }

        matches!(
            state,
            smoltcp::socket::tcp::State::SynReceived
                | smoltcp::socket::tcp::State::Established
                | smoltcp::socket::tcp::State::CloseWait
                | smoltcp::socket::tcp::State::FinWait1
                | smoltcp::socket::tcp::State::FinWait2
        )
    }

    #[inline]
    fn apply_close_action(
        socket: &mut smoltcp::socket::tcp::Socket,
        action: CloseAction,
        defer_fin: bool,
    ) {
        match action.kind {
            DeferredTcpCloseKind::Reset => socket.abort(),
            DeferredTcpCloseKind::GracefulFin => {
                if action.abort_on_post_close_data {
                    socket.shutdown_recv();
                }
                if !defer_fin {
                    socket.close();
                }
            }
        }
    }

    pub fn do_bind(&self, local_endpoint: smoltcp::wire::IpEndpoint) -> Result<(), SystemError> {
        self.do_bind_scoped(local_endpoint.into())
    }

    pub(super) fn do_bind_scoped(
        &self,
        address: crate::net::socket::endpoint::InetEndpoint,
    ) -> Result<(), SystemError> {
        let local_endpoint = address.wire();
        if local_endpoint.addr.version() != self.ip_version {
            return Err(SystemError::EAFNOSUPPORT);
        }
        if matches!(local_endpoint.addr, smoltcp::wire::IpAddress::Ipv6(addr) if addr.is_multicast())
        {
            return Err(SystemError::EINVAL);
        }
        super::super::common::port_policy::check_bind_access(
            &self.netns(),
            local_endpoint,
            self.ip_version,
        )?;
        if !matches!(
            self.inner.read().as_ref(),
            Some(inner::Inner::Init(inner::Init::Unbound(_)))
        ) {
            return Err(SystemError::EINVAL);
        }
        // Reject invalid mapped/v6-only input before fallible capacity work;
        // bind_once repeats this while holding inner against option changes.
        self.normalize_endpoint(local_endpoint, false)?;
        self.with_new_handle_capacity(|| self.bind_once(local_endpoint, address.scope_id))
    }

    fn bind_once(
        &self,
        local_endpoint: smoltcp::wire::IpEndpoint,
        scope: u32,
    ) -> Result<(), SystemError> {
        let mut writer = self.inner.write();
        if !matches!(
            writer.as_ref(),
            Some(inner::Inner::Init(inner::Init::Unbound(_)))
        ) {
            return Err(SystemError::EINVAL);
        }
        let local_endpoint = self.normalize_endpoint(local_endpoint, false)?;
        if crate::net::socket::endpoint::needs_scope_id(local_endpoint.addr) {
            let mut update = self.device_binding.prepare_scope_bind(scope)?;
            update.commit();
            let device = core::num::NonZeroU32::new(self.device_binding.ifindex() as u32);
            writer
                .as_mut()
                .expect("TCP state is present")
                .for_each_socket_mut(|socket| socket.set_bound_device(device));
        }
        let v6_only = self
            .options
            .ipv6_only
            .load(core::sync::atomic::Ordering::Relaxed);
        if matches!(local_endpoint.addr, smoltcp::wire::IpAddress::Ipv6(address) if !address.is_unspecified())
        {
            let device = self.device_binding.resolve_iface(&self.netns)?;
            if matches!(local_endpoint.addr, smoltcp::wire::IpAddress::Ipv6(address) if address.is_unicast_link_local())
            {
                super::super::common::explicit_bind_iface(
                    local_endpoint.addr,
                    &self.netns,
                    device,
                )?;
            }
        }
        match writer.take().expect("Tcp inner::Inner is None") {
            inner::Inner::Init(inner) => match inner.bind(
                local_endpoint,
                self.netns(),
                v6_only,
                self.device_binding.clone(),
                &self.port_owner,
            ) {
                Ok(bound) => {
                    // Linux inet6_bind() makes a concrete native IPv6 binding v6-only.
                    if local_endpoint.addr.version() == smoltcp::wire::IpVersion::Ipv6
                        && !local_endpoint.addr.is_unspecified()
                    {
                        self.options
                            .ipv6_only
                            .store(true, core::sync::atomic::Ordering::Relaxed);
                    }
                    writer.replace(inner::Inner::Init(bound));
                    Ok(())
                }
                Err((inner, err)) => {
                    writer.replace(inner::Inner::Init(inner));
                    Err(err)
                }
            },
            any => {
                writer.replace(any);
                log::error!("TcpSocket::do_bind: not Init");
                Err(SystemError::EINVAL)
            }
        }
    }

    pub fn do_listen(&self, backlog: usize) -> Result<(), SystemError> {
        let mut recovery = crate::mm::allocation::AllocationRecoveryState::new();
        let stack = self.netns.tcp_stack();
        'prepare: loop {
            let unbound = matches!(
                self.inner.read().as_ref(),
                Some(inner::Inner::Init(inner::Init::Unbound(_)))
            );
            if unbound {
                let unspecified = match self.ip_version {
                    smoltcp::wire::IpVersion::Ipv4 => {
                        smoltcp::wire::IpAddress::Ipv4(smoltcp::wire::Ipv4Address::UNSPECIFIED)
                    }
                    smoltcp::wire::IpVersion::Ipv6 => {
                        smoltcp::wire::IpAddress::Ipv6(smoltcp::wire::Ipv6Address::UNSPECIFIED)
                    }
                };
                if let Err(error) = self.do_bind(smoltcp::wire::IpEndpoint::new(unspecified, 0)) {
                    if !matches!(
                        self.inner.read().as_ref(),
                        Some(inner::Inner::Init(inner::Init::Bound(_)))
                            | Some(inner::Inner::Listening(_))
                    ) {
                        return Err(error);
                    }
                }
            }
            let snapshot = {
                let state = self.inner.read();
                match state.as_ref() {
                    Some(inner::Inner::Init(inner::Init::Bound((_, _, reservation)))) => Some((
                        reservation.id,
                        reservation.owner(),
                        reservation.port,
                        self.device_binding.ifindex(),
                    )),
                    Some(inner::Inner::Listening(_)) => None,
                    _ => return Err(SystemError::EINVAL),
                }
            };
            let mut prepared = if let Some((id, owner, port, device)) = snapshot {
                let creator = crate::cgroup::memory::object_for_task(
                    &crate::process::ProcessManager::current_pcb(),
                );
                let attempt = (|| {
                    let slots = inner::ListenerSlots::prepare(&creator, 1)?;
                    let binding = Arc::try_new(
                        crate::net::socket::inet::common::SocketDeviceBinding::from_ifindex(device),
                    )
                    .map_err(|_| SystemError::ENOMEM)?;
                    let observer = owner.prepare_child(port, binding)?;
                    Ok::<_, crate::mm::allocation::MemoryAllocationError>(
                        inner::PreparedListenerStart {
                            parent_id: id,
                            device,
                            observer,
                            slots: Some(slots),
                        },
                    )
                })();
                match attempt {
                    Ok(prepared) => Some(prepared),
                    Err(error) => {
                        error.recover(&mut recovery)?;
                        continue;
                    }
                }
            } else {
                None
            };
            // Both initial listen and relisten start with an unpublished
            // binding. Reserve capacity before taking the state writer.
            let mut reserved = if prepared.is_some() {
                Some((self.prepare_bound_slot()?, self.self_ref.upgrade().unwrap()))
            } else {
                None
            };
            let mut writer = self.inner.write();
            if prepared.is_none()
                && matches!(
                    writer.as_ref(),
                    Some(inner::Inner::Init(inner::Init::Bound(_)))
                )
            {
                continue 'prepare;
            }
            let mut published = false;
            let inner = writer.take().expect("Tcp inner::Inner is None");
            let (listening, err) = match inner {
                inner::Inner::Init(init @ inner::Init::Bound(_)) => {
                    let listen_result = init.listen(
                        backlog,
                        self.device_binding.clone(),
                        [
                            self.options
                                .ip_mtu_discover
                                .load(core::sync::atomic::Ordering::Relaxed)
                                as u8,
                            self.options
                                .ipv6_mtu_discover
                                .load(core::sync::atomic::Ordering::Relaxed)
                                as u8,
                        ],
                        prepared.as_mut().expect("prepared bound listener"),
                        self.memory.clone(),
                    );
                    match listen_result {
                        Ok(listening) => {
                            // A logical listener remains live when all physical
                            // accept slots are occupied. Publish its receive domain
                            // for smoltcp's unmatched-SYN fallback.
                            //
                            let port = listening.get_name().port;
                            stack.register_tcp_listener(
                                listening.reservation.as_ref().unwrap().id,
                                listening.domain,
                                port,
                                self.device_binding.ifindex() as u32,
                            );
                            let (slot, socket) = reserved.take().expect("prepared listener slot");
                            published = slot.publish(socket).is_some();
                            (inner::Inner::Listening(listening), None)
                        }
                        Err((init, err)) => (inner::Inner::Init(init), Some(err)),
                    }
                }
                inner::Inner::Listening(mut listening) => {
                    let err = listening.set_backlog(backlog).err();
                    (inner::Inner::Listening(listening), err)
                }
                _ => (inner, Some(SystemError::EINVAL)),
            };
            writer.replace(listening);
            drop(writer);
            drop(prepared);
            if published {
                // A handshake can precede publication and miss the previous
                // notification snapshot. Arrange a fresh pass after unlock.
                stack.request_poll();
            }

            if let Some(err) = err {
                if err == SystemError::EAGAIN_OR_EWOULDBLOCK {
                    continue;
                }
                return Err(err);
            }
            return Ok(());
        }
    }

    pub fn try_accept(&self) -> Result<(Arc<TcpSocket>, smoltcp::wire::IpEndpoint), SystemError> {
        // peek_accept reads the live queue. Only drive pending protocol work.
        let stack = self.netns.tcp_stack();
        if stack.poll_due(crate::time::Instant::now().total_micros() as u64) {
            stack.poll();
        }
        let mut recovery = crate::mm::allocation::AllocationRecoveryState::new();
        loop {
            let (handle, identity) = {
                let reader = self.inner.read();
                let Some(inner::Inner::Listening(listening)) = reader.as_ref() else {
                    return Err(SystemError::EINVAL);
                };
                listening
                    .peek_accept()
                    .ok_or(SystemError::EAGAIN_OR_EWOULDBLOCK)?
            };
            // Neither the passive handle nor its buffers are consumed until
            // the complete accepted body/header and port identity are ready.
            let binding = self.netns.tcp_ports().prepare_accept_binding(identity)?;
            let (account, creator) =
                crate::cgroup::memory::io::MemoryIoSource::current_socket_owners();
            let prepared = (|| {
                let reserved = self.netns.tcp_stack().reserve_bound_slot(&creator)?;
                let memory = crate::net::socket::buffer::SocketMemory::prepare(&account, creator)?;
                let socket = TcpSocket::prepare_accepted(
                    self.is_nonblock(),
                    self.netns(),
                    self.ip_version,
                    memory,
                    &binding,
                )?;
                Ok::<_, crate::mm::allocation::MemoryAllocationError>((socket, reserved))
            })();
            let (prepared, reserved) = match prepared {
                Ok(prepared) => prepared,
                Err(error) => {
                    drop(binding);
                    error.recover(&mut recovery)?;
                    continue;
                }
            };
            let result = {
                let mut writer = self.inner.write();
                match writer.as_mut() {
                    Some(inner::Inner::Listening(listening)) => {
                        listening.accept_prepared(handle, &binding, &prepared.memory().sock)
                    }
                    _ => Err(SystemError::EINVAL.into()),
                }
            };
            let (established, point, retired_device) = match result {
                Ok(result) => result,
                Err(error) => {
                    drop(prepared);
                    drop(reserved);
                    drop(binding);
                    error.recover(&mut recovery)?;
                    continue;
                }
            };
            drop(retired_device);
            drop(binding);
            let socket = prepared.commit(established);
            socket.options.ipv6_only.store(
                self.options
                    .ipv6_only
                    .load(core::sync::atomic::Ordering::Relaxed),
                core::sync::atomic::Ordering::Relaxed,
            );
            let _ = reserved.publish(socket.clone());
            return Ok((socket, point));
        }
    }

    pub(super) fn start_connect_scoped(
        &self,
        address: crate::net::socket::endpoint::InetEndpoint,
    ) -> Result<(), SystemError> {
        let remote_endpoint = address.wire();
        self.normalize_endpoint(remote_endpoint, true)?;
        let progress = self
            .with_new_handle_capacity(|| self.start_connect_once(remote_endpoint, address.scope_id))
            .map_err(|error| {
                if matches!(remote_endpoint.addr, smoltcp::wire::IpAddress::Ipv6(_)) {
                    super::super::common::ipv6_connect_error(error)
                } else {
                    error
                }
            })?;
        let ConnectProgress::Pending(id) = progress else {
            return Ok(());
        };
        // Return the one-shot result from the predicate that consumed it.
        self.wait_queue.wait_until_interruptible(|| {
            self.update_events();
            let writer = self.inner.write();
            // Another caller may have consumed the failure and started a
            // new handshake before this waiter reacquired the socket.
            if writer.as_ref().and_then(inner::Inner::active_open_id) != Some(id) {
                return Some(Err(SystemError::EPIPE));
            }
            match self.complete_connect(writer, false) {
                Ok(ConnectProgress::Pending(_)) => None,
                Ok(ConnectProgress::Complete) => Some(Ok(())),
                Err(error) => Some(Err(error)),
            }
        })?
    }

    fn start_connect_once(
        &self,
        remote_endpoint: smoltcp::wire::IpEndpoint,
        scope: u32,
    ) -> Result<ConnectProgress, SystemError> {
        let mut prepared_registration = None;
        let mut writer = loop {
            if matches!(self.inner.read().as_ref(), Some(inner::Inner::Init(_)))
                && prepared_registration.is_none()
            {
                prepared_registration =
                    Some((self.prepare_bound_slot()?, self.self_ref.upgrade().unwrap()));
            }
            let writer = self.inner.write();
            if matches!(writer.as_ref(), Some(inner::Inner::Init(_)))
                && prepared_registration.is_none()
            {
                drop(writer);
                continue;
            }
            break writer;
        };
        let remote_endpoint = self.normalize_endpoint(remote_endpoint, true)?;
        if matches!(remote_endpoint.addr, smoltcp::wire::IpAddress::Ipv6(address) if address.is_multicast())
        {
            return Err(SystemError::ENETUNREACH);
        }
        if crate::net::socket::endpoint::needs_scope_id(remote_endpoint.addr)
            && matches!(writer.as_ref(), Some(inner::Inner::Init(_)))
        {
            let mut update = self.device_binding.prepare_scope_connect(scope, 0)?;
            update.commit();
            let device = core::num::NonZeroU32::new(self.device_binding.ifindex() as u32);
            writer
                .as_mut()
                .expect("TCP state is present")
                .for_each_socket_mut(|socket| socket.set_bound_device(device));
        }
        let remote_endpoint =
            crate::net::socket::inet::common::normalize_unspecified_endpoint_to_loopback(
                remote_endpoint,
            );
        // Explicit-source and self-connect paths need the same device/route
        // validation as implicit binding, before changing the socket state.
        if let Some(inner::Inner::Init(inner::Init::Bound((_, local, _)))) = writer.as_ref() {
            if matches!(local.addr, smoltcp::wire::IpAddress::Ipv6(_))
                && !local.addr.is_unspecified()
            {
                let device = self.device_binding.resolve_iface(&self.netns)?;
                crate::net::route::resolve_ipv6_output_route(
                    &self.netns,
                    remote_endpoint.addr,
                    device.map(|iface| iface.nic_id() as u32),
                    Some(local.addr),
                )?;
            }
            if local.addr.version() == smoltcp::wire::IpVersion::Ipv4
                && !local.addr.is_unspecified()
            {
                let device = self.device_binding.resolve_iface(&self.netns)?;
                crate::net::route::resolve_ipv4_route(
                    &self.netns,
                    remote_endpoint.addr,
                    device.map(|iface| iface.nic_id() as u32),
                    Some(local.addr),
                )?;
            }
        }
        if !matches!(writer.as_ref(), Some(inner::Inner::Init(_))) {
            return self.complete_connect(writer, true);
        }
        let (slot, socket) = prepared_registration.expect("prepared connect slot");
        // Publish before exposing the SYN to another poller. ICMP feedback
        // cannot be replayed by a later readiness refresh.
        let published = slot.publish(socket).ok_or(SystemError::EALREADY)?;
        let id = published.id();
        self.begin_open(
            &mut writer,
            remote_endpoint,
            super::registration::ConnectingRegistration(published),
        )?;
        let nonblock = self.is_nonblock();
        drop(writer);
        self.netns.tcp_stack().poll();
        if nonblock {
            Err(SystemError::EINPROGRESS)
        } else {
            Ok(ConnectProgress::Pending(id))
        }
    }

    // Keep the unbound transport and rollback storage off the stack during
    // synchronous polling, which may recursively flush another socket.
    #[inline(never)]
    fn begin_open(
        &self,
        state: &mut Option<inner::Inner>,
        remote: smoltcp::wire::IpEndpoint,
        registration: super::registration::ConnectingRegistration,
    ) -> Result<(), SystemError> {
        let policy = match remote.addr.version() {
            smoltcp::wire::IpVersion::Ipv4 => &self.options.ip_mtu_discover,
            smoltcp::wire::IpVersion::Ipv6 => &self.options.ipv6_mtu_discover,
        }
        .load(core::sync::atomic::Ordering::Relaxed) as u8;
        state
            .as_mut()
            .expect("initial TCP state")
            .for_each_socket_mut(|socket| {
                socket
                    .set_pmtu_discover(policy)
                    .expect("validated PMTU policy");
            });
        let Some(inner::Inner::Init(init)) = state.take() else {
            unreachable!()
        };
        match init.connect(remote, self, registration) {
            Ok(connecting) => {
                *state = Some(inner::Inner::Connecting(connecting));
                Ok(())
            }
            Err((init, error)) => {
                *state = Some(inner::Inner::Init(init));
                Err(error)
            }
        }
    }

    fn complete_connect(
        &self,
        mut writer: crate::libs::rwsem::RwSemWriteGuard<'_, Option<inner::Inner>>,
        retry: bool,
    ) -> Result<ConnectProgress, SystemError> {
        use inner::Inner;
        match writer.as_ref().expect("TCP state is present") {
            Inner::Connecting(conn) => match conn.completion() {
                None => {
                    let id = conn.active_open_id();
                    if retry {
                        if self.is_nonblock() {
                            return Err(SystemError::EALREADY);
                        }
                        drop(writer);
                        self.netns.tcp_stack().poll();
                    }
                    return Ok(ConnectProgress::Pending(id));
                }
                Some(Ok(())) => Inner::promote_connected(&mut writer),
                Some(Err(error)) => return self.rollback_connect(writer, error),
            },
            Inner::Established(es) if retry && es.connect_confirmed() => {
                return Err(SystemError::EISCONN)
            }
            Inner::Established(_) => {}
            Inner::Listening(_) if retry => return Err(SystemError::EISCONN),
            Inner::Closed(_) if retry => return Err(SystemError::ENOTCONN),
            _ => return Err(SystemError::EINVAL),
        }
        let Some(Inner::Established(es)) = writer.as_mut() else {
            unreachable!()
        };
        match es.finish_connect() {
            Ok(()) => Ok(ConnectProgress::Complete),
            Err(error) => self.rollback_connect(writer, error),
        }
    }

    fn rollback_connect(
        &self,
        mut writer: crate::libs::rwsem::RwSemWriteGuard<'_, Option<inner::Inner>>,
        error: SystemError,
    ) -> Result<ConnectProgress, SystemError> {
        use inner::Inner;
        let init = match writer.take() {
            Some(Inner::Connecting(conn)) => conn.into_failed_init(),
            Some(Inner::Established(es)) => es.into_failed_init(self.ip_version),
            _ => unreachable!(),
        };
        *writer = Some(Inner::Init(init));
        drop(writer);
        // The failed slot can disappear before the poller's snapshot.
        self.notify_waiters();
        Err(error)
    }

    pub fn do_shutdown(&self, _how: ShutdownBit) -> Result<(), SystemError> {
        let how = _how;
        if how.is_empty() {
            return Err(SystemError::EINVAL);
        }

        if how.contains(ShutdownBit::SHUT_WR) {
            if let Err(e) = self.flush_cork_buffer() {
                if e != SystemError::EAGAIN_OR_EWOULDBLOCK {
                    return Err(e);
                }
            }
        }

        let mut post_poll = None;

        // Linux/gVisor 语义：TIME_WAIT/Closed 的 stream socket 上 shutdown 应返回 ENOTCONN。
        // 但 Listening 和 Connecting 状态下的 shutdown 是允许的。
        // Serialize pending cork data, FIN and the shutdown bit with send's
        // enqueue path. Keep the same cork -> inner order as close.
        let mut cork_buf = self.cork_buf.lock();
        let mut writer = self.inner.write();
        let snapshot = match writer.as_ref() {
            Some(inner::Inner::Listening(listener))
                if how.contains(ShutdownBit::SHUT_RD) && listener.inners.is_empty() =>
            {
                listener.refill_snapshot()
            }
            _ => None,
        };
        if let Some(snapshot) = snapshot {
            // Accept handed off the last slot. Take a snapshot without consuming the
            // worker request before preparing a replacement for Bound.
            drop(writer);
            drop(cork_buf);
            self.refill_listener(snapshot, false);
            cork_buf = self.cork_buf.lock();
            writer = self.inner.write();
        }
        let inner = writer.take().expect("Tcp inner::Inner is None");

        let (replace, record_bits) = match inner {
            inner::Inner::Established(mut established) => {
                let state = established.with(|socket| socket.state());
                if matches!(
                    state,
                    smoltcp::socket::tcp::State::TimeWait | smoltcp::socket::tcp::State::Closed
                ) {
                    writer.replace(inner::Inner::Established(established));
                    return Err(SystemError::ENOTCONN);
                }
                established.confirm_connect();

                if how.contains(ShutdownBit::SHUT_WR) && !self.is_send_shutdown() {
                    self.send_fin_deferred
                        .store(!cork_buf.is_empty(), core::sync::atomic::Ordering::Relaxed);
                    if cork_buf.is_empty() {
                        // smoltcp orders FIN after its queued data; waiting for
                        // ACKs here would unnecessarily delay shutdown.
                        established.with_mut(|socket| socket.close());
                    }
                    post_poll = Some(PostPoll::Shutdown(established.stack().clone()));
                }

                // For Established stream sockets, shutdown affects both send/recv behavior.
                (inner::Inner::Established(established), how)
            }
            inner::Inner::Listening(mut listening) => {
                if how.contains(ShutdownBit::SHUT_RD) {
                    // Another accept can win the new slot before we reacquire
                    // the guards. Leave the listener registered for a retry.
                    let Some(keep) = listening.inners.pop() else {
                        writer.replace(inner::Inner::Listening(listening));
                        return Err(SystemError::ENOBUFS);
                    };
                    let local = listening.get_name();
                    let reservation_id = listening.reservation.as_ref().unwrap().id;

                    let stack = self.netns().tcp_stack().clone();
                    stack.unregister_tcp_listener(reservation_id);
                    stack.unbind_socket(self.self_ref.upgrade().unwrap());

                    keep.with_mut::<smoltcp::socket::tcp::Socket, _, _>(|socket| {
                        socket.abort();
                        // The retained slot may have belonged to a completed
                        // child with different options before shutdown.
                        socket.set_listen_keep_alive(listening.keepalive);
                    });
                    for bound in &listening.inners {
                        bound.with_mut::<smoltcp::socket::tcp::Socket, _, _>(|socket| {
                            socket.abort();
                        });
                    }
                    for bound in listening.inners.drain(..) {
                        bound.release();
                    }

                    post_poll = Some(PostPoll::Listener(keep.stack().clone()));

                    // Linux: shutdown(SHUT_RD) on a listening socket stops listening.
                    // Do not record SHUT_RD bit here because recv() on an unconnected
                    // stream socket should not become EOF just due to this operation.
                    (
                        inner::Inner::Init(inner::Init::Bound((
                            keep,
                            local,
                            listening.reservation.take().unwrap(),
                        ))),
                        ShutdownBit::from_bits_truncate(0),
                    )
                } else {
                    (
                        inner::Inner::Listening(listening),
                        ShutdownBit::from_bits_truncate(0),
                    )
                }
            }
            inner::Inner::Connecting(connecting) => {
                if connecting.is_transport_established() {
                    let mut established = unsafe { connecting.into_established() };
                    established.confirm_connect();

                    if how.contains(ShutdownBit::SHUT_WR) {
                        self.send_fin_deferred
                            .store(!cork_buf.is_empty(), core::sync::atomic::Ordering::Relaxed);
                        if cork_buf.is_empty() {
                            established.with_mut(|socket| socket.close());
                        }
                        post_poll = Some(PostPoll::Shutdown(established.stack().clone()));
                    }

                    (inner::Inner::Established(established), how)
                } else {
                    connecting.set_shutdown_reset();
                    connecting.with_mut(|socket| socket.abort());
                    post_poll = Some(PostPoll::Abort(connecting.stack().clone()));

                    // For still-connecting sockets, only SHUT_WR is meaningful for
                    // user-visible send() behavior (EPIPE). Recording SHUT_RD would
                    // incorrectly make recv() return EOF on an unconnected stream socket.
                    (
                        inner::Inner::Connecting(connecting),
                        if how.contains(ShutdownBit::SHUT_WR) {
                            ShutdownBit::SHUT_WR
                        } else {
                            ShutdownBit::from_bits_truncate(0)
                        },
                    )
                }
            }
            other => {
                writer.replace(other);
                return Err(SystemError::ENOTCONN);
            }
        };

        if !record_bits.is_empty() {
            self.shutdown.fetch_or(
                record_bits.bits() as usize,
                core::sync::atomic::Ordering::AcqRel,
            );
        }

        writer.replace(replace);
        drop(writer);
        drop(cork_buf);

        // 唤醒等待者（含 poll/epoll），让状态变化可见。
        if let Some(poll) = post_poll {
            poll.run();
        }
        self.notify();
        Ok(())
    }

    pub fn close_socket(&self) -> Result<(), SystemError> {
        let mut cork = self.cork_buf.lock();
        let mut writer = self.inner.write();
        if let Some(inner::Inner::Established(socket)) = writer.as_ref() {
            let mut pending = socket.with(|tcp| {
                if tcp.recv_queue() != 0 || self.should_abort_established_zero_linger(tcp.state()) {
                    tcp.unsent_bytes_if_window_open()
                } else {
                    0
                }
            });
            if pending != 0 {
                let stack = socket.stack().clone();

                // An abort purges the transmit queue. Give already queued
                // bytes an output opportunity. Continue only while this
                // socket admits new payload, independent of window updates.
                for _ in 0..super::poll_util::STACK_POLL_BATCH_ROUNDS {
                    drop(writer);
                    drop(cork);
                    let _ = stack.poll();
                    cork = self.cork_buf.lock();
                    writer = self.inner.write();
                    let Some(inner::Inner::Established(socket)) = writer.as_ref() else {
                        break;
                    };
                    let remaining = socket.with(|tcp| tcp.unsent_bytes_if_window_open());
                    if remaining == 0 || remaining >= pending {
                        break;
                    }
                    pending = remaining;
                }
            }
        }

        let Some(inner) = writer.take() else {
            log::warn!("TcpSocket::close: already closed, unexpected");
            return Ok(());
        };

        let mut post_poll = None;

        // close(fd) must not break in-flight syscalls that already hold a
        // reference to this socket object (gVisor ClosedWriteBlockingSocket).
        // So we do NOT leave self.inner as None; we always reinsert it below.

        match inner {
            inner::Inner::Connecting(conn) => match conn.close(self) {
                inner::ConnectingClose::Closed(closed) => {
                    writer.replace(inner::Inner::Closed(closed));
                }
                inner::ConnectingClose::Abort(mut conn) => {
                    let handle = conn.handle();
                    let local_port = conn.get_name().port;
                    let iface = conn.stack().clone();
                    let me: alloc::sync::Weak<dyn InetSocket> = self.self_ref.clone();
                    conn.with_mut(|socket| socket.abort());
                    let initial_state = conn.with(|socket| socket.state());
                    conn.release_port();
                    iface.defer_tcp_close(DeferredTcpCloseRequest {
                        handle,
                        local_port,
                        sock: me,
                        initial_state,
                        kind: DeferredTcpCloseKind::Reset,
                        reason: DeferredTcpCloseReason::ConnectingClose,
                        abort_on_post_close_data: false,
                        pending_cork: None,
                    });
                    post_poll = Some(PostPoll::Abort(iface));
                    writer.replace(inner::Inner::Established(conn));
                }
            },
            inner::Inner::Established(mut es) => {
                es.unregister(self);
                let handle = es.handle();
                let local_port = es.get_name().port;
                let iface = es.stack().clone();
                let me: alloc::sync::Weak<dyn InetSocket> = self.self_ref.clone();
                let (close_action, initial_state, defer_fin) = es.with_mut(|socket| {
                    let action = self.decide_established_close(socket);
                    let defer_fin = action.kind == DeferredTcpCloseKind::GracefulFin
                        && socket.may_send()
                        && !cork.is_empty();
                    Self::apply_close_action(socket, action, defer_fin);
                    (action, socket.state(), defer_fin)
                });
                let pending_cork = defer_fin.then_some(core::mem::take(&mut *cork));
                // The transport may stay writable until the deferred close
                // queues the tail. No new user writes or SHUT_WR can overtake it.
                self.send_fin_deferred
                    .store(false, core::sync::atomic::Ordering::Relaxed);
                self.shutdown.fetch_or(
                    ShutdownBit::SHUT_WR.bits() as usize,
                    core::sync::atomic::Ordering::AcqRel,
                );
                es.release_port();
                iface.defer_tcp_close(DeferredTcpCloseRequest {
                    handle,
                    local_port,
                    sock: me,
                    initial_state,
                    kind: close_action.kind,
                    reason: close_action.reason,
                    abort_on_post_close_data: close_action.abort_on_post_close_data,
                    pending_cork,
                });
                post_poll = Some(PostPoll::Close(iface));
                writer.replace(inner::Inner::Established(es));
            }
            inner::Inner::Listening(mut ls) => {
                // close(listen_fd) should stop listening on the port.
                let reservation_id = ls.reservation.as_ref().unwrap().id;
                let post_close_iface = ls.inners.first().map(|b| b.stack().clone());
                let stack = self.netns().tcp_stack().clone();
                stack.unregister_tcp_listener(reservation_id);
                stack.unbind_socket(self.self_ref.upgrade().unwrap());
                ls.close();
                // IMPORTANT:
                // `ls.release()` 会把 Listening::inners 里的 handle 从 SocketSet 中 remove。
                // 由于 poll 路径可能已经快照了该 TcpSocket 的 Arc，并在 close_socket() 之后仍调用一次 notify，
                // 如果我们仍把 inner 维持在 Listening 状态，则 update_events() 会遍历 inners 并访问已失效 handle，
                // 导致 smoltcp panic: "handle does not refer to a valid socket"。
                //
                // 因此这里必须在 release 后把状态切到显式 Closed，确保后续 update_events 不再触达 SocketSet，
                // 同时语义上也更“优雅”。
                ls.release();
                let ver = match ls.get_name().addr {
                    smoltcp::wire::IpAddress::Ipv6(_) => smoltcp::wire::IpVersion::Ipv6,
                    _ => smoltcp::wire::IpVersion::Ipv4,
                };
                writer.replace(inner::Inner::Closed(inner::Closed::new(ver)));
                post_poll = post_close_iface.map(PostPoll::Listener);
            }
            inner::Inner::Init(init) => {
                writer.replace(inner::Inner::Closed(init.close()));
            }
            inner::Inner::Closed(closed) => {
                // Already closed: keep the Closed state.
                writer.replace(inner::Inner::Closed(closed));
            }
        };
        drop(writer);
        drop(cork);
        if let Some(poll) = post_poll {
            poll.run();
        }
        self.notify();
        Ok(())
    }
}
