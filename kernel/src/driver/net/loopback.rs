use super::PacketBuffer;
use crate::arch::rand::rand;
use crate::driver::base::class::Class;
use crate::driver::base::device::bus::Bus;
use crate::driver::base::device::driver::Driver;
use crate::driver::base::device::{Device, DeviceCommonData, DeviceType, IdTable};
use crate::driver::base::kobject::{
    KObjType, KObject, KObjectCommonData, KObjectState, LockedKObjectState,
};
use crate::driver::base::kset::KSet;
use crate::driver::net::types::InterfaceFlags;
use crate::driver::net::{napi::napi_schedule, napi::NapiStruct};
use crate::filesystem::kernfs::KernFSInode;
use crate::init::initcall::INITCALL_DEVICE;
use crate::libs::prepared_queue::{Node, Queue};
use crate::libs::rwsem::{RwSemReadGuard, RwSemWriteGuard};
use crate::libs::spinlock::{SpinLock, SpinLockGuard};
use crate::net::LOOPBACK_IFINDEX;
use crate::process::namespace::net_namespace::INIT_NET_NAMESPACE;
use crate::time::Instant;
use alloc::boxed::Box;
use alloc::fmt::Debug;
use alloc::string::{String, ToString};
use alloc::sync::{Arc, Weak};
use smoltcp::wire::HardwareAddress;
use smoltcp::{
    phy::{self},
    wire::{IpAddress, IpCidr},
};
use system_error::SystemError;
use unified_init::macros::unified_init;

use crate::libs::once::Once;

use super::{register_netdevice, NetDeivceState, NetDeviceCommonData, Operstate};

use super::{Iface, IfaceCommon, MtuBounds};

/// Hand an actual loopback transmission to the input queue. The input
/// interface can differ from the interface whose loopback stats are updated.
/// Reassembly and multicast delivery clones use generic injection instead.
pub(super) fn inject_loopback_output(
    target: &dyn Iface,
    loopback: Option<&IfaceCommon>,
    ingress_ifindex: u32,
    ip_packet: &[u8],
    origin: super::LocalPacketOrigin,
    ct_context: Option<crate::net::conntrack::CtPacketContext>,
    mark: u32,
) -> Result<(), SystemError> {
    let result = super::inject_local_ip_packet_with_context_and_mark(
        target,
        ingress_ifindex,
        target.mac(),
        ip_packet,
        false,
        origin,
        ct_context,
        mark,
    );
    if let Some(loopback) = loopback {
        match result {
            Ok(()) => loopback.record_loopback(ip_packet.len()),
            Err(SystemError::ENOBUFS) => loopback.record_rx_drop(),
            Err(_) => {}
        }
    }
    result
}

const DEVICE_NAME: &str = "loopback";
/// Linux's userspace-visible loopback MTU and packet-buffer capacity.
pub(crate) const LOOPBACK_IPV6_CIDR: IpCidr = IpCidr::Ipv6(smoltcp::wire::Ipv6Cidr::new(
    smoltcp::wire::Ipv6Address::LOCALHOST,
    128,
));

const LOOPBACK_MTU: usize = 64 * 1024;
/// IPv4 requires room for its minimum header. smoltcp also uses this lower
/// bound for its shared IPv4/IPv6 MTU, independently of Linux's administrative
/// loopback MTU range.
const LOOPBACK_STACK_MIN_MTU: usize = 68;
/// smoltcp currently shares one MTU across IPv4 and IPv6. Keep its projection
/// within IPv4's 16-bit total-length field while the device retains Linux's
/// 64 KiB administrative MTU and packet-buffer capacity.
const LOOPBACK_STACK_MTU: usize = u16::MAX as usize;

/// ## 环回接收令牌
/// 用于储存lo网卡接收到的数据
pub struct LoopbackRxToken {
    buffer: PacketBuffer,
    driver: LoopbackDriver,
}

impl phy::RxToken for LoopbackRxToken {
    /// ## 实现Rxtoken的consume函数
    /// 接受一个函数 `f`，并在 `self.buffer` 上调用它。
    ///
    /// ## 参数
    /// - mut self ：一个可变的 `LoopbackRxToken` 实例。
    /// - f ：接受一个可变的 u8 切片，并返回类型 `R` 的结果。
    ///
    /// ## 返回值
    /// 返回函数 `f` 在 `self.buffer` 上的调用结果。
    fn consume<R, F>(self, f: F) -> R
    where
        F: FnOnce(&[u8]) -> R,
    {
        if let Some(iface) = self.driver.iface() {
            crate::net::socket::packet::deliver_ip_to_packet_sockets(
                &iface,
                &self.buffer,
                crate::net::socket::packet::PacketType::Loopback,
            );
        }
        f(self.buffer.as_slice())
    }
}

/// ## 环回发送令牌
/// 返回驱动用于操作lo设备
pub struct LoopbackTxToken {
    driver: LoopbackDriver,
    prepared: Option<LoopbackReservation>,
}

impl phy::TxToken for LoopbackTxToken {
    fn prepare_buffer(&mut self, len: usize) -> Result<(), phy::TxEgressError> {
        if self
            .prepared
            .as_ref()
            .is_some_and(|prepared| prepared.bytes == len)
        {
            return Ok(());
        }
        // Publish a replacement only after preparation succeeds. On failure
        // the earlier exact-size reservation remains valid for its old frame.
        let mut prepared = self
            .driver
            .reserve_slot(len)
            .map_err(|_| phy::TxEgressError::Exhausted)?;
        let mut buffer =
            PacketBuffer::try_with_capacity(len).map_err(|_| phy::TxEgressError::Exhausted)?;
        buffer
            .resize(len, 0)
            .map_err(|_| phy::TxEgressError::Exhausted)?;
        *prepared.node.as_mut().unwrap().value_mut() = buffer;
        self.prepared = Some(prepared);
        Ok(())
    }

    fn consume<R, F>(mut self, len: usize, f: F) -> R
    where
        F: FnOnce(&mut [u8]) -> R,
    {
        let mut prepared = self
            .prepared
            .take()
            .expect("loopback TX requires exact preparation");
        assert_eq!(prepared.bytes, len);
        let buffer = prepared.node.as_mut().unwrap().value_mut();
        let result = f(buffer.as_mut_slice());
        if let Some(iface) = self.driver.iface() {
            crate::net::socket::packet::deliver_ip_to_packet_sockets(
                &iface,
                buffer,
                crate::net::socket::packet::PacketType::Outgoing,
            );
        }
        let _ = prepared.commit();
        result
    }
}

const LOOPBACK_QUEUE_FRAMES: usize = 1024;
const LOOPBACK_QUEUE_BYTES: usize = 4 * 1024 * 1024;

#[derive(Default)]
pub struct Loopback {
    queue: Queue<PacketBuffer>,
    queued_bytes: usize,
    reserved_frames: usize,
    reserved_bytes: usize,
}

impl Loopback {
    fn loopback_receive(&mut self) -> Option<PacketBuffer> {
        let node = self.queue.pop_node()?;
        self.queued_bytes -= node.value().capacity();
        Some(node.into_value())
    }
}

struct LoopbackReservation {
    driver: LoopbackDriver,
    node: Option<Box<Node<PacketBuffer>>>,
    bytes: usize,
}

impl LoopbackReservation {
    fn commit(mut self) -> Result<(), SystemError> {
        // An MTU change invalidates emission but never its prepared resources.
        self.driver
            .validate_frame_len(self.node.as_ref().unwrap().value().len())?;
        debug_assert_eq!(self.node.as_ref().unwrap().value().capacity(), self.bytes);
        let node = self.node.take().unwrap();
        let len = node.value().len();
        {
            let mut inner = self.driver.inner.lock();
            inner.reserved_frames -= 1;
            inner.reserved_bytes -= self.bytes;
            inner.queued_bytes += self.bytes;
            inner.queue.push_node(node);
        }
        if let Some(iface) = self.driver.iface() {
            iface.common().record_loopback(len);
        }
        self.driver.notify_rx();
        Ok(())
    }
}

impl Drop for LoopbackReservation {
    fn drop(&mut self) {
        if self.node.is_some() {
            let mut inner = self.driver.inner.lock();
            inner.reserved_frames -= 1;
            inner.reserved_bytes -= self.bytes;
        }
    }
}

/// ## Loopback驱动
/// 负责操作Loopback设备实现基本的网卡功能
#[derive(Clone)]
pub struct LoopbackDriver {
    pub inner: Arc<SpinLock<Loopback>>,
    /// 指向所属网络接口的弱引用，用于唤醒 netns 轮询线程
    iface: Arc<SpinLock<Option<Weak<dyn Iface>>>>,
}

impl Default for LoopbackDriver {
    /// ## LoopbackDriver创建函数
    fn default() -> Self {
        let inner = Arc::new(SpinLock::new(Loopback::default()));
        LoopbackDriver {
            inner,
            iface: Arc::new(SpinLock::new(None)),
        }
    }
}

impl phy::Device for LoopbackDriver {
    type RxToken<'a>
        = LoopbackRxToken
    where
        Self: 'a;
    type TxToken<'a>
        = LoopbackTxToken
    where
        Self: 'a;
    /// ## 返回设备的物理层特性。
    /// smoltcp 的共享 IPv4/IPv6 MTU 能力使用 IPv4 可表示上限；
    /// Linux 可见的 64 KiB loopback MTU 由 `LoopbackInterface` 单独公布。
    fn capabilities(&self) -> phy::DeviceCapabilities {
        let mut result = phy::DeviceCapabilities::default();
        result.max_transmission_unit = LOOPBACK_STACK_MTU;
        result.max_burst_size = Some(1);
        result.medium = smoltcp::phy::Medium::Ip;
        return result;
    }
    /// ## Loopback驱动处理接受数据事件
    /// 驱动调用Loopback的receive函数，处理buffer封装成（rx，tx）返回给上层
    ///
    /// ## 参数
    /// - `&mut self` ：自身可变引用
    /// - `_timestamp`
    ///
    /// ## 返回值
    /// - None: 如果接收队列为空，返回 `None`，以通知上层没有可以接收的包
    /// - Option::Some((rx, tx))：如果接收队列不为空，返回 `Some`，其中包含一个接收令牌 `rx` 和一个发送令牌 `tx`
    fn receive(
        &mut self,
        _timestamp: smoltcp::time::Instant,
    ) -> Option<(Self::RxToken<'_>, Self::TxToken<'_>)> {
        let buffer = self.inner.lock().loopback_receive()?;

        let rx = LoopbackRxToken {
            buffer,
            driver: self.clone(),
        };
        let tx = LoopbackTxToken {
            driver: self.clone(),
            prepared: None,
        };
        Some((rx, tx))
    }
    /// ## Loopback驱动处理发送数据包事件
    /// Loopback驱动在需要发送数据时会调用这个函数来获取一个发送令牌。
    ///
    /// ## 参数
    /// - `&mut self` ：自身可变引用
    /// - `_timestamp`
    ///
    /// ## 返回值
    /// - 返回一个 `Some`，其中包含一个发送令牌，该令牌包含一个对自身的克隆引用
    fn transmit(&mut self, _timestamp: smoltcp::time::Instant) -> Option<Self::TxToken<'_>> {
        Some(LoopbackTxToken {
            driver: self.clone(),
            prepared: None,
        })
    }
}

impl LoopbackDriver {
    pub fn set_iface(&self, iface: Weak<dyn Iface>) {
        *self.iface.lock() = Some(iface);
    }

    pub fn iface(&self) -> Option<Arc<dyn Iface>> {
        self.iface.lock().as_ref().and_then(|w| w.upgrade())
    }

    pub fn has_pending_rx(&self) -> bool {
        !self.inner.lock().queue.is_empty()
    }

    fn packet_len_limit(&self) -> usize {
        self.iface().map_or(LOOPBACK_MTU, |iface| iface.mtu())
    }

    fn validate_frame_len(&self, len: usize) -> Result<(), SystemError> {
        if len > self.packet_len_limit() {
            return Err(SystemError::EMSGSIZE);
        }
        Ok(())
    }

    fn reserve_slot(&self, len: usize) -> Result<LoopbackReservation, SystemError> {
        self.reserve_storage(len, len)
    }

    fn reserve_storage(
        &self,
        wire_len: usize,
        bytes: usize,
    ) -> Result<LoopbackReservation, SystemError> {
        self.validate_frame_len(wire_len)?;
        let node = Node::try_new(PacketBuffer::new())?;
        let mut inner = self.inner.lock();
        if inner.queue.len() + inner.reserved_frames >= LOOPBACK_QUEUE_FRAMES
            || bytes
                > LOOPBACK_QUEUE_BYTES.saturating_sub(inner.queued_bytes + inner.reserved_bytes)
        {
            return Err(SystemError::ENOBUFS);
        }
        inner.reserved_frames += 1;
        inner.reserved_bytes += bytes;
        drop(inner);
        Ok(LoopbackReservation {
            driver: self.clone(),
            node: Some(node),
            bytes,
        })
    }

    fn notify_rx(&self) {
        if let Some(iface) = self.iface() {
            if let Some(napi) = iface.napi_struct() {
                napi_schedule(napi);
            } else if let Some(netns) = iface.common().net_namespace() {
                netns.wakeup_poll_thread();
            }
        }
    }

    pub fn try_raw_transmit(&self, frame: &[u8]) -> Result<(), SystemError> {
        self.validate_frame_len(frame.len())?;
        let mut prepared = self.reserve_slot(frame.len())?;
        *prepared.node.as_mut().unwrap().value_mut() = PacketBuffer::try_from_slice(frame)?;
        prepared.commit()
    }
}

/// ## LoopbackInterface结构
/// 封装驱动包裹器和iface，设置接口名称
#[cast_to([sync] Iface)]
#[cast_to([sync] Device)]
pub struct LoopbackInterface {
    driver: LoopbackDriver,
    common: IfaceCommon,
    inner: SpinLock<InnerLoopbackInterface>,
    locked_kobj_state: LockedKObjectState,
}

pub struct InnerLoopbackInterface {
    netdevice_common: NetDeviceCommonData,
    device_common: DeviceCommonData,
    kobj_common: KObjectCommonData,
}

impl Debug for LoopbackInterface {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("LoopbackInterface")
            .field("common", &self.common)
            .finish()
    }
}

impl LoopbackInterface {
    pub const DEVICE_NAME: &str = "lo";

    /// ## `new` 是一个公共函数，用于创建一个新的 `LoopbackInterface` 实例。
    /// 使用 Linux 约定的 loopback 接口 ID。创建一个新的接口配置，设置其硬件地址和随机种子，使用接口配置和驱动器创建一个新的 `smoltcp::iface::Interface` 实例。
    /// 设置接口的 IP 地址为 127.0.0.1。
    /// Saves a cloneable driver handle; the underlying queue and the interface
    /// back-reference are protected by a shared lock.
    /// 创建一个新的 `LoopbackInterface` 实例，包含驱动器、接口 ID、接口和名称，并将其封装在一个 `Arc` 中。
    /// ## 参数
    /// - `driver`：一个 `LoopbackDriver` 实例，用于驱动网络环回操作。
    ///
    /// ## 返回值
    /// 返回一个 `Arc<Self>`，即一个指向新创建的 `LoopbackInterface` 实例的智能指针。
    pub fn new(driver: LoopbackDriver) -> Arc<Self> {
        Self::new_with_ifindex(driver, LOOPBACK_IFINDEX)
    }

    /// 在指定网络命名空间中创建 loopback，使用给定的 per-netns ifindex（Linux 新 netns 中 lo 通常为 1）。
    pub fn new_with_ifindex(mut driver: LoopbackDriver, ifindex: usize) -> Arc<Self> {
        let iface_id = ifindex;

        // let hardware_addr = HardwareAddress::Ethernet(smoltcp::wire::EthernetAddress([
        //     0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
        // ]));

        let hardware_addr = HardwareAddress::Ip;

        let mut iface_config = smoltcp::iface::Config::new(hardware_addr);

        iface_config.random_seed = rand() as u64;
        iface_config.is_loopback = true;

        let mut iface = crate::driver::net::packet_storage::new_interface(
            iface_config,
            &mut driver,
            Instant::now().into(),
        );

        iface.set_any_ip(true);

        let addr = IpAddress::v4(127, 0, 0, 1);
        let cidr = IpCidr::new(addr, 8);

        //设置网卡地址为127.0.0.1
        iface.update_ip_addrs(|ip_addrs| {
            ip_addrs.push(cidr).expect("Push ipCidr failed: full");
            ip_addrs
                .push(LOOPBACK_IPV6_CIDR)
                .expect("Push ipCidr failed: full");
        });

        // Like Linux's gen_lo_setup(), construction records only the
        // device-intrinsic flag. Registration owns PRESENT, administrative
        // policy owns UP, and user_visible_flags() derives runtime flags.
        let flags = InterfaceFlags::LOOPBACK;
        let mtu = LOOPBACK_MTU;

        let iface = Arc::new(LoopbackInterface {
            driver,
            common: IfaceCommon::new(
                iface_id,
                super::types::InterfaceType::LOOPBACK,
                Self::DEVICE_NAME.to_string(),
                mtu,
                flags,
                iface,
            ),
            inner: SpinLock::new(InnerLoopbackInterface {
                netdevice_common: NetDeviceCommonData::default(),
                device_common: DeviceCommonData::default(),
                kobj_common: KObjectCommonData::default(),
            }),
            locked_kobj_state: LockedKObjectState::default(),
        });

        // 记录 iface 弱引用，用于 lo 发送时唤醒 netns 轮询线程
        let iface_dyn = iface.clone() as Arc<dyn Iface>;
        iface.driver.set_iface(Arc::downgrade(&iface_dyn));

        // 设置 NAPI：让 loopback 也走 bounded poll（对齐 Linux）。
        let napi_struct = NapiStruct::new(iface.clone(), 10);
        *iface.common.napi_struct.write() = Some(napi_struct);

        iface
    }

    fn inner(&self) -> SpinLockGuard<'_, InnerLoopbackInterface> {
        return self.inner.lock();
    }
}

//TODO: 向sysfs注册lo设备
impl KObject for LoopbackInterface {
    fn as_any_ref(&self) -> &dyn core::any::Any {
        self
    }

    fn set_inode(&self, inode: Option<Arc<KernFSInode>>) {
        self.inner().kobj_common.kern_inode = inode;
    }

    fn inode(&self) -> Option<Arc<KernFSInode>> {
        self.inner().kobj_common.kern_inode.clone()
    }

    fn parent(&self) -> Option<Weak<dyn KObject>> {
        self.inner().kobj_common.parent.clone()
    }

    fn set_parent(&self, parent: Option<Weak<dyn KObject>>) {
        self.inner().kobj_common.parent = parent;
    }

    fn kset(&self) -> Option<Arc<KSet>> {
        self.inner().kobj_common.kset.clone()
    }

    fn set_kset(&self, kset: Option<Arc<KSet>>) {
        self.inner().kobj_common.kset = kset;
    }

    fn kobj_type(&self) -> Option<&'static dyn KObjType> {
        self.inner().kobj_common.kobj_type
    }

    fn name(&self) -> String {
        self.common.name()
    }

    fn set_name(&self, name: String) {
        self.common.set_name(name);
    }

    fn kobj_state(&self) -> RwSemReadGuard<'_, KObjectState> {
        self.locked_kobj_state.read()
    }

    fn kobj_state_mut(&self) -> RwSemWriteGuard<'_, KObjectState> {
        self.locked_kobj_state.write()
    }

    fn set_kobj_state(&self, state: KObjectState) {
        *self.locked_kobj_state.write() = state;
    }

    fn set_kobj_type(&self, ktype: Option<&'static dyn KObjType>) {
        self.inner().kobj_common.kobj_type = ktype;
    }
}

impl Device for LoopbackInterface {
    fn dev_type(&self) -> DeviceType {
        DeviceType::Net
    }

    fn id_table(&self) -> IdTable {
        IdTable::new(DEVICE_NAME.to_string(), None)
    }

    fn bus(&self) -> Option<Weak<dyn Bus>> {
        self.inner().device_common.bus.clone()
    }

    fn set_bus(&self, bus: Option<Weak<dyn Bus>>) {
        self.inner().device_common.bus = bus;
    }

    fn class(&self) -> Option<Arc<dyn Class>> {
        let mut guard = self.inner();
        let r = guard.device_common.class.clone()?.upgrade();
        if r.is_none() {
            guard.device_common.class = None;
        }

        return r;
    }

    fn set_class(&self, class: Option<Weak<dyn Class>>) {
        self.inner().device_common.class = class;
    }

    fn driver(&self) -> Option<Arc<dyn Driver>> {
        let r = self.inner().device_common.driver.clone()?.upgrade();
        if r.is_none() {
            self.inner().device_common.driver = None;
        }

        return r;
    }

    fn set_driver(&self, driver: Option<Weak<dyn Driver>>) {
        self.inner().device_common.driver = driver;
    }

    fn is_dead(&self) -> bool {
        false
    }

    fn can_match(&self) -> bool {
        self.inner().device_common.can_match
    }

    fn set_can_match(&self, can_match: bool) {
        self.inner().device_common.can_match = can_match;
    }

    fn state_synced(&self) -> bool {
        true
    }

    fn dev_parent(&self) -> Option<Weak<dyn Device>> {
        self.inner().device_common.get_parent_weak_or_clear()
    }

    fn set_dev_parent(&self, parent: Option<Weak<dyn Device>>) {
        self.inner().device_common.parent = parent;
    }
}

impl Iface for LoopbackInterface {
    fn destroy_on_netns_exit(&self) -> bool {
        true
    }

    fn common(&self) -> &IfaceCommon {
        &self.common
    }

    fn iface_name(&self) -> String {
        self.common.name()
    }

    /// 由于lo网卡设备不是实际的物理设备，其mac地址需要手动设置为一个默认值，这里默认为00:00:00:00:00
    fn mac(&self) -> smoltcp::wire::EthernetAddress {
        let mac = [0x00, 0x00, 0x00, 0x00, 0x00, 0x00];
        smoltcp::wire::EthernetAddress(mac)
    }

    fn poll(&self) -> bool {
        // loopback 特有语义：
        // 一次 `poll()` 的 egress 阶段可能会把新包重新塞回 lo 的本地接收队列。
        // 即使 smoltcp 没返回 `SocketStateChanged` / `poll_at == Now`，
        // 这些新包也需要立刻再 poll 一轮才能被当前线程吃掉。
        let mut driver = self.driver.clone();
        let progressed = self.common.poll(&mut driver);
        progressed || self.driver.has_pending_rx()
    }

    fn poll_napi(&self, budget: usize) -> super::napi::NapiPollResult {
        // 与普通 poll 相同：若 egress 刚把包送回 lo 队列，则 NAPI 也必须继续自驱动。
        let mut driver = self.driver.clone();
        let mut result = self.common.poll_napi(&mut driver, budget);
        result.poll_again |= self.driver.has_pending_rx();
        result
    }

    fn raw_transmit(&self, frame: &[u8]) -> Result<(), SystemError> {
        if frame.len() < 14 {
            return Err(SystemError::EINVAL);
        }
        self.driver.try_raw_transmit(&frame[14..])?;
        if let Some(iface) = self.driver.iface() {
            crate::net::socket::packet::deliver_to_packet_sockets(
                &iface,
                frame,
                crate::net::socket::packet::PacketType::Outgoing,
            );
        }
        Ok(())
    }

    fn raw_transmit_owned(&self, mut frame: PacketBuffer) -> Result<(), SystemError> {
        let len = frame.len().checked_sub(14).ok_or(SystemError::EINVAL)?;
        // Preserve the existing allocation while removing the synthetic
        // Ethernet header. Residency is capacity, MTU validation is wire len.
        let mut prepared = self.driver.reserve_storage(len, frame.capacity())?;
        if let Some(iface) = self.driver.iface() {
            crate::net::socket::packet::deliver_to_packet_sockets(
                &iface,
                &frame,
                crate::net::socket::packet::PacketType::Outgoing,
            );
        }
        frame.as_mut_slice().copy_within(14.., 0);
        frame.truncate(len);
        *prepared.node.as_mut().unwrap().value_mut() = frame;
        prepared.commit()
    }

    fn route_and_send(
        &self,
        next_hop: &smoltcp::wire::IpAddress,
        ip_packet: &[u8],
    ) -> Result<(), super::RouteSendError> {
        if next_hop.version() == smoltcp::wire::IpVersion::Ipv6 && !self.common().ipv6_enabled() {
            return Err(SystemError::ENETDOWN.into());
        }
        if ip_packet.len() > self.mtu() {
            return Err(SystemError::EMSGSIZE.into());
        }
        inject_loopback_output(
            self,
            Some(self.common()),
            LOOPBACK_IFINDEX as u32,
            ip_packet,
            super::LocalPacketOrigin::LocalOutput,
            None,
            0,
        )
        .map_err(Into::into)
    }

    fn addr_assign_type(&self) -> u8 {
        return self.inner().netdevice_common.addr_assign_type;
    }

    fn net_device_type(&self) -> u16 {
        self.inner().netdevice_common.net_device_type = 24; // 环回设备
        return self.inner().netdevice_common.net_device_type;
    }

    fn net_state(&self) -> NetDeivceState {
        return self.inner().netdevice_common.state;
    }

    fn set_net_state(&self, state: NetDeivceState) {
        self.inner().netdevice_common.state |= state;
    }

    fn clear_net_state(&self, state: NetDeivceState) {
        self.inner().netdevice_common.state &= !state;
    }

    fn operstate(&self) -> Operstate {
        return self.inner().netdevice_common.operstate;
    }

    fn set_operstate(&self, state: Operstate) {
        self.inner().netdevice_common.operstate = state;
    }

    fn mtu(&self) -> usize {
        self.common.mtu()
    }

    fn mtu_bounds(&self) -> MtuBounds {
        MtuBounds {
            // Match Linux's standard loopback MTU while retaining the
            // protocol-safe smoltcp projection in stack_mtu().
            min: 0,
            max: LOOPBACK_MTU,
        }
    }

    fn stack_mtu(&self, configured_mtu: usize) -> usize {
        configured_mtu.clamp(LOOPBACK_STACK_MIN_MTU, LOOPBACK_STACK_MTU)
    }
}

pub fn generate_loopback_iface_default() -> Arc<LoopbackInterface> {
    let iface = LoopbackInterface::new(LoopbackDriver::default());

    // Preserve DragonOS's initial-netns bootstrap policy explicitly. Fresh
    // network namespaces follow Linux and leave lo administratively down;
    // neither policy belongs in the device constructor.
    let prepared = iface
        .common
        .prepare_configured_flags(InterfaceFlags::UP, InterfaceFlags::UP)
        .expect("initial loopback flags must be representable");
    iface.common.publish_configured_flags(prepared);
    iface.set_net_state(NetDeivceState::__LINK_STATE_START);
    iface.set_operstate(Operstate::IF_OPER_UP);
    iface.common.open_tx();

    iface
}

pub fn loopback_probe() {
    loopback_driver_init();
}

/// # lo网卡设备初始化函数
/// 创建驱动和iface，初始化一个lo网卡，添加到全局NET_DEVICES中
pub fn loopback_driver_init() {
    static INIT: Once = Once::new();
    INIT.call_once(|| {
        // If already initialized (e.g., by earlier init path), do nothing.
        if INIT_NET_NAMESPACE.loopback_iface().is_some() {
            return;
        }

        let iface = generate_loopback_iface_default();

        register_netdevice(&INIT_NET_NAMESPACE, iface.clone())
            .expect("register loopback in root netns");
        INIT_NET_NAMESPACE.set_loopback_iface(iface.clone());
    });
}

/// ## lo网卡设备的注册函数
#[unified_init(INITCALL_DEVICE)]
pub fn loopback_init() -> Result<(), SystemError> {
    loopback_probe();
    log::debug!("Successfully init loopback device");
    return Ok(());
}

#[cfg(feature = "mm_selftest")]
pub(crate) fn buffer_selftest() -> bool {
    fn run() -> Result<bool, SystemError> {
        let mut driver = LoopbackDriver::default();
        let mut tx = <LoopbackDriver as phy::Device>::transmit(
            &mut driver,
            smoltcp::time::Instant::from_millis(0),
        )
        .unwrap();
        phy::TxToken::prepare_buffer(&mut tx, 17).map_err(|_| SystemError::ENOMEM)?;
        phy::TxToken::prepare_buffer(&mut tx, 17).map_err(|_| SystemError::ENOMEM)?;
        if phy::TxToken::prepare_buffer(&mut tx, usize::MAX).is_ok() {
            return Ok(false);
        }
        {
            let inner = driver.inner.lock();
            if inner.reserved_frames != 1 || inner.reserved_bytes != 17 {
                return Ok(false);
            }
        }
        phy::TxToken::consume(tx, 17, |bytes| bytes.fill(0xa5));
        let rx = driver
            .inner
            .lock()
            .loopback_receive()
            .ok_or(SystemError::EIO)?;
        if rx.len() != 17 || rx.iter().any(|byte| *byte != 0xa5) {
            return Ok(false);
        }
        drop(rx);

        if !super::local_output::native_output_selftest(&mut driver, true)? {
            return Ok(false);
        }
        let native = driver
            .inner
            .lock()
            .loopback_receive()
            .ok_or(SystemError::EIO)?;
        if native.len() != 64 || native[14..].iter().any(|byte| *byte != 0xa5) {
            return Ok(false);
        }
        drop(native);
        let mut reservations = Queue::new();
        for _ in 0..LOOPBACK_QUEUE_FRAMES {
            reservations.push_node(Node::try_new(driver.reserve_slot(1)?)?);
        }
        if !matches!(driver.reserve_slot(1), Err(SystemError::ENOBUFS)) {
            return Ok(false);
        }
        if !super::local_output::native_output_selftest(&mut driver, false)? {
            return Ok(false);
        }
        drop(reservations.pop_node());
        drop(driver.reserve_slot(1)?);
        drop(reservations);
        let mut reservations = Queue::new();
        for _ in 0..LOOPBACK_QUEUE_BYTES / LOOPBACK_MTU {
            reservations.push_node(Node::try_new(driver.reserve_slot(LOOPBACK_MTU)?)?);
        }
        if !matches!(driver.reserve_slot(1), Err(SystemError::ENOBUFS)) {
            return Ok(false);
        }
        drop(reservations);
        let iface = LoopbackInterface::new(driver.clone());
        *iface.common.napi_struct.write() = Some(NapiStruct::new_disabled(iface.clone(), 10));
        let mut frame = PacketBuffer::try_with_capacity(128)?;
        frame.resize(17, 0)?;
        frame[14..].copy_from_slice(b"own");
        let pointer = frame.as_ptr();
        iface.raw_transmit_owned(frame)?;
        let stats = iface.common().link_stats();
        if driver.inner.lock().queued_bytes != 128
            || stats.rx_packets != 1
            || stats.tx_packets != 1
            || stats.rx_bytes != 3
            || stats.tx_bytes != 3
        {
            return Ok(false);
        }
        let frame = driver
            .inner
            .lock()
            .loopback_receive()
            .ok_or(SystemError::EIO)?;
        if frame.as_slice() != b"own" || frame.as_ptr() != pointer || frame.capacity() != 128 {
            return Ok(false);
        }
        drop(frame);
        let inner = driver.inner.lock();
        Ok(inner.queue.is_empty()
            && inner.queued_bytes == 0
            && inner.reserved_frames == 0
            && inner.reserved_bytes == 0)
    }
    run().unwrap_or(false) && super::local_output::loopback_output_selftest().unwrap_or(false)
}
