use super::*;
use crate::iface::{TcpControlSegment, TcpIngressHandler, TcpIngressResult};
use crate::socket::tcp;
use alloc::sync::Arc;
use core::sync::atomic::{AtomicUsize, Ordering};

#[derive(Debug)]
struct Handler {
    result: TcpIngressResult,
    calls: AtomicUsize,
}

impl TcpIngressHandler for Handler {
    fn handle_tcp_ingress(
        &self,
        _meta: PacketMeta,
        ip: &IpRepr,
        segment: &[u8],
    ) -> TcpIngressResult {
        assert_eq!(ip.next_header(), IpProtocol::Tcp);
        assert_eq!(ip.payload_len(), segment.len());
        self.calls.fetch_add(1, Ordering::Relaxed);
        self.result
    }
}

struct TransportDevice {
    inner: crate::tests::TestingDevice,
    available: bool,
    current: bool,
}

impl Device for TransportDevice {
    fn stable_tcp_path(&self) -> Option<u64> {
        self.inner.stable_tcp_path()
    }

    fn policy_current(&self) -> bool {
        self.current
    }

    type RxToken<'a> = crate::tests::RxToken;
    type TxToken<'a> = crate::tests::TxToken<'a>;

    fn capabilities(&self) -> crate::phy::DeviceCapabilities {
        self.inner.capabilities()
    }

    fn receive(&mut self, _: Instant) -> Option<(Self::RxToken<'_>, Self::TxToken<'_>)> {
        None
    }

    fn transmit(&mut self, now: Instant) -> Option<Self::TxToken<'_>> {
        if self.available {
            self.inner.transmit(now)
        } else {
            None
        }
    }

    fn outbound_ip_mtu(&self, _: IpAddress, _: PacketMeta) -> usize {
        1280
    }
}

fn segment(ip: &mut IpRepr) -> Vec<u8> {
    segment_with(ip, &[], None)
}

fn segment_with(ip: &mut IpRepr, payload: &[u8], mss: Option<u16>) -> Vec<u8> {
    let repr = TcpRepr {
        src_port: 40000,
        dst_port: 80,
        control: TcpControl::Syn,
        seq_number: TcpSeqNumber(100),
        ack_number: None,
        urgent_at: None,
        window_len: 256,
        window_scale: None,
        max_seg_size: mss,
        sack_permitted: false,
        sack_ranges: [None; 3],
        timestamp: None,
        payload,
    };
    ip.set_payload_len(repr.buffer_len());
    let mut bytes = vec![0; repr.buffer_len()];
    repr.emit(
        &mut TcpPacket::new_unchecked(&mut bytes),
        &ip.src_addr(),
        &ip.dst_addr(),
        &ChecksumCapabilities::default(),
    );
    bytes
}

fn addresses() -> Vec<IpRepr> {
    vec![
        #[cfg(feature = "proto-ipv4")]
        IpRepr::Ipv4(Ipv4Repr {
            src_addr: Ipv4Address::new(192, 0, 2, 1),
            dst_addr: Ipv4Address::new(192, 0, 2, 2),
            next_header: IpProtocol::Tcp,
            payload_len: 0,
            hop_limit: 64,
        }),
        #[cfg(feature = "proto-ipv6")]
        IpRepr::Ipv6(Ipv6Repr {
            src_addr: Ipv6Address::new(0x2001, 0xdb8, 0, 0, 0, 0, 0, 1),
            dst_addr: Ipv6Address::new(0x2001, 0xdb8, 0, 0, 0, 0, 0, 2),
            next_header: IpProtocol::Tcp,
            payload_len: 0,
            hop_limit: 64,
        }),
    ]
}

#[derive(Debug, Default)]
struct ControlHandler {
    control: std::sync::OnceLock<TcpControlSegment>,
    ordinary: AtomicUsize,
}

impl TcpIngressHandler for ControlHandler {
    fn handle_tcp_ingress(&self, _: PacketMeta, _: &IpRepr, _: &[u8]) -> TcpIngressResult {
        self.ordinary.fetch_add(1, Ordering::Relaxed);
        TcpIngressResult::Consumed
    }

    fn handle_tcp_control(&self, control: TcpControlSegment, segment: &[u8]) -> TcpIngressResult {
        assert_eq!(control.ip().payload_len(), segment.len());
        assert!(self.control.set(control).is_ok());
        TcpIngressResult::Consumed
    }
}

#[test]
fn tcp_control_requires_verified_checksum_and_empty_payload() {
    for mut ip in addresses() {
        let (mut iface, mut sockets, _) = setup(Medium::Ip);
        let handler = Arc::new(ControlHandler::default());
        sockets.set_tcp_ingress_handler(Some(handler.clone()));
        let data = segment_with(&mut ip, b"x", None);
        let meta = PacketMeta::default();
        assert!(iface
            .inner
            .process_tcp(&mut sockets, meta, ip.clone(), &data)
            .is_none());
        assert_eq!(handler.ordinary.load(Ordering::Relaxed), 1);

        let mut bad = segment(&mut ip);
        bad[16] ^= 1;
        assert!(iface
            .inner
            .process_tcp(&mut sockets, meta, ip.clone(), &bad)
            .is_none());
        assert_eq!(handler.ordinary.load(Ordering::Relaxed), 1);
        iface.inner.caps.checksum.tcp = crate::phy::Checksum::Tx;
        assert!(iface
            .inner
            .process_tcp(&mut sockets, meta, ip, &bad)
            .is_none());
        assert_eq!(handler.ordinary.load(Ordering::Relaxed), 2);
        assert!(handler.control.get().is_none());
    }
}

#[test]
fn tcp_control_preserves_syn_options_and_retries_without_reoffering() {
    for mut ip in addresses() {
        let (mut iface, mut sockets, _) = setup(Medium::Ip);
        let handler = Arc::new(ControlHandler::default());
        sockets.set_tcp_ingress_handler(Some(handler.clone()));
        let meta = PacketMeta {
            #[cfg(feature = "packetmeta-id")]
            id: 7,
            ..PacketMeta::default()
        };
        let bytes = segment_with(&mut ip, &[], Some(1200));
        assert!(iface
            .inner
            .process_tcp(&mut sockets, meta, ip.clone(), &bytes)
            .is_none());
        drop(bytes);
        let control = handler.control.get().unwrap();
        assert_eq!(control.ip(), &ip);
        assert_eq!(control.meta(), meta);
        assert_eq!(control.tcp().max_seg_size, Some(1200));
        assert_eq!(control.tcp().seq_number, TcpSeqNumber(100));

        let mut listener = tcp::Socket::new(
            tcp::SocketBuffer::new(vec![0; 64]),
            tcp::SocketBuffer::new(vec![0; 64]),
        );
        listener.listen(80).unwrap();
        let handle = sockets.add(listener);
        let mut device = TransportDevice {
            inner: crate::tests::TestingDevice::new(Medium::Ip),
            available: false,
            current: true,
        };
        let now = Instant::from_millis(123);
        assert!(!iface.process_tcp_control(now, &mut device, &mut sockets, control));
        assert_eq!(
            sockets.get::<tcp::Socket>(handle).state(),
            tcp::State::Listen
        );
        device.available = true;
        assert!(iface.process_tcp_control(now, &mut device, &mut sockets, control));
        assert_eq!(
            sockets.get::<tcp::Socket>(handle).state(),
            tcp::State::SynReceived
        );
        assert_eq!(handler.ordinary.load(Ordering::Relaxed), 0);
    }
}

#[test]
fn tcp_handler_consumed_suppresses_socket_and_reset() {
    for mut ip in addresses() {
        let (mut iface, mut sockets, _) = setup(Medium::Ip);
        let handler = Arc::new(Handler {
            result: TcpIngressResult::Consumed,
            calls: AtomicUsize::new(0),
        });
        sockets.set_tcp_ingress_handler(Some(handler.clone()));
        let mut listener = tcp::Socket::new(
            tcp::SocketBuffer::new(vec![0; 64]),
            tcp::SocketBuffer::new(vec![0; 64]),
        );
        listener.listen(80).unwrap();
        let handle = sockets.add(listener);
        let bytes = segment(&mut ip);
        assert!(iface
            .inner
            .process_tcp(&mut sockets, PacketMeta::default(), ip.clone(), &bytes)
            .is_none());
        assert_eq!(handler.calls.load(Ordering::Relaxed), 1);
        assert_eq!(
            sockets.get::<tcp::Socket>(handle).state(),
            tcp::State::Listen
        );
        sockets.remove(handle);
        assert!(iface
            .inner
            .process_tcp(&mut sockets, PacketMeta::default(), ip, &bytes)
            .is_none());
        assert_eq!(handler.calls.load(Ordering::Relaxed), 2);
    }
}

#[test]
#[cfg(feature = "proto-ipv6")]
fn tcp_anycast_skips_listener_but_matches_existing_connection() {
    let (mut iface, mut sockets, _) = setup(Medium::Ip);
    let mut ip = addresses()
        .into_iter()
        .find(|ip| matches!(ip, IpRepr::Ipv6(_)))
        .unwrap();
    let bytes = segment(&mut ip);
    let mut listener = tcp::Socket::new(
        tcp::SocketBuffer::new(vec![0; 64]),
        tcp::SocketBuffer::new(vec![0; 64]),
    );
    listener.listen(80).unwrap();
    let handle = sockets.add(listener);
    let anycast = PacketMeta {
        ipv6_anycast: true,
        ..PacketMeta::default()
    };
    assert!(iface
        .inner
        .process_tcp(&mut sockets, anycast, ip.clone(), &bytes)
        .is_none());
    assert!(sockets.get::<tcp::Socket>(handle).is_listening());
    assert!(iface
        .inner
        .process_tcp(&mut sockets, PacketMeta::default(), ip.clone(), &bytes)
        .is_none());
    assert_eq!(
        sockets.get::<tcp::Socket>(handle).state(),
        tcp::State::SynReceived
    );

    let mut server_seq = None;
    sockets
        .get_mut::<tcp::Socket>(handle)
        .dispatch(&mut iface.inner, |_, (_, repr)| {
            server_seq = Some(repr.seq_number);
            Ok::<(), ()>(())
        })
        .unwrap();
    let packet = TcpPacket::new_checked(&bytes[..]).unwrap();
    let mut ack = TcpRepr::parse(
        &packet,
        &ip.src_addr(),
        &ip.dst_addr(),
        &ChecksumCapabilities::default(),
    )
    .unwrap();
    ack.control = TcpControl::None;
    ack.seq_number += 1;
    ack.ack_number = Some(server_seq.unwrap() + 1);
    let mut reply = vec![0; ack.buffer_len()];
    ack.emit(
        &mut TcpPacket::new_unchecked(&mut reply),
        &ip.src_addr(),
        &ip.dst_addr(),
        &ChecksumCapabilities::default(),
    );
    iface.inner.process_tcp(&mut sockets, anycast, ip, &reply);
    assert_eq!(
        sockets.get::<tcp::Socket>(handle).state(),
        tcp::State::Established
    );
}

#[test]
#[cfg(feature = "proto-ipv6")]
fn tcp_handler_normalizes_ipv6_extension_metadata() {
    let (mut iface, mut sockets, _) = setup(Medium::Ip);
    let handler = Arc::new(Handler {
        result: TcpIngressResult::Consumed,
        calls: AtomicUsize::new(0),
    });
    sockets.set_tcp_ingress_handler(Some(handler.clone()));
    let mut ip = addresses()
        .into_iter()
        .find(|ip| matches!(ip, IpRepr::Ipv6(_)))
        .unwrap();
    let bytes = segment(&mut ip);
    let IpRepr::Ipv6(mut ipv6) = ip else {
        unreachable!()
    };
    ipv6.next_header = IpProtocol::HopByHop;
    ipv6.payload_len += 8;
    assert!(iface
        .inner
        .process_tcp(&mut sockets, PacketMeta::default(), ipv6.into(), &bytes,)
        .is_none());
    assert_eq!(handler.calls.load(Ordering::Relaxed), 1);
}

#[test]
#[cfg(feature = "packetmeta-id")]
fn tcp_transport_preserves_device_constraint() {
    for mut ip in addresses() {
        let (mut iface, mut sockets, mut device) = setup(Medium::Ip);
        let mut socket = tcp::Socket::new(
            tcp::SocketBuffer::new(vec![0; 256]),
            tcp::SocketBuffer::new(vec![0; 256]),
        );
        socket.listen(80).unwrap();
        socket.set_bound_device(core::num::NonZeroU32::new(7));
        let handle = sockets.add(socket);
        let bytes = segment(&mut ip);
        let mut meta = PacketMeta::with_id(8);
        assert!(iface.process_tcp_ingress(
            Instant::ZERO,
            &mut device,
            &mut sockets,
            meta,
            ip.clone(),
            &bytes
        ));
        assert_eq!(
            sockets.get::<tcp::Socket>(handle).state(),
            tcp::State::Listen
        );
        meta.id = 7;
        assert!(iface.process_tcp_ingress(
            Instant::ZERO,
            &mut device,
            &mut sockets,
            meta,
            ip,
            &bytes
        ));
        assert_eq!(
            sockets.get::<tcp::Socket>(handle).state(),
            tcp::State::SynReceived
        );
    }
}

#[test]
fn tcp_handler_not_handled_preserves_reset_and_bad_checksum_is_not_offered() {
    for mut ip in addresses() {
        let (mut iface, mut sockets, _) = setup(Medium::Ip);
        let handler = Arc::new(Handler {
            result: TcpIngressResult::NotHandled,
            calls: AtomicUsize::new(0),
        });
        sockets.set_tcp_ingress_handler(Some(handler.clone()));
        let mut bytes = segment(&mut ip);
        assert!(iface
            .inner
            .process_tcp(&mut sockets, PacketMeta::default(), ip.clone(), &bytes)
            .is_some());
        bytes[16] ^= 1;
        assert!(iface
            .inner
            .process_tcp(&mut sockets, PacketMeta::default(), ip, &bytes)
            .is_none());
        assert_eq!(handler.calls.load(Ordering::Relaxed), 1);
    }
}

#[test]
fn tcp_transport_unconfigured_destination_capacity_and_routed_synack_mss() {
    for mut ip in addresses() {
        let (mut iface, mut sockets, _) = setup(Medium::Ip);
        iface.update_ip_addrs(|addrs| addrs.clear());
        let mut socket = tcp::Socket::new(
            tcp::SocketBuffer::new(vec![0; 256]),
            tcp::SocketBuffer::new(vec![0; 256]),
        );
        socket.listen(IpListenEndpoint::from(80)).unwrap();
        let handle = sockets.add(socket);
        let mut device = TransportDevice {
            inner: crate::tests::TestingDevice::new(Medium::Ip),
            available: false,
            current: true,
        };
        let bytes = segment(&mut ip);
        assert!(!iface.process_tcp_ingress(
            Instant::from_millis(123),
            &mut device,
            &mut sockets,
            PacketMeta::default(),
            ip.clone(),
            &bytes,
        ));
        assert_eq!(
            sockets.get::<tcp::Socket>(handle).state(),
            tcp::State::Listen
        );
        device.available = true;
        assert!(iface.process_tcp_ingress(
            Instant::from_millis(124),
            &mut device,
            &mut sockets,
            PacketMeta::default(),
            ip.clone(),
            &bytes,
        ));
        assert_eq!(
            sockets.get::<tcp::Socket>(handle).state(),
            tcp::State::SynReceived
        );
        iface.poll_egress(Instant::from_millis(124), &mut device, &mut sockets);
        let response = device.inner.tx_queue.pop_front().unwrap();
        let tcp_packet = TcpPacket::new_checked(&response[ip.header_len()..]).unwrap();
        let repr = TcpRepr::parse(
            &tcp_packet,
            &ip.dst_addr(),
            &ip.src_addr(),
            &ChecksumCapabilities::default(),
        )
        .unwrap();
        assert_eq!(repr.control, TcpControl::Syn);
        assert_eq!(
            repr.max_seg_size,
            Some((1280 - ip.header_len() - 20) as u16)
        );
    }
}

#[test]
fn tcp_transport_rejects_inconsistent_ip_metadata() {
    for mut ip in addresses() {
        let (mut iface, mut sockets, mut device) = setup(Medium::Ip);
        let bytes = segment(&mut ip);
        ip.set_payload_len(bytes.len() + 1);
        assert!(iface.process_tcp_ingress(
            Instant::ZERO,
            &mut device,
            &mut sockets,
            PacketMeta::default(),
            ip.clone(),
            &bytes,
        ));
        assert!(device.tx_queue.is_empty());
        ip.set_payload_len(bytes.len());
        match &mut ip {
            #[cfg(feature = "proto-ipv4")]
            IpRepr::Ipv4(ip) => ip.next_header = IpProtocol::Udp,
            #[cfg(feature = "proto-ipv6")]
            IpRepr::Ipv6(ip) => ip.next_header = IpProtocol::Udp,
        }
        assert!(iface.process_tcp_ingress(
            Instant::ZERO,
            &mut device,
            &mut sockets,
            PacketMeta::default(),
            ip,
            &bytes,
        ));
        assert!(device.tx_queue.is_empty());
    }
}

mod deferred_output {
    use super::*;

    struct RetryDevice {
        local: IpEndpoint,
        failure: Option<crate::phy::IpOutputError>,
        remote: IpEndpoint,
        attempts: Vec<Vec<u8>>,
    }
    struct RetryToken<'a>(&'a mut RetryDevice);
    impl TxToken for RetryToken<'_> {
        fn deferred_ip_output(&self, _: IpVersion, _: crate::phy::IpOutputClass) -> bool {
            true
        }
        fn consume<R, F: FnOnce(&mut [u8]) -> R>(self, _: usize, _: F) -> R {
            panic!("complete IP admission required")
        }
        fn consume_full_ip<F>(
            self,
            len: usize,
            _: PacketMeta,
            _: crate::phy::IpOutputClass,
            _: Option<u16>,
            emit: F,
        ) -> Result<(), crate::phy::IpOutputError>
        where
            F: FnOnce(&mut [u8]),
        {
            let mut bytes = vec![0; len];
            emit(&mut bytes);
            self.0.attempts.push(bytes);
            if let Some(error) = self.0.failure.take() {
                Err(error)
            } else {
                Ok(())
            }
        }
    }
    impl Device for RetryDevice {
        fn stable_tcp_path(&self) -> Option<u64> {
            Some(1)
        }
        type RxToken<'a> = crate::tests::RxToken;
        type TxToken<'a> = RetryToken<'a>;
        fn receive(&mut self, _: Instant) -> Option<(Self::RxToken<'_>, Self::TxToken<'_>)> {
            None
        }
        fn transmit(&mut self, _: Instant) -> Option<Self::TxToken<'_>> {
            Some(RetryToken(self))
        }
        fn capabilities(&self) -> crate::phy::DeviceCapabilities {
            crate::phy::DeviceCapabilities {
                medium: Medium::Ip,
                max_transmission_unit: 1500,
                ..Default::default()
            }
        }
        fn outbound_tcp_mtu(&self, local: IpEndpoint, remote: IpEndpoint, _: PacketMeta) -> usize {
            assert!(
                local == self.local
                    || local == IpEndpoint::new(self.local.addr, self.local.port + 1)
            );
            assert_eq!(remote, self.remote);
            1500
        }
        fn outbound_tcp_mtu_generation(&self) -> u64 {
            7
        }
    }
    #[test]
    fn tcp_transport_mtu_retry_preserves_sequence_and_avoids_neighbor_wait() {
        for ip in addresses() {
            let (mut iface, mut sockets, _) = setup(Medium::Ip);
            let local = IpEndpoint::new(ip.src_addr(), 40000);
            let remote = IpEndpoint::new(ip.dst_addr(), 80);
            let mut device = RetryDevice {
                local,
                failure: Some(crate::phy::IpOutputError::MtuRetry(1280)),
                remote,
                attempts: Vec::new(),
            };
            let mut socket = tcp::Socket::new(
                tcp::SocketBuffer::new(vec![0; 256]),
                tcp::SocketBuffer::new(vec![0; 256]),
            );
            socket.connect(iface.context(), remote, local).unwrap();
            let handle = sockets.add(socket);
            iface.poll_egress(Instant::ZERO, &mut device, &mut sockets);
            let first = TcpPacket::new_checked(&device.attempts[0][ip.header_len()..]).unwrap();
            let seq = first.seq_number();
            assert!(!sockets
                .get::<tcp::Socket>(handle)
                .accepts_pmtu_quote(local, remote, seq, 0));
            // Same-time poll must reach TCP again, without neighbor_missing delay.
            iface.poll_egress(Instant::ZERO, &mut device, &mut sockets);
            assert_eq!(device.attempts.len(), 2);
            let second = TcpPacket::new_checked(&device.attempts[1][ip.header_len()..]).unwrap();
            assert_eq!(second.seq_number(), seq);
            let repr = TcpRepr::parse(
                &second,
                &local.addr,
                &remote.addr,
                &ChecksumCapabilities::default(),
            )
            .unwrap();
            assert_eq!(
                repr.max_seg_size,
                Some((1280 - ip.header_len() - 20) as u16)
            );
            assert!(sockets.get::<tcp::Socket>(handle).accepts_pmtu_quote(
                local,
                remote,
                seq + 1,
                0
            ));
        }
    }

    #[test]
    fn deferred_exhaustion_only_delays_the_rejected_connection() {
        for ip in addresses() {
            for indexed in [false, true] {
                let (mut iface, mut sockets, _) = setup(Medium::Ip);
                let remote = IpEndpoint::new(ip.dst_addr(), 80);
                let mut device = RetryDevice {
                    local: IpEndpoint::new(ip.src_addr(), 40000),
                    remote,
                    failure: Some(crate::phy::IpOutputError::Exhausted),
                    attempts: Vec::new(),
                };
                for port in [40000, 40001] {
                    let mut socket = tcp::Socket::new(
                        tcp::SocketBuffer::new(vec![0; 256]),
                        tcp::SocketBuffer::new(vec![0; 256]),
                    );
                    socket
                        .connect(
                            iface.context(),
                            remote,
                            IpEndpoint::new(ip.src_addr(), port),
                        )
                        .unwrap();
                    sockets.add(socket);
                }
                if indexed {
                    sockets.enable_deadlines();
                }
                let now = Instant::from_millis(100);
                let retry = now + Duration::from_millis(1);
                iface.poll_egress(now, &mut device, &mut sockets);
                assert_eq!(device.attempts.len(), 2);
                assert_eq!(iface.poll_at_after_egress(now, &mut sockets), Some(retry));
                iface.poll_egress(now + Duration::from_micros(500), &mut device, &mut sockets);
                assert_eq!(device.attempts.len(), 2);
                device.failure = Some(crate::phy::IpOutputError::Exhausted);
                assert_eq!(
                    iface.poll_egress(retry, &mut device, &mut sockets),
                    PollResult::None
                );
                let next = retry + Duration::from_millis(1);
                assert_eq!(iface.poll_at_after_egress(retry, &mut sockets), Some(next));
                assert_eq!(
                    iface.poll_egress(next, &mut device, &mut sockets),
                    PollResult::SocketStateChanged
                );
                assert_eq!(device.attempts.len(), 4);
                let packets: Vec<_> = device
                    .attempts
                    .iter()
                    .map(|bytes| TcpPacket::new_checked(&bytes[ip.header_len()..]).unwrap())
                    .collect();
                assert_eq!(packets[0].src_port(), 40000);
                assert_eq!(packets[1].src_port(), 40001);
                assert_eq!(packets[2].src_port(), 40000);
                assert_eq!(packets[0].seq_number(), packets[2].seq_number());
                assert_eq!(packets[3].src_port(), 40000);
                assert_eq!(packets[0].seq_number(), packets[3].seq_number());
                assert!(packets.iter().all(|packet| packet.syn()));
            }
        }
    }
}

#[test]
fn tcp_independent_egress_and_retry_deadlines() {
    for ip in addresses() {
        let (mut iface, mut sockets, _) = setup(Medium::Ip);
        let mut device = TransportDevice {
            inner: crate::tests::TestingDevice::new(Medium::Ip),
            available: true,
            current: true,
        };
        let remote = IpEndpoint::new(ip.dst_addr(), 80);
        for port in [40000, 40001] {
            let mut socket = tcp::Socket::new(
                tcp::SocketBuffer::new(vec![0; 256]),
                tcp::SocketBuffer::new(vec![0; 256]),
            );
            let local = IpEndpoint::new(ip.src_addr(), port);
            socket.connect(iface.context(), remote, local).unwrap();
            sockets.add(socket);
        }

        let now = Instant::from_millis(100);
        assert_eq!(iface.poll_at(now, &sockets), Some(Instant::ZERO));
        let mut progress = PollResult::None;
        let retry = {
            let mut items = sockets.items_mut();
            let first = items.next().unwrap();
            let second = items.next().unwrap();
            assert!(iface
                .socket_egress_one(&mut device, second, &mut progress)
                .is_continue());
            assert_eq!(progress, PollResult::SocketStateChanged);
            let retry = iface.socket_poll_at(second).unwrap();
            assert!(retry > now);
            assert_eq!(iface.socket_poll_at(first), Some(Instant::ZERO));

            device.available = false;
            assert!(iface
                .socket_egress_one(&mut device, first, &mut progress)
                .is_break());
            assert_eq!(progress, PollResult::SocketStateChanged);
            device.available = true;
            device.current = false;
            assert!(iface
                .socket_egress_one(&mut device, first, &mut progress)
                .is_break());
            assert_eq!(iface.socket_poll_at(first), Some(Instant::ZERO));
            retry
        };
        assert_eq!(device.inner.tx_queue.len(), 1);
        let packet = TcpPacket::new_checked(&device.inner.tx_queue[0][ip.header_len()..]).unwrap();
        assert_eq!(packet.src_port(), 40001);
        device.current = true;
        let later = now + Duration::from_millis(1);
        assert_eq!(
            iface.poll_egress(later, &mut device, &mut sockets),
            PollResult::SocketStateChanged
        );
        assert_eq!(device.inner.tx_queue.len(), 2);
        assert_eq!(iface.poll_at(later, &sockets), Some(retry));
    }
}

#[test]
fn indexed_egress_preserves_order_and_protocol_deadlines() {
    for ip in addresses() {
        let (mut iface, mut sockets, _) = setup(Medium::Ip);
        let mut device = TransportDevice {
            inner: crate::tests::TestingDevice::new(Medium::Ip),
            available: true,
            current: true,
        };
        let mut handles = Vec::new();
        for port in 41000..41005 {
            let mut socket = tcp::Socket::new(
                tcp::SocketBuffer::new(vec![0; 256]),
                tcp::SocketBuffer::new(vec![0; 256]),
            );
            socket.listen(port).unwrap();
            handles.push(sockets.add(socket));
        }
        sockets.enable_deadlines();
        let now = Instant::from_millis(100);
        iface.poll_egress(now, &mut device, &mut sockets);
        assert_eq!(sockets.next_due(0, now), None);
        assert_eq!(sockets.earliest_deadline(), Ok(None));
        assert_eq!(sockets.completed_egress, Some(now));
        device.current = false;
        iface.poll_egress(now, &mut device, &mut sockets);
        assert_eq!(sockets.completed_egress, None);
        device.current = true;
        iface.poll_egress(now, &mut device, &mut sockets);
        let peer = IpEndpoint::new(ip.dst_addr(), 80);
        for index in [4usize, 1] {
            let socket = sockets.get_mut::<tcp::Socket>(handles[index]);
            socket.abort();
            socket
                .connect(
                    iface.context(),
                    peer,
                    IpEndpoint::new(ip.src_addr(), 41000 + index as u16),
                )
                .unwrap();
        }
        assert_eq!(sockets.next_due(0, now), Some(handles[1]));
        assert_eq!(
            iface.poll_at_after_egress(now, &mut sockets),
            Some(Instant::ZERO)
        );
        device.available = false;
        iface.poll_egress(now, &mut device, &mut sockets);
        assert!(device.inner.tx_queue.is_empty());
        assert_eq!(sockets.earliest_deadline(), Err(()));
        assert_eq!(
            iface.poll_at_after_egress(now, &mut sockets),
            iface.poll_at(now, &sockets)
        );
        // Backpressure and a changed route must not preserve a stale
        // schedule or consume any part of the unsent batch.
        device.inner.first_path.set(Some(1));
        iface.poll_egress(now, &mut device, &mut sockets);
        assert!(device.inner.tx_queue.is_empty());
        assert!(sockets.retry_path);
        assert_eq!(sockets.completed_egress, None);
        assert_eq!(
            iface.poll_at_after_egress(now, &mut sockets),
            Some(Instant::ZERO)
        );
        assert!(!sockets.retry_path);
        device.available = true;
        iface.poll_egress(now, &mut device, &mut sockets);
        assert_eq!(device.inner.tx_queue.len(), 2);
        for (packet, port) in device.inner.tx_queue.iter().zip([41001, 41004]) {
            assert_eq!(
                TcpPacket::new_checked(&packet[ip.header_len()..])
                    .unwrap()
                    .src_port(),
                port
            );
        }
        let retry = iface.poll_at(now, &sockets).unwrap();
        assert!(retry > now);
        assert_eq!(sockets.earliest_deadline(), Ok(Some(retry)));
        assert_eq!(iface.poll_at_after_egress(now, &mut sockets), Some(retry));
        assert_eq!(sockets.completed_egress, None);
        iface.poll_egress(retry, &mut device, &mut sockets);
        assert_eq!(device.inner.tx_queue.len(), 4);
        assert_eq!(
            iface.poll_at_after_egress(retry, &mut sockets),
            iface.poll_at(retry, &sockets)
        );
        assert_eq!(
            sockets.earliest_deadline(),
            Ok(iface.poll_at(retry, &sockets))
        );
    }
}

#[test]
fn dense_listeners_recover_after_path_changes_mid_pass() {
    let (mut iface, mut sockets, mut device) = setup(Medium::Ip);
    let mut handles = Vec::new();
    for port in 41000..41019 {
        let mut socket = tcp::Socket::new(
            tcp::SocketBuffer::new(vec![0; 64]),
            tcp::SocketBuffer::new(vec![0; 64]),
        );
        socket.listen(port).unwrap();
        handles.push(sockets.add(socket));
    }
    sockets.remove(handles[10]);
    sockets.enable_deadlines();
    let now = Instant::from_millis(100);
    device.first_path.set(Some(1));
    iface.poll_egress(now, &mut device, &mut sockets);
    assert_eq!(sockets.completed_egress, None);
    assert_eq!(
        iface.poll_at_after_egress(now, &mut sockets),
        Some(Instant::ZERO)
    );
    assert_eq!(sockets.next_due(0, now), Some(handles[0]));
    iface.poll_egress(now, &mut device, &mut sockets);
    assert_eq!(sockets.next_due(0, now), None);
    assert_eq!(sockets.completed_egress, Some(now));
    assert_eq!(iface.poll_at_after_egress(now, &mut sockets), None);
    assert_eq!(sockets.completed_egress, None);
    sockets.get_mut::<tcp::Socket>(handles[17]);
    assert_eq!(sockets.next_due(0, now), Some(handles[17]));
    iface.poll_egress(now, &mut device, &mut sockets);
    assert_eq!(sockets.next_due(0, now), None);
    assert_eq!(iface.poll_at_after_egress(now, &mut sockets), None);
    assert!(device.tx_queue.is_empty());
}

#[test]
fn dense_egress_resumes_at_blocked_socket() {
    for ip in addresses() {
        let (mut iface, mut sockets, inner) = setup(Medium::Ip);
        let mut device = TransportDevice {
            inner,
            available: false,
            current: true,
        };
        let mut handles = Vec::new();
        for port in 41000..41013 {
            let mut socket = tcp::Socket::new(
                tcp::SocketBuffer::new(vec![0; 256]),
                tcp::SocketBuffer::new(vec![0; 256]),
            );
            if port < 41011 {
                socket.listen(port).unwrap();
            } else {
                socket
                    .connect(
                        iface.context(),
                        IpEndpoint::new(ip.dst_addr(), 80),
                        IpEndpoint::new(ip.src_addr(), port),
                    )
                    .unwrap();
            }
            handles.push(sockets.add(socket));
        }
        sockets.enable_deadlines();
        let now = Instant::from_millis(100);
        iface.poll_egress(now, &mut device, &mut sockets);
        assert!(device.inner.tx_queue.is_empty());
        assert_eq!(sockets.completed_egress, None);
        assert_eq!(sockets.next_due(0, now), Some(handles[11]));
        assert_eq!(sockets.next_due(12, now), Some(handles[12]));
        assert_eq!(
            iface.poll_at_after_egress(now, &mut sockets),
            Some(Instant::ZERO)
        );
        device.available = true;
        iface.poll_egress(now, &mut device, &mut sockets);
        assert_eq!(device.inner.tx_queue.len(), 2);
        for (packet, port) in device.inner.tx_queue.iter().zip([41011, 41012]) {
            let tcp = TcpPacket::new_checked(&packet[ip.header_len()..]).unwrap();
            assert_eq!(tcp.src_port(), port);
        }
        let retry = iface.poll_at(now, &sockets).unwrap();
        assert!(retry > now);
        assert_eq!(iface.poll_at_after_egress(now, &mut sockets), Some(retry));
    }
}

#[test]
fn ingress_invalidates_idle_on_ack_data_and_reset() {
    use core::sync::atomic::AtomicBool;
    use Ordering::Relaxed;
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
    for (mut ip, compact, batch_reset) in addresses()
        .into_iter()
        .flat_map(|ip| [(ip.clone(), false), (ip, true)])
        .flat_map(|(ip, compact)| [(ip.clone(), compact, false), (ip, compact, true)])
    {
        let (mut iface, mut sockets, mut device) = setup(Medium::Ip);
        // Exercise the indexed path as well as the small linear set.
        if batch_reset {
            sockets.enable_deadlines();
            for _ in 0..16 {
                sockets.add(tcp::Socket::new(
                    tcp::SocketBuffer::new(vec![0; 8]),
                    tcp::SocketBuffer::new(vec![0; 8]),
                ));
            }
        }
        let mut socket = tcp::Socket::new(
            tcp::SocketBuffer::new(vec![0; 256]),
            tcp::SocketBuffer::new(vec![0; 8]),
        );
        socket.listen(80).unwrap();
        socket.set_lifecycle_observer(Some(observer.clone()));
        let h = sockets.add(socket);
        let syn = segment(&mut ip);
        let now = Instant::ZERO;
        assert!(iface.process_tcp_ingress(
            now,
            &mut device,
            &mut sockets,
            PacketMeta::default(),
            ip.clone(),
            &syn
        ));
        iface.poll_egress(now, &mut device, &mut sockets);
        let response = device.tx_queue.pop_front().unwrap();
        let ack = TcpPacket::new_checked(&response[ip.header_len()..])
            .unwrap()
            .seq_number()
            + 1;
        for step in 0..4 {
            let mut bytes = segment_with(&mut ip, if step == 2 { b"x" } else { b"" }, None);
            let mut pkt = TcpPacket::new_unchecked(&mut bytes);
            pkt.set_syn(false);
            pkt.set_ack(true);
            pkt.set_rst(step == 3);
            pkt.set_seq_number(TcpSeqNumber(if step == 3 { 102 } else { 101 }));
            pkt.set_ack_number(if step == 0 { ack } else { ack + 8 });
            pkt.fill_checksum(&ip.src_addr(), &ip.dst_addr());
            // A single notification pass can follow both data and reset.
            let rearm = !batch_reset || step != 3;
            if rearm {
                observer.0.store(true, Relaxed);
            }
            if compact && step != 2 {
                let handler = Arc::new(ControlHandler::default());
                sockets.set_tcp_ingress_handler(Some(handler.clone()));
                assert!(iface
                    .inner
                    .process_tcp(&mut sockets, PacketMeta::default(), ip.clone(), &bytes)
                    .is_none());
                sockets.set_tcp_ingress_handler(None);
                assert_eq!(observer.0.load(Relaxed), rearm);
                let control = handler.control.get().unwrap();
                assert!(iface.process_tcp_control(now, &mut device, &mut sockets, control));
            } else {
                assert!(iface.process_tcp_ingress(
                    now,
                    &mut device,
                    &mut sockets,
                    PacketMeta::default(),
                    ip.clone(),
                    &bytes
                ));
            }
            assert!(!observer.0.load(Relaxed));
            let s = sockets.get::<tcp::Socket>(h);
            match step {
                0 => {
                    assert_eq!(s.state(), tcp::State::Established);
                    assert_eq!(
                        sockets
                            .get_mut::<tcp::Socket>(h)
                            .send_slice(b"12345678")
                            .unwrap(),
                        8
                    );
                    assert!(!sockets.get::<tcp::Socket>(h).can_send());
                    iface.poll_egress(now, &mut device, &mut sockets);
                }
                1 => {
                    assert!(s.can_send());
                    s.take_notifications(tcp::Notifications::all());
                }
                2 => assert_eq!(s.recv_queue(), 1),
                _ => {
                    assert_eq!(s.state(), tcp::State::Closed);
                    assert_eq!(s.reset_state(), Some(tcp::State::Established));
                    let pending = s.take_notifications(tcp::Notifications::all());
                    assert!(pending.contains(tcp::Notifications::ERROR));
                    assert!(pending.contains(tcp::Notifications::READ));
                    assert!(s.take_notifications(tcp::Notifications::all()).is_empty());
                }
            }
        }
    }
}

#[test]
fn indexed_tcp_ingress_preserves_first_match_after_mutation_and_reuse() {
    for ip in addresses() {
        let (mut iface, mut set, _) = setup(Medium::Ip);
        set.enable_deadlines();
        let make = |cx: &mut crate::iface::Context, port: u16| {
            let mut s = tcp::Socket::new(
                tcp::SocketBuffer::new(vec![0; 64]),
                tcp::SocketBuffer::new(vec![0; 64]),
            );
            s.connect(cx, (ip.src_addr(), port), (ip.dst_addr(), 80))
                .unwrap();
            s
        };
        let handles: Vec<_> = (0..96)
            .map(|i| set.add(make(iface.context(), 40000 + i)))
            .collect();
        let first = handles[3];
        let last = handles[93];
        let lookup = |set: &mut SocketSet<'_, '_>, cx: &mut crate::iface::Context, port: u16| {
            let repr = TcpRepr {
                src_port: port,
                dst_port: 80,
                control: TcpControl::None,
                seq_number: TcpSeqNumber(1),
                ack_number: Some(TcpSeqNumber(2)),
                urgent_at: None,
                window_len: 64,
                window_scale: None,
                max_seg_size: None,
                sack_permitted: false,
                sack_ranges: [None; 3],
                timestamp: None,
                payload: &[],
            };
            set.find_tcp_socket_mut(cx, PacketMeta::default(), &ip, &repr, false, |_| true)
                .map(|(h, _)| h)
        };
        for (i, h) in handles.iter().enumerate() {
            assert_eq!(
                lookup(&mut set, iface.context(), 40000 + i as u16),
                Some(*h)
            );
        }
        *set.get_mut::<tcp::Socket>(first) = make(iface.context(), 40093);
        assert_eq!(lookup(&mut set, iface.context(), 40003), None);
        assert_eq!(lookup(&mut set, iface.context(), 40093), Some(first));
        #[cfg(feature = "packetmeta-id")]
        {
            set.get_mut::<tcp::Socket>(first)
                .set_bound_device(core::num::NonZeroU32::new(7));
            assert_eq!(lookup(&mut set, iface.context(), 40093), Some(last));
        }
        set.remove(first);
        assert_eq!(lookup(&mut set, iface.context(), 40093), Some(last));
        let reserved = set.reserve_slot_no_grow().unwrap();
        assert_eq!(reserved, first);
        set.add_reserved(reserved, make(iface.context(), 40093));
        assert_eq!(lookup(&mut set, iface.context(), 40093), Some(first));
        *set.iter_mut().find(|(h, _)| *h == first).unwrap().1 =
            crate::socket::Socket::Tcp(make(iface.context(), 40100));
        assert_eq!(lookup(&mut set, iface.context(), 40093), Some(last));
        // A pending change followed by growth must rebuild the buckets
        // using the new capacity, including old entries with colliding keys.
        let added = set.add(make(iface.context(), 40101));
        assert_eq!(lookup(&mut set, iface.context(), 40101), Some(added));
        for (i, h) in handles.iter().enumerate() {
            if i != 3 {
                assert_eq!(
                    lookup(&mut set, iface.context(), 40000 + i as u16),
                    Some(*h)
                );
            }
        }
        assert_eq!(lookup(&mut set, iface.context(), 40100), Some(first));
        // Egress can retire a tuple without going through get_mut.
        set.due_item(first).0.socket = crate::socket::Socket::Tcp(make(iface.context(), 40102));
        assert_eq!(lookup(&mut set, iface.context(), 40100), None);
        assert_eq!(lookup(&mut set, iface.context(), 40102), Some(first));
        // Removal and replacement before the next lookup share one dirty link.
        set.remove(first);
        assert_eq!(set.add(make(iface.context(), 40103)), first);
        assert_eq!(lookup(&mut set, iface.context(), 40102), None);
        assert_eq!(lookup(&mut set, iface.context(), 40103), Some(first));

        // Bulk replacement forces a rebuild, with the oldest slots at
        // the tail. Remove those first, then reuse one before lookup.
        for (_, socket) in set.iter_mut() {
            *socket = crate::socket::Socket::Tcp(make(iface.context(), 40000));
        }
        assert_eq!(lookup(&mut set, iface.context(), 40000), Some(handles[0]));
        for &h in handles[..64].iter().rev() {
            set.remove(h);
        }
        assert_eq!(set.add(make(iface.context(), 40001)), handles[0]);
        assert_eq!(lookup(&mut set, iface.context(), 40000), Some(handles[64]));
        assert_eq!(lookup(&mut set, iface.context(), 40001), Some(handles[0]));
        set.remove(handles[64]);
        assert_eq!(lookup(&mut set, iface.context(), 40000), Some(handles[65]));
    }
}
