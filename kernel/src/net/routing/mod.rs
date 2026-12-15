use crate::driver::net::Iface;
use crate::libs::rwsem::{RwSem, RwSemWriteGuard};
use crate::net::routing::nat::ConnTracker;
use crate::net::routing::nat::DnatPolicy;
use crate::net::routing::nat::FiveTuple;
use crate::net::routing::nat::NatPktStatus;
use crate::net::routing::nat::NatPolicy;
use crate::net::routing::nat::SnatPolicy;
use crate::process::namespace::net_namespace::NetNamespace;
use crate::process::namespace::net_namespace::INIT_NET_NAMESPACE;
use alloc::string::String;
use alloc::sync::{Arc, Weak};
use alloc::vec::Vec;
use core::sync::atomic::{AtomicBool, Ordering};
use smoltcp::wire::{EthernetFrame, IpAddress, IpCidr, Ipv4Packet, Ipv6Address};
use system_error::SystemError;

mod nat;
pub mod uapi;

/// 路由决策结果
#[derive(Debug)]
pub struct RouteDecision {
    /// 出接口
    pub interface: Arc<dyn Iface>,
    /// 下一跳地址（先写在这里
    pub next_hop: IpAddress,
}

#[derive(Debug)]
pub enum IngressRouteDecision {
    Local(Arc<dyn Iface>),
    Broadcast(Arc<dyn Iface>),
    Forward(RouteDecision),
}

#[derive(Debug)]
pub struct Router {
    /// Authoritative Linux-visible route state for this network namespace.
    pub(in crate::net) fib: RwSem<crate::net::route::FibTable>,
    pub(self) nat_tracker: Arc<ConnTracker>,
    pub ns: RwSem<Weak<NetNamespace>>,
    /// Execution mode for namespace-routed output. It is derived from the committed FIB
    /// at rest and forced on while a writer publishes the FIB's per-interface
    /// smoltcp projections, making the complete control-plane transaction the
    /// only observable generation.
    authoritative_output: AtomicBool,
    ipv6_reject_deadline_us: crate::libs::spinlock::SpinLock<i64>,
    pub(crate) pmtu: crate::libs::spinlock::SpinLock<crate::net::route::pmtu::PmtuCache>,
}

/// Write access to the namespace FIB.
///
/// The execution mode is forced before any projection changes and derived
/// again from the committed FIB when the guard is dropped. Keeping both sides
/// of that publication protocol in the guard prevents individual writers from
/// having to remember a separate generation handoff.
pub(in crate::net) struct RouterFibWriteGuard<'a> {
    fib: RwSemWriteGuard<'a, crate::net::route::FibTable>,
    authoritative_output: &'a AtomicBool,
    invalidate_pmtu: bool,
    pmtu: &'a crate::libs::spinlock::SpinLock<crate::net::route::pmtu::PmtuCache>,
}

impl RouterFibWriteGuard<'_> {
    /// An edit that failed before publishing must keep existing exceptions.
    pub(in crate::net) fn keep_pmtu(&mut self) {
        self.invalidate_pmtu = false;
    }
}

impl core::ops::Deref for RouterFibWriteGuard<'_> {
    type Target = crate::net::route::FibTable;

    fn deref(&self) -> &Self::Target {
        &self.fib
    }
}

impl core::ops::DerefMut for RouterFibWriteGuard<'_> {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.fib
    }
}

impl Drop for RouterFibWriteGuard<'_> {
    fn drop(&mut self) {
        // Publication invalidates route exceptions, including device/address
        // changes which retain the same prefix or reuse an interface index.
        if self.invalidate_pmtu {
            self.pmtu.lock().invalidate();
        }
        self.authoritative_output
            .store(self.fib.requires_authoritative_output(), Ordering::Release);
    }
}

impl Router {
    pub fn new(_name: String) -> Arc<Self> {
        Arc::new(Self {
            fib: RwSem::new(crate::net::route::FibTable::default()),
            nat_tracker: Arc::new(ConnTracker::default()),
            ns: RwSem::new(Weak::default()),
            authoritative_output: AtomicBool::new(false),
            ipv6_reject_deadline_us: crate::libs::spinlock::SpinLock::new(0),
            pmtu: crate::libs::spinlock::SpinLock::new(
                crate::net::route::pmtu::PmtuCache::default(),
            ),
        })
    }

    /// 创建一个空的Router实例，主要用于初始化网络命名空间时使用
    /// 注意： 这个Router实例不会启动轮询线程
    pub fn new_empty() -> Arc<Self> {
        Arc::new(Self {
            fib: RwSem::new(crate::net::route::FibTable::default()),
            ns: RwSem::new(Weak::default()),
            nat_tracker: Arc::new(ConnTracker::default()),
            authoritative_output: AtomicBool::new(false),
            ipv6_reject_deadline_us: crate::libs::spinlock::SpinLock::new(0),
            pmtu: crate::libs::spinlock::SpinLock::new(
                crate::net::route::pmtu::PmtuCache::default(),
            ),
        })
    }

    pub(in crate::net) fn fib_write(&self) -> RouterFibWriteGuard<'_> {
        let fib = self.fib.write();
        // The existing execution-mode handoff is also the projection
        // publication gate. A poller that observes it takes the FIB read lock;
        // a poller that raced the store rechecks after locking smoltcp and
        // restarts. Consequently no data-plane reader can enter between two
        // per-interface projection updates. Drop restores the mode derived
        // from the newly committed FIB before releasing the write lock.
        self.authoritative_output.store(true, Ordering::Release);
        RouterFibWriteGuard {
            fib,
            authoritative_output: &self.authoritative_output,
            invalidate_pmtu: true,
            pmtu: &self.pmtu,
        }
    }

    pub(crate) fn requires_authoritative_output(&self) -> bool {
        self.authoritative_output.load(Ordering::Acquire)
    }

    /// Bound route-generated ICMPv6 errors per namespace. The virtual
    /// deadline allows a burst of 50 and replenishes one slot per millisecond.
    pub(in crate::net) fn admit_ipv6_reject_reply(&self) -> bool {
        const INTERVAL_US: i64 = 1_000;
        const BURST: i64 = 50;
        let now = crate::time::Instant::now().total_micros();
        let mut deadline = self.ipv6_reject_deadline_us.lock();
        if *deadline > now + (BURST - 1) * INTERVAL_US {
            return false;
        }
        *deadline = (*deadline).max(now) + INTERVAL_US;
        true
    }

    pub fn lookup_ingress_route(
        &self,
        dest_ip: IpAddress,
        ingress_oif: u32,
        source: Option<Ipv6Address>,
    ) -> Option<IngressRouteDecision> {
        let netns = self.ns.read().upgrade()?;
        let decision = crate::net::route::lookup_ingress(&netns, dest_ip, ingress_oif, source)?;
        let interface = netns.device_list().get(&(decision.oif as usize)).cloned()?;
        match decision.matched.kind {
            crate::net::route::RTN_LOCAL => Some(IngressRouteDecision::Local(interface)),
            crate::net::route::RTN_BROADCAST => Some(IngressRouteDecision::Broadcast(interface)),
            crate::net::route::RTN_UNICAST
                if interface
                    .flags()
                    .contains(crate::driver::net::types::InterfaceFlags::UP) =>
            {
                Some(IngressRouteDecision::Forward(RouteDecision {
                    interface,
                    next_hop: decision.next_hop,
                }))
            }
            _ => None,
        }
    }

    pub fn nat_tracker(&self) -> Arc<ConnTracker> {
        self.nat_tracker.clone()
    }
}

/// 获取初始化网络命名空间下的路由表
pub fn init_netns_router() -> Arc<Router> {
    INIT_NET_NAMESPACE.router().clone()
}

/// 可供路由设备应该实现的 trait
pub trait RouterEnableDevice: Iface {
    /// # 网卡处理可路由的包
    /// ## 参数
    /// - `packet`: 需要处理的以太网帧
    /// ## 返回值
    /// - `Ok(())`: 通过路由处理成功
    /// - `Err(None)`: 忽略非IPv4包或没有路由到达的包，告诉外界没有经过处理，应该交由网卡进行默认处理
    /// - `Err(Some(SystemError))`: 处理失败，可能是包格式错误或其他系统错误
    fn handle_routable_packet(
        &self,
        ether_frame: &EthernetFrame<&[u8]>,
    ) -> Result<(), Option<SystemError>> {
        match ether_frame.ethertype() {
            smoltcp::wire::EthernetProtocol::Ipv4 => {
                // 获取IPv4包的可变引用
                let mut payload_mut = ether_frame.payload().to_vec();
                let mut ipv4_packet_mut =
                    Ipv4Packet::new_checked(&mut payload_mut).map_err(|e| {
                        log::warn!("Invalid IPv4 packet: {:?}", e);
                        Some(SystemError::EINVAL)
                    })?;

                let maybe_tuple = FiveTuple::extract_from_ipv4_packet(
                    &Ipv4Packet::new_checked(ether_frame.payload()).unwrap(),
                );

                // === PRE-ROUTING HOOK ===

                let pkt_status = self.pre_routing_hook(&maybe_tuple, &mut ipv4_packet_mut);
                ipv4_packet_mut.fill_checksum();

                // === PRE-ROUTING HOOK END ===

                let dst_ip = ipv4_packet_mut.dst_addr();

                // Classify through the namespace built-in rule chain, just
                // like Linux ingress routing. Local destinations must never
                // re-enter the forwarding path.
                let router = self.netns_router();

                let decision =
                    match router.lookup_ingress_route(dst_ip.into(), self.nic_id() as u32, None) {
                        Some(d) => d,
                        None => {
                            log::warn!("No route to {}", dst_ip);
                            return Err(None);
                        }
                    };

                drop(router);

                let decision = match decision {
                    IngressRouteDecision::Local(interface) => {
                        if interface.nic_id() == self.nic_id() {
                            return Err(None);
                        }
                        interface
                            .inject_local_ip_packet(
                                self.nic_id() as u32,
                                ether_frame.src_addr(),
                                ipv4_packet_mut.as_ref(),
                                false,
                                crate::driver::net::LocalPacketOrigin::LinkIngressPending,
                            )
                            .map_err(Some)?;
                        return Ok(());
                    }
                    IngressRouteDecision::Broadcast(interface) => {
                        if interface.nic_id() == self.nic_id() {
                            return Err(None);
                        }
                        interface
                            .inject_local_ip_packet(
                                self.nic_id() as u32,
                                ether_frame.src_addr(),
                                ipv4_packet_mut.as_ref(),
                                true,
                                crate::driver::net::LocalPacketOrigin::LinkIngressPending,
                            )
                            .map_err(Some)?;
                        return Ok(());
                    }
                    IngressRouteDecision::Forward(decision) => decision,
                };

                // TTL is consumed only by forwarding, never by local input.
                if ipv4_packet_mut.hop_limit() <= 1 {
                    log::warn!("TTL exceeded for packet to {}", dst_ip);
                    return Err(Some(SystemError::EINVAL));
                }

                // === POST-ROUTING HOOK ===

                self.post_routing_hook(&maybe_tuple, &mut ipv4_packet_mut, &pkt_status);
                ipv4_packet_mut.fill_checksum();

                // === POST-ROUTING HOOK END ===

                // 检查是否是从同一个接口进来又要从同一个接口出去（避免回路）
                if self.iface_name() == decision.interface.iface_name() {
                    log::info!(
                        "Ignoring packet loop from {} to {}",
                        self.iface_name(),
                        dst_ip
                    );
                    return Err(None);
                }

                // 创建修改后的IP包（递减TTL）
                sub_ttl_ipv4(&mut ipv4_packet_mut);
                ipv4_packet_mut.fill_checksum();

                // 交给出接口进行发送
                let next_hop = &decision.next_hop;
                decision
                    .interface
                    .route_and_send_or_queue(next_hop, ipv4_packet_mut.as_ref())
                    .map_err(Some)?;

                // log::info!("Routed packet from {} to {} ", self.iface_name(), dst_ip);
                Ok(())
            }
            smoltcp::wire::EthernetProtocol::Arp => {
                // 忽略ARP包
                // log::info!(
                //     "Ignoring non-IPv4 packet on interface {}",
                //     self.iface_name()
                // );
                Err(None)
            }
            smoltcp::wire::EthernetProtocol::Ipv6 => {
                let packet = smoltcp::wire::Ipv6Packet::new_checked(ether_frame.payload())
                    .map_err(|_| Some(SystemError::EINVAL))?;
                let repr = smoltcp::wire::Ipv6Repr::parse(&packet)
                    .map_err(|_| Some(SystemError::EINVAL))?;
                // Scoped destinations and neighbor discovery belong to the
                // physical receiving interface, not the address owner. In
                // particular a unicast NA must update that interface's cache.
                if repr.dst_addr.is_multicast()
                    || repr.dst_addr.is_unicast_link_local()
                    || repr.dst_addr.is_loopback()
                    || repr.dst_addr.is_unspecified()
                    || ipv6_is_neighbor_discovery(&packet).map_err(Some)?
                {
                    return Err(None);
                }
                let Some(IngressRouteDecision::Local(interface)) =
                    self.netns_router().lookup_ingress_route(
                        repr.dst_addr.into(),
                        self.nic_id() as u32,
                        Some(repr.src_addr),
                    )
                else {
                    // This path implements host delivery only, not IPv6
                    // forwarding. Let the physical stack reject other input.
                    return Err(None);
                };
                if interface.nic_id() == self.nic_id() {
                    return Err(None);
                }
                interface
                    .inject_local_ip_packet(
                        self.nic_id() as u32,
                        ether_frame.src_addr(),
                        &ether_frame.payload()[..40 + repr.payload_len],
                        false,
                        crate::driver::net::LocalPacketOrigin::LinkIngressPending,
                    )
                    .map_err(Some)
            }
            _ => {
                log::warn!(
                    "Unknown ethertype {:?}, ignoring packet",
                    ether_frame.ethertype()
                );
                Err(None)
            }
        }
    }

    fn pre_routing_hook(
        &self,
        tuple: &Option<FiveTuple>,
        ipv4_packet_mut: &mut Ipv4Packet<&mut Vec<u8>>,
    ) -> NatPktStatus {
        let Some(tuple) = tuple else {
            return NatPktStatus::Untouched;
        };

        let tracker = self.netns_router().nat_tracker();

        if let Some((new_dst_ip, new_dst_port)) = tracker.snat.lock().process_return_traffic(tuple)
        {
            // log::info!(
            //     "Reverse SNAT: Translating {}:{} to {}:{}",
            //     tuple.src_addr,
            //     tuple.src_port,
            //     new_dst_ip,
            //     new_dst_port
            // );

            SnatPolicy::update_dst(
                tuple.src_addr,
                new_dst_ip,
                new_dst_port,
                tuple.protocol,
                ipv4_packet_mut,
            );

            let new_tuple = FiveTuple {
                dst_addr: new_dst_ip,
                dst_port: new_dst_port,
                src_addr: tuple.src_addr,
                src_port: tuple.src_port,
                protocol: tuple.protocol,
            };

            return NatPktStatus::ReverseSnat(new_tuple);
        }

        let mut dnat_guard = tracker.dnat.lock();
        if let Some((new_dst_ip, new_dst_port)) = dnat_guard.process_new_connection(tuple) {
            // log::info!(
            //     "DNAT: Translating {}:{} to {}:{}",
            //     tuple.dst_addr,
            //     tuple.dst_port,
            //     new_dst_ip,
            //     new_dst_port
            // );

            DnatPolicy::update_dst(
                tuple.src_addr,
                new_dst_ip,
                new_dst_port,
                tuple.protocol,
                ipv4_packet_mut,
            );

            let new_tuple = FiveTuple {
                dst_addr: new_dst_ip,
                dst_port: new_dst_port,
                src_addr: tuple.src_addr,
                src_port: tuple.src_port,
                protocol: tuple.protocol,
            };

            return NatPktStatus::NewDnat(new_tuple);
        }

        return NatPktStatus::Untouched;
    }

    fn post_routing_hook(
        &self,
        tuple: &Option<FiveTuple>,
        ipv4_packet_mut: &mut Ipv4Packet<&mut Vec<u8>>,
        pkt_status: &NatPktStatus,
    ) {
        let tuple = match pkt_status {
            NatPktStatus::ReverseSnat(t) => t,
            NatPktStatus::NewDnat(t) => t,
            NatPktStatus::Untouched => {
                let Some(tuple) = tuple else {
                    return;
                };
                tuple
            }
        };

        let tracker = self.netns_router().nat_tracker();

        if let Some((new_src_ip, new_src_port)) = tracker.dnat.lock().process_return_traffic(tuple)
        {
            // log::info!(
            //     "Reverse DNAT: Translating src {}:{} -> {}:{}",
            //     tuple.src_addr,
            //     tuple.src_port,
            //     new_src_ip,
            //     new_src_port
            // );

            DnatPolicy::update_src(
                tuple.dst_addr,
                new_src_ip,
                new_src_port,
                tuple.protocol,
                ipv4_packet_mut,
            );

            return;
        }

        let mut snat_guard = tracker.snat.lock();
        if let Some((new_src_ip, new_src_port)) = snat_guard.process_new_connection(tuple) {
            // log::info!(
            //     "SNAT: Translating {}:{} -> {}:{}",
            //     tuple.src_addr,
            //     tuple.src_port,
            //     new_src_ip,
            //     new_src_port
            // );

            //TODO 应该加一个判断snat，可以支持直接改成出口接口的ip
            // // 修改源IP地址
            SnatPolicy::update_src(
                tuple.dst_addr,
                new_src_ip,
                new_src_port,
                tuple.protocol,
                ipv4_packet_mut,
            );

            return;
        }
    }

    /// 检查IP地址是否是当前接口的IP
    /// todo 这里实现有误，不应该判断是否当前接口的IP，而是应该判断是否是当前网络命名空间的IP
    fn netns_router(&self) -> Arc<Router> {
        self.net_namespace()
            .map_or_else(init_netns_router, |ns| ns.router().clone())
    }
}

/// Recognize the IPv6 formats accepted by smoltcp without bypassing its
/// validation of NDP checksums, hop limit, or options. Hop-by-hop is the only
/// extension header currently dispatched by that stack.
fn ipv6_is_neighbor_discovery(
    packet: &smoltcp::wire::Ipv6Packet<&[u8]>,
) -> Result<bool, SystemError> {
    use smoltcp::wire::{IpProtocol, Ipv6ExtHeader};
    let mut protocol = packet.next_header();
    let mut payload = packet.payload();
    if protocol == IpProtocol::HopByHop {
        let header = Ipv6ExtHeader::new_checked(payload).map_err(|_| SystemError::EINVAL)?;
        protocol = header.next_header();
        let header_len = (usize::from(header.header_len()) + 1) * 8;
        payload = payload.get(header_len..).ok_or(SystemError::EINVAL)?;
    }
    Ok(protocol == IpProtocol::Icmpv6
        && payload
            .first()
            .is_some_and(|kind| (133..=137).contains(kind)))
}

#[cfg(test)]
mod ipv6_input_tests {
    use super::ipv6_is_neighbor_discovery;
    use smoltcp::wire::Ipv6Packet;

    #[test]
    fn neighbor_discovery_is_recognized_with_supported_extension_header() {
        // The physical smoltcp interface still validates ICMPv6 and checksum.
        let mut bytes = [0u8; 56];
        bytes[0] = 0x60;
        bytes[4..6].copy_from_slice(&16u16.to_be_bytes());
        bytes[6] = 0; // Hop-by-hop.
        bytes[40] = 58; // ICMPv6 follows the 8-byte extension.
        bytes[48] = 136; // A unicast NA is still link-scoped protocol traffic.
        assert!(ipv6_is_neighbor_discovery(&Ipv6Packet::new_checked(&bytes[..]).unwrap()).unwrap());
        bytes[48] = 129; // Ordinary echo replies must remain routable.
        assert!(
            !ipv6_is_neighbor_discovery(&Ipv6Packet::new_checked(&bytes[..]).unwrap()).unwrap()
        );
        bytes[6] = 58;
        bytes[40] = 135; // Direct NS, no extension.
        assert!(ipv6_is_neighbor_discovery(&Ipv6Packet::new_checked(&bytes[..]).unwrap()).unwrap());
        bytes[6] = 0;
        bytes[41] = 2; // Truncated extension cannot be indexed unchecked.
        assert!(ipv6_is_neighbor_discovery(&Ipv6Packet::new_checked(&bytes[..]).unwrap()).is_err());
    }
}

fn sub_ttl_ipv4(ipv4_packet: &mut Ipv4Packet<&mut Vec<u8>>) {
    let new_ttl = ipv4_packet.hop_limit().saturating_sub(1);
    ipv4_packet.set_hop_limit(new_ttl);
}

/// # 每一个`RouterEnableDevice`应该有的公共数据，包含
/// - 当前接口的arp_table，记录邻居（//todo：将网卡的发送以及处理逻辑从smoltcp中移动出来，目前只是简单为veth实现这个，因为可以直接查到对端的mac地址）
#[derive(Debug)]
pub struct RouterEnableDeviceCommon {
    /// 当前接口的邻居缓存
    // pub arp_table: RwLock<BTreeMap<IpAddress, EthernetAddress>>,
    /// 当前接口的IP地址列表（因为如果直接通过smoltcp获取ip的话可能导致死锁，因此则这里维护一份）
    pub ip_addrs: RwSem<Vec<IpCidr>>,
}

impl Default for RouterEnableDeviceCommon {
    fn default() -> Self {
        Self {
            // arp_table: RwLock::new(BTreeMap::new()),
            ip_addrs: RwSem::new(Vec::new()),
        }
    }
}
