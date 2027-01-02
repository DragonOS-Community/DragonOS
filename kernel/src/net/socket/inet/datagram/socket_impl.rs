use super::*;
use crate::net::socket::endpoint::InetEndpoint;
use crate::net::socket::timeout::SocketTimeout;
use crate::net::socket::SocketInodeMetadata;
use crate::syscall::user_access::UserBufferReader;
use crate::syscall::user_buffer::UserBuffer;
use smoltcp::phy::EMPTY_ROUTE_COOKIE;

impl UdpSocket {
    // Destination validation must finish before consuming a socket error.
    // A connected send keeps its implicit destination for route-cache lookup.
    fn admit_datagram(
        &self,
        address: Option<&Endpoint>,
    ) -> Result<(Option<InetEndpoint>, IpVersion), SystemError> {
        let remote = match address {
            Some(Endpoint::Ip(dest)) => Some(*dest),
            Some(_) if self.ip_version == IpVersion::Ipv4 => return Err(SystemError::EAFNOSUPPORT),
            Some(_) => return Err(SystemError::EINVAL),
            None => None,
        };
        let dest = match remote {
            Some(dest) => dest.wire(),
            None => self
                .connected_peer()
                .map_err(|_| SystemError::EDESTADDRREQ)?,
        };
        if self.ip_version == IpVersion::Ipv4 && matches!(dest.addr, Ipv6(_)) {
            return Err(SystemError::EAFNOSUPPORT);
        }
        // Linux rejects an explicit zero port, but send() may still use
        // an association created by connect() with port zero.
        if remote.is_some() && dest.port == 0 {
            return Err(SystemError::EINVAL);
        }
        // sock_alloc_send_pskb reports a hard error before send shutdown,
        // including on retries after waiting for space.
        self.take_socket_error()?;
        if self.shutdown.load(Ordering::Acquire) & 0x02 != 0 {
            return Err(SystemError::EPIPE);
        }
        let family = match Self::normalize_unspecified_dest(dest).addr {
            Ipv4(_) => IpVersion::Ipv4,
            Ipv6(_) => IpVersion::Ipv6,
        };
        Ok((remote, family))
    }

    // Materialize the record exactly once, after admission and without socket
    // locks. A blocked sender rechecks socket state but never rereads user data.
    fn send_record<B: AsRef<[u8]>>(
        &self,
        address: Option<&Endpoint>,
        flags: PMSG,
        payload: impl FnOnce() -> Result<B, SystemError>,
    ) -> Result<usize, SystemError> {
        let target = self.admit_datagram(address)?;
        let data = payload()?;
        self.send_admitted(data.as_ref(), address, flags, target)
    }

    fn send_admitted(
        &self,
        buf: &[u8],
        address: Option<&Endpoint>,
        flags: PMSG,
        (mut remote, mut family): (Option<InetEndpoint>, IpVersion),
    ) -> Result<usize, SystemError> {
        let mut timeout = None;
        loop {
            let to = remote.map(|endpoint| Self::normalize_unspecified_dest(endpoint.wire()));
            let result = match family {
                IpVersion::Ipv4 => self.try_send_ipv4_prepared(buf, to),
                IpVersion::Ipv6 => self.try_send_ipv6_prepared(
                    buf,
                    to,
                    remote.and_then(|endpoint| endpoint.scope_oif()),
                ),
            };
            if result != Err(SystemError::EAGAIN_OR_EWOULDBLOCK) {
                return result;
            }
            // Successful sends need neither a wait budget nor a flag lookup.
            if timeout.is_none() && (flags.contains(PMSG::DONTWAIT) || self.is_nonblock()) {
                return result;
            }
            timeout
                .get_or_insert_with(|| SocketTimeout::new(self.send_timeout()))
                .wait_io(&self.wait_queue, || self.can_send_to(remote, buf.len()))?;
            (remote, family) = self.admit_datagram(address)?;
        }
    }

    /// None denotes shutdown after draining the queue. A zero-length
    /// datagram still carries a source and is returned as Some.
    fn recv_user_record(
        &self,
        dst: &mut UserBuffer<'_>,
        flags: PMSG,
        deadline: Option<crate::time::Instant>,
    ) -> Result<Option<inner::UdpReceived>, SystemError> {
        let nonblock = self.is_nonblock() || flags.contains(PMSG::DONTWAIT);
        let mut timeout = SocketTimeout::for_receive(self.recv_timeout(), deadline);
        // User capacity is independent of the storage admitted for this record.
        let buf_cap = dst.len();
        let mut buf = RecvBuffer::default();

        let peek = flags.contains(PMSG::PEEK);
        let mut received = loop {
            let storage_capacity = buf.capacity();
            match self.try_recv_record(buf.bytes_mut(storage_capacity), peek, buf_cap) {
                Ok(ReceiveAttempt::Ready(received)) => break received,
                Ok(ReceiveAttempt::NeedBuffer(required)) => {
                    // The attempt has released queue, inner and socket-set guards.
                    // Admission can recover here without replaying a receive.
                    buf.prepare(required)?;
                }
                Err(SystemError::EAGAIN_OR_EWOULDBLOCK) if !nonblock => {
                    if self.shutdown.load(Ordering::Acquire) & 0x01 != 0 {
                        return Ok(None);
                    }
                    timeout.wait_io(&self.wait_queue, || self.can_recv())?;
                }
                Err(error) => return Err(error),
            }
        };
        let owned = received.owned.take();
        let bytes = owned
            .as_deref()
            .unwrap_or_else(|| buf.bytes(received.copied));
        crate::net::socket::recv_buffer::copy_record(dst, bytes)?;
        Ok(Some(received))
    }

    fn connected_peer(&self) -> Result<IpEndpoint, SystemError> {
        if let Some(UdpInner::Bound(bound)) = self.inner.read().as_ref() {
            if let Ok(remote) = bound.remote_endpoint() {
                return Ok(remote);
            }
        }
        Err(SystemError::EAGAIN_OR_EWOULDBLOCK)
    }

    /// Keep the socket's address family at the name-query ABI boundary while
    /// routing and receive matching continue to use normalized IPv4 endpoints.
    fn name_endpoint(&self, mut endpoint: IpEndpoint) -> Endpoint {
        if self.ip_version == IpVersion::Ipv6 {
            if let Ipv4(addr) = endpoint.addr {
                endpoint.addr = Ipv6(addr.to_ipv6_mapped());
            }
        }
        Endpoint::ip(
            crate::net::socket::endpoint::InetEndpoint::from(endpoint)
                .with_scope(self.bound_device_ifindex() as u32),
        )
    }
}

impl Socket for UdpSocket {
    fn bind_endpoint_from_user(
        &self,
        addr: *const SockAddr,
        len: u32,
    ) -> Result<Endpoint, SystemError> {
        crate::net::socket::inet::common::bind::endpoint_from_user(addr, len, self.ip_version)
    }

    fn send_endpoint_from_user(
        &self,
        addr: *const SockAddr,
        len: u32,
    ) -> Result<Endpoint, SystemError> {
        if self.ip_version != IpVersion::Ipv4 {
            return SockAddr::to_endpoint(addr, len);
        }
        // An IPv4 socket rejects AF_INET6 even for a mapped address.
        let endpoint = SockAddr::to_endpoint_preserving_mapped(addr, len)?;
        if matches!(
            endpoint,
            Endpoint::Ip(crate::net::socket::endpoint::InetEndpoint { addr: Ipv6(_), .. })
        ) {
            return Err(SystemError::EAFNOSUPPORT);
        }
        Ok(endpoint)
    }

    fn uses_ipv4_ifreq(&self) -> bool {
        self.ip_version == IpVersion::Ipv4
    }

    fn netns(&self) -> Arc<crate::process::namespace::net_namespace::NetNamespace> {
        UdpSocket::netns(self)
    }

    fn take_hard_error(&self) -> Option<SystemError> {
        self.take_socket_error().err()
    }

    fn set_hard_error(&self, error: SystemError) {
        self.errqueue.lock().0 = -error.to_posix_errno();
    }

    fn fsnotify_watch_counter(&self) -> &AtomicUsize {
        &self.fsnotify_watches
    }

    fn open_file_counter(&self) -> &AtomicUsize {
        &self.open_files
    }

    fn wait_queue(&self) -> &WaitQueue {
        &self.wait_queue
    }

    fn set_nonblocking(&self, nonblocking: bool) {
        self.nonblock
            .store(nonblocking, core::sync::atomic::Ordering::Relaxed);
    }

    fn bind(&self, local_endpoint: Endpoint) -> Result<(), SystemError> {
        match local_endpoint {
            Endpoint::Ip(local_endpoint) => self.do_bind(local_endpoint),
            _ => Err(SystemError::EAFNOSUPPORT),
        }
    }

    fn send_buffer_size(&self) -> usize {
        // Check if custom buffer size was set via setsockopt
        let custom_size = self.send_buf_size.load(Ordering::Acquire);
        if custom_size > 0 {
            // Linux doubles the value when returning via getsockopt
            return custom_size * 2;
        }

        // Otherwise return actual buffer capacity
        match self.inner.read().as_ref() {
            Some(UdpInner::Bound(bound)) => {
                bound.with_socket(|socket| socket.payload_send_capacity())
            }
            _ => inner::DEFAULT_TX_BUF_SIZE * 2, // Linux doubles default too
        }
    }

    fn recv_buffer_size(&self) -> usize {
        // Check if custom buffer size was set via setsockopt
        let custom_size = self.recv_buf_size.load(Ordering::Acquire);
        if custom_size > 0 {
            // Linux doubles the value when returning via getsockopt
            // log::debug!(
            //     "recv_buffer_size: custom_size={}, returning={}",
            //     custom_size,
            //     custom_size * 2
            // );
            return custom_size * 2;
        }

        // Otherwise return actual buffer capacity
        if self.ip_version == IpVersion::Ipv4 {
            return self.receive_queue.capacity();
        }
        let size = match self.inner.read().as_ref() {
            Some(UdpInner::Bound(bound)) => {
                bound.with_socket(|socket| socket.payload_recv_capacity())
            }
            _ => inner::DEFAULT_RX_BUF_SIZE * 2, // Linux doubles default too
        };
        // log::debug!("recv_buffer_size: no custom size, returning={}", size);
        size
    }

    fn recv_bytes_available(&self) -> usize {
        if let Some(len) = self.receive_queue.first_len() {
            return len;
        }
        match self.inner.write().as_mut() {
            Some(UdpInner::Unbound(unbound)) => unbound.recv_bytes_available(),
            Some(UdpInner::Bound(bound)) => {
                // For UDP, FIONREAD should return the size of the first packet,
                // not the total bytes in the queue
                bound.with_mut_socket(|socket| match socket.peek() {
                    Ok((payload, _)) => payload.len(),
                    Err(_) => 0, // No packets available
                })
            }
            _ => 0,
        }
    }

    fn connect(&self, endpoint: Endpoint) -> Result<(), SystemError> {
        match endpoint {
            Endpoint::Ip(remote) => {
                if self.ip_version == IpVersion::Ipv4 && matches!(remote.addr, Ipv6(_)) {
                    return Err(SystemError::EAFNOSUPPORT);
                }
                let requested_scope = if crate::net::socket::endpoint::needs_scope_id(remote.addr) {
                    let fallback = if remote.addr.is_multicast() {
                        self.ipv6_multicast_ifindex.load(Ordering::Acquire)
                    } else {
                        0
                    };
                    let mut update = self
                        .device_binding
                        .prepare_scope_connect(remote.scope_id, fallback)?;
                    let _placement = self.iface_placement.write();
                    let inner = self.inner.read();
                    if inner.is_none() {
                        return Err(SystemError::EBADF);
                    }
                    update.commit();
                    if let Some(UdpInner::Bound(bound)) = inner.as_ref() {
                        bound.update_receive_filter(self.bound_device_ifindex());
                    }
                    Some((remote.scope_id, fallback))
                } else {
                    None
                };
                let remote = remote.wire();
                let remote = Self::normalize_unspecified_dest(remote);
                loop {
                    // Like inet_autobind before prot->connect, this stage owns
                    // its own placement transaction. Preparation/recovery must
                    // not run under the subsequent peer-publication lock.
                    self.bind_ephemeral(remote.addr).map_err(|error| {
                        if matches!(remote.addr, Ipv6(_)) {
                            super::super::common::ipv6_connect_error(error)
                        } else {
                            error
                        }
                    })?;
                    // Autobind can race an explicit bind while preparing its
                    // storage. Recheck the requested scope before publishing
                    // the peer; never connect on the other bind's device.
                    let mut update = requested_scope
                        .map(|(scope, fallback)| {
                            self.device_binding.prepare_scope_connect(scope, fallback)
                        })
                        .transpose()?;
                    let _placement = self.iface_placement.write();
                    let local = match self.inner.read().as_ref() {
                        Some(UdpInner::Bound(inner)) => inner.endpoint(),
                        // A concurrent disconnect may remove the implicit bind
                        // before we acquire placement. No peer was published yet.
                        Some(_) => continue,
                        None => return Err(SystemError::EBADF),
                    };
                    if let Some(update) = update.as_mut() {
                        update.commit();
                    }
                    let (required_oif, multicast_source) =
                        output_flow::socket_constraints(self, remote.addr).map_err(|error| {
                            if matches!(remote.addr, Ipv6(_)) {
                                super::super::common::ipv6_connect_error(error)
                            } else {
                                error
                            }
                        })?;
                    let (connected_source, route_cookie) = match remote.addr {
                        Ipv4(_) => (
                            output_flow::resolve_ipv4_send_flow(
                                &self.netns,
                                local,
                                remote.addr,
                                required_oif,
                                multicast_source,
                            )?
                            .map(|flow| flow.source),
                            EMPTY_ROUTE_COOKIE,
                        ),
                        Ipv6(_) => {
                            let resolved = crate::net::route::resolve_ipv6_socket_route(
                                &self.netns,
                                remote.addr,
                                required_oif,
                                output_flow::bound_source_constraint(&self.netns, local),
                                crate::net::route::Ipv6RouteIntent::Connect,
                            )?;
                            (Some(resolved.source.into()), resolved.route_cookie)
                        }
                    };
                    return match self.inner.read().as_ref() {
                        Some(UdpInner::Bound(inner)) => {
                            inner.connect(super::inner::UdpConnection {
                                remote,
                                source: connected_source,
                                required_oif,
                                route_cookie,
                            });
                            let receive_local = local
                                .addr
                                .filter(|address| !address.is_unspecified())
                                .or(connected_source);
                            self.receive_queue.connect(remote, receive_local);
                            inner.update_receive_filter(self.bound_device_ifindex());
                            Ok(())
                        }
                        Some(_) => Err(SystemError::ENOTCONN),
                        None => Err(SystemError::EBADF),
                    };
                }
            }
            Endpoint::Unspecified => {
                // AF_UNSPEC disconnects and drops an implicit bind.
                self.disconnect_udp()
            }
            _ => Err(SystemError::EAFNOSUPPORT),
        }
    }

    fn send(&self, buffer: &[u8], flags: PMSG) -> Result<usize, SystemError> {
        self.send_record(None, flags, || Ok(buffer))
    }

    fn send_to(&self, buffer: &[u8], flags: PMSG, address: Endpoint) -> Result<usize, SystemError> {
        self.send_record(Some(&address), flags, || Ok(buffer))
    }

    fn prepare_user_send(
        &self,
        _len: usize,
        address: Option<&Endpoint>,
    ) -> Result<(), SystemError> {
        self.admit_datagram(address).map(|_| ())
    }

    fn send_user_buffer(
        &self,
        reader: &UserBufferReader<'_>,
        len: usize,
        flags: PMSG,
        address: Option<Endpoint>,
    ) -> Result<usize, SystemError> {
        self.send_record(address.as_ref(), flags, || {
            crate::net::socket::base::copy_user_buffer_to_vec(reader, len)
        })
    }

    fn recv(&self, buffer: &mut [u8], flags: PMSG) -> Result<usize, SystemError> {
        let nonblock = self.is_nonblock() || flags.contains(PMSG::DONTWAIT);
        let mut timeout = SocketTimeout::new(self.recv_timeout());
        // Check if read is shutdown
        // Linux allows reading buffered data even after SHUT_RD, only returns EOF when buffer is empty
        let shutdown_bits = self.shutdown.load(Ordering::Acquire);
        let is_recv_shutdown = shutdown_bits & 0x01 != 0;

        let peek = flags.contains(PMSG::PEEK);

        if nonblock {
            let result = self.try_recv(buffer, peek);
            // If shutdown and no data available, return EOF instead of EWOULDBLOCK
            if is_recv_shutdown && matches!(result, Err(SystemError::EAGAIN_OR_EWOULDBLOCK)) {
                return Ok(0);
            }
            return result.map(|(copy_len, _endpoint, orig_len)| {
                Self::recv_return_len(copy_len, orig_len, flags)
            });
        } else {
            loop {
                // Re-check shutdown state inside the loop
                let shutdown_bits = self.shutdown.load(Ordering::Acquire);
                let is_recv_shutdown = shutdown_bits & 0x01 != 0;

                match self.try_recv(buffer, peek) {
                    Ok((copy_len, _endpoint, orig_len)) => {
                        return Ok(Self::recv_return_len(copy_len, orig_len, flags));
                    }
                    Err(SystemError::EAGAIN_OR_EWOULDBLOCK) => {
                        // If shutdown and no data available, return EOF
                        if is_recv_shutdown {
                            return Ok(0);
                        }
                        timeout.wait_io(&self.wait_queue, || self.can_recv())?;
                    }
                    Err(e) => return Err(e),
                }
            }
        }
    }

    fn read_to_user_buffer(&self, dst: &mut UserBuffer<'_>) -> Result<usize, SystemError> {
        if dst.is_empty() {
            return Ok(0);
        }
        Ok(self
            .recv_user_record(dst, PMSG::empty(), None)?
            .map_or(0, |record| record.copied))
    }

    fn recv_from_user_buffer(
        &self,
        buffer: &mut UserBuffer<'_>,
        flags: PMSG,
    ) -> Result<(usize, Endpoint), SystemError> {
        crate::net::socket::recv_buffer::check_record_buffer(buffer)?;
        let Some(received) = self.recv_user_record(buffer, flags, None)? else {
            return Ok((0, self.name_endpoint(self.connected_peer()?)));
        };
        let source = crate::net::socket::endpoint::InetEndpoint::from(received.source)
            .with_scope(received.ifindex as u32);
        Ok((
            Self::recv_return_len(received.copied, received.original_len, flags),
            Endpoint::ip(source),
        ))
    }

    fn recv_from(
        &self,
        buffer: &mut [u8],
        flags: PMSG,
        _address: Option<Endpoint>,
    ) -> Result<(usize, Endpoint), SystemError> {
        let nonblock = self.is_nonblock() || flags.contains(PMSG::DONTWAIT);
        let mut timeout = SocketTimeout::new(self.recv_timeout());
        // Linux allows reading buffered data even after SHUT_RD
        // For blocking mode, check shutdown state in the loop

        let peek = flags.contains(PMSG::PEEK);

        return if nonblock {
            let result = self.try_recv(buffer, peek);
            // For non-blocking sockets, always return EAGAIN when no data
            // Even after shutdown, don't convert to EOF
            result.map(|(copy_len, endpoint, orig_len)| {
                (
                    Self::recv_return_len(copy_len, orig_len, flags),
                    Endpoint::ip(endpoint),
                )
            })
        } else {
            loop {
                // Re-check shutdown state inside the loop
                let shutdown_bits = self.shutdown.load(Ordering::Acquire);
                let is_recv_shutdown = shutdown_bits & 0x01 != 0;

                match self.try_recv(buffer, peek) {
                    Ok((copy_len, endpoint, orig_len)) => {
                        return Ok((
                            Self::recv_return_len(copy_len, orig_len, flags),
                            Endpoint::ip(endpoint),
                        ));
                    }
                    Err(SystemError::EAGAIN_OR_EWOULDBLOCK) => {
                        // If shutdown and no data available, return EOF
                        if is_recv_shutdown {
                            return Ok((0, self.name_endpoint(self.connected_peer()?)));
                        }
                        timeout.wait_io(&self.wait_queue, || self.can_recv())?;
                        // log::debug!("UdpSocket::recv_from: wake up");
                    }
                    Err(e) => return Err(e),
                }
            }
        };
    }

    fn do_close(&self) -> Result<(), SystemError> {
        self.close();
        Ok(())
    }

    fn shutdown(&self, how: ShutdownBit) -> Result<(), SystemError> {
        // For UDP, shutdown requires the socket to be connected (both SHUT_RD and SHUT_WR)
        // Check if socket is connected
        match self.inner.read().as_ref() {
            Some(UdpInner::Bound(bound)) => {
                if bound.remote_endpoint().is_err() {
                    return Err(SystemError::ENOTCONN);
                }
            }
            Some(UdpInner::Unbound(_)) => {
                return Err(SystemError::ENOTCONN);
            }
            None => return Err(SystemError::EBADF),
        }

        // Set the shutdown bits atomically
        // Use fetch_or to set the bits we want
        let _old = self.shutdown.fetch_or(
            (if how.is_recv_shutdown() { 0x01 } else { 0 })
                | (if how.is_send_shutdown() { 0x02 } else { 0 }),
            Ordering::Release,
        );

        // log::debug!(
        //     "UDP shutdown: old={:#x}, recv={}, send={}",
        //     _old,
        //     how.is_recv_shutdown(),
        //     how.is_send_shutdown()
        // );

        // Wake up any threads blocked in recv() or send() so they can check the shutdown state
        self.wait_queue.wakeup_all(None);

        Ok(())
    }

    fn set_option(&self, level: PSOL, name: usize, val: &[u8]) -> Result<(), SystemError> {
        match level {
            PSOL::SOCKET => {
                let opt = PSO::try_from(name as u32).map_err(|_| SystemError::ENOPROTOOPT)?;
                self.set_socket_option(opt, val)
            }
            PSOL::IP => {
                let opt = IpOption::try_from(name as u32).map_err(|_| SystemError::ENOPROTOOPT)?;
                self.set_ip_option(opt, val)
            }
            PSOL::IPV6 => {
                if self.ip_version != IpVersion::Ipv6 {
                    return Err(SystemError::ENOPROTOOPT);
                }
                let opt = PIPV6::try_from(name as u32).map_err(|_| SystemError::ENOPROTOOPT)?;
                self.set_ipv6_option(opt, val)
            }
            _ => Err(SystemError::ENOPROTOOPT),
        }
    }

    fn option(&self, level: PSOL, name: usize, value: &mut [u8]) -> Result<usize, SystemError> {
        // log::debug!(
        //     "UDP getsockopt called: level={:?}, name={}, value_len={}",
        //     level,
        //     name,
        //     value.len()
        // );
        match level {
            PSOL::SOCKET => {
                let opt = PSO::try_from(name as u32).map_err(|_| SystemError::ENOPROTOOPT)?;
                self.get_socket_option(opt, value)
            }
            PSOL::IP => {
                let opt = IpOption::try_from(name as u32).map_err(|_| SystemError::ENOPROTOOPT)?;
                self.get_ip_option(opt, value)
            }
            PSOL::IPV6 => {
                if self.ip_version != IpVersion::Ipv6 {
                    return Err(SystemError::EOPNOTSUPP_OR_ENOTSUP);
                }
                let opt = PIPV6::try_from(name as u32).map_err(|_| SystemError::ENOPROTOOPT)?;
                self.get_ipv6_option(opt, value)
            }
            _ => Err(SystemError::ENOPROTOOPT),
        }
    }

    fn remote_endpoint(&self) -> Result<Endpoint, SystemError> {
        match self.inner.read().as_ref() {
            Some(UdpInner::Bound(bound)) => {
                let remote = bound.remote_endpoint()?;
                if remote.port == 0 {
                    return Err(SystemError::ENOTCONN);
                }
                Ok(self.name_endpoint(remote))
            }
            Some(_) => Err(SystemError::ENOTCONN),
            None => Err(SystemError::EBADF),
        }
    }

    fn local_endpoint(&self) -> Result<Endpoint, SystemError> {
        let unspecified_addr = match self.ip_version {
            IpVersion::Ipv4 => UNSPECIFIED_LOCAL_ENDPOINT_V4.addr,
            IpVersion::Ipv6 => UNSPECIFIED_LOCAL_ENDPOINT_V6.addr,
        };

        match self.inner.read().as_ref() {
            Some(UdpInner::Bound(bound)) => {
                let IpListenEndpoint { addr, port } = bound.endpoint();

                // If bound to "any" address (0.0.0.0 or ::), but connected to a specific address,
                // return the actual local address that would be used for the connection
                let local_addr = if let Some(addr) = addr {
                    addr
                } else if let Some(source) = bound.connected_source() {
                    source
                } else {
                    // Socket is bound to ANY - check if connected
                    if let Ok(remote) = bound.remote_endpoint() {
                        // Connected: return the local address for the interface that can reach the remote
                        // For loopback, return loopback address; otherwise get from interface
                        match remote.addr {
                            Ipv4(addr) if addr.is_loopback() => Ipv4(addr),
                            Ipv6(addr) if addr.is_loopback() => Ipv6(addr),
                            _ => {
                                // Get the first IP address from the interface
                                let iface_guard = bound.inner().iface().smol_iface().lock();
                                if let Some(cidr) = iface_guard.ip_addrs().first() {
                                    cidr.address()
                                } else {
                                    unspecified_addr
                                }
                            }
                        }
                    } else {
                        // Not connected, return "any"
                        unspecified_addr
                    }
                };

                Ok(self.name_endpoint(IpEndpoint::new(local_addr, port)))
            }
            Some(UdpInner::Unbound(unbound)) => Ok(self.name_endpoint(IpEndpoint::new(
                unbound.bound_address().unwrap_or(unspecified_addr),
                0,
            ))),
            None => Err(SystemError::EBADF),
        }
    }

    fn recv_msg(
        &self,
        msg: &mut crate::net::posix::MsgHdr,
        flags: PMSG,
        iovs: &crate::syscall::iov::IoVecs,
        deadline: Option<crate::time::Instant>,
    ) -> Result<usize, SystemError> {
        // Handle MSG_ERRQUEUE for socket error queue
        if flags.contains(PMSG::ERRQUEUE) {
            let entry = self
                .pop_errqueue()
                .ok_or(SystemError::EAGAIN_OR_EWOULDBLOCK)?;

            let ipv6_packet = entry
                .packet
                .is_some_and(|packet| packet.local_address.version() == IpVersion::Ipv6);
            let options = super::super::common::error_queue::ErrorCmsgOptions {
                pktinfo: !ipv6_packet && self.recv_pktinfo_v4.load(Ordering::Acquire),
                ttl: false,
                tos: if ipv6_packet {
                    self.recv_tclass.load(Ordering::Acquire)
                } else {
                    self.recv_tos.load(Ordering::Acquire)
                },
            };
            return entry.recv_msg_with_options(msg, options, iovs);
        }

        let mut dst = UserBuffer::new_vectored(iovs, iovs.total_len());
        let received = match self.recv_user_record(&mut dst, flags, deadline)? {
            Some(record) => record,
            None => inner::UdpReceived {
                owned: None,
                copied: 0,
                source: self.connected_peer()?,
                original_len: 0,
                destination: IpEndpoint::new(self.unspecified_addr(), 0),
                ifindex: 0,
            },
        };
        let copy_len = received.copied;
        let orig_len = received.original_len;
        let src_endpoint = Endpoint::ip(
            crate::net::socket::endpoint::InetEndpoint::from(received.source)
                .with_scope(received.ifindex as u32),
        );

        // log::debug!(
        //     "recv_msg: received {} bytes from {:?}",
        //     recv_size,
        //     src_endpoint
        // );

        // Write source address if requested
        if msg.msg_name != 0 {
            let src_addr = msg.msg_name;
            // log::debug!(
            //     "recv_msg: writing endpoint to user, msg_namelen={}",
            //     msg.msg_namelen
            // );
            let actual_len = src_endpoint.write_to_user_msghdr(src_addr, msg.msg_namelen)?;
            msg.msg_namelen = actual_len;
            // log::debug!(
            //     "recv_msg: endpoint written, updated msg_namelen={}",
            //     msg.msg_namelen
            // );
        } else {
            // log::debug!("recv_msg: msg_name is NULL, skipping endpoint write");
            msg.msg_namelen = 0;
        }

        let cmsg_len = msg.msg_controllen;
        msg.msg_controllen = 0;
        msg.msg_flags = 0;
        if orig_len > copy_len {
            msg.msg_flags |= PMSG::TRUNC.bits() as i32;
        }
        if cmsg_len > 0 {
            let mut write_off = 0usize;
            let mut cmsg_buf = CmsgBuffer {
                ptr: msg.msg_control,
                len: cmsg_len,
                write_off: &mut write_off,
            };
            self.build_udp_recv_cmsgs(
                &mut cmsg_buf,
                &mut msg.msg_flags,
                received.destination,
                received.ifindex,
            )?;
            msg.msg_controllen = write_off;
        }

        // log::debug!("recv_msg: returning {} bytes", recv_size);
        Ok(Self::recv_return_len(copy_len, orig_len, flags))
    }

    fn send_msg(
        &self,
        msg: crate::net::socket::SendMessage<'_>,
        flags: PMSG,
    ) -> Result<usize, SystemError> {
        self.send_record(msg.destination.as_ref(), flags, || msg.gather_record())
    }

    fn epoll_items(&self) -> &crate::net::socket::common::EPollItems {
        &self.epoll_items
    }

    fn fasync_items(&self) -> &FAsyncItems {
        &self.fasync_items
    }

    fn check_io_event(&self) -> EPollEventType {
        let mut event = EPollEventType::empty();
        let has_error = {
            let state = self.errqueue.lock();
            state.0 != 0 || !state.1.is_empty()
        };
        if has_error {
            event.insert(EP::EPOLLERR);
        }
        let queued_data = !self.receive_queue.is_empty();
        match self.inner.read().as_ref() {
            Some(UdpInner::Unbound(unbound)) => {
                if self.send_account.is_writable() {
                    event.insert(EP::EPOLLOUT | EP::EPOLLWRNORM | EP::EPOLLWRBAND);
                }
                if queued_data || unbound.can_recv() {
                    event.insert(EP::EPOLLIN | EP::EPOLLRDNORM);
                }
            }
            Some(UdpInner::Bound(bound)) => {
                let can_recv = bound.with_socket(|socket| socket.can_recv());

                if can_recv || queued_data {
                    event.insert(EP::EPOLLIN | EP::EPOLLRDNORM);
                }

                if self.send_account.is_writable() {
                    event.insert(EP::EPOLLOUT | EP::EPOLLWRNORM | EP::EPOLLWRBAND);
                }
            }
            None => {
                // Socket is closed
                event.insert(EP::EPOLLERR | EP::EPOLLHUP);
            }
        }
        event
    }

    fn socket_inode_id(&self) -> InodeId {
        self.inode_id
    }

    fn inode_metadata(&self) -> &SocketInodeMetadata {
        &self.inode_metadata
    }

    fn send_bytes_available(&self) -> Result<usize, SystemError> {
        Ok(if self.inner.read().is_some() {
            self.send_account.available()
        } else {
            0
        })
    }
}

impl InetSocket for UdpSocket {
    fn notify_iface_poll(&self) {
        // Namespace delivery, errors and output completions notify directly.
        // Only smoltcp fallback input still needs the interface callback.
        let pending = match self.inner.read().as_ref() {
            Some(UdpInner::Bound(bound)) => {
                bound.with_mut_socket(|socket| socket.take_recv_notification())
            }
            _ => false,
        };
        if pending {
            self.notify_datagram();
        }
    }
}
