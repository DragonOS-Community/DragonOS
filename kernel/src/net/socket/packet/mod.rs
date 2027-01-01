//! AF_PACKET sockets.
mod binding;
mod fanout;
mod mreq;
mod ring;
mod rx;
mod sockopt;
mod tx;
mod uapi;

use alloc::collections::VecDeque;
use alloc::sync::{Arc, Weak};
use alloc::vec::Vec;
use core::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicUsize, Ordering};
use system_error::SystemError;

use crate::cbpf::SockFilter;
use crate::driver::net::Iface;
use crate::filesystem::epoll::EPollEventType;
use crate::filesystem::vfs::{fasync::FAsyncItems, vcore::generate_inode_id, InodeId};
use crate::libs::{mutex::Mutex, rwsem::RwSem, wait_queue::WaitQueue};
use crate::net::socket::common::EPollItems;
use crate::net::socket::endpoint::Endpoint;
use crate::net::socket::{Socket, SocketInodeMetadata, PMSG, PSOCK, PSOL};
use crate::process::cred::CAPFlags;
use crate::process::namespace::net_namespace::NetNamespace;
use crate::process::ProcessManager;
use crate::rcu::RcuOptionArcSlot;

pub(crate) use fanout::{membership_value, FanoutGroup, FanoutJoinParams};
pub use ring::RingWriteResult;
#[allow(unused_imports)]
pub use uapi::{
    eth_protocol, fanout_flag, fanout_mode, packet_mreq_type, packet_option, PacketMreq,
    PacketType, SockAddrLl, TpacketAuxdata,
};

const DEFAULT_RX_BUFFER_SIZE: usize = 256 * 1024;
const DEFAULT_TX_BUFFER_SIZE: usize = 256 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PacketSocketType {
    Raw,
    Dgram,
}

/// Metadata captured at the packet-tap boundary. Keeping this structure
/// `Copy` lets the NAPI receive path pass device information to every packet
/// socket without consulting the sleepable netdevice registry.
#[derive(Debug, Clone, Copy)]
pub(crate) struct PacketIngressMetadata {
    pub ifindex: u32,
    pub hatype: u16,
    pub pkt_type: PacketType,
}

impl PacketIngressMetadata {
    #[inline]
    fn from_iface(iface: &Arc<dyn Iface>, pkt_type: PacketType) -> Self {
        Self {
            ifindex: iface.nic_id() as u32,
            hatype: iface.type_() as u16,
            pkt_type,
        }
    }
}

#[derive(Debug, Clone, Default)]
pub struct PacketMetadata {
    pub src_mac: [u8; 6],
    #[allow(dead_code)]
    pub dst_mac: [u8; 6],
    pub protocol: u16,
    pub ifindex: u32,
    pub hatype: u16,
    pub pkt_type: PacketType,
    pub wire_len: usize,
    #[allow(dead_code)]
    pub mac_offset: usize,
    pub net_offset: usize,
    pub vlan_tci: u16,
    pub vlan_tpid: u16,
}

#[derive(Debug, Clone)]
pub struct ReceivedPacket {
    pub data: alloc::vec::Vec<u8>,
    pub metadata: PacketMetadata,
    accounted_bytes: usize,
}

#[derive(Debug, Default)]
pub struct PacketSocketOptions {
    pub auxdata: bool,
}

#[cast_to([sync] Socket)]
#[derive(Debug)]
pub struct PacketSocket {
    pub(super) sock_type: PacketSocketType,
    pub(super) binding: binding::PacketBinding,
    pub(super) bind_lock: Mutex<()>,
    pub(super) bound_iface: RwSem<Option<Arc<dyn Iface>>>,
    pub(super) rx_buffer: Mutex<VecDeque<ReceivedPacket>>,
    pending_error: crate::net::socket::common::PendingError,
    pub(super) rx_buffer_bytes: AtomicUsize,
    pub(super) send_buffer_bytes: AtomicUsize,
    pub(super) recv_buffer_bytes: AtomicUsize,
    pub(super) options: RwSem<PacketSocketOptions>,
    pub(super) stats_packets: AtomicU32,
    pub(super) stats_drops: AtomicU32,
    pub(super) nonblock: AtomicBool,
    pub(super) send_timeout_ticks: AtomicU64,
    pub(super) recv_timeout_ticks: AtomicU64,
    pub(super) wait_queue: WaitQueue,
    memberships: Mutex<mreq::PacketMembershipState>,
    inode_id: InodeId,
    inode_metadata: SocketInodeMetadata,
    open_files: AtomicUsize,
    fsnotify_watches: AtomicUsize,
    pub(super) self_ref: Weak<Self>,
    pub(super) netns: Arc<NetNamespace>,
    /// cBPF filter program; an empty slot is the single source of truth for “not installed”.
    pub(super) filter: RcuOptionArcSlot<Vec<SockFilter>>,
    /// Serializes SO_ATTACH_FILTER, SO_DETACH_FILTER, and SO_LOCK_FILTER.
    pub(super) filter_locked: Mutex<bool>,
    /// Control-plane PACKET_FANOUT state: bit 32 marks active membership and
    /// the low 32 bits are the Linux getsockopt encoding.
    pub(super) fanout_membership: AtomicU64,
    /// Writer/cleanup lifecycle marker. The NAPI delivery path uses this bit
    /// to reject inactive entries retained by an older topology snapshot.
    registry_active: AtomicBool,
    epoll_items: EPollItems,
    fasync_items: FAsyncItems,
    /// Serializes slow RX-ring control transactions without blocking ingress,
    /// which only holds [`ring_state`] for short snapshots or commits.
    pub(super) ring_control_lock: Mutex<()>,
    pub(super) ring_state: Mutex<ring::RingState>,
    /// Stable mmap fault operations. Dynamic backing remains owned by the
    /// active `PacketRingInstance` in `ring_state`.
    mmap_fs: Arc<ring::PacketFakeFs>,
}

impl PacketSocket {
    pub fn new(sock_type: PSOCK, protocol: u16, nonblock: bool) -> Result<Arc<Self>, SystemError> {
        if !ProcessManager::current_cred().has_capability(CAPFlags::CAP_NET_RAW) {
            return Err(SystemError::EPERM);
        }
        let sock_type = match sock_type {
            PSOCK::Raw => PacketSocketType::Raw,
            PSOCK::Datagram => PacketSocketType::Dgram,
            _ => return Err(SystemError::ESOCKTNOSUPPORT),
        };
        let netns = ProcessManager::current_netns();
        let inode_id = generate_inode_id();
        let socket = Arc::new_cyclic(|me| Self {
            sock_type,
            binding: binding::PacketBinding::new(0, protocol),
            bind_lock: Mutex::new(()),
            bound_iface: RwSem::new(None),
            rx_buffer: Mutex::new(VecDeque::new()),
            pending_error: Default::default(),
            rx_buffer_bytes: AtomicUsize::new(0),
            send_buffer_bytes: AtomicUsize::new(DEFAULT_TX_BUFFER_SIZE),
            recv_buffer_bytes: AtomicUsize::new(DEFAULT_RX_BUFFER_SIZE),
            options: RwSem::new(PacketSocketOptions::default()),
            stats_packets: AtomicU32::new(0),
            stats_drops: AtomicU32::new(0),
            nonblock: AtomicBool::new(nonblock),
            send_timeout_ticks: AtomicU64::new(crate::net::socket::common::INFINITE_TIMEOUT_TICKS),
            recv_timeout_ticks: AtomicU64::new(crate::net::socket::common::INFINITE_TIMEOUT_TICKS),
            wait_queue: WaitQueue::default(),
            memberships: Mutex::new(mreq::PacketMembershipState::default()),
            inode_id,
            inode_metadata: SocketInodeMetadata::new(inode_id),
            open_files: AtomicUsize::new(0),
            fsnotify_watches: AtomicUsize::new(0),
            self_ref: me.clone(),
            netns,
            fanout_membership: AtomicU64::new(0),
            registry_active: AtomicBool::new(true),
            epoll_items: EPollItems::default(),
            filter: RcuOptionArcSlot::new_none(),
            filter_locked: Mutex::new(false),
            fasync_items: FAsyncItems::default(),
            ring_control_lock: Mutex::new(()),
            ring_state: Mutex::new(ring::RingState::new()),
            mmap_fs: Arc::new(ring::PacketFakeFs),
        });
        socket
            .netns
            .register_packet_socket(socket.self_ref.clone())?;
        Ok(socket)
    }
    pub fn is_nonblock(&self) -> bool {
        self.nonblock.load(Ordering::Relaxed)
    }

    pub(crate) fn is_packet_registry_active(&self) -> bool {
        self.registry_active.load(Ordering::Acquire)
    }

    pub(crate) fn deactivate_packet_registry(&self) {
        self.registry_active.store(false, Ordering::Release);
    }
    /// Returns the configured receive timeout in scheduler ticks, or None for infinite wait.
    pub(super) fn recv_timeout_ticks(&self) -> Option<u64> {
        let ticks = self.recv_timeout_ticks.load(Ordering::Relaxed);
        if ticks == crate::net::socket::common::INFINITE_TIMEOUT_TICKS {
            None
        } else {
            Some(ticks)
        }
    }
    pub fn netns(&self) -> Arc<NetNamespace> {
        self.netns.clone()
    }
    pub fn self_ref(&self) -> Weak<Self> {
        self.self_ref.clone()
    }

    /// Called by `PacketFakeFs::vma_close` when a VMA covering the ring is
    /// torn down. Decrements the mapped count so teardown can proceed.
    pub fn ring_vma_opened(&self) {
        let mut state = self.ring_state.lock();
        state.mapped = state
            .mapped
            .checked_add(1)
            .expect("packet ring VMA count overflow");
    }

    pub fn ring_vma_closed(&self) {
        let mut state = self.ring_state.lock();
        state.mapped = state
            .mapped
            .checked_sub(1)
            .expect("packet ring VMA close without matching open");
    }
}

/// Classify an Ethernet frame once at the AF_PACKET ingress boundary.
pub fn classify_packet(frame: &[u8], iface: &Arc<dyn Iface>) -> PacketType {
    if frame.len() < 6 {
        return PacketType::Host;
    }
    let dst = &frame[..6];
    if dst == [0xff; 6] {
        PacketType::Broadcast
    } else if dst[0] & 1 != 0 {
        PacketType::Multicast
    } else if dst == iface.mac().as_bytes() {
        PacketType::Host
    } else {
        PacketType::OtherHost
    }
}

/// Common AF_PACKET tap for Ethernet netdevices.
pub fn deliver_to_packet_sockets(iface: &Arc<dyn Iface>, frame: &[u8], pkt_type: PacketType) {
    if let Some(netns) = iface.net_namespace() {
        if let Some(tap) = netns.packet_tap() {
            tap.deliver(PacketIngressMetadata::from_iface(iface, pkt_type), frame);
        }
    }
}

pub fn packet_sockets_active(iface: &Arc<dyn Iface>) -> bool {
    iface
        .net_namespace()
        .is_some_and(|netns| netns.has_packet_sockets())
}

/// DragonOS loopback uses smoltcp's IP medium. Linux AF_PACKET exposes a
/// link-layer view, so synthesize the minimal loopback Ethernet header here.
pub fn deliver_ip_to_packet_sockets(iface: &Arc<dyn Iface>, packet: &[u8], pkt_type: PacketType) {
    let Some(netns) = iface.net_namespace() else {
        return;
    };
    let Some(tap) = netns.packet_tap() else {
        return;
    };
    let protocol = match packet.first().map(|byte| byte >> 4) {
        Some(4) => eth_protocol::ETH_P_IP,
        Some(6) => eth_protocol::ETH_P_IPV6,
        _ => return,
    };
    let mut frame = Vec::new();
    if frame.try_reserve_exact(14 + packet.len()).is_err() {
        return;
    }
    frame.resize(12, 0);
    frame.extend_from_slice(&protocol.to_be_bytes());
    frame.extend_from_slice(packet);
    tap.deliver(PacketIngressMetadata::from_iface(iface, pkt_type), &frame);
}

impl Socket for PacketSocket {
    fn check_recv_flags(&self, flags: PMSG) -> Result<(), SystemError> {
        // Linux packet_recvmsg checks the raw allowlist before selecting a
        // receive source. Unknown bits must survive syscall decoding.
        let allowed = PMSG::PEEK | PMSG::DONTWAIT | PMSG::TRUNC | PMSG::ERRQUEUE;
        if flags.bits() & !allowed.bits() != 0 {
            return Err(SystemError::EINVAL);
        }
        if flags.contains(PMSG::ERRQUEUE) {
            // There is currently no packet timestamp/error producer. The empty
            // error queue never waits or consumes an ordinary queue packet.
            return Err(SystemError::EAGAIN_OR_EWOULDBLOCK);
        }
        Ok(())
    }

    fn set_nonblocking(&self, nonblocking: bool) {
        self.nonblock.store(nonblocking, Ordering::Relaxed);
    }

    fn uses_ipv4_ifreq(&self) -> bool {
        true
    }

    fn netns(&self) -> Arc<NetNamespace> {
        PacketSocket::netns(self)
    }

    fn take_hard_error(&self) -> Option<SystemError> {
        self.pending_error.take()
    }

    fn set_hard_error(&self, error: SystemError) {
        self.pending_error.set(error);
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
    fn bind(&self, endpoint: Endpoint) -> Result<(), SystemError> {
        self.bind_endpoint(endpoint)
    }
    fn send_buffer_size(&self) -> usize {
        self.send_buffer_bytes.load(Ordering::Relaxed)
    }
    fn recv_buffer_size(&self) -> usize {
        self.recv_buffer_bytes.load(Ordering::Relaxed)
    }
    fn connect(&self, _: Endpoint) -> Result<(), SystemError> {
        Err(SystemError::EOPNOTSUPP_OR_ENOTSUP)
    }
    fn send(&self, b: &[u8], f: PMSG) -> Result<usize, SystemError> {
        self.send_packet(b, f, None)
    }
    fn send_to(&self, b: &[u8], f: PMSG, a: Endpoint) -> Result<usize, SystemError> {
        self.send_endpoint(b, f, a)
    }
    fn validate_send_buffer_len(
        &self,
        len: usize,
        address: Option<&Endpoint>,
    ) -> Result<(), SystemError> {
        self.validate_packet_send_len(len, address)
    }
    fn send_user_buffer(
        &self,
        reader: &crate::syscall::user_access::UserBufferReader<'_>,
        len: usize,
        flags: PMSG,
        address: Option<Endpoint>,
    ) -> Result<usize, SystemError> {
        self.send_packet_user_buffer(reader, len, flags, address)
    }
    fn recv(&self, b: &mut [u8], f: PMSG) -> Result<usize, SystemError> {
        self.recv_packet(b, f)
    }
    fn recv_from_user_buffer(
        &self,
        buffer: &mut crate::syscall::user_buffer::UserBuffer<'_>,
        flags: PMSG,
    ) -> Result<(usize, Endpoint), SystemError> {
        if let Err(error) = super::recv_buffer::check_record_buffer(buffer) {
            self.check_recv_flags(flags)?;
            return Err(error);
        }
        self.recv_packet_into(flags, |data| super::recv_buffer::copy_record(buffer, data))
    }
    fn recv_from(
        &self,
        b: &mut [u8],
        f: PMSG,
        _: Option<Endpoint>,
    ) -> Result<(usize, Endpoint), SystemError> {
        self.recv_packet_into(f, |data| {
            let n = b.len().min(data.len());
            b[..n].copy_from_slice(&data[..n]);
            Ok(n)
        })
    }
    fn do_close(&self) -> Result<(), SystemError> {
        self.close_binding()
    }
    fn remote_endpoint(&self) -> Result<Endpoint, SystemError> {
        Err(SystemError::ENOTCONN)
    }
    fn local_endpoint(&self) -> Result<Endpoint, SystemError> {
        self.packet_local_endpoint()
    }
    fn recv_msg(
        &self,
        m: &mut crate::net::posix::MsgHdr,
        f: PMSG,
        iovs: &crate::syscall::iov::IoVecs,
        deadline: Option<crate::time::Instant>,
    ) -> Result<usize, SystemError> {
        self.recv_packet_msg(m, f, iovs, deadline)
    }
    fn send_msg(
        &self,
        msg: crate::net::socket::SendMessage<'_>,
        f: PMSG,
    ) -> Result<usize, SystemError> {
        self.send_packet_msg(msg, f)
    }
    fn epoll_items(&self) -> &EPollItems {
        &self.epoll_items
    }
    fn fasync_items(&self) -> &FAsyncItems {
        &self.fasync_items
    }
    fn check_io_event(&self) -> EPollEventType {
        self.packet_io_event()
    }
    fn socket_inode_id(&self) -> InodeId {
        self.inode_id
    }
    fn inode_metadata(&self) -> &SocketInodeMetadata {
        &self.inode_metadata
    }
    fn option(&self, l: PSOL, n: usize, v: &mut [u8]) -> Result<usize, SystemError> {
        self.packet_option(l, n, v)
    }
    fn set_option(&self, l: PSOL, n: usize, v: &[u8]) -> Result<(), SystemError> {
        self.set_packet_option(l, n, v)
    }
    fn mmap_layout(&self) -> Option<crate::net::socket::base::SocketMmapLayout> {
        let state = self.ring_state.lock();
        state
            .ring
            .as_ref()
            .map(|ring| crate::net::socket::base::SocketMmapLayout {
                page_cache: ring.page_cache().clone(),
                size: ring.total_size(),
            })
    }
    fn mmap_fs(&self) -> Option<Arc<dyn crate::filesystem::vfs::FileSystem>> {
        Some(self.mmap_fs.clone())
    }
    fn mmap_validate(&self, len: usize, offset: usize) -> Result<(), SystemError> {
        let mut state = self.ring_state.lock();
        let Some(ring_arc) = state.ring.as_ref() else {
            return Err(SystemError::EINVAL);
        };
        // Linux packet_mmap(): offset must be 0 and length must equal the
        // total ring size. Partial mappings or non-zero offsets are EINVAL.
        let ring_size = ring_arc.total_size();
        if offset != 0 || len != ring_size {
            return Err(SystemError::EINVAL);
        }
        state.mapped = state
            .mapped
            .checked_add(1)
            .expect("packet ring VMA count overflow");
        Ok(())
    }
}
