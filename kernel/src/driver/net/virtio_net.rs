use core::{
    any::Any,
    fmt::{Debug, Formatter},
};

use alloc::{
    string::{String, ToString},
    sync::{Arc, Weak},
    vec::Vec,
};
use log::{debug, error};
use napi_state::CompleteState;
use smoltcp::{iface, phy, wire};
use unified_init::macros::unified_init;
use virtio_drivers::{
    device::net::{ReceiveParser, RxOffloads, TcpGsoKind, VirtIONetRaw},
    transport::{DeviceStatus, DeviceType as VirtioDeviceType, Transport},
    PhysAddr,
};

use super::{
    bridge::{BridgeCommonData, BridgeEnableDevice, BridgePortState},
    Iface, IfacePollScope, MtuBounds, NetDeivceState, NetDeviceCommonData, Operstate,
};
use crate::{
    arch::rand::rand,
    driver::{
        base::{
            class::Class,
            device::{
                bus::Bus,
                driver::{Driver, DriverCommonData},
                Device, DeviceCommonData, DeviceId, DeviceType, IdTable,
            },
            kobject::{KObjType, KObject, KObjectCommonData, KObjectState, LockedKObjectState},
            kset::KSet,
        },
        net::{
            napi::{
                __napi_schedule, napi_complete_state, napi_disable, napi_schedule,
                napi_schedule_prep, NapiStruct, ScheduleState,
            },
            register_netdevice,
            types::InterfaceFlags,
        },
        virtio::{
            irq::virtio_irq_manager,
            sysfs::{virtio_bus, virtio_device_manager, virtio_driver_manager},
            transport::{DeferredVirtioIrq, PciVirtioIrqLease, VirtIOTransport},
            virtio_impl::HalImpl,
            VirtIODevice, VirtIODeviceIndex, VirtIODriver, VirtIODriverCommonData, VirtioDeviceId,
            VIRTIO_VENDOR_ID,
        },
    },
    exception::{irqdesc::IrqReturn, IrqNumber},
    filesystem::{kernfs::KernFSInode, sysfs::AttributeGroup},
    init::initcall::INITCALL_POSTCORE,
    libs::{
        lazy_init::Lazy,
        rwlock::RwLock,
        rwsem::{RwSemReadGuard, RwSemWriteGuard},
        spinlock::{SpinLock, SpinLockGuard},
    },
    mm::dma::{DmaAllocOptions, DmaBuffer, DmaDirection},
    net::generate_iface_id,
    process::namespace::net_namespace::INIT_NET_NAMESPACE,
    time::Instant,
};
use system_error::SystemError;

mod driver;
mod rx_filter;

const VIRTIO_NET_BASENAME: &str = "virtio_net";
const VIRTIO_NET_QUEUE_SIZE: usize = 64;
const VIRTIO_NET_BUFFER_SIZE: usize = 4096;
// A complete non-jumbo IPv6 GSO packet plus Ethernet/VLAN and virtio headers.
// The current DMA allocator rounds this 17-page request to 32 physical pages.
const VIRTIO_NET_RX_BUFFER_SIZE: usize = 17 * 4096;
const VIRTIO_NET_IP_MTU: usize = 1500;
// smoltcp expects the complete Ethernet frame size here. Without
// VIRTIO_NET_F_MTU, Linux exposes the standard 1500-byte IP MTU.
const VIRTIO_NET_MAX_FRAME_SIZE: usize = VIRTIO_NET_IP_MTU + 14;
const VIRTIO_NET_RX_QUEUE: u16 = 0;
const VIRTIO_NET_TX_QUEUE: u16 = 1;

fn ethernet_frame_limit(frame: &[u8], ip_mtu: usize) -> usize {
    let vlan =
        frame.len() >= 18 && matches!(u16::from_be_bytes([frame[12], frame[13]]), 0x8100 | 0x88a8);
    ip_mtu + if vlan { 18 } else { 14 }
}

/// Network-only transport wrapper which resets the device before its DMA
/// buffers are released.
struct VirtioNetTransport(VirtIOTransport, bool);

impl VirtioNetTransport {
    fn reset_device(&mut self) {
        if self.1 {
            return;
        }
        self.0.set_status(DeviceStatus::empty());
        while self.0.get_status() != DeviceStatus::empty() {
            core::hint::spin_loop();
        }
        self.1 = true;
    }
}

impl Transport for VirtioNetTransport {
    fn device_type(&self) -> VirtioDeviceType {
        self.0.device_type()
    }

    fn read_device_features(&mut self) -> u64 {
        self.0.read_device_features()
    }

    fn write_driver_features(&mut self, driver_features: u64) {
        self.0.write_driver_features(driver_features)
    }

    fn max_queue_size(&mut self, queue: u16) -> u32 {
        self.0.max_queue_size(queue)
    }

    fn notify(&mut self, queue: u16) {
        self.0.notify(queue)
    }

    fn get_status(&self) -> DeviceStatus {
        self.0.get_status()
    }

    fn set_status(&mut self, status: DeviceStatus) {
        self.0.set_status(status)
    }

    fn set_guest_page_size(&mut self, guest_page_size: u32) {
        self.0.set_guest_page_size(guest_page_size)
    }

    fn requires_legacy_layout(&self) -> bool {
        self.0.requires_legacy_layout()
    }

    fn queue_set(
        &mut self,
        queue: u16,
        size: u32,
        descriptors: PhysAddr,
        driver_area: PhysAddr,
        device_area: PhysAddr,
    ) {
        self.0
            .queue_set(queue, size, descriptors, driver_area, device_area)
    }

    fn queue_unset(&mut self, queue: u16) {
        // VirtIONetRaw unsets queues from its Drop implementation. DragonOS's
        // PCI transport cannot legally rewrite active queue configuration, so
        // stop all device DMA before forwarding the first unset.
        self.reset_device();
        self.0.queue_unset(queue)
    }

    fn queue_used(&mut self, queue: u16) -> bool {
        self.0.queue_used(queue)
    }

    fn ack_interrupt(&mut self) -> bool {
        self.0.ack_interrupt()
    }

    fn begin_init<F>(&mut self, supported_features: F) -> F
    where
        F: bitflags2::Flags<Bits = u64> + core::ops::BitAnd<Output = F> + Debug,
    {
        self.0.begin_init(supported_features)
    }

    fn finish_init(&mut self) {
        self.0.finish_init()
    }

    fn config_space<T: 'static>(&self) -> virtio_drivers::Result<core::ptr::NonNull<T>> {
        self.0.config_space()
    }
}

impl Drop for VirtioNetTransport {
    fn drop(&mut self) {
        self.reset_device();
    }
}

/// virtio net device
#[cast_to([sync] VirtIODevice)]
#[cast_to([sync] Device)]
pub struct VirtIONetDevice {
    dev_id: Arc<DeviceId>,
    inner: SpinLock<InnerVirtIONetDevice>,
    locked_kobj_state: LockedKObjectState,
    device_inner: VirtIONicDeviceInner,
    _irq_lease: Option<PciVirtioIrqLease>,

    // 指向对应的interface
    iface_ref: RwLock<Weak<VirtioInterface>>,

    /// 是否使用MSIX中断
    irq_is_msix: bool,
}

impl Debug for VirtIONetDevice {
    fn fmt(&self, f: &mut Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("VirtIONetDevice")
            .field("dev_id", &self.dev_id.id())
            .finish()
    }
}

unsafe impl Send for VirtIONetDevice {}
unsafe impl Sync for VirtIONetDevice {}

struct InnerVirtIONetDevice {
    name: Option<String>,
    virtio_index: Option<VirtIODeviceIndex>,
    kobj_common: KObjectCommonData,
    device_common: DeviceCommonData,
}

impl Debug for InnerVirtIONetDevice {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("InnerVirtIONetDevice").finish()
    }
}

impl VirtIONetDevice {
    // Bus registration can synchronously probe the device. Keep the queue
    // construction temporaries off that nested registration stack.
    #[inline(never)]
    pub(crate) fn new(
        transport: VirtIOTransport,
        dev_id: Arc<DeviceId>,
    ) -> Option<(Arc<Self>, Option<DeferredVirtioIrq>)> {
        // 设置中断
        let irq_setup = match transport.setup_irq(dev_id.clone()) {
            Ok(setup) => setup,
            Err(err) => {
                error!("VirtIONetDevice '{dev_id:?}' setup_irq failed: {:?}", err);
                return None;
            }
        };

        let irq_is_msix = transport.irq_is_msix();
        let driver_net = match VirtIoNetImpl::new(VirtioNetTransport(transport, false)) {
            Ok(net) => net,
            Err(err) => {
                error!("VirtIONet init failed: {err:?}");
                return None;
            }
        };
        let (irq_lease, deferred_irq) = irq_setup.into_parts();
        let mac = wire::EthernetAddress::from_bytes(&driver_net.mac_address());
        debug!("VirtIONetDevice mac: {:?}", mac);
        let device_inner = VirtIONicDeviceInner::new(driver_net);
        // Keep queue notifications disabled while the device is only
        // prepared. The outer device owns every posted DMA buffer across a
        // failed probe, and the first committed NAPI cycle enables callbacks.
        let dev = Arc::new(Self {
            dev_id,
            inner: SpinLock::new(InnerVirtIONetDevice {
                name: None,
                virtio_index: None,
                kobj_common: KObjectCommonData::default(),
                device_common: DeviceCommonData::default(),
            }),
            locked_kobj_state: LockedKObjectState::default(),
            device_inner,
            _irq_lease: irq_lease,
            iface_ref: RwLock::new(Weak::new()),
            irq_is_msix,
        });

        // dev.set_driver(Some(Arc::downgrade(&virtio_net_driver()) as Weak<dyn Driver>));

        return Some((dev, deferred_irq));
    }

    fn inner(&self) -> SpinLockGuard<'_, InnerVirtIONetDevice> {
        return self.inner.lock();
    }

    pub fn set_iface(&self, iface: &Arc<VirtioInterface>) {
        *self.iface_ref.write() = Arc::downgrade(iface);
    }

    pub fn iface(&self) -> Option<Arc<VirtioInterface>> {
        self.iface_ref.read().upgrade()
    }
}

impl KObject for VirtIONetDevice {
    fn as_any_ref(&self) -> &dyn Any {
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

    fn set_kobj_type(&self, ktype: Option<&'static dyn KObjType>) {
        self.inner().kobj_common.kobj_type = ktype;
    }

    fn name(&self) -> String {
        self.device_name()
    }

    fn set_name(&self, _name: String) {
        // do nothing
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
}

impl Device for VirtIONetDevice {
    fn dev_type(&self) -> DeviceType {
        DeviceType::Net
    }

    fn id_table(&self) -> IdTable {
        IdTable::new(VIRTIO_NET_BASENAME.to_string(), None)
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

    fn attribute_groups(&self) -> Option<&'static [&'static dyn AttributeGroup]> {
        None
    }
}

impl VirtIODevice for VirtIONetDevice {
    fn handle_irq(&self, _irq: IrqNumber) -> Result<IrqReturn, SystemError> {
        // MSI-X identifies the device without taking the queue lock for
        // a read-to-clear access to the legacy PCI ISR.
        if !self.irq_is_msix && !self.device_inner.ack_interrupt() {
            log::debug!(
                "VirtIONetDevice '{:?}' ack_interrupt not set",
                self.dev_id.id()
            );
        }

        let Some(iface) = self.iface() else {
            error!(
                "VirtIONetDevice '{:?}' has no associated iface to handle irq",
                self.dev_id.id()
            );
            return Ok(IrqReturn::Handled);
        };

        let Some(napi) = iface.napi_struct() else {
            log::error!("Virtio net device {} has no napi_struct", iface.name());
            return Ok(IrqReturn::Handled);
        };

        // log::debug!("virtio net irq: schedule napi");
        napi_schedule(napi);

        // self.netns.wakeup_poll_thread();
        return Ok(IrqReturn::Handled);
    }

    fn dev_id(&self) -> &Arc<DeviceId> {
        return &self.dev_id;
    }

    fn set_device_name(&self, name: String) {
        self.inner().name = Some(name);
    }

    fn device_name(&self) -> String {
        self.inner()
            .name
            .clone()
            .unwrap_or_else(|| "virtio_net".to_string())
    }

    fn set_virtio_device_index(&self, index: VirtIODeviceIndex) {
        self.inner().virtio_index = Some(index);
    }

    fn virtio_device_index(&self) -> Option<VirtIODeviceIndex> {
        return self.inner().virtio_index;
    }

    fn device_type_id(&self) -> u32 {
        virtio_drivers::transport::DeviceType::Network as u32
    }

    fn vendor(&self) -> u32 {
        VIRTIO_VENDOR_ID.into()
    }

    fn irq(&self) -> Option<IrqNumber> {
        None
    }
}

type RawVirtioNet = VirtIONetRaw<HalImpl, VirtioNetTransport, VIRTIO_NET_QUEUE_SIZE>;

struct RxDmaBuffer {
    dma: DmaBuffer,
    packet_offset: usize,
    packet_len: usize,
    used_len: usize,
    gso: Option<net_gso::Cursor>,
    ingress_generation: u64,
}

impl RxDmaBuffer {
    fn packet(&self) -> &[u8] {
        &self.dma.as_slice()[self.packet_offset..self.packet_offset + self.packet_len]
    }
}

struct TxDmaBuffer {
    dma: DmaBuffer,
    used_len: usize,
}

pub struct VirtIoNetImpl {
    // Keep the raw driver first: its transport reset must run before DMA slots are dropped.
    inner: RawVirtioNet,
    rx_slots: Vec<Option<RxDmaBuffer>>,
    tx_inflight: Vec<Option<TxDmaBuffer>>,
    tx_free: Vec<TxDmaBuffer>,
    // Buffers submitted under a token that failed validation must stay alive
    // until reset; returning them to the CPU would create a DMA use-after-free.
    rx_quarantine: Vec<RxDmaBuffer>,
    tx_quarantine: Vec<TxDmaBuffer>,
    poisoned: bool,
    pending_rx: Option<RxDmaBuffer>,
    // Includes lock-free metadata/protocol initialization and an outstanding
    // segmented token. Ordinary tokens never clear another token's gate.
    rx_inflight: bool,
}

impl VirtIoNetImpl {
    fn dma_buffer(direction: DmaDirection, size: usize) -> Result<DmaBuffer, SystemError> {
        DmaBuffer::try_alloc_bytes(
            size,
            DmaAllocOptions {
                direction,
                use_pool: false,
                ..Default::default()
            },
        )
    }

    fn new(mut transport: VirtioNetTransport) -> Result<Self, SystemError> {
        let rx_size = transport.max_queue_size(VIRTIO_NET_RX_QUEUE);
        let tx_size = transport.max_queue_size(VIRTIO_NET_TX_QUEUE);
        if rx_size < VIRTIO_NET_QUEUE_SIZE as u32 || tx_size < VIRTIO_NET_QUEUE_SIZE as u32 {
            error!(
                "virtio-net requires queue size {}, device offers rx={} tx={}",
                VIRTIO_NET_QUEUE_SIZE, rx_size, tx_size
            );
            return Err(SystemError::ENODEV);
        }

        // Allocate every fallible payload buffer before the device starts consuming descriptors.
        let mut rx_buffers = Vec::with_capacity(VIRTIO_NET_QUEUE_SIZE);
        let mut tx_free = Vec::with_capacity(VIRTIO_NET_QUEUE_SIZE);
        for _ in 0..VIRTIO_NET_QUEUE_SIZE {
            rx_buffers.push(RxDmaBuffer {
                dma: Self::dma_buffer(DmaDirection::FromDevice, VIRTIO_NET_RX_BUFFER_SIZE)?,
                packet_offset: 0,
                packet_len: 0,
                used_len: 0,
                gso: None,
                ingress_generation: 0,
            });
            tx_free.push(TxDmaBuffer {
                dma: Self::dma_buffer(DmaDirection::ToDevice, VIRTIO_NET_BUFFER_SIZE)?,
                used_len: 0,
            });
        }

        let mut rx_slots = (0..VIRTIO_NET_QUEUE_SIZE).map(|_| None).collect::<Vec<_>>();
        let tx_inflight = (0..VIRTIO_NET_QUEUE_SIZE).map(|_| None).collect();
        let mut rx_quarantine = Vec::new();
        // Declared last so an initialization error drops/resets the raw device
        // before any buffer already submitted to it is released.
        let mut inner = RawVirtioNet::new_with_rx_filter(
            transport,
            RxOffloads::TCPV4 | RxOffloads::TCPV6 | RxOffloads::ECN,
        )
        .map_err(|_| SystemError::EIO)?;
        // VirtQueue starts with callbacks enabled. Publish suppression before
        // the first RX descriptor becomes device-owned; the first committed
        // NAPI cycle is the only path that enables callbacks.
        inner.disable_interrupts();

        for mut buffer in rx_buffers {
            // SAFETY: DmaBuffer is page-backed and stays owned by rx_slots until completion.
            let token = unsafe { inner.receive_begin(buffer.dma.as_mut_slice()) }
                .map_err(|_| SystemError::EIO)?;
            let Some(slot) = rx_slots.get_mut(token as usize) else {
                rx_quarantine.push(buffer);
                return Err(SystemError::EIO);
            };
            if slot.is_some() {
                rx_quarantine.push(buffer);
                return Err(SystemError::EIO);
            }
            *slot = Some(buffer);
        }

        Ok(Self {
            inner,
            rx_slots,
            tx_inflight,
            tx_free,
            rx_quarantine,
            tx_quarantine: Vec::new(),
            poisoned: false,
            pending_rx: None,
            rx_inflight: false,
        })
    }

    fn mac_address(&self) -> [u8; 6] {
        self.inner.mac_address()
    }

    fn poison(&mut self, reason: &'static str) {
        if !self.poisoned {
            error!("virtio-net queue poisoned: {reason}");
            self.inner.disable_interrupts();
            self.poisoned = true;
        }
    }

    /// Transfer one CPU-owned source and immutable parser out of the IRQ lock.
    /// Packet validation/checksum work happens after this owner transaction.
    fn take_receive(&mut self) -> Result<Option<(RxDmaBuffer, ReceiveParser)>, SystemError> {
        if self.poisoned {
            return Err(SystemError::EIO);
        }
        if self.rx_inflight {
            return Ok(None);
        }
        if let Some(buffer) = self.pending_rx.take() {
            self.rx_inflight = true;
            return Ok(Some((buffer, self.inner.receive_parser())));
        }
        let token = match self.inner.poll_receive_checked() {
            Ok(Some(token)) => token,
            Ok(None) => return Ok(None),
            Err(_) => {
                self.poison("RX completion token out of range");
                return Err(SystemError::EIO);
            }
        };
        let index = token as usize;
        let Some(slot) = self.rx_slots.get_mut(index) else {
            self.poison("RX token out of range");
            return Err(SystemError::EIO);
        };
        let Some(mut buffer) = slot.take() else {
            self.poison("RX token has no device-owned buffer");
            return Err(SystemError::EIO);
        };
        // SAFETY: the allocation was submitted under this token and remained
        // device-owned in rx_slots until pop_used/unshare completed.
        let used = match unsafe { self.inner.reclaim_receive(token, buffer.dma.as_mut_slice()) } {
            Ok(used) => used,
            Err(_) => {
                // Descriptor ownership is uncertain; retain the DMA target.
                self.rx_slots[index] = Some(buffer);
                self.poison("RX completion/token mismatch");
                return Err(SystemError::EIO);
            }
        };
        if used > buffer.dma.len() {
            self.rx_quarantine.push(buffer);
            self.poison("RX completion exceeds submitted DMA buffer");
            return Err(SystemError::EIO);
        }
        buffer.used_len = used;
        self.rx_inflight = true;
        Ok(Some((buffer, self.inner.receive_parser())))
    }

    /// A token returns only CPU-owned storage. Never overwrite pending state
    /// with another owner, and resubmit to DMA only after its final segment.
    fn return_rx(&mut self, mut buffer: RxDmaBuffer) -> Result<bool, SystemError> {
        let segmented = buffer.gso.is_some();
        if segmented {
            self.rx_inflight = false;
        }
        if self.poisoned {
            return Err(SystemError::EIO);
        }
        if buffer
            .gso
            .as_ref()
            .is_some_and(|cursor| !cursor.is_finished())
        {
            debug_assert!(self.pending_rx.is_none());
            self.pending_rx = Some(buffer);
        } else {
            buffer.gso = None;
            self.recycle_rx(buffer)?;
        }
        // Even a last-segment late return may unblock already-used hardware
        // entries hidden behind the gate. Resume NAPI after releasing this lock.
        Ok(segmented)
    }

    fn recycle_rx(&mut self, mut buffer: RxDmaBuffer) -> Result<(), SystemError> {
        if self.poisoned {
            return Err(SystemError::EIO);
        }
        buffer.packet_offset = 0;
        buffer.packet_len = 0;
        buffer.used_len = 0;
        buffer.gso = None;
        // SAFETY: ownership returns to the queue and the allocation stays in rx_slots.
        let token = unsafe { self.inner.receive_begin(buffer.dma.as_mut_slice()) }
            .map_err(|_| SystemError::EIO)?;
        let Some(slot) = self.rx_slots.get_mut(token as usize) else {
            self.rx_quarantine.push(buffer);
            self.poison("recycled RX token out of range");
            return Err(SystemError::EIO);
        };
        if slot.is_some() {
            self.rx_quarantine.push(buffer);
            self.poison("recycled RX token already occupied");
            return Err(SystemError::EIO);
        }
        *slot = Some(buffer);
        Ok(())
    }

    fn reap_tx_completions(&mut self) -> Result<usize, SystemError> {
        let mut completed = 0;
        loop {
            let token = match self.inner.poll_transmit_checked() {
                Ok(Some(token)) => token,
                Ok(None) => break,
                Err(_) => {
                    self.poison("TX completion token out of range");
                    return Err(SystemError::EIO);
                }
            };
            let index = token as usize;
            let Some(slot) = self.tx_inflight.get_mut(index) else {
                self.poison("TX completion token out of range");
                return Err(SystemError::EIO);
            };
            let Some(buffer) = slot.take() else {
                self.poison("TX completion token has no buffer");
                return Err(SystemError::EIO);
            };
            let result = unsafe {
                self.inner
                    .transmit_complete(token, &buffer.dma.as_slice()[..buffer.used_len])
            };
            if result.is_err() {
                self.tx_inflight[index] = Some(buffer);
                self.poison("TX completion/token mismatch");
                return Err(SystemError::EIO);
            }
            self.tx_free.push(buffer);
            completed += 1;
        }
        Ok(completed)
    }

    fn has_rx_completion(&mut self) -> Result<bool, SystemError> {
        if self.rx_inflight {
            return Ok(false);
        }
        if self.pending_rx.is_some() {
            return Ok(true);
        }
        match self.inner.poll_receive_checked() {
            Ok(token) => Ok(token.is_some()),
            Err(_) => {
                self.poison("RX completion token out of range");
                Err(SystemError::EIO)
            }
        }
    }

    fn reserve_tx(&mut self) -> Option<TxDmaBuffer> {
        if self.poisoned || self.reap_tx_completions().is_err() || self.tx_free.len() < 2 {
            return None;
        }
        self.tx_free.pop()
    }

    /// RX-path replies may consume the final buffer deliberately kept out of
    /// the ordinary transmit path. A completely full ring still falls back to
    /// the interface-owned software output queue.
    fn reserve_response_tx(&mut self) -> Option<TxDmaBuffer> {
        if self.poisoned || self.reap_tx_completions().is_err() || self.tx_free.is_empty() {
            return None;
        }
        self.tx_free.pop()
    }

    fn release_tx(&mut self, mut buffer: TxDmaBuffer) {
        buffer.used_len = 0;
        self.tx_free.push(buffer);
    }

    fn submit_tx(&mut self, buffer: TxDmaBuffer) -> Result<(), SystemError> {
        if self.poisoned {
            self.release_tx(buffer);
            return Err(SystemError::EIO);
        }
        let used_len = buffer.used_len;
        let submitted = unsafe {
            self.inner
                .transmit_begin(&buffer.dma.as_slice()[..used_len])
        };
        let token = match submitted {
            Ok(token) => token,
            Err(_) => {
                self.poison("reserved TX descriptor could not be submitted");
                self.release_tx(buffer);
                return Err(SystemError::EIO);
            }
        };
        let Some(slot) = self.tx_inflight.get_mut(token as usize) else {
            self.tx_quarantine.push(buffer);
            self.poison("submitted TX token out of range");
            return Err(SystemError::EIO);
        };
        if slot.is_some() {
            self.tx_quarantine.push(buffer);
            self.poison("submitted TX token already occupied");
            return Err(SystemError::EIO);
        }
        *slot = Some(buffer);
        Ok(())
    }
}

unsafe impl Send for VirtIoNetImpl {}
unsafe impl Sync for VirtIoNetImpl {}

/// Virtio网络设备驱动(加锁)
#[derive(Clone)]
pub struct VirtIONicDeviceInner {
    pub inner: Arc<SpinLock<VirtIoNetImpl>>,
    /// The interface binding is published once before registration.
    iface: Arc<Lazy<Weak<dyn super::Iface>>>,
    rx_generation: u64,
    bridge_rx: bool,
}

impl Debug for VirtIONicDeviceInner {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("VirtIONicDriver").finish()
    }
}

#[cast_to([sync] Iface)]
#[cast_to([sync] BridgeEnableDevice)]
#[cast_to([sync] Device)]
#[derive(Debug)]
pub struct VirtioInterface {
    device_inner: VirtIONicDeviceInner,
    iface_common: super::IfaceCommon,
    rx_filter: Option<Arc<rx_filter::RxFilter>>,
    bridge_port: BridgePortState,
    inner: SpinLock<InnerVirtIOInterface>,
    locked_kobj_state: LockedKObjectState,
}

#[derive(Debug)]
struct InnerVirtIOInterface {
    kobj_common: KObjectCommonData,
    device_common: DeviceCommonData,
    netdevice_common: NetDeviceCommonData,
}

impl VirtioInterface {
    // Release the interface construction frame before probe enters nested
    // device registration. Its temporary protocol state spans several pages.
    #[inline(never)]
    pub fn new(mut device_inner: VirtIONicDeviceInner) -> Result<Arc<Self>, SystemError> {
        // Each probe attempt owns its interface binding. Only the hardware
        // ring is shared with the device that may be probed again.
        device_inner.iface = Arc::new(Lazy::new());
        let iface_id = generate_iface_id();
        let mut iface_config = iface::Config::new(wire::HardwareAddress::Ethernet(
            wire::EthernetAddress(device_inner.inner.lock_irqsave().mac_address()),
        ));
        iface_config.random_seed = rand() as u64;

        let iface = crate::driver::net::packet_storage::new_interface(
            iface_config,
            &mut device_inner,
            Instant::now().into(),
        );

        // Linux registers netdevs administratively DOWN (BROADCAST|MULTICAST
        // only); userspace — dragon-network or a guest agent — brings the
        // link up. Baking UP/RUNNING/LOWER_UP in at probe time deviates from
        // Linux and confuses clients that re-apply dumped flags.
        let flags = InterfaceFlags::BROADCAST | InterfaceFlags::MULTICAST;
        let iface_name = format!("eth{}", iface_id);
        let mut iface_common = super::IfaceCommon::new(
            iface_id,
            crate::driver::net::types::InterfaceType::ETHER,
            iface_name,
            VIRTIO_NET_IP_MTU,
            flags,
            iface,
        );
        let rx_filter = if device_inner.inner.lock_irqsave().inner.supports_rx_filter() {
            let filter = rx_filter::RxFilter::new(device_inner.clone())?;
            iface_common = iface_common.with_receive_filter(filter.projector()?);
            Some(filter)
        } else {
            None
        };
        let iface = Arc::new(VirtioInterface {
            device_inner,
            locked_kobj_state: LockedKObjectState::default(),
            iface_common,
            rx_filter,
            bridge_port: BridgePortState::new(),
            inner: SpinLock::new(InnerVirtIOInterface {
                kobj_common: KObjectCommonData::default(),
                device_common: DeviceCommonData::default(),
                netdevice_common: NetDeviceCommonData::default(),
            }),
        });

        // 设置 device_inner 对接口的弱引用，用于 packet socket 分发
        iface
            .device_inner
            .set_iface(Arc::downgrade(&iface) as Weak<dyn super::Iface>);

        // 设置napi struct
        let napi_struct = NapiStruct::new(iface.clone(), 64);
        *iface.common().napi_struct.write() = Some(napi_struct);

        Ok(iface)
    }

    fn update_bridge_carrier(&self) {
        if let Some(bridge) = self
            .bridge_port
            .data()
            .and_then(|data| data.bridge_driver_ref.upgrade())
        {
            bridge.update_carrier_from_ports();
        }
    }

    fn poll_bridge_ingress(
        &self,
        device: &VirtIONicDeviceInner,
        port: &BridgeCommonData,
        budget: usize,
    ) -> usize {
        let mut work = 0;
        for _ in 0..budget {
            let token = match device.receive() {
                Ok(Some(token)) => token,
                Ok(None) => break,
                Err(error) => {
                    error!("virtio-net bridge receive failed: {error:?}");
                    break;
                }
            };
            // Use the same AF_PACKET tap and DMA retirement as stack RX.
            phy::RxToken::consume(token, |frame| {
                port.receive(frame);
            });
            work += 1;
        }
        work
    }

    fn inner(&self) -> SpinLockGuard<'_, InnerVirtIOInterface> {
        return self.inner.lock();
    }
}

impl Drop for VirtioInterface {
    fn drop(&mut self) {
        debug_assert!(
            self.net_namespace().is_none(),
            "VirtioInterface dropped while still registered in a network namespace"
        );
    }
}

impl Device for VirtioInterface {
    fn dev_type(&self) -> DeviceType {
        DeviceType::Net
    }

    fn id_table(&self) -> IdTable {
        IdTable::new(VIRTIO_NET_BASENAME.to_string(), None)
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

impl VirtIONicDeviceInner {
    pub fn new(driver_net: VirtIoNetImpl) -> Self {
        let inner = Arc::new(SpinLock::new(driver_net));
        VirtIONicDeviceInner {
            inner,
            iface: Arc::new(Lazy::new()),
            rx_generation: 0,
            bridge_rx: false,
        }
    }

    pub fn ack_interrupt(&self) -> bool {
        self.inner.lock_irqsave().inner.ack_interrupt()
    }

    /// 设置所属网络接口的引用
    fn set_iface(&self, iface: Weak<dyn super::Iface>) {
        self.iface.init(iface);
    }

    /// 获取所属网络接口
    pub fn iface(&self) -> Option<Arc<dyn super::Iface>> {
        self.iface.try_get().and_then(Weak::upgrade)
    }

    fn receive(&self) -> Result<Option<VirtioNetRxToken>, SystemError> {
        let candidate = self.inner.lock_irqsave().take_receive()?;
        let Some((mut buffer, parser)) = candidate else {
            return Ok(None);
        };
        if buffer.gso.is_some() && buffer.ingress_generation != self.rx_generation {
            // An aggregate started before an administrative or bridge
            // transition cannot contribute later segments to the new path.
            let mut driver = self.inner.lock_irqsave();
            driver.rx_inflight = false;
            buffer.gso = None;
            driver.recycle_rx(buffer)?;
            return Ok(None);
        }
        let iface = self.iface();
        if buffer.gso.is_none() {
            buffer.ingress_generation = self.rx_generation;
            let prepared = parser.prepare(buffer.dma.as_mut_slice(), buffer.used_len);
            let Ok((header_len, packet_len, metadata)) = prepared else {
                if let Some(iface) = &iface {
                    iface.common().record_rx_drop();
                }
                // Reclaimed ownership is known: a bad protocol frame is a
                // packet drop, not a queue-integrity failure.
                let mut driver = self.inner.lock_irqsave();
                driver.rx_inflight = false;
                driver.recycle_rx(buffer)?;
                return Ok(None);
            };
            buffer.packet_offset = header_len;
            buffer.packet_len = packet_len;
            if let Some(gso) = metadata.gso {
                let parameters = net_gso::Parameters {
                    version: match gso.kind {
                        TcpGsoKind::TcpV4 => net_gso::IpVersion::V4,
                        TcpGsoKind::TcpV6 => net_gso::IpVersion::V6,
                    },
                    segment_size: gso.gso_size,
                    checksum: gso.checksum.map(|checksum| net_gso::PartialChecksum {
                        start: checksum.start,
                        offset: checksum.offset,
                    }),
                };
                let mtu = iface
                    .as_ref()
                    .map_or(VIRTIO_NET_IP_MTU, |iface| iface.mtu());
                match net_gso::Cursor::new(buffer.packet(), parameters, mtu) {
                    Ok(cursor) => buffer.gso = Some(cursor),
                    Err(_) => {
                        if let Some(iface) = &iface {
                            iface.common().record_rx_drop();
                        }
                        let mut driver = self.inner.lock_irqsave();
                        driver.rx_inflight = false;
                        driver.recycle_rx(buffer)?;
                        return Ok(None);
                    }
                }
            }
            // Count the received buffer before software GSO splits it.
            if let Some(iface) = &iface {
                iface.common().record_rx(packet_len);
            }
        }
        if let Some(cursor) = buffer.gso.as_mut() {
            let offset = buffer.packet_offset;
            let end = offset + cursor.source_len();
            buffer.packet_len = cursor
                .next_segment(&mut buffer.dma.as_mut_slice()[offset..end])
                .expect("pending GSO cursor must have an unconsumed segment");
        } else {
            // Ordinary tokens may coexist; their eventual return does not
            // release the exclusive owner gate of a subsequent GSO token.
            self.inner.lock_irqsave().rx_inflight = false;
        }
        Ok(Some(VirtioNetRxToken {
            driver: self.clone(),
            rx_buffer: Some(buffer),
            iface,
        }))
    }

    fn return_rx(&self, buffer: RxDmaBuffer, iface: Option<&dyn Iface>) {
        let result = self.inner.lock_irqsave().return_rx(buffer);
        match result {
            Ok(true) => {
                if let Some(napi) = iface.and_then(|iface| iface.napi_struct()) {
                    napi_schedule(napi);
                }
            }
            Ok(false) => {}
            Err(error) => error!("virtio-net failed to return RX buffer: {error:?}"),
        }
    }

    fn submit_frame<R, F>(
        &self,
        mut buffer: TxDmaBuffer,
        len: usize,
        fill: F,
    ) -> (R, Result<(), SystemError>)
    where
        F: FnOnce(&mut [u8]) -> R,
    {
        let iface = self.iface();
        let tap_iface = iface
            .as_ref()
            .filter(|iface| crate::net::socket::packet::packet_sockets_active(iface));
        let mut driver = self.inner.lock_irqsave();
        let header_len = driver
            .inner
            .fill_buffer_header(buffer.dma.as_mut_slice())
            .expect("preallocated virtio TX buffer is smaller than its header");
        let frame_end = header_len
            .checked_add(len)
            .filter(|end| *end <= buffer.dma.len())
            .expect("smoltcp exceeded advertised virtio-net MTU");
        let result = fill(&mut buffer.dma.as_mut_slice()[header_len..frame_end]);
        let tap_frame =
            tap_iface.map(|iface| (iface, buffer.dma.as_slice()[header_len..frame_end].to_vec()));
        buffer.used_len = frame_end;
        let submit_result = driver.submit_tx(buffer);
        drop(driver);

        if submit_result.is_ok() {
            if let Some(iface) = &iface {
                iface.common().record_tx(len);
            }
            if let Some((iface, frame)) = tap_frame {
                crate::net::socket::packet::deliver_to_packet_sockets(
                    iface,
                    &frame,
                    crate::net::socket::packet::PacketType::Outgoing,
                );
            }
        }
        (result, submit_result)
    }

    pub fn try_raw_transmit(&self, frame: &[u8]) -> Result<(), SystemError> {
        if frame.len() > ethernet_frame_limit(frame, VIRTIO_NET_IP_MTU) {
            return Err(SystemError::EMSGSIZE);
        }
        let buffer = self
            .inner
            .lock_irqsave()
            .reserve_tx()
            .ok_or(SystemError::ENOBUFS)?;
        let (_, result) = self.submit_frame(buffer, frame.len(), |buf| buf.copy_from_slice(frame));
        result
    }

    fn try_response_transmit(&self, frame: &[u8]) -> Result<(), SystemError> {
        if frame.len() > VIRTIO_NET_MAX_FRAME_SIZE {
            return Err(SystemError::EMSGSIZE);
        }
        let buffer = self
            .inner
            .lock_irqsave()
            .reserve_response_tx()
            .ok_or(SystemError::ENOBUFS)?;
        let (_, result) = self.submit_frame(buffer, frame.len(), |buf| buf.copy_from_slice(frame));
        result
    }
}

pub struct VirtioNetRxToken {
    driver: VirtIONicDeviceInner,
    rx_buffer: Option<RxDmaBuffer>,
    iface: Option<Arc<dyn Iface>>,
}

pub struct VirtioNetTxToken {
    driver: VirtIONicDeviceInner,
    tx_buffer: Option<TxDmaBuffer>,
    reply: Option<super::NativeReply>,
    meta: phy::PacketMeta,
}

impl VirtioNetTxToken {
    fn deferred(driver: VirtIONicDeviceInner) -> Self {
        Self {
            driver,
            tx_buffer: None,
            reply: None,
            meta: phy::PacketMeta::default(),
        }
    }

    fn reserved(driver: VirtIONicDeviceInner, tx_buffer: TxDmaBuffer) -> Self {
        Self {
            driver,
            tx_buffer: Some(tx_buffer),
            reply: None,
            meta: phy::PacketMeta::default(),
        }
    }
}

impl phy::Device for VirtIONicDeviceInner {
    type RxToken<'a>
        = VirtioNetRxToken
    where
        Self: 'a;
    type TxToken<'a>
        = VirtioNetTxToken
    where
        Self: 'a;

    fn receive(
        &mut self,
        _timestamp: smoltcp::time::Instant,
    ) -> Option<(Self::RxToken<'_>, Self::TxToken<'_>)> {
        if self.bridge_rx {
            return None;
        }
        match VirtIONicDeviceInner::receive(self) {
            Ok(Some(token)) => Some((token, VirtioNetTxToken::deferred(self.clone()))),
            Ok(None) => None,
            Err(err) => {
                error!("VirtIO receive failed: {err:?}");
                None
            }
        }
    }

    fn transmit(&mut self, _timestamp: smoltcp::time::Instant) -> Option<Self::TxToken<'_>> {
        let buffer = self.inner.lock_irqsave().reserve_tx()?;
        Some(VirtioNetTxToken::reserved(self.clone(), buffer))
    }

    fn capabilities(&self) -> phy::DeviceCapabilities {
        let mut caps = phy::DeviceCapabilities::default();
        // 网卡的最大传输单元. 请与IP层的MTU进行区分。这个值应当是网卡的最大传输单元，而不是IP层的MTU。
        caps.max_transmission_unit = VIRTIO_NET_MAX_FRAME_SIZE;
        /*
           Maximum burst size, in terms of MTU.
           The network device is unable to send or receive bursts large than the value returned by this function.
           If None, there is no fixed limit on burst size, e.g. if network buffers are dynamically allocated.
        */
        caps.max_burst_size = None;
        return caps;
    }
}

impl phy::TxToken for VirtioNetTxToken {
    fn prepare_buffer(&mut self, len: usize) -> Result<(), phy::TxEgressError> {
        if len > VIRTIO_NET_MAX_FRAME_SIZE {
            return Err(phy::TxEgressError::Exhausted);
        }
        if self.tx_buffer.is_some() {
            return Ok(());
        }
        if let Some(reply) = self.reply.as_mut() {
            return reply.prepare_buffer(len);
        }
        let iface = self.driver.iface().ok_or(phy::TxEgressError::Exhausted)?;
        self.reply = Some(super::NativeReply::prepare(iface, len)?);
        Ok(())
    }
    fn set_meta(&mut self, meta: phy::PacketMeta) {
        self.meta = meta;
    }

    fn consume<R, F>(mut self, len: usize, f: F) -> R
    where
        F: FnOnce(&mut [u8]) -> R,
    {
        if let Some(buffer) = self.tx_buffer.take() {
            let (result, _) = self.driver.submit_frame(buffer, len, f);
            return result;
        }

        let mut reply = self
            .reply
            .take()
            .expect("RX reply storage prepared before emit");
        assert_eq!(reply.frame.len(), len);
        let result = f(&mut reply.frame);
        let generation = reply.generation();
        match self.driver.try_response_transmit(&reply.frame) {
            Ok(()) => {}
            Err(SystemError::ENOBUFS) | Err(SystemError::EAGAIN_OR_EWOULDBLOCK) => {
                reply.defer(phy::Medium::Ethernet, self.meta, generation);
            }
            Err(err) => error!("virtio-net failed to transmit RX-path reply: {err:?}"),
        }
        result
    }
}

impl phy::RxToken for VirtioNetRxToken {
    fn consume<R, F>(mut self, f: F) -> R
    where
        F: FnOnce(&[u8]) -> R,
    {
        let packet = self.rx_buffer.as_ref().unwrap().packet();

        // 向注册的 packet socket 分发数据包
        if let Some(iface) = &self.iface {
            let pkt_type = crate::net::socket::packet::classify_packet(packet, iface);
            crate::net::socket::packet::deliver_to_packet_sockets(iface, packet, pkt_type);
        }

        let result = f(packet);
        // Keep the owner in self while callbacks run, so unwinding also uses
        // Drop's one return path and cannot strand the segment gate.
        let rx_buf = self.rx_buffer.take().unwrap();
        self.driver.return_rx(rx_buf, self.iface.as_deref());
        result
    }
}

impl Drop for VirtioNetRxToken {
    fn drop(&mut self) {
        if let Some(buffer) = self.rx_buffer.take() {
            self.driver.return_rx(buffer, self.iface.as_deref());
        }
    }
}

impl Drop for VirtioNetTxToken {
    fn drop(&mut self) {
        if let Some(buffer) = self.tx_buffer.take() {
            self.driver.inner.lock_irqsave().release_tx(buffer);
        }
    }
}

/// @brief virtio-net 驱动的初始化与测试
pub fn virtio_net(
    transport: VirtIOTransport,
    dev_id: Arc<DeviceId>,
    dev_parent: Option<Arc<dyn Device>>,
) {
    let virtio_net_deivce = VirtIONetDevice::new(transport, dev_id);
    if let Some((virtio_net_deivce, deferred_irq)) = virtio_net_deivce {
        debug!("VirtIONetDevice '{:?}' created", virtio_net_deivce.dev_id);
        if let Some(dev_parent) = dev_parent {
            virtio_net_deivce.set_dev_parent(Some(Arc::downgrade(&dev_parent)));
        }
        if let Some(deferred_irq) = deferred_irq {
            if let Err(err) = deferred_irq.install(virtio_net_deivce.dev_id().clone()) {
                error!(
                    "VirtIONetDevice '{:?}' setup_irq failed: {:?}",
                    virtio_net_deivce.dev_id(),
                    err
                );
                return;
            }
        }
        virtio_device_manager()
            .device_add(virtio_net_deivce.clone() as Arc<dyn VirtIODevice>)
            .expect("Add virtio net failed");
    }
}

impl Iface for VirtioInterface {
    fn common(&self) -> &super::IfaceCommon {
        &self.iface_common
    }

    fn mac(&self) -> wire::EthernetAddress {
        let mac: [u8; 6] = self.device_inner.inner.lock_irqsave().mac_address();
        return wire::EthernetAddress::from_bytes(&mac);
    }

    fn permanent_mac(&self) -> [u8; 6] {
        // Virtio requires a device-provided MAC at probe time.
        self.mac().0
    }

    #[inline]
    fn iface_name(&self) -> String {
        return self.iface_common.name();
    }

    fn poll(&self) -> bool {
        // External virtio-net interfaces have one data-plane owner: NAPI.
        // Socket syscalls and the namespace timer poller only request work;
        // they must not enter smoltcp/device polling concurrently on another CPU.
        if let Some(napi) = self.napi_struct() {
            napi_schedule(napi);
        }
        false
    }

    fn poll_napi(&self, budget: usize) -> super::napi::NapiPollResult {
        let mut device = self.device_inner.clone();
        let tx_available = {
            let mut driver = device.inner.lock_irqsave();
            let tx_completed = driver.reap_tx_completions().unwrap_or_else(|err| {
                error!("virtio-net TX completion failed before NAPI poll: {err:?}");
                0
            });
            if driver.poisoned {
                // Return through the normal completion hook once so it can
                // atomically move this NAPI instance to DISABLE. Continuing
                // into smoltcp can otherwise report poll_at=Now forever while
                // the failed device refuses every transmit reservation.
                return super::napi::NapiPollResult::idle();
            }
            tx_completed != 0
        };
        if tx_available {
            // We already own this NAPI poll cycle, so make the egress-owned
            // packets runnable without scheduling a redundant cycle.
            self.common().release_tx_backpressure();
        }
        let (generation, port) = self.bridge_port.ingress_snapshot();
        device.rx_generation = generation;
        if let Some(port) = port.filter(|_| self.common().poll_scope() == IfacePollScope::Full) {
            device.bridge_rx = true;
            // Give namespace-local input and ready output a share of the
            // same packet budget even while the bridge RX ring stays full.
            let rx_budget = if self.common().has_ready_local_work(Instant::now().into()) {
                budget / 2
            } else {
                budget
            };
            let bridged = self.poll_bridge_ingress(&device, &port, rx_budget);
            let stack = self.iface_common.poll_napi(&mut device, budget - bridged);
            return super::napi::NapiPollResult::new(
                bridged + stack.work_done,
                stack.poll_again || (rx_budget != 0 && bridged == rx_budget),
            );
        }
        self.iface_common.poll_napi(&mut device, budget)
    }

    fn napi_poll_begin(&self) {
        let mut driver = self.device_inner.inner.lock_irqsave();
        if !driver.poisoned {
            driver.inner.disable_interrupts();
        }
    }

    fn napi_complete(&self, napi: Arc<NapiStruct>) {
        let interrupt_state = {
            let mut driver = self.device_inner.inner.lock_irqsave();
            if driver.poisoned {
                drop(driver);
                napi_disable(&napi);
                return;
            }
            // The DOWN transition first takes this driver lock to mask IRQs.
            // After it publishes DOWN, LocalOnly NAPI may run, but it must not
            // re-enable physical callbacks. Checking under the same lock also
            // orders this decision against begin_admin_down().
            if !self.flags().contains(InterfaceFlags::UP) {
                driver.inner.disable_interrupts();
                drop(driver);
                crate::driver::net::napi::napi_complete(napi);
                return;
            }
            driver.inner.enable_interrupts_prepare()
        };

        match napi_complete_state(&napi) {
            CompleteState::Disabled | CompleteState::Paused => {
                // Administrative DOWN may race an in-flight poll after its
                // completion path tentatively re-enabled callbacks.
                self.device_inner
                    .inner
                    .lock_irqsave()
                    .inner
                    .disable_interrupts();
            }
            CompleteState::Missed => {
                self.device_inner
                    .inner
                    .lock_irqsave()
                    .inner
                    .disable_interrupts();
                __napi_schedule(napi);
            }
            CompleteState::Completed => {
                let mut acquired = false;
                let tx_available;
                {
                    let mut driver = self.device_inner.inner.lock_irqsave();
                    let tx_completed = driver.reap_tx_completions().unwrap_or_else(|err| {
                        error!("virtio-net TX completion failed during NAPI complete: {err:?}");
                        0
                    });
                    tx_available = tx_completed != 0;
                    let has_rx = driver.has_rx_completion().unwrap_or_else(|err| {
                        error!(
                            "virtio-net RX completion check failed during NAPI complete: {err:?}"
                        );
                        false
                    });
                    let has_work = driver.inner.interrupt_pending(interrupt_state)
                        || tx_completed != 0
                        || has_rx;
                    if has_work && napi_schedule_prep(&napi) == ScheduleState::Acquired {
                        driver.inner.disable_interrupts();
                        acquired = true;
                    }
                }
                if tx_available {
                    self.common().notify_tx_available();
                }
                if acquired {
                    __napi_schedule(napi);
                }
            }
        }
    }

    fn raw_transmit(&self, frame: &[u8]) -> Result<(), SystemError> {
        // submit_frame() owns the outgoing packet-socket tap for all virtio
        // transmit paths, including raw frames.
        self.device_inner.try_raw_transmit(frame)?;
        // AF_PACKET bypasses smoltcp's socket send path. Request this
        // NAPI-owned device to reap TX and consume an immediate response
        // without imposing a synchronous full-stack poll on other drivers.
        if let Some(napi) = self.napi_struct() {
            napi_schedule(napi);
        }
        Ok(())
    }

    // fn as_any_ref(&'static self) -> &'static dyn core::any::Any {
    //     return self;
    // }

    fn addr_assign_type(&self) -> u8 {
        return self.inner().netdevice_common.addr_assign_type;
    }

    fn net_device_type(&self) -> u16 {
        self.inner().netdevice_common.net_device_type = 1; // 以太网设备
        return self.inner().netdevice_common.net_device_type;
    }

    fn net_state(&self) -> NetDeivceState {
        return self.inner().netdevice_common.state;
    }

    fn set_net_state(&self, state: NetDeivceState) {
        self.inner().netdevice_common.state |= state;
        if state
            .intersects(NetDeivceState::__LINK_STATE_START | NetDeivceState::__LINK_STATE_NOCARRIER)
        {
            self.update_bridge_carrier();
        }
    }

    fn clear_net_state(&self, state: NetDeivceState) {
        self.inner().netdevice_common.state &= !state;
        if state
            .intersects(NetDeivceState::__LINK_STATE_START | NetDeivceState::__LINK_STATE_NOCARRIER)
        {
            self.update_bridge_carrier();
        }
    }

    fn operstate(&self) -> Operstate {
        return self.inner().netdevice_common.operstate;
    }

    fn set_operstate(&self, state: Operstate) {
        self.inner().netdevice_common.operstate = state;
    }

    fn mtu(&self) -> usize {
        self.iface_common.mtu()
    }

    fn mtu_bounds(&self) -> MtuBounds {
        MtuBounds {
            min: 68,
            max: VIRTIO_NET_IP_MTU,
        }
    }

    fn bridge_port_state(&self) -> Option<&BridgePortState> {
        Some(&self.bridge_port)
    }

    fn quiesce_admin_down(&self) {
        self.bridge_port.advance_generation();
    }

    fn supports_packet_mac_filter(&self) -> bool {
        self.rx_filter.is_some()
    }

    fn sync_receive_filter_after_link_change(&self) {
        if let Some(filter) = &self.rx_filter {
            filter.synchronize_link(self.flags().contains(InterfaceFlags::UP));
        }
    }

    fn begin_admin_down(&self) {
        self.device_inner
            .inner
            .lock_irqsave()
            .inner
            .disable_interrupts();
    }
}

impl BridgeEnableDevice for VirtioInterface {
    fn bridge_ingress_generation(&self) -> u64 {
        self.bridge_port.generation()
    }

    fn receive_from_bridge(&self, frame: &[u8]) {
        if frame.len() <= ethernet_frame_limit(frame, self.mtu()) {
            if let Some(_tx) = self.common().try_acquire_tx() {
                let _ = self.raw_transmit(frame);
            }
        }
    }

    fn enable_bridge_receive(&self) -> Result<(), SystemError> {
        self.rx_filter
            .as_ref()
            .ok_or(SystemError::EOPNOTSUPP_OR_ENOTSUP)?
            .set_bridge_mode(self.common(), true)
    }

    fn disable_bridge_receive(&self) {
        if let Some(filter) = &self.rx_filter {
            if let Err(error) = filter.set_bridge_mode(self.common(), false) {
                log::warn!("virtio-net could not disable bridge receive mode: {error:?}");
            }
        }
    }
}

impl KObject for VirtioInterface {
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
        self.iface_common.name()
    }

    fn set_name(&self, name: String) {
        self.iface_common.set_name(name);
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
