//! Linux-compatible network-device ioctls shared by all socket families.
//!
//! Query commands read the namespace captured by the socket at creation time,
//! matching Linux `sock_net(sk)`. Query commands return one device property
//! through the `ifreq` union. Mutation commands only translate the ABI and
//! delegate to the same RTNL-serialized link and address cores as rtnetlink.

use alloc::{sync::Arc, vec::Vec};
use core::mem::size_of;

use smoltcp::wire::{IpCidr, Ipv4Address, Ipv4Cidr};
use system_error::SystemError;

use crate::{
    driver::net::{types::InterfaceFlags, Iface},
    net::{
        link::{LinkFlagsUpdate, LinkMtuUpdate, LinkTarget, LinkUpdate},
        posix::SockAddrIn,
        socket::IFNAMSIZ,
    },
    process::{
        cred::{ns_capable, CAPFlags},
        namespace::net_namespace::NetNamespace,
    },
    syscall::user_access::{UserBufferReader, UserBufferWriter},
};

pub(super) const SIOCGIFCONF: u32 = 0x8912;
pub(super) const SIOCGIFFLAGS: u32 = 0x8913;
pub(super) const SIOCSIFFLAGS: u32 = 0x8914;
pub(super) const SIOCGIFADDR: u32 = 0x8915;
pub(super) const SIOCSIFADDR: u32 = 0x8916;
pub(super) const SIOCGIFBRDADDR: u32 = 0x8919;
pub(super) const SIOCGIFNETMASK: u32 = 0x891b;
pub(super) const SIOCGIFMTU: u32 = 0x8921;
pub(super) const SIOCSIFMTU: u32 = 0x8922;
pub(super) const SIOCGIFHWADDR: u32 = 0x8927;
pub(super) const SIOCGIFINDEX: u32 = 0x8933;
pub(super) const SIOCGIFTXQLEN: u32 = 0x8942;

/// Native x86_64 Linux `struct ifreq` layout.
#[repr(C)]
#[derive(Debug, Clone, Copy)]
struct IfReq {
    ifr_name: [u8; IFNAMSIZ],
    ifr_ifru: [u8; 24],
}

const _: () = assert!(size_of::<IfReq>() == 40);

impl Default for IfReq {
    fn default() -> Self {
        Self {
            ifr_name: [0; IFNAMSIZ],
            ifr_ifru: [0; 24],
        }
    }
}

impl IfReq {
    fn full_name_bytes(&mut self) -> &[u8] {
        self.ifr_name[IFNAMSIZ - 1] = 0;
        let nul = self
            .ifr_name
            .iter()
            .position(|byte| *byte == 0)
            .unwrap_or(IFNAMSIZ);
        &self.ifr_name[..nul]
    }

    fn canonical_name_bytes(&mut self) -> &[u8] {
        let name = self.full_name_bytes();
        let alias = name
            .iter()
            .position(|byte| *byte == b':')
            .unwrap_or(name.len());
        &name[..alias]
    }

    fn lookup_name(&mut self) -> Result<&str, SystemError> {
        let name =
            core::str::from_utf8(self.canonical_name_bytes()).map_err(|_| SystemError::ENODEV)?;
        if name.is_empty() {
            return Err(SystemError::ENODEV);
        }
        Ok(name)
    }

    fn set_i32(&mut self, value: i32) {
        self.ifr_ifru[..size_of::<i32>()].copy_from_slice(&value.to_ne_bytes());
    }

    fn get_i32(&self) -> i32 {
        i32::from_ne_bytes(
            self.ifr_ifru[..size_of::<i32>()]
                .try_into()
                .expect("ifreq union contains an i32"),
        )
    }

    fn get_flags(&self) -> InterfaceFlags {
        let value = i16::from_ne_bytes(
            self.ifr_ifru[..size_of::<i16>()]
                .try_into()
                .expect("ifreq union contains an i16"),
        );
        InterfaceFlags::from_bits_truncate((value as u16) as u32)
    }

    fn set_flags(&mut self, flags: u32) {
        let flags = flags as i16;
        self.ifr_ifru[..size_of::<i16>()].copy_from_slice(&flags.to_ne_bytes());
    }

    fn set_hwaddr(&mut self, iface: &Arc<dyn Iface>) {
        let family = iface.type_() as u16;
        self.ifr_ifru[..size_of::<u16>()].copy_from_slice(&family.to_ne_bytes());
        self.ifr_ifru[size_of::<u16>()..size_of::<u16>() + 6]
            .copy_from_slice(iface.mac().as_bytes());
    }

    fn set_name(&mut self, name: &str) {
        let bytes = name.as_bytes();
        let len = bytes.len().min(IFNAMSIZ - 1);
        self.ifr_name[..len].copy_from_slice(&bytes[..len]);
    }

    fn ipv4_addr(&self) -> Option<Ipv4Address> {
        let bytes = &self.ifr_ifru;
        (u16::from_ne_bytes([bytes[0], bytes[1]]) == super::AddressFamily::INet as u16)
            .then(|| Ipv4Address::new(bytes[4], bytes[5], bytes[6], bytes[7]))
    }

    fn set_sockaddr_in(&mut self, addr: &SockAddrIn) {
        let bytes = unsafe {
            core::slice::from_raw_parts(
                addr as *const SockAddrIn as *const u8,
                size_of::<SockAddrIn>(),
            )
        };
        self.ifr_ifru[..size_of::<SockAddrIn>()].copy_from_slice(bytes);
    }
}

fn read_ifreq(data: usize) -> Result<IfReq, SystemError> {
    let reader = UserBufferReader::new(data as *const IfReq, size_of::<IfReq>(), true)?;
    reader.buffer_protected(0)?.read_one(0)
}

fn write_ifreq(data: usize, ifreq: &IfReq) -> Result<(), SystemError> {
    let mut writer = UserBufferWriter::new(data as *mut IfReq, size_of::<IfReq>(), true)?;
    writer.buffer_protected(0)?.write_one(0, ifreq)
}

fn find_iface(netns: &Arc<NetNamespace>, name: &str) -> Result<Arc<dyn Iface>, SystemError> {
    netns
        .device_list()
        .iter()
        .find_map(|(_, iface)| (iface.iface_name() == name).then(|| iface.clone()))
        .ok_or(SystemError::ENODEV)
}

fn ipv4_sockaddr_in(addr: Ipv4Address) -> SockAddrIn {
    SockAddrIn {
        sin_family: 2,
        sin_port: 0,
        sin_addr: u32::from_ne_bytes(addr.octets()),
        sin_zero: [0; 8],
    }
}

// Match devinet_ioctl: prefer an exact IPv4 address within the requested
// label, then fall back to the first address carrying that label.
fn lookup_ipv4_ifaddr(
    iface: &Arc<dyn Iface>,
    label: &[u8],
    preferred: Option<Ipv4Address>,
) -> Option<(Ipv4Cidr, Option<Ipv4Address>)> {
    let default_label = iface.iface_name();
    let smol = iface.smol_iface().lock();
    let metadata = iface.common().address_metadata().lock();
    let mut first = None;
    for cidr in smol.ip_addrs() {
        let IpCidr::Ipv4(v4) = cidr else { continue };
        let entry = metadata.iter().find(|entry| entry.cidr == *cidr);
        let name = entry
            .and_then(|entry| entry.label.as_ref())
            .map_or(default_label.as_bytes(), |name| name.as_bytes());
        if name != label {
            continue;
        }
        let address = (*v4, entry.and_then(|entry| entry.broadcast));
        if preferred.is_none() || preferred == Some(v4.address()) {
            return Some(address);
        }
        first.get_or_insert(address);
    }
    first
}

pub(super) fn handle_netdev_query(
    netns: Arc<NetNamespace>,
    cmd: u32,
    data: usize,
) -> Result<usize, SystemError> {
    let mut ifreq = read_ifreq(data)?;
    // Serialize address selection with renames and address changes. Keep
    // user copies outside RTNL and leave other device queries unchanged.
    let guard =
        matches!(cmd, SIOCGIFADDR | SIOCGIFBRDADDR | SIOCGIFNETMASK).then(crate::net::rtnl::lock);
    let iface = find_iface(&netns, ifreq.lookup_name()?)?;

    match cmd {
        SIOCGIFINDEX => ifreq.set_i32(iface.nic_id() as i32),
        SIOCGIFFLAGS => ifreq.set_flags(iface.user_visible_flags().bits()),
        SIOCGIFMTU => ifreq.set_i32(iface.mtu() as i32),
        SIOCGIFTXQLEN => ifreq.set_i32(iface.common().tx_queue_len() as i32),
        SIOCGIFHWADDR => ifreq.set_hwaddr(&iface),
        SIOCGIFADDR | SIOCGIFBRDADDR | SIOCGIFNETMASK => {
            let preferred = ifreq.ipv4_addr();
            let (cidr, broadcast) = lookup_ipv4_ifaddr(&iface, ifreq.full_name_bytes(), preferred)
                .ok_or(SystemError::EADDRNOTAVAIL)?;
            let addr = match cmd {
                SIOCGIFADDR => cidr.address(),
                SIOCGIFBRDADDR => broadcast.unwrap_or(Ipv4Address::UNSPECIFIED),
                SIOCGIFNETMASK => cidr.netmask(),
                _ => unreachable!(),
            };
            ifreq.set_sockaddr_in(&ipv4_sockaddr_in(addr));
        }
        _ => return Err(SystemError::ENOTTY),
    }

    drop(guard);
    write_ifreq(data, &ifreq)?;
    Ok(0)
}

pub(super) fn handle_netdev_mutation(
    netns: Arc<NetNamespace>,
    cmd: u32,
    data: usize,
) -> Result<usize, SystemError> {
    // Linux copies the whole ifreq before the capability check, so EFAULT has
    // precedence over EPERM and device lookup errors.
    let mut ifreq = read_ifreq(data)?;
    if !ns_capable(netns.user_ns(), CAPFlags::CAP_NET_ADMIN) {
        return Err(SystemError::EPERM);
    }
    if cmd == SIOCSIFADDR {
        let addr = ifreq.ipv4_addr().ok_or(SystemError::EINVAL)?;
        let rtnl = crate::net::rtnl::lock();
        let iface = find_iface(&netns, ifreq.lookup_name()?)?;
        let label = ifreq.full_name_bytes();
        let old = lookup_ipv4_ifaddr(&iface, label, None).map(|(cidr, _)| cidr);
        crate::net::address::set_ipv4_address(&rtnl, &iface, label, old, addr)?;
        return Ok(0);
    }

    let update = match cmd {
        SIOCSIFFLAGS => LinkUpdate {
            flags: Some(LinkFlagsUpdate::Replace(ifreq.get_flags())),
            ..Default::default()
        },
        SIOCSIFMTU => LinkUpdate {
            mtu: Some(LinkMtuUpdate::Ioctl(ifreq.get_i32())),
            ..Default::default()
        },
        _ => return Err(SystemError::ENOTTY),
    };

    let name = ifreq.lookup_name()?;
    let rtnl = crate::net::rtnl::lock();
    let committed = crate::net::link::mutate_link(&rtnl, &netns, LinkTarget::Name(name), update)?;
    super::netlink::notify_link_commit(&rtnl, &netns, committed);
    Ok(0)
}

/// Native x86_64 Linux `struct ifconf` layout.
#[repr(C)]
#[derive(Debug, Clone, Copy)]
struct IfConf {
    ifc_len: i32,
    ifc_buf: usize,
}

const _: () = assert!(size_of::<IfConf>() == 16);

fn read_ifconf(data: usize) -> Result<IfConf, SystemError> {
    let reader = UserBufferReader::new(data as *const IfConf, size_of::<IfConf>(), true)?;
    reader.buffer_protected(0)?.read_one(0)
}

fn write_ifconf_len(data: usize, len: i32) -> Result<(), SystemError> {
    let mut writer = UserBufferWriter::new(data as *mut i32, size_of::<i32>(), true)?;
    writer.buffer_protected(0)?.write_one(0, &len)
}

fn snapshot_ifconf(netns: &Arc<NetNamespace>) -> Result<Vec<IfReq>, SystemError> {
    let _rtnl_guard = crate::net::rtnl::lock();
    let devices = netns.device_list();
    let mut snapshot = Vec::new();
    snapshot
        .try_reserve_exact(devices.len())
        .map_err(|_| SystemError::ENOMEM)?;
    for (_, iface) in devices.iter() {
        let Some(ipv4) = iface.common().ipv4_addr() else {
            continue;
        };
        let mut ifreq = IfReq::default();
        ifreq.set_name(&iface.iface_name());
        ifreq.set_sockaddr_in(&ipv4_sockaddr_in(ipv4));
        snapshot.push(ifreq);
    }
    Ok(snapshot)
}

pub(super) fn handle_siocgifconf(
    netns: Arc<NetNamespace>,
    data: usize,
) -> Result<usize, SystemError> {
    let input = read_ifconf(data)?;
    let ifreqs = snapshot_ifconf(&netns)?;
    let required = ifreqs.len() * size_of::<IfReq>();

    if input.ifc_buf == 0 {
        write_ifconf_len(data, required as i32)?;
        return Ok(0);
    }

    let capacity = if input.ifc_len < 0 {
        0
    } else {
        input.ifc_len as usize / size_of::<IfReq>()
    };
    let count = capacity.min(ifreqs.len());
    let bytes = count * size_of::<IfReq>();
    if bytes != 0 {
        let mut writer = UserBufferWriter::new(input.ifc_buf as *mut u8, bytes, true)?;
        let mut buffer = writer.buffer_protected(0)?;
        for (index, ifreq) in ifreqs.iter().take(count).enumerate() {
            buffer.write_one(index * size_of::<IfReq>(), ifreq)?;
        }
    }

    write_ifconf_len(data, bytes as i32)?;
    Ok(0)
}
