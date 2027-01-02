mod multicast;
pub use multicast::MulticastMessage;

use crate::net::socket::netlink::addr::multicast::GroupIdSet;
use crate::net::socket::netlink::kobject::message::KobjectUeventMessage;
use crate::net::socket::netlink::netfilter::{NetfilterKernelSocket, NetfilterMessage};
use crate::net::socket::netlink::route::kern::NetlinkRouteKernelSocket;
use crate::net::socket::netlink::route::message::RouteNlPacket;
use crate::process::namespace::net_namespace::NetNamespace;
use crate::process::ProcessManager;
use crate::{libs::rand, net::socket::netlink::addr::NetlinkSocketAddr};
use crate::{
    libs::rwsem::RwSem,
    net::socket::netlink::{
        receiver::{MessageQueue, MessageReceiver},
        table::multicast::MulticastGroup,
    },
};
use alloc::boxed::Box;
use alloc::collections::BTreeMap;
use alloc::fmt::Debug;
use alloc::sync::{Arc, Weak};
use alloc::vec::Vec;
use core::any::Any;
use hashbrown::HashMap;
use system_error::SystemError;

pub const MAX_ALLOWED_PROTOCOL_ID: u32 = 32;
const MAX_GROUPS: u32 = 64;

#[derive(Debug)]
pub struct NetlinkSocketTable {
    route: Arc<RwSem<ProtocolSocketTable<RouteNlPacket>>>,
    kobject_uevent: Arc<RwSem<ProtocolSocketTable<KobjectUeventMessage>>>,
    netfilter: Arc<RwSem<ProtocolSocketTable<NetfilterMessage>>>,
}

impl Default for NetlinkSocketTable {
    fn default() -> Self {
        Self {
            route: Arc::new(RwSem::new(ProtocolSocketTable::new())),
            kobject_uevent: Arc::new(RwSem::new(ProtocolSocketTable::new())),
            netfilter: Arc::new(RwSem::new(ProtocolSocketTable::new())),
        }
    }
}

impl NetlinkSocketTable {
    pub fn route(&self) -> Arc<RwSem<ProtocolSocketTable<RouteNlPacket>>> {
        self.route.clone()
    }

    pub fn kobject_uevent(&self) -> Arc<RwSem<ProtocolSocketTable<KobjectUeventMessage>>> {
        self.kobject_uevent.clone()
    }

    pub fn netfilter(&self) -> Arc<RwSem<ProtocolSocketTable<NetfilterMessage>>> {
        self.netfilter.clone()
    }
}

#[derive(Debug)]
pub struct ProtocolSocketTable<Message: Debug> {
    unicast_sockets: BTreeMap<u32, MessageReceiver<Message>>,
    multicast_groups: Box<[MulticastGroup]>,
}

impl<Message: 'static + Debug> ProtocolSocketTable<Message> {
    fn new() -> Self {
        let multicast_groups = (0u32..MAX_GROUPS).map(|_| MulticastGroup::new()).collect();
        Self {
            unicast_sockets: BTreeMap::new(),
            multicast_groups,
        }
    }

    fn bind(
        &mut self,
        socket_table: Arc<RwSem<ProtocolSocketTable<Message>>>,
        addr: &NetlinkSocketAddr,
        receiver: MessageReceiver<Message>,
    ) -> Result<BoundHandle<Message>, SystemError> {
        let port = if addr.port() != 0 {
            addr.port()
        } else {
            let mut random_port = ProcessManager::current_pid().data() as u32;
            while random_port == 0 || self.unicast_sockets.contains_key(&random_port) {
                random_port = rand::soft_rand() as u32;
            }
            random_port
        };

        if self.unicast_sockets.contains_key(&port) {
            return Err(SystemError::EADDRINUSE);
        }

        self.unicast_sockets.insert(port, receiver);

        for group_id in addr.groups().ids_iter() {
            let group = &mut self.multicast_groups[group_id as usize];
            group.add_member(port);
        }

        Ok(BoundHandle::new(socket_table, port, addr.groups()))
    }

    fn group_receivers(
        &self,
        dst_groups: GroupIdSet,
        excluded_port: Option<u32>,
    ) -> Result<Vec<MessageReceiver<Message>>, SystemError> {
        let mut receivers = Vec::new();
        for group_id in dst_groups.ids_iter() {
            let Some(group) = self.multicast_groups.get(group_id as usize) else {
                continue;
            };
            for member in group.members() {
                if Some(*member) == excluded_port {
                    continue;
                }
                if let Some(receiver) = self.unicast_sockets.get(member) {
                    receivers.try_reserve(1).map_err(|_| SystemError::ENOMEM)?;
                    receivers.push(receiver.clone());
                }
            }
        }
        Ok(receivers)
    }

    fn has_group_listeners(&self, group_id: u32) -> bool {
        group_id
            .checked_sub(1)
            .and_then(|index| self.multicast_groups.get(index as usize))
            .is_some_and(|group| !group.members().is_empty())
    }
}

#[derive(Debug)]
pub struct BoundHandle<Message: 'static + Debug> {
    socket_table: Arc<RwSem<ProtocolSocketTable<Message>>>,
    port: u32,
    groups: GroupIdSet,
}

impl<Message: 'static + Debug> BoundHandle<Message> {
    fn new(
        socket_table: Arc<RwSem<ProtocolSocketTable<Message>>>,
        port: u32,
        groups: GroupIdSet,
    ) -> Self {
        Self {
            socket_table,
            port,
            groups,
        }
    }

    pub(super) const fn port(&self) -> u32 {
        self.port
    }

    pub(super) fn addr(&self) -> NetlinkSocketAddr {
        NetlinkSocketAddr::new(self.port, self.groups)
    }

    pub(super) fn add_groups(&mut self, groups: GroupIdSet) {
        let mut protocol_sockets = self.socket_table.write();

        for group_id in groups.ids_iter() {
            let group = &mut protocol_sockets.multicast_groups[group_id as usize];
            group.add_member(self.port);
        }

        self.groups.add_groups(groups);
    }

    pub(super) fn drop_groups(&mut self, groups: GroupIdSet) {
        let mut protocol_sockets = self.socket_table.write();

        for group_id in groups.ids_iter() {
            let group = &mut protocol_sockets.multicast_groups[group_id as usize];
            group.remove_member(self.port);
        }

        self.groups.drop_groups(groups);
    }

    pub(super) fn bind_groups(&mut self, groups: GroupIdSet) {
        let mut protocol_sockets = self.socket_table.write();

        for group_id in self.groups.ids_iter() {
            let group = &mut protocol_sockets.multicast_groups[group_id as usize];
            group.remove_member(self.port);
        }

        for group_id in groups.ids_iter() {
            let group = &mut protocol_sockets.multicast_groups[group_id as usize];
            group.add_member(self.port);
        }

        self.groups = groups;
    }
}

impl<Message: 'static + Debug> Drop for BoundHandle<Message> {
    fn drop(&mut self) {
        let mut protocol_sockets = self.socket_table.write();

        protocol_sockets.unicast_sockets.remove(&self.port);

        for group_id in self.groups.ids_iter() {
            let group = &mut protocol_sockets.multicast_groups[group_id as usize];
            group.remove_member(self.port);
        }
    }
}

pub trait SupportedNetlinkProtocol: Debug {
    type Message: 'static + Send + Debug + Clone;
    type SocketState: Default + Debug + Send + Sync;

    fn multicast_group_count() -> u32;

    fn new_message_queue() -> MessageQueue<Self::Message>;

    fn message_bytes(message: &Self::Message) -> &[u8];

    fn message_source(_message: &Self::Message) -> NetlinkSocketAddr {
        NetlinkSocketAddr::new_unspecified()
    }

    fn drive_receive(_bound: &crate::net::socket::netlink::common::bound::BoundNetlink<Self>)
    where
        Self: Sized,
    {
    }

    fn userspace_send_supported() -> bool {
        false
    }

    fn send_userspace(
        _buf: Vec<u8>,
        _to: NetlinkSocketAddr,
        _netns: Arc<NetNamespace>,
        _nonblocking: bool,
        _timeout: Option<crate::time::Duration>,
    ) -> Result<usize, SystemError> {
        Err(SystemError::EOPNOTSUPP_OR_ENOTSUP)
    }

    fn check_bind(
        _addr: &NetlinkSocketAddr,
        _netns: &Arc<NetNamespace>,
    ) -> Result<(), SystemError> {
        Ok(())
    }

    fn check_connect(
        _addr: &NetlinkSocketAddr,
        _netns: &Arc<NetNamespace>,
    ) -> Result<(), SystemError> {
        Ok(())
    }

    fn check_explicit_send(
        _addr: &NetlinkSocketAddr,
        _netns: &Arc<NetNamespace>,
    ) -> Result<(), SystemError> {
        Ok(())
    }

    fn check_membership(_netns: &Arc<NetNamespace>) -> Result<(), SystemError> {
        Ok(())
    }

    fn socket_table(netns: Arc<NetNamespace>) -> Arc<RwSem<ProtocolSocketTable<Self::Message>>>;

    fn bind(
        addr: &NetlinkSocketAddr,
        receiver: MessageReceiver<Self::Message>,
        netns: Arc<NetNamespace>,
    ) -> Result<BoundHandle<Self::Message>, SystemError> {
        let socket_table = Self::socket_table(netns);
        let mut socket_table_guard = socket_table.write();
        socket_table_guard.bind(socket_table.clone(), addr, receiver)
    }

    fn unicast(
        dst_port: u32,
        message: Self::Message,
        netns: Arc<NetNamespace>,
    ) -> Result<(), SystemError> {
        Self::receiver(dst_port, netns)?.enqueue_message(message)
    }

    fn receiver(
        dst_port: u32,
        netns: Arc<NetNamespace>,
    ) -> Result<MessageReceiver<Self::Message>, SystemError> {
        Self::socket_table(netns)
            .read()
            .unicast_sockets
            .get(&dst_port)
            .filter(|receiver| !receiver.is_closed())
            .cloned()
            .ok_or(SystemError::ECONNREFUSED)
    }

    fn enqueue_dump(
        dst_port: u32,
        message: Self::Message,
        netns: Arc<NetNamespace>,
    ) -> Result<(), SystemError> {
        Self::receiver(dst_port, netns)?.enqueue_dump(message)
    }

    fn report_overrun(dst_port: u32, netns: Arc<NetNamespace>) {
        if let Ok(receiver) = Self::receiver(dst_port, netns) {
            receiver.report_overrun();
        }
    }

    fn notify_group(
        group_id: u32,
        excluded_port: u32,
        message: Self::Message,
        netns: Arc<NetNamespace>,
    ) where
        Self::Message: MulticastMessage,
    {
        let Some(index) = group_id.checked_sub(1).filter(|index| *index < MAX_GROUPS) else {
            return;
        };
        let table = Self::socket_table(netns);
        let receivers = table
            .read()
            .group_receivers(GroupIdSet::new_u64(1u64 << index), Some(excluded_port));
        if let Ok(receivers) = receivers {
            for receiver in receivers {
                let _ = receiver.enqueue_message(message.clone());
            }
        }
    }

    fn report_group_overrun(group_id: u32, excluded_port: u32, netns: Arc<NetNamespace>) {
        let Some(index) = group_id.checked_sub(1).filter(|index| *index < MAX_GROUPS) else {
            return;
        };
        let table = Self::socket_table(netns);
        let receivers = table
            .read()
            .group_receivers(GroupIdSet::new_u64(1u64 << index), Some(excluded_port));
        if let Ok(receivers) = receivers {
            for receiver in receivers {
                receiver.report_overrun();
            }
        }
    }

    fn has_group_listeners(group_id: u32, netns: Arc<NetNamespace>) -> bool {
        Self::socket_table(netns)
            .read()
            .has_group_listeners(group_id)
    }

    //todo 多播消息用
    #[allow(unused)]
    fn multicast(
        dst_groups: GroupIdSet,
        message: Self::Message,
        netns: Arc<NetNamespace>,
    ) -> Result<(), SystemError>
    where
        Self::Message: MulticastMessage,
    {
        let table = Self::socket_table(netns);
        let receivers = table.read().group_receivers(dst_groups, None)?;
        let mut result = Ok(());
        for receiver in receivers {
            if let Err(error) = receiver.enqueue_message(message.clone()) {
                result = Err(error);
            }
        }
        result
    }
}

#[derive(Debug)]
pub struct NetlinkRouteProtocol;

impl SupportedNetlinkProtocol for NetlinkRouteProtocol {
    type Message = RouteNlPacket;
    type SocketState = crate::net::socket::netlink::route::dump::RouteSocketState;

    fn message_bytes(message: &Self::Message) -> &[u8] {
        message.as_bytes()
    }
    fn message_source(message: &Self::Message) -> NetlinkSocketAddr {
        message.source()
    }
    fn drive_receive(bound: &crate::net::socket::netlink::common::bound::BoundNetlink<Self>) {
        bound.protocol_state.drive_if_queue_empty(
            &bound.receive_queue,
            bound.handle.port(),
            &bound.netns,
        );
    }

    fn multicast_group_count() -> u32 {
        33
    }

    fn new_message_queue() -> MessageQueue<Self::Message> {
        MessageQueue::new(RouteNlPacket::queue_charge)
    }

    fn check_connect(
        addr: &NetlinkSocketAddr,
        netns: &Arc<NetNamespace>,
    ) -> Result<(), SystemError> {
        if addr.port() != 0 || !addr.groups().is_empty() {
            Self::check_group_send_permission(netns)?;
        }
        Ok(())
    }

    fn check_explicit_send(
        addr: &NetlinkSocketAddr,
        netns: &Arc<NetNamespace>,
    ) -> Result<(), SystemError> {
        Self::check_connect(addr, netns)
    }

    fn socket_table(netns: Arc<NetNamespace>) -> Arc<RwSem<ProtocolSocketTable<Self::Message>>> {
        netns.netlink_socket_table().route()
    }
}

impl NetlinkRouteProtocol {
    pub(super) fn check_group_send_permission(
        netns: &Arc<NetNamespace>,
    ) -> Result<(), SystemError> {
        use crate::process::cred::CAPFlags;
        if ProcessManager::current_cred()
            .has_capability_in_ns(netns.user_ns(), CAPFlags::CAP_NET_ADMIN)
        {
            Ok(())
        } else {
            Err(SystemError::EPERM)
        }
    }
}

#[derive(Debug)]
pub struct NetlinkKobjectUeventProtocol;

#[derive(Debug)]
pub struct NetlinkNetfilterProtocol;

type UeventTable = RwSem<ProtocolSocketTable<KobjectUeventMessage>>;

// A netns may be released on its NAPI stack. Retain only weak table
// references and reclaim expired entries on the next bind.
static UNTAGGED_UEVENT_TABLES: RwSem<Vec<Weak<UeventTable>>> = RwSem::new(Vec::new());

impl NetlinkKobjectUeventProtocol {
    pub(crate) fn broadcast_untagged(message: KobjectUeventMessage) -> Result<(), SystemError> {
        let tables = {
            let registry = UNTAGGED_UEVENT_TABLES.read();
            let mut tables = Vec::new();
            tables
                .try_reserve_exact(registry.len())
                .map_err(|_| SystemError::ENOMEM)?;
            tables.extend(registry.iter().filter_map(Weak::upgrade));
            tables
        };
        // Snapshot each table separately. No registry or table lock may be
        // held when enqueueing wakes a receiver or dispatches async signals.
        let mut result = Ok(());
        for table in tables {
            let receivers = table.read().group_receivers(GroupIdSet::new(1), None);
            match receivers {
                Ok(receivers) => {
                    for receiver in receivers {
                        // A closed or congested listener cannot block its peers.
                        let _ = receiver.enqueue_message(message.clone());
                    }
                }
                Err(error) => result = Err(error),
            }
        }
        result
    }
}

impl SupportedNetlinkProtocol for NetlinkKobjectUeventProtocol {
    type Message = KobjectUeventMessage;
    type SocketState = ();

    fn bind(
        addr: &NetlinkSocketAddr,
        receiver: MessageReceiver<Self::Message>,
        netns: Arc<NetNamespace>,
    ) -> Result<BoundHandle<Self::Message>, SystemError> {
        use crate::process::namespace::user_namespace::INIT_USER_NAMESPACE;
        let table = netns.netlink_socket_table().kobject_uevent();
        // Linux uevent_net_init selects the netns owner, not the opener.
        // Bind also covers sockets joining multicast group 1 later.
        if Arc::ptr_eq(netns.user_ns(), &INIT_USER_NAMESPACE) {
            let weak = Arc::downgrade(&table);
            let mut registry = UNTAGGED_UEVENT_TABLES.write();
            registry.retain(|entry| entry.strong_count() != 0);
            if !registry.iter().any(|entry| entry.ptr_eq(&weak)) {
                registry.try_reserve(1).map_err(|_| SystemError::ENOMEM)?;
                registry.push(weak);
            }
        }
        let mut sockets = table.write();
        sockets.bind(table.clone(), addr, receiver)
    }

    fn message_bytes(message: &Self::Message) -> &[u8] {
        message.as_bytes()
    }

    fn new_message_queue() -> MessageQueue<Self::Message> {
        MessageQueue::new(KobjectUeventMessage::queue_charge)
    }

    fn userspace_send_supported() -> bool {
        true
    }

    fn send_userspace(
        buf: Vec<u8>,
        to: NetlinkSocketAddr,
        netns: Arc<NetNamespace>,
        nonblocking: bool,
        timeout: Option<crate::time::Duration>,
    ) -> Result<usize, SystemError> {
        crate::net::socket::netlink::kobject::send_userspace(buf, to, netns, nonblocking, timeout)
    }

    fn multicast_group_count() -> u32 {
        1
    }

    fn socket_table(netns: Arc<NetNamespace>) -> Arc<RwSem<ProtocolSocketTable<Self::Message>>> {
        netns.netlink_socket_table().kobject_uevent()
    }
}

pub fn is_valid_protocol(protocol: u32) -> bool {
    protocol < MAX_ALLOWED_PROTOCOL_ID
}

pub trait NetlinkKernelSocket: Debug + Send + Sync {
    fn protocol(&self) -> StandardNetlinkProtocol;

    /// 用于实现动态转换
    fn as_any_ref(&self) -> &dyn Any;
}

/// 为一个网络命名空间生成支持的 Netlink 内核套接字
pub fn generate_supported_netlink_kernel_sockets() -> HashMap<u32, Arc<dyn NetlinkKernelSocket>> {
    let mut sockets: HashMap<u32, Arc<dyn NetlinkKernelSocket>> =
        HashMap::with_capacity(MAX_ALLOWED_PROTOCOL_ID as usize);
    let route_socket = Arc::new(NetlinkRouteKernelSocket::new());
    sockets.insert(route_socket.protocol().into(), route_socket);

    let netfilter_socket = Arc::new(NetfilterKernelSocket);
    sockets.insert(netfilter_socket.protocol().into(), netfilter_socket);

    // Add other supported netlink kernel sockets here
    sockets
}

#[expect(non_camel_case_types)]
#[repr(u32)]
#[derive(Debug, Clone, Copy)]
pub enum StandardNetlinkProtocol {
    /// Routing/device hook
    ROUTE = 0,
    /// Unused number
    UNUSED = 1,
    /// Reserved for user mode socket protocols
    USERSOCK = 2,
    /// Unused number, formerly ip_queue
    FIREWALL = 3,
    /// Socket monitoring
    SOCK_DIAG = 4,
    /// Netfilter/iptables ULOG
    NFLOG = 5,
    /// IPsec
    XFRM = 6,
    /// SELinux event notifications
    SELINUX = 7,
    /// Open-iSCSI
    ISCSI = 8,
    /// Auditing
    AUDIT = 9,
    FIB_LOOKUP = 10,
    CONNECTOR = 11,
    /// Netfilter subsystem
    NETFILTER = 12,
    IP6_FW = 13,
    /// DECnet routing messages
    DNRTMSG = 14,
    /// Kernel messages to userspace
    KOBJECT_UEVENT = 15,
    GENERIC = 16,
    /// Leave room for NETLINK_DM (DM Events)
    /// SCSI Transports
    SCSITRANSPORT = 18,
    ECRYPTFS = 19,
    RDMA = 20,
    /// Crypto layer
    CRYPTO = 21,
    /// SMC monitoring
    SMC = 22,
}

impl From<StandardNetlinkProtocol> for u32 {
    fn from(value: StandardNetlinkProtocol) -> Self {
        value as u32
    }
}

impl TryFrom<u32> for StandardNetlinkProtocol {
    type Error = ();

    fn try_from(value: u32) -> Result<Self, Self::Error> {
        match value {
            0 => Ok(StandardNetlinkProtocol::ROUTE),
            1 => Ok(StandardNetlinkProtocol::UNUSED),
            2 => Ok(StandardNetlinkProtocol::USERSOCK),
            3 => Ok(StandardNetlinkProtocol::FIREWALL),
            4 => Ok(StandardNetlinkProtocol::SOCK_DIAG),
            5 => Ok(StandardNetlinkProtocol::NFLOG),
            6 => Ok(StandardNetlinkProtocol::XFRM),
            7 => Ok(StandardNetlinkProtocol::SELINUX),
            8 => Ok(StandardNetlinkProtocol::ISCSI),
            9 => Ok(StandardNetlinkProtocol::AUDIT),
            10 => Ok(StandardNetlinkProtocol::FIB_LOOKUP),
            11 => Ok(StandardNetlinkProtocol::CONNECTOR),
            12 => Ok(StandardNetlinkProtocol::NETFILTER),
            13 => Ok(StandardNetlinkProtocol::IP6_FW),
            14 => Ok(StandardNetlinkProtocol::DNRTMSG),
            15 => Ok(StandardNetlinkProtocol::KOBJECT_UEVENT),
            16 => Ok(StandardNetlinkProtocol::GENERIC),
            18 => Ok(StandardNetlinkProtocol::SCSITRANSPORT),
            19 => Ok(StandardNetlinkProtocol::ECRYPTFS),
            20 => Ok(StandardNetlinkProtocol::RDMA),
            21 => Ok(StandardNetlinkProtocol::CRYPTO),
            22 => Ok(StandardNetlinkProtocol::SMC),
            _ => Err(()),
        }
    }
}
