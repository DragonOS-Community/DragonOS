use super::*;
#[cfg(feature = "alloc")]
use crate::iface::{TcpControlSegment, TcpIngressResult};

impl InterfaceInner {
    pub fn process_tcp<'frame>(
        &mut self,
        sockets: &mut SocketSet,
        meta: PacketMeta,
        ip_repr: IpRepr,
        ip_payload: &'frame [u8],
    ) -> Option<Packet<'frame>> {
        let (src_addr, dst_addr) = (ip_repr.src_addr(), ip_repr.dst_addr());
        let tcp_packet = check!(TcpPacket::new_checked(ip_payload));
        let tcp_repr = check!(TcpRepr::parse(
            &tcp_packet,
            &src_addr,
            &dst_addr,
            &self.caps.checksum
        ));

        #[cfg(feature = "alloc")]
        if let Some(handler) = sockets.tcp_ingress_handler() {
            // IPv6 extension headers and IP fragments have already been removed.
            // Describe precisely the validated transport segment handed off.
            let mut transport_ip = ip_repr.clone();
            match &mut transport_ip {
                #[cfg(feature = "proto-ipv4")]
                IpRepr::Ipv4(ip) => ip.next_header = IpProtocol::Tcp,
                #[cfg(feature = "proto-ipv6")]
                IpRepr::Ipv6(ip) => ip.next_header = IpProtocol::Tcp,
            }
            transport_ip.set_payload_len(ip_payload.len());
            // A deferred consumer may require software verification even
            // when the ingress device advertises checksum offload.
            let result =
                if tcp_repr.payload.is_empty() && self.caps.checksum.tcp.rx() && !cfg!(fuzzing) {
                    handler.handle_tcp_control(
                        TcpControlSegment {
                            meta,
                            ip: transport_ip,
                            tcp: TcpRepr {
                                payload: &[],
                                ..tcp_repr
                            },
                        },
                        ip_payload,
                    )
                } else {
                    handler.handle_tcp_ingress(meta, &transport_ip, ip_payload)
                };
            if result == TcpIngressResult::Consumed {
                return None;
            }
        }

        self.process_tcp_repr(sockets, meta, &ip_repr, &tcp_repr)
    }

    fn process_tcp_repr(
        &mut self,
        sockets: &mut SocketSet,
        meta: PacketMeta,
        ip_repr: &IpRepr,
        tcp_repr: &TcpRepr<'_>,
    ) -> Option<Packet<'static>> {
        #[cfg(feature = "alloc")]
        if let Some(result) = sockets.process_tcp_sockets(self, meta, ip_repr, tcp_repr) {
            return result
                .map(|(tx, ip, tcp)| Packet::new(ip, IpPayload::Tcp(tcp)).with_tx_meta(tx));
        }

        // With allocation, process_tcp_sockets already handled every
        // non-listener, including attached and detached TIME_WAIT entries.
        #[cfg(feature = "alloc")]
        let roles = [true];
        #[cfg(not(feature = "alloc"))]
        let roles = [false, true];
        for listening in roles {
            #[cfg(feature = "proto-ipv6")]
            if listening && meta.ipv6_anycast {
                return None;
            }
            let matched = if listening {
                sockets.find_tcp_listener_mut(self, meta, ip_repr, tcp_repr, |_| true)
            } else {
                sockets.find_tcp_socket_mut(self, meta, ip_repr, tcp_repr, false, |_| true)
            };
            if let Some((_, socket)) = matched {
                let tx_meta = socket.egress_meta();
                return socket
                    .process_with_meta(self, meta, ip_repr, tcp_repr)
                    .map(|(ip, tcp)| Packet::new(ip, IpPayload::Tcp(tcp)).with_tx_meta(tx_meta));
            }
        }

        #[cfg(feature = "alloc")]
        if tcp_repr.control == TcpControl::Syn
            && tcp_repr.ack_number.is_none()
            && sockets
                .tcp_is_listening(IpEndpoint::new(ip_repr.dst_addr(), tcp_repr.dst_port), meta)
        {
            // A logical listener still exists, but all of its socket slots are
            // occupied. Let the peer retransmit instead of reporting a closed port.
            return None;
        }

        if tcp_repr.control == TcpControl::Rst
            || ip_repr.dst_addr().is_unspecified()
            || ip_repr.src_addr().is_unspecified()
        {
            // Never reply to a TCP RST packet with another TCP RST packet. We also never want to
            // send a TCP RST packet with unspecified addresses.
            None
        } else {
            // The packet wasn't handled by a socket, send a TCP RST packet.
            let (ip, tcp) = crate::socket::tcp::Socket::rst_reply(ip_repr, tcp_repr);
            Some(Packet::new(ip, IpPayload::Tcp(tcp)))
        }
    }
}

impl Interface {
    /// Process a TCP segment already classified as local by an external IP layer.
    ///
    /// The caller must perform IP validation, reassembly and local destination
    /// checks. `ip_repr` must describe the TCP segment without extension headers.
    /// TCP length and checksum are checked here using this interface's checksum
    /// capabilities. No interface address lookup is performed.
    ///
    /// Returns false only when no transmit token is available; no protocol state
    /// is changed and the caller should retain the input for retry. True includes
    /// invalid packets deliberately dropped. Reserve sufficient token capacity
    /// before calling: processing may generate an immediate TCP response.
    /// The socket set normally has no external ingress handler installed.
    pub fn process_tcp_ingress(
        &mut self,
        timestamp: Instant,
        device: &mut (impl Device + ?Sized),
        sockets: &mut SocketSet<'_, '_>,
        meta: PacketMeta,
        ip_repr: IpRepr,
        segment: &[u8],
    ) -> bool {
        if ip_repr.next_header() != IpProtocol::Tcp || ip_repr.payload_len() != segment.len() {
            return true;
        }
        self.dispatch_tcp_ingress(timestamp, device, sockets, |inner, sockets| {
            inner.process_tcp(sockets, meta, ip_repr, segment)
        })
    }

    /// Deliver a verified header to the final socket set without invoking
    /// another ingress handler. Retain it for retry if no TX token is available.
    #[cfg(feature = "alloc")]
    pub fn process_tcp_control(
        &mut self,
        timestamp: Instant,
        device: &mut (impl Device + ?Sized),
        sockets: &mut SocketSet<'_, '_>,
        control: &TcpControlSegment,
    ) -> bool {
        self.dispatch_tcp_ingress(timestamp, device, sockets, |inner, sockets| {
            inner.process_tcp_repr(sockets, control.meta, &control.ip, &control.tcp)
        })
    }

    fn dispatch_tcp_ingress<'frame>(
        &mut self,
        timestamp: Instant,
        device: &mut (impl Device + ?Sized),
        sockets: &mut SocketSet<'_, '_>,
        process: impl FnOnce(&mut InterfaceInner, &mut SocketSet<'_, '_>) -> Option<Packet<'frame>>,
    ) -> bool {
        let Some(token) = device.transmit(timestamp) else {
            return false;
        };
        self.inner.now = timestamp;
        #[cfg(feature = "alloc")]
        sockets.expire_tcp_time_wait(timestamp);
        if let Some(response) = process(&mut self.inner, sockets) {
            let tx_meta = response.tx_meta();
            // Dispatch failure is a network drop, just as in ordinary ingress.
            let _ = self
                .inner
                .dispatch_ip(token, tx_meta, response, &mut self.fragmenter);
        }
        true
    }
}
