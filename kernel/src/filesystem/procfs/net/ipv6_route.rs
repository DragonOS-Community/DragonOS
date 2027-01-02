//! Linux `/proc/net/ipv6_route` view of the network namespace IPv6 FIB.

use alloc::{
    string::String,
    sync::{Arc, Weak},
};
use core::fmt::Write;
use smoltcp::wire::{IpAddress, IpCidr, Ipv6Address};
use system_error::SystemError;

use crate::{
    arch::MMArch,
    filesystem::{
        procfs::{
            template::{configure_seq_file, Builder, FileOps, ProcFileBuilder, ProcfsSeekKind},
            utils::{proc_seq_operation, ProcfsSeqOperation},
        },
        vfs::{file::FileFlags, FilePrivateData, IndexNode, InodeMode, OpenFileBehavior},
    },
    libs::mutex::MutexGuard,
    mm::MemoryManagementArch,
    net::route::{self, RouteEntry},
    process::namespace::net_namespace::NetNamespace,
};

// Linux <uapi/linux/route.h> and <uapi/linux/ipv6_route.h> flags.
const RTF_UP: u32 = 0x0000_0001;
const RTF_GATEWAY: u32 = 0x0000_0002;
const RTF_HOST: u32 = 0x0000_0004;
const RTF_REJECT: u32 = 0x0000_0200;
const RTF_DEFAULT: u32 = 0x0001_0000;
const RTF_ADDRCONF: u32 = 0x0004_0000;
const RTF_PREFIX_RT: u32 = 0x0008_0000;
const RTF_ANYCAST: u32 = 0x0010_0000;
const RTF_NONEXTHOP: u32 = 0x0020_0000;
const RTF_EXPIRES: u32 = 0x0040_0000;
const RTF_LOCAL: u32 = 0x8000_0000;

/// Typical minimum formatted line length:
/// 32 + 1 + 2 + 1 + 32 + 1 + 2 + 1 + 32 + 1 + 8 + 1 + 8 + 1 + 8 + 1 + 8 + 1 + 8 + 1 = 150.
const MIN_LINE_SIZE: usize = 150;

#[derive(Debug)]
pub(super) struct Ipv6RouteFileOps(super::NetDirOps);

impl Ipv6RouteFileOps {
    pub(super) fn new_inode(
        view: &super::NetDirOps,
        parent: Weak<dyn IndexNode>,
    ) -> Arc<dyn IndexNode> {
        ProcFileBuilder::new(Self(view.clone()), InodeMode::S_IRUGO)
            .parent(parent)
            .build()
            .unwrap()
    }
}

fn format_ipv6_hex(addr: Ipv6Address) -> [u8; 32] {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = [0u8; 32];
    for (i, byte) in addr.octets().iter().enumerate() {
        out[i * 2] = HEX[(byte >> 4) as usize];
        out[i * 2 + 1] = HEX[(byte & 0x0f) as usize];
    }
    out
}

fn route_flags(entry: &RouteEntry, dst_plen: u8, has_gateway: bool) -> u32 {
    let mut flags = RTF_UP;
    if has_gateway {
        flags |= RTF_GATEWAY;
    } else {
        flags |= RTF_NONEXTHOP;
    }
    if dst_plen == 128 && entry.kind != route::RTN_LOCAL {
        flags |= RTF_HOST;
    }
    match entry.kind {
        route::RTN_LOCAL => flags |= RTF_LOCAL,
        route::RTN_ANYCAST => flags |= RTF_ANYCAST,
        kind if route::is_ipv6_reject_or_throw(kind) => {
            flags |= RTF_REJECT | RTF_NONEXTHOP;
            flags &= !RTF_GATEWAY;
        }
        _ => {}
    }
    if entry.learned_default().is_some() {
        flags |= RTF_DEFAULT | RTF_ADDRCONF;
    } else if entry.is_ra_prefix() {
        flags |= RTF_ADDRCONF | RTF_PREFIX_RT;
    }
    if entry.expires_at_us().is_some() {
        flags |= RTF_EXPIRES;
    }
    flags
}

fn append_entry(
    out: &mut alloc::vec::Vec<u8>,
    netns: &NetNamespace,
    entry: &RouteEntry,
) -> Result<(), SystemError> {
    let IpCidr::Ipv6(destination) = entry.destination else {
        return Err(SystemError::EINVAL);
    };
    let dst_hex = format_ipv6_hex(destination.address());
    let dst_plen = destination.prefix_len();

    let (src_addr, src_plen) = match entry.source {
        Some(IpCidr::Ipv6(src)) => (src.address(), src.prefix_len()),
        _ => (Ipv6Address::UNSPECIFIED, 0),
    };
    let src_hex = format_ipv6_hex(src_addr);

    let (gw_addr, has_gateway) = match entry.gateway {
        Some(IpAddress::Ipv6(gw))
            if !gw.is_unspecified() && !route::is_ipv6_reject_or_throw(entry.kind) =>
        {
            (gw, true)
        }
        _ => (Ipv6Address::UNSPECIFIED, false),
    };
    let gw_hex = format_ipv6_hex(gw_addr);
    let flags = route_flags(entry, dst_plen, has_gateway);

    let dst_str = core::str::from_utf8(&dst_hex).unwrap();
    let src_str = core::str::from_utf8(&src_hex).unwrap();
    let gw_str = core::str::from_utf8(&gw_hex).unwrap();

    let iface = netns.device_list().get(&(entry.oif as usize)).cloned();
    let mut line = String::new();
    let mut write_line = |name: &str| {
        let width = name.len().max(8);
        line.try_reserve(MIN_LINE_SIZE + width.saturating_sub(8))
            .map_err(|_| SystemError::ENOMEM)?;
        let padding = width - name.len();
        writeln!(
            line,
            "{dst_str} {dst_plen:02x} {src_str} {src_plen:02x} {gw_str} {:08x} {:08x} {:08x} {:08x} {:padding$}{name}",
            entry.priority,
            1u32,
            0u32,
            flags,
            "",
        )
        .map_err(|_| SystemError::EIO)
    };
    match iface {
        Some(iface) => iface.common().with_iface_name(write_line)?,
        None => write_line("")?,
    }

    out.try_reserve(line.len())
        .map_err(|_| SystemError::ENOMEM)?;
    out.extend_from_slice(line.as_bytes());
    Ok(())
}

impl FileOps for Ipv6RouteFileOps {
    const SEEK_KIND: ProcfsSeekKind = ProcfsSeekKind::Seq;

    fn configure_open_file(&self, _data: &FilePrivateData, behavior: &mut OpenFileBehavior) {
        configure_seq_file(behavior);
    }

    fn supports_read_iter_flags(&self) -> bool {
        false
    }

    fn open(
        &self,
        data: &mut MutexGuard<FilePrivateData>,
        flags: &FileFlags,
    ) -> Result<(), SystemError> {
        if flags.access_flags() != FileFlags::O_RDONLY {
            return Err(SystemError::EACCES);
        }
        let FilePrivateData::Procfs(pdata) = &mut **data else {
            return Err(SystemError::EINVAL);
        };
        // Pin the selected network namespace at open and keep that view
        // alive across setns(), unshare() and descriptor transfer.
        pdata.net_ns = Some(self.0.namespace()?);
        Ok(())
    }

    fn seq_operation(
        &self,
        operation: ProcfsSeqOperation<'_>,
        data: &mut MutexGuard<FilePrivateData>,
    ) -> Result<usize, SystemError> {
        let FilePrivateData::Procfs(pdata) = &**data else {
            return Err(SystemError::EINVAL);
        };
        let netns = pdata.net_ns.clone().ok_or(SystemError::EINVAL)?;
        let seek = matches!(operation, ProcfsSeqOperation::Seek { .. });
        let mut snapshot = None;
        proc_seq_operation(operation, data, |cursor, want, out| {
            let index = cursor.unwrap_or(0);
            let entries = match &mut snapshot {
                Some(entries) => entries,
                slot => slot.insert(route::snapshot_ipv6_routes(&netns)?),
            };
            let bytes = if seek { want } else { MMArch::PAGE_SIZE };
            let count = (bytes / MIN_LINE_SIZE)
                .max(1)
                .min(entries.len().saturating_sub(index));
            if count == 0 {
                return Ok(None);
            }
            let end = index + count;
            for row in &entries[index..end] {
                append_entry(out, &netns, &row.entry)?;
            }
            Ok((end < entries.len()).then_some(end))
        })
    }
}
