use alloc::sync::Arc;

use smoltcp::wire::IpAddress;
use system_error::SystemError;

use crate::filesystem::epoll::EPollEventType;
use crate::net::socket::endpoint::Endpoint;
use crate::net::socket::{SocketInodeMetadata, PMSG, PSOL};

use super::inner::RawInner;
use super::{InetSocket, RawSocket};

type EP = crate::filesystem::epoll::EPollEventType;

impl crate::net::socket::Socket for RawSocket {
    fn bind_endpoint_from_user(
        &self,
        addr: *const crate::net::posix::SockAddr,
        len: u32,
    ) -> Result<Endpoint, SystemError> {
        if self.is_ipv6() {
            crate::net::socket::inet::common::bind::endpoint_from_user_preserving_mapped(
                addr,
                len,
                self.ip_version,
            )
            .map_err(|error| {
                if error == SystemError::EAFNOSUPPORT {
                    SystemError::EINVAL
                } else {
                    error
                }
            })
        } else {
            crate::net::posix::SockAddr::to_endpoint(addr, len)
        }
    }

    fn uses_ipv4_ifreq(&self) -> bool {
        !self.is_ipv6()
    }

    fn netns(&self) -> Arc<crate::process::namespace::net_namespace::NetNamespace> {
        RawSocket::netns(self)
    }

    fn take_hard_error(&self) -> Option<SystemError> {
        self.take_pending_error().err()
    }

    fn set_hard_error(&self, error: SystemError) {
        self.errors.lock().0 = -error.to_posix_errno();
    }

    fn fsnotify_watch_counter(&self) -> &core::sync::atomic::AtomicUsize {
        &self.fsnotify_watches
    }

    fn open_file_counter(&self) -> &core::sync::atomic::AtomicUsize {
        &self.open_files
    }

    fn wait_queue(&self) -> &crate::libs::wait_queue::WaitQueue {
        &self.wait_queue
    }

    fn bind(&self, local_endpoint: Endpoint) -> Result<(), SystemError> {
        if let Endpoint::Ip(endpoint) = local_endpoint {
            if matches!(endpoint.addr, IpAddress::Ipv6(address) if address.to_ipv4_mapped().is_some())
            {
                return Err(SystemError::EADDRNOTAVAIL);
            }
            return self.do_bind_scoped(endpoint);
        }
        Err(SystemError::EAFNOSUPPORT)
    }

    fn send_buffer_size(&self) -> usize {
        self.options.read().sock_sndbuf as usize
    }

    fn recv_buffer_size(&self) -> usize {
        self.options.read().sock_rcvbuf as usize
    }

    fn connect(&self, endpoint: Endpoint) -> Result<(), SystemError> {
        if let Endpoint::Ip(remote) = endpoint {
            if !self.addr_matches_ip_version(remote.addr) {
                return Err(SystemError::EAFNOSUPPORT);
            }
            if matches!(remote.addr, IpAddress::Ipv6(_)) {
                return self.connect_ipv6(remote);
            }

            // Linux 语义：connect(2) 会为本端选择一个具体的可路由地址，
            // 使得 getsockname(2) 不返回 0.0.0.0/::。
            let need_local = match self.inner.read().as_ref() {
                Some(RawInner::Bound(b) | RawInner::Wildcard(b)) => b
                    .local_addr()
                    .is_none_or(|address| address.is_unspecified()),
                _ => true,
            };
            // Select and publish a source for an any binding. The same route
            // path handles loopback; this is not a second explicit bind.
            if need_local {
                self.bind_ephemeral(remote.addr)?;
            }
            let guard = self.inner.read();
            return match guard.as_ref() {
                Some(RawInner::Bound(inner)) => {
                    inner.connect(remote.addr);
                    self.connected_port
                        .store(remote.port as u32, core::sync::atomic::Ordering::Release);
                    Ok(())
                }
                Some(RawInner::Wildcard(inner)) => {
                    inner.connect(remote.addr);
                    self.connected_port
                        .store(remote.port as u32, core::sync::atomic::Ordering::Release);
                    Ok(())
                }
                _ => Err(SystemError::EINVAL),
            };
        }
        Err(SystemError::EAFNOSUPPORT)
    }

    fn send_endpoint_from_user(
        &self,
        addr: *const crate::net::posix::SockAddr,
        addrlen: u32,
    ) -> Result<Endpoint, SystemError> {
        use crate::net::posix::{SockAddr, SockAddrIn, MAX_SOCKADDR_LEN};
        use crate::net::socket::AddressFamily;

        // Both sendto and sendmsg import the address here, before any
        // payload access or socket error consumption. RAW accepts a zero
        // family as the socket family and IPv6 allows the RFC 2133 layout.
        let mut storage = [0; MAX_SOCKADDR_LEN as usize];
        let bytes = SockAddr::copy_address(addr, addrlen, &mut storage)?;
        let (expected, minimum) = if self.is_ipv6() {
            (AddressFamily::INet6 as u16, 24)
        } else {
            (
                AddressFamily::INet as u16,
                core::mem::size_of::<SockAddrIn>(),
            )
        };
        if bytes.len() < minimum {
            return Err(SystemError::EINVAL);
        }
        let family = u16::from_ne_bytes([bytes[0], bytes[1]]);
        if family != 0 && family != expected {
            return Err(SystemError::EAFNOSUPPORT);
        }
        storage[..2].copy_from_slice(&expected.to_ne_bytes());
        SockAddr::decode_preserving_mapped(&storage[..addrlen as usize])
    }

    fn shutdown(&self, _how: crate::net::socket::common::ShutdownBit) -> Result<(), SystemError> {
        // Raw socket 的 shutdown 在 connect 前返回 ENOTCONN；connect 后为 no-op。
        let connected = match self.inner.read().as_ref() {
            Some(RawInner::Bound(b) | RawInner::Wildcard(b)) => b.remote_addr().is_some(),
            _ => false,
        };
        if connected {
            Ok(())
        } else {
            Err(SystemError::ENOTCONN)
        }
    }

    fn listen(&self, _backlog: usize) -> Result<(), SystemError> {
        Err(SystemError::EOPNOTSUPP_OR_ENOTSUP)
    }

    fn accept(&self) -> Result<(Arc<dyn crate::net::socket::Socket>, Endpoint), SystemError> {
        Err(SystemError::EOPNOTSUPP_OR_ENOTSUP)
    }

    fn send(&self, buffer: &[u8], flags: PMSG) -> Result<usize, SystemError> {
        RawSocket::send(self, buffer, flags)
    }

    fn send_to(&self, buffer: &[u8], flags: PMSG, address: Endpoint) -> Result<usize, SystemError> {
        RawSocket::send_to(self, buffer, flags, address)
    }

    fn prepare_user_send(
        &self,
        len: usize,
        _address: Option<&Endpoint>,
    ) -> Result<(), SystemError> {
        if len > u16::MAX as usize {
            return Err(SystemError::EMSGSIZE);
        }
        self.take_pending_error()
    }

    fn recv(&self, buffer: &mut [u8], flags: PMSG) -> Result<usize, SystemError> {
        RawSocket::recv(self, buffer, flags)
    }

    fn recv_from_user_buffer(
        &self,
        buffer: &mut crate::syscall::user_buffer::UserBuffer<'_>,
        flags: PMSG,
    ) -> Result<(usize, Endpoint), SystemError> {
        crate::net::socket::recv_buffer::check_record_buffer(buffer)?;
        self.recv_user_record(buffer, flags, None, None)
    }

    fn recv_from(
        &self,
        buffer: &mut [u8],
        flags: PMSG,
        address: Option<Endpoint>,
    ) -> Result<(usize, Endpoint), SystemError> {
        RawSocket::recv_from(self, buffer, flags, address)
    }

    fn do_close(&self) -> Result<(), SystemError> {
        self.close();
        Ok(())
    }

    fn remote_endpoint(&self) -> Result<Endpoint, SystemError> {
        // Linux 语义：raw socket 的 getpeername(2) 即使 connect 之后也返回 ENOTCONN。
        Err(SystemError::ENOTCONN)
    }

    fn local_endpoint(&self) -> Result<Endpoint, SystemError> {
        let proto = self.protocol_u16();
        match self.inner.read().as_ref() {
            Some(RawInner::Bound(bound)) => {
                if let Some(addr) = bound.local_addr() {
                    Ok(Endpoint::ip(
                        crate::net::socket::endpoint::InetEndpoint::from(
                            smoltcp::wire::IpEndpoint::new(addr, proto),
                        )
                        .with_scope(self.device_binding.ifindex() as u32),
                    ))
                } else {
                    Ok(self.unspecified_endpoint(proto))
                }
            }
            _ => Ok(self.unspecified_endpoint(proto)),
        }
    }

    fn recv_msg(
        &self,
        msg: &mut crate::net::posix::MsgHdr,
        flags: PMSG,
        iovs: &crate::syscall::iov::IoVecs,
        deadline: Option<crate::time::Instant>,
    ) -> Result<usize, SystemError> {
        RawSocket::recv_msg(self, msg, flags, iovs, deadline)
    }

    fn send_msg(
        &self,
        msg: crate::net::socket::SendMessage<'_>,
        flags: PMSG,
    ) -> Result<usize, SystemError> {
        RawSocket::send_msg(self, msg, flags)
    }

    fn epoll_items(&self) -> &crate::net::socket::common::EPollItems {
        &self.epoll_items
    }

    fn fasync_items(&self) -> &crate::filesystem::vfs::fasync::FAsyncItems {
        &self.fasync_items
    }

    fn check_io_event(&self) -> EPollEventType {
        let mut event = EPollEventType::empty();
        {
            let errors = self.errors.lock();
            if errors.0 != 0 || !errors.1.is_empty() {
                event.insert(EP::EPOLLERR);
            }
        }

        if !self.loopback_rx.lock().pkts.is_empty() {
            event.insert(EP::EPOLLIN | EP::EPOLLRDNORM);
        }

        match self.inner.read().as_ref() {
            None | Some(RawInner::Unbound(_)) => {
                if self.ip_version != smoltcp::wire::IpVersion::Ipv4
                    || self.send_account.is_writable()
                {
                    event.insert(EP::EPOLLOUT | EP::EPOLLWRNORM | EP::EPOLLWRBAND);
                }
            }
            Some(RawInner::Wildcard(bound)) => {
                let (can_recv, can_send) =
                    bound.with_socket(|socket| (socket.can_recv(), socket.can_send()));

                if can_recv {
                    event.insert(EP::EPOLLIN | EP::EPOLLRDNORM);
                }

                if (self.ip_version == smoltcp::wire::IpVersion::Ipv4
                    && self.send_account.is_writable())
                    || (self.ip_version != smoltcp::wire::IpVersion::Ipv4 && can_send)
                {
                    event.insert(EP::EPOLLOUT | EP::EPOLLWRNORM | EP::EPOLLWRBAND);
                }
            }
            Some(RawInner::Bound(bound)) => {
                let (can_recv, can_send) =
                    bound.with_socket(|socket| (socket.can_recv(), socket.can_send()));

                if can_recv {
                    event.insert(EP::EPOLLIN | EP::EPOLLRDNORM);
                }

                if (self.ip_version == smoltcp::wire::IpVersion::Ipv4
                    && self.send_account.is_writable())
                    || (self.ip_version != smoltcp::wire::IpVersion::Ipv4 && can_send)
                {
                    event.insert(EP::EPOLLOUT | EP::EPOLLWRNORM | EP::EPOLLWRBAND);
                }
            }
        }
        event
    }

    fn socket_inode_id(&self) -> crate::filesystem::vfs::InodeId {
        self.inode_id
    }

    fn inode_metadata(&self) -> &SocketInodeMetadata {
        &self.inode_metadata
    }

    fn option(&self, level: PSOL, name: usize, value: &mut [u8]) -> Result<usize, SystemError> {
        match level {
            PSOL::SOCKET => self.option_socket_level(name, value),
            PSOL::RAW => self.option_raw_level(name, value),
            PSOL::IP => self.option_ip_level(name, value),
            PSOL::IPV6 => self.option_ipv6_level(name, value),
            PSOL::ICMPV6 => self.option_icmpv6_level(name, value),
            _ => Err(SystemError::ENOPROTOOPT),
        }
    }

    fn set_option(&self, level: PSOL, name: usize, val: &[u8]) -> Result<(), SystemError> {
        match level {
            PSOL::SOCKET => self.set_option_socket_level(name, val),
            PSOL::RAW => self.set_option_raw_level(name, val),
            PSOL::IP => self.set_option_ip_level(name, val),
            PSOL::IPV6 => self.set_option_ipv6_level(name, val),
            PSOL::ICMPV6 => self.set_option_icmpv6_level(name, val),
            _ => Err(SystemError::ENOPROTOOPT),
        }
    }

    fn recv_bytes_available(&self) -> usize {
        let guard = self.inner.read();
        match *guard {
            Some(RawInner::Wildcard(ref bound)) => {
                bound.with_mut_socket(|socket| match socket.peek() {
                    Ok(payload) => payload.len(),
                    Err(_) => 0,
                })
            }
            Some(RawInner::Bound(ref bound)) => {
                bound.with_mut_socket(|socket| match socket.peek() {
                    Ok(payload) => payload.len(),
                    Err(_) => 0,
                })
            }
            _ => 0,
        }
    }

    fn send_bytes_available(&self) -> Result<usize, SystemError> {
        if self.ip_version == smoltcp::wire::IpVersion::Ipv4 {
            return Ok(self.send_account.available());
        }
        let guard = self.inner.read();
        Ok(match *guard {
            Some(RawInner::Wildcard(ref bound)) => {
                bound.with_socket(|socket| socket.payload_send_capacity() - socket.send_queue())
            }
            Some(RawInner::Bound(ref bound)) => {
                bound.with_socket(|socket| socket.payload_send_capacity() - socket.send_queue())
            }
            _ => 0,
        })
    }
}

impl InetSocket for RawSocket {
    fn on_iface_events(&self) {
        // Raw socket 不需要特殊的接口事件处理
    }
}
