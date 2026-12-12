use crate::{
    arch::rand::rand,
    driver::{
        base::{
            class::Class,
            device::{self, bus::Bus, driver::Driver, DeviceCommonData, DeviceType, IdTable},
            kobject::{KObjType, KObject, KObjectCommonData, KObjectState, LockedKObjectState},
            kset::KSet,
        },
        net::{
            napi::{napi_schedule, NapiStruct},
            register_netdevice,
            types::{InterfaceFlags, InterfaceType},
            veth::VethInterface,
            Iface, IfaceCommon, IfacePollScope, MtuBounds, NetDeivceState, NetDeviceCommonData,
            Operstate,
        },
    },
    filesystem::kernfs::KernFSInode,
    init::initcall::INITCALL_DEVICE,
    libs::{
        rwlock::RwLock,
        rwsem::{RwSemReadGuard, RwSemWriteGuard},
        spinlock::{SpinLock, SpinLockGuard},
    },
    net::generate_iface_id,
    process::namespace::net_namespace::{NetNamespace, INIT_NET_NAMESPACE},
    time::Instant,
};
use alloc::string::ToString;
use alloc::sync::Weak;
use alloc::{collections::VecDeque, string::String, sync::Arc, vec::Vec};
use core::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use hashbrown::HashMap;
use smoltcp::{
    phy::{self, DeviceCapabilities, RxToken},
    wire::{EthernetAddress, EthernetFrame, HardwareAddress, IpAddress, IpCidr},
};
use system_error::SystemError;
use unified_init::macros::unified_init;

mod forwarding;
mod iface;
mod ip;
pub(super) mod sysfs;

pub use self::forwarding::{Bridge, BridgePort, BridgePortId};
use self::forwarding::{BridgeEgress, BRIDGE_MAX_LOCAL_FRAMES, BRIDGE_MTU};
pub use self::iface::BridgeIface;
pub(super) use self::ip::BridgeDnat;

#[derive(Debug)]
pub struct BridgeDriver {
    pub inner: SpinLock<Bridge>,
    pub netns: RwLock<Weak<NetNamespace>>,
    local_iface: SpinLock<Weak<BridgeIface>>,
    local_rx_queue: SpinLock<crate::libs::prepared_queue::Queue<super::PacketBuffer>>,
    active: AtomicBool,
    mtu_set_by_user: AtomicBool,
    in_flight: AtomicUsize,
    self_ref: Weak<BridgeDriver>,
    next_port_id: AtomicUsize,
    ingress_generation: AtomicUsize,
}

impl BridgeDriver {
    pub fn new(name: &str) -> Arc<Self> {
        Arc::new_cyclic(|self_ref| BridgeDriver {
            inner: SpinLock::new(Bridge::new(name)),
            netns: RwLock::new(Weak::new()),
            local_iface: SpinLock::new(Weak::new()),
            local_rx_queue: SpinLock::new(crate::libs::prepared_queue::Queue::new()),
            active: AtomicBool::new(true),
            mtu_set_by_user: AtomicBool::new(false),
            in_flight: AtomicUsize::new(0),
            self_ref: self_ref.clone(),
            next_port_id: AtomicUsize::new(0),
            ingress_generation: AtomicUsize::new(0),
        })
    }

    fn next_port_id(&self) -> BridgePortId {
        self.next_port_id
            .fetch_add(1, core::sync::atomic::Ordering::Relaxed)
    }

    pub(crate) fn mtu_set_by_user(&self) -> bool {
        self.mtu_set_by_user.load(Ordering::Acquire)
    }

    pub(crate) fn mark_mtu_set_by_user(&self) {
        self.mtu_set_by_user.store(true, Ordering::Release);
    }

    pub fn add_device(&self, device: Arc<dyn BridgeEnableDevice>) {
        self.try_add_device(device)
            .expect("fixture bridge port must be valid");
    }

    fn try_add_device(&self, device: Arc<dyn BridgeEnableDevice>) -> Result<(), SystemError> {
        if let Some(netns) = self.netns() {
            let port_netns = device.net_namespace().ok_or(SystemError::ENODEV)?;
            if !Arc::ptr_eq(&netns, &port_netns) {
                return Err(SystemError::EINVAL);
            }
        }
        if device.common_bridge_data().is_some() {
            return Err(SystemError::EBUSY);
        }
        let port = BridgePort::try_new(
            self.next_port_id(),
            device.clone(),
            &self.self_ref.upgrade().unwrap(),
        )?;
        self.inner.lock().reserve_port()?;
        device.enable_bridge_receive()?;
        self.inner.lock().add_port(port.clone());
        device.set_common_bridge_data(&port);
        self.update_carrier_from_ports();
        Ok(())
    }

    pub fn remove_device(&self, device: Arc<dyn BridgeEnableDevice>) {
        self.try_remove_device(device)
            .expect("fixture bridge port must be attached");
    }

    fn try_remove_device(&self, device: Arc<dyn BridgeEnableDevice>) -> Result<(), SystemError> {
        let data = device.common_bridge_data().ok_or(SystemError::EINVAL)?;
        let owner = data
            .bridge_driver_ref
            .upgrade()
            .ok_or(SystemError::ENODEV)?;
        if !core::ptr::eq(self, owner.as_ref()) {
            return Err(SystemError::EINVAL);
        }
        let port = self
            .inner
            .lock()
            .remove_port(data.id)
            .ok_or(SystemError::ENODEV)?;
        // Never wait while holding the bridge/FDB lock: veth classification
        // enters this lock while its own ingress barrier is held.
        port.wait_idle();
        device.clear_common_bridge_data(data.id);
        device.disable_bridge_receive();
        self.update_carrier_from_ports();
        Ok(())
    }

    fn commit_remove_devices(&self, devices: Vec<(BridgePortId, Arc<dyn BridgeEnableDevice>)>) {
        for (port_id, device) in devices {
            // RTNL kept this prevalidated port membership unchanged.
            let port = self
                .inner
                .lock()
                .remove_port(port_id)
                .expect("prepared bridge port must still exist");
            port.wait_idle();
            device.clear_common_bridge_data(port_id);
            device.disable_bridge_receive();
        }
        self.update_carrier_from_ports();
    }

    pub(crate) fn update_carrier_from_ports(&self) {
        self.update_carrier(false);
    }

    fn update_carrier_on_admin_change(&self) {
        self.update_carrier(true);
    }

    fn update_carrier(&self, preserve_empty: bool) {
        let mut bridge = self.inner.lock();
        // A down or carrier-less port must not keep a learned unicast entry:
        // otherwise the lookup targets that port and the frame is discarded
        // instead of being flooded to a host that moved elsewhere.
        bridge.forget_inactive_ports();
        // An administrative transition with no ports retains the carrier
        // bit. Adding/removing a port or changing the MAC recalculates it,
        // including when the last port has just been removed.
        let port_carrier = (!(preserve_empty && bridge.ports.is_empty())).then(|| {
            self.active.load(Ordering::Acquire)
                && bridge.ports.values().any(BridgePort::can_forward)
        });
        drop(bridge);
        if let Some(local) = self.local_iface() {
            local.publish_carrier(port_carrier);
        }
    }

    pub(crate) fn port_mac_changed(
        &self,
        port_id: BridgePortId,
        old: EthernetAddress,
        new: EthernetAddress,
    ) {
        let mut bridge = self.inner.lock();
        if bridge.ports.contains_key(&port_id) {
            if let Some(count) = bridge.port_local_macs.get_mut(&old) {
                *count -= 1;
                if *count == 0 {
                    bridge.port_local_macs.remove(&old);
                }
            }
            *bridge.port_local_macs.entry(new).or_insert(0) += 1;
            bridge.forget_macs(old, new);
        }
    }

    pub fn handle_frame(&self, ingress_port_id: BridgePortId, frame: &[u8]) {
        let Some(_activity) = self.enter_data_path() else {
            return;
        };
        if self.handle_ip_frame(ingress_port_id, frame, None, None) {
            return;
        }
        let mut bridge = self.inner.lock();
        let ingress = bridge.ports.get(&ingress_port_id).cloned();
        let Some(_ingress_activity) = ingress.as_ref().and_then(BridgePort::enter) else {
            return;
        };
        let decision = bridge.select_egress(ingress_port_id, frame);
        drop(bridge);
        let Ok(decision) = decision else {
            return;
        };
        if decision.local {
            self.enqueue_local(frame, decision.local_stack_dst);
        }
        self.transmit_egress(decision.egress, frame);
    }

    fn transmit_egress(&self, egress: BridgeEgress, frame: &[u8]) {
        match egress {
            BridgeEgress::None => {}
            BridgeEgress::One(port) => port.transmit(frame),
            BridgeEgress::Flood(ports) => {
                for port in &ports {
                    port.transmit(frame);
                }
            }
        }
    }

    fn enqueue_local(&self, frame: &[u8], local_stack_dst: Option<EthernetAddress>) {
        let Some(local) = self.local_iface() else {
            return;
        };
        // Like Linux bridge local delivery, account the packet after the
        // Ethernet header, before attempting to queue it to the host stack.
        local.common().record_rx(frame.len().saturating_sub(14));
        let local_iface: Arc<dyn Iface> = local.clone();
        let packet_type = if local_stack_dst.is_some() {
            crate::net::socket::packet::PacketType::Host
        } else {
            crate::net::socket::packet::classify_packet(frame, &local_iface)
        };
        // AF_PACKET observes the original Ethernet header. Only the private
        // smoltcp input copy needs the bridge MAC to pass its L2 admission
        // check for a local FDB entry owned by a port.
        crate::net::socket::packet::deliver_to_packet_sockets(&local_iface, frame, packet_type);
        let Ok(mut owned) = super::PacketBuffer::try_from_slice(frame) else {
            local.common().record_rx_drop();
            return;
        };
        if let Some(dst) = local_stack_dst {
            owned[..6].copy_from_slice(dst.as_bytes());
        }
        let Ok(node) = crate::libs::prepared_queue::Node::try_new(owned) else {
            local.common().record_rx_drop();
            return;
        };
        let mut queue = self.local_rx_queue.lock();
        if queue.len() >= BRIDGE_MAX_LOCAL_FRAMES {
            local.common().record_rx_drop();
            return;
        }
        queue.push_node(node);
        drop(queue);
        if let Some(napi) = local.napi_struct() {
            napi_schedule(napi);
        }
    }

    fn local_transmit(&self, frame: &[u8]) -> Result<(), SystemError> {
        let _activity = self.enter_data_path().ok_or(SystemError::ENETDOWN)?;
        let vlan_header = frame.len() >= 18
            && matches!(u16::from_be_bytes([frame[12], frame[13]]), 0x8100 | 0x88a8);
        let max_frame = self
            .local_iface()
            .map(|iface| iface.mtu() + 14)
            .unwrap_or(BRIDGE_MTU + 14)
            + if vlan_header { 4 } else { 0 };
        if frame.len() > max_frame {
            return Err(SystemError::EMSGSIZE);
        }
        let frame = EthernetFrame::new_checked(frame).map_err(|_| SystemError::EINVAL)?;
        let iface = self.local_iface().map(|iface| iface as Arc<dyn Iface>);
        if let Some(iface) = &iface {
            crate::net::socket::packet::deliver_to_packet_sockets(
                iface,
                frame.as_ref(),
                crate::net::socket::packet::PacketType::Outgoing,
            );
        }
        let dst = frame.dst_addr();
        let egress = {
            let mut bridge = self.inner.lock();
            bridge.sweep_if_due();
            if bridge.local_mac == Some(dst) || bridge.port_local_macs.contains_key(&dst) {
                BridgeEgress::None
            } else if dst.is_broadcast() || dst.as_bytes()[0] & 1 != 0 {
                bridge.flood_ports(None)?
            } else if let Some(entry) = bridge.mac_table.get(&dst) {
                bridge
                    .ports
                    .get(&entry.port_id)
                    .cloned()
                    .map_or(BridgeEgress::None, BridgeEgress::One)
            } else {
                bridge.flood_ports(None)?
            }
        };
        if let Some(iface) = iface {
            iface.common().record_tx(frame.as_ref().len());
        }
        self.transmit_egress(egress, frame.as_ref());
        Ok(())
    }

    pub fn local_iface(&self) -> Option<Arc<BridgeIface>> {
        self.local_iface.lock().upgrade()
    }

    fn enter_data_path(&self) -> Option<BridgeActivity<'_>> {
        self.in_flight.fetch_add(1, Ordering::SeqCst);
        if !self.active.load(Ordering::SeqCst) {
            self.in_flight.fetch_sub(1, Ordering::SeqCst);
            return None;
        }
        Some(BridgeActivity { bridge: self })
    }

    fn wait_idle(&self) {
        while self.in_flight.load(Ordering::SeqCst) != 0 {
            crate::sched::sched_yield();
        }
    }

    pub fn detach_all_ports(&self) -> Result<(), SystemError> {
        loop {
            let next = self
                .inner
                .lock()
                .ports
                .values()
                .next()
                .map(|port| port.bridge_enable.clone());
            let Some(device) = next else {
                return Ok(());
            };
            self.try_remove_device(device)?;
        }
    }

    pub fn name(&self) -> String {
        self.inner.lock().name().to_string()
    }

    pub fn set_netns(&self, netns: &Arc<NetNamespace>) {
        *self.netns.write() = Arc::downgrade(netns);
    }

    pub fn clear_netns(&self) {
        *self.netns.write() = Weak::new();
    }

    pub fn netns(&self) -> Option<Arc<NetNamespace>> {
        self.netns.read().upgrade()
    }
}

struct BridgeActivity<'a> {
    bridge: &'a BridgeDriver,
}

impl Drop for BridgeActivity<'_> {
    fn drop(&mut self) {
        self.bridge.in_flight.fetch_sub(1, Ordering::SeqCst);
    }
}

/// 可供桥接设备应该实现的 trait
pub trait BridgeEnableDevice: Iface {
    fn bridge_ingress_generation(&self) -> u64;
    /// 接收来自桥的数据帧
    fn receive_from_bridge(&self, frame: &[u8]);

    /// Required hardware reception is configured before member publication.
    fn enable_bridge_receive(&self) -> Result<(), SystemError> {
        Ok(())
    }

    /// The port has already stopped forwarding when this is called.
    fn disable_bridge_receive(&self) {}

    fn set_common_bridge_data(&self, port: &BridgePort) {
        self.bridge_port_state()
            .expect("bridge device owns port state")
            .set(port);
    }

    fn common_bridge_data(&self) -> Option<BridgeCommonData> {
        self.bridge_port_state()?.data()
    }

    fn clear_common_bridge_data(&self, bridge_id: BridgePortId) {
        self.bridge_port_state()
            .expect("bridge device owns port state")
            .clear(bridge_id);
    }
}

/// An Ethernet device's bridge membership and its sysfs projection.
#[derive(Debug)]
pub struct BridgePortState {
    inner: SpinLock<BridgePortStateInner>,
}

#[derive(Debug, Default)]
struct BridgePortStateInner {
    data: Option<BridgeCommonData>,
    generation: u64,
    sysfs: Option<sysfs::BridgePortSysfs>,
}

impl BridgePortState {
    pub(super) fn new() -> Self {
        Self {
            inner: SpinLock::new(BridgePortStateInner::default()),
        }
    }

    pub(super) fn data(&self) -> Option<BridgeCommonData> {
        self.inner.lock_irqsave().data.clone()
    }

    pub(super) fn projection(&self) -> Option<sysfs::BridgePortSysfs> {
        self.inner.lock_irqsave().sysfs.clone()
    }

    pub(super) fn ingress_snapshot(&self) -> (u64, Option<BridgeCommonData>) {
        let state = self.inner.lock_irqsave();
        (state.generation, state.data.clone())
    }

    pub(super) fn generation(&self) -> u64 {
        self.inner.lock_irqsave().generation
    }

    pub(super) fn advance_generation(&self) {
        let mut state = self.inner.lock_irqsave();
        state.generation = state.generation.wrapping_add(1);
    }

    fn set(&self, port: &BridgePort) {
        let mut state = self.inner.lock_irqsave();
        state.generation = state.generation.wrapping_add(1);
        state.data = Some(BridgeCommonData {
            id: port.id,
            bridge_driver_ref: port.bridge_driver_ref.clone(),
        });
    }

    fn set_projection(&self, projection: sysfs::BridgePortSysfs) {
        self.inner.lock_irqsave().sysfs = Some(projection);
    }

    fn clear(&self, id: BridgePortId) {
        let mut state = self.inner.lock_irqsave();
        if state.data.as_ref().is_some_and(|data| data.id == id) {
            state.data = None;
            state.generation = state.generation.wrapping_add(1);
            let projection = state.sysfs.take();
            drop(state);
            if let Some(projection) = projection {
                projection.remove();
            }
        }
    }
}

#[derive(Debug, Clone)]
pub struct BridgeCommonData {
    pub id: BridgePortId,
    pub bridge_driver_ref: Weak<BridgeDriver>,
}

impl BridgeCommonData {
    pub(super) fn receive(&self, frame: &[u8]) {
        if let Some(bridge) = self.bridge_driver_ref.upgrade() {
            bridge.handle_frame(self.id, frame);
        }
    }

    pub(crate) fn master(&self) -> Option<Arc<BridgeIface>> {
        self.bridge_driver_ref.upgrade()?.local_iface()
    }

    fn is_forwarding(&self) -> Option<bool> {
        let driver = self.bridge_driver_ref.upgrade()?;
        let bridge = driver.inner.lock();
        let port = bridge.ports.get(&self.id)?;
        Some(driver.active.load(Ordering::Acquire) && port.can_forward())
    }

    /// Return the bridge ifindex and mode for this membership.
    pub(crate) fn hairpin_state(&self) -> Option<(u32, bool)> {
        let driver = self.bridge_driver_ref.upgrade()?;
        let master = driver.local_iface()?;
        let hairpin = driver.inner.lock().ports.get(&self.id)?.hairpin;
        Some((master.nic_id() as u32, hairpin))
    }

    pub(crate) fn set_hairpin(
        &self,
        _rtnl: &crate::net::rtnl::RtnlGuard,
        enabled: bool,
    ) -> Result<(), SystemError> {
        let driver = self
            .bridge_driver_ref
            .upgrade()
            .ok_or(SystemError::EOPNOTSUPP_OR_ENOTSUP)?;
        let mut bridge = driver.inner.lock();
        let port = bridge
            .ports
            .get_mut(&self.id)
            .ok_or(SystemError::EOPNOTSUPP_OR_ENOTSUP)?;
        port.hairpin = enabled;
        Ok(())
    }
}

fn bridge_probe() {
    let (iface1, iface2) = VethInterface::new_pair("veth_a", "veth_b");
    let (iface3, iface4) = VethInterface::new_pair("veth_c", "veth_d");

    let addr1 = IpAddress::v4(200, 0, 0, 1);
    let cidr1 = IpCidr::new(addr1, 24);
    let addr2 = IpAddress::v4(200, 0, 0, 2);
    let cidr2 = IpCidr::new(addr2, 24);

    let addr3 = IpAddress::v4(200, 0, 0, 3);
    let cidr3 = IpCidr::new(addr3, 24);
    let addr4 = IpAddress::v4(200, 0, 0, 4);
    let cidr4 = IpCidr::new(addr4, 24);

    crate::net::address::initialize_address(&(iface1.clone() as Arc<dyn Iface>), cidr1)
        .expect("initialize veth address");
    crate::net::address::initialize_address(&(iface2.clone() as Arc<dyn Iface>), cidr2)
        .expect("initialize veth address");
    crate::net::address::initialize_address(&(iface3.clone() as Arc<dyn Iface>), cidr3)
        .expect("initialize veth address");
    crate::net::address::initialize_address(&(iface4.clone() as Arc<dyn Iface>), cidr4)
        .expect("initialize veth address");

    // iface1.add_direct_route(cidr4, addr2);

    let turn_on = |a: &Arc<VethInterface>| {
        a.set_net_state(NetDeivceState::__LINK_STATE_START);
        a.set_operstate(Operstate::IF_OPER_UP);
        // NET_DEVICES.write_irqsave().insert(a.nic_id(), a.clone());
        register_netdevice(&INIT_NET_NAMESPACE, a.clone())
            .expect("register bridge fixture interface in root netns");
    };

    turn_on(&iface1);
    turn_on(&iface2);
    turn_on(&iface3);
    turn_on(&iface4);

    let bridge = BridgeDriver::new("bridge0");
    bridge.set_netns(&INIT_NET_NAMESPACE);
    INIT_NET_NAMESPACE.insert_bridge(bridge.clone());

    bridge.add_device(iface3);
    bridge.add_device(iface2);

    log::info!("Bridge device created");
}

#[unified_init(INITCALL_DEVICE)]
pub fn bridge_init() -> Result<(), SystemError> {
    if super::net_test_fixtures_enabled() {
        bridge_probe();
    }
    Ok(())
}
