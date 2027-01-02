//! Linux `/proc/net/ipv6_route` view of the network namespace IPv6 FIB.

use super::LineWriter;
use alloc::sync::{Arc, Weak};
use core::fmt::Write;
use smoltcp::wire::{IpAddress, IpCidr, Ipv6Address};
use system_error::SystemError;

use crate::{
    filesystem::{
        procfs::{
            template::{configure_seq_file, Builder, FileOps, ProcFileBuilder, ProcfsSeekKind},
            utils::{proc_seq_operation, ProcfsSeqOperation, SEQ_SLICE_MAX},
        },
        vfs::{file::FileFlags, FilePrivateData, IndexNode, InodeMode, OpenFileBehavior},
    },
    libs::mutex::MutexGuard,
    net::{
        route::{self, RouteEntry, RouterPreference},
        socket::IFNAMSIZ,
        LOOPBACK_IFINDEX,
    },
    process::namespace::net_namespace::NetNamespace,
};

// Linux <uapi/linux/route.h> and <uapi/linux/ipv6_route.h> flags.
const RTF_UP: u32 = 0x0000_0001;
const RTF_GATEWAY: u32 = 0x0000_0002;
const RTNH_F_ONLINK: u32 = 0x0000_0004;
const RTF_REJECT: u32 = 0x0000_0200;
const RTF_DEFAULT: u32 = 0x0001_0000;
const RTF_ADDRCONF: u32 = 0x0004_0000;
const RTF_PREFIX_RT: u32 = 0x0008_0000;
const RTF_NONEXTHOP: u32 = 0x0020_0000;
const RTF_EXPIRES: u32 = 0x0040_0000;
const RTF_LOCAL: u32 = 0x8000_0000;

// The fixed part takes 141 bytes, followed by %8s and a newline.
const MAX_LINE_SIZE: usize = 141 + (IFNAMSIZ - 1) + 1;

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

fn route_flags(entry: &RouteEntry, destination: Ipv6Address) -> u32 {
    // Linux fib6_is_reject() also rejects routes through the loopback
    // device unless the destination is loopback or the route is local.
    if route::is_ipv6_reject_or_throw(entry.kind)
        || (entry.oif == LOOPBACK_IFINDEX as u32
            && !destination.is_loopback()
            && entry.kind != route::RTN_LOCAL)
    {
        return RTF_REJECT | RTF_NONEXTHOP;
    }

    let mut flags = RTF_UP | (u32::from(entry.nexthop_flags) & RTNH_F_ONLINK);
    if entry.gateway.is_some() {
        flags |= RTF_GATEWAY;
    }
    if entry.kind == route::RTN_LOCAL {
        flags |= RTF_LOCAL;
        if entry.ipv6_address_local {
            flags |= RTF_NONEXTHOP;
        }
    }
    if let Some(default) = entry.learned_default() {
        let preference = match default.preference {
            RouterPreference::High => 1u32,
            RouterPreference::Medium => 0,
            RouterPreference::Low => 3,
        };
        flags |= RTF_DEFAULT | RTF_ADDRCONF | (preference << 27);
    } else if entry.is_ra_prefix() {
        flags |= RTF_ADDRCONF | RTF_PREFIX_RT;
    }
    if entry.expires_at_us().is_some() {
        flags |= RTF_EXPIRES;
    }
    flags
}

fn write_entry(
    line: &mut [u8; MAX_LINE_SIZE],
    netns: &NetNamespace,
    entry: &RouteEntry,
) -> Result<usize, SystemError> {
    let IpCidr::Ipv6(destination) = entry.destination else {
        return Err(SystemError::EINVAL);
    };
    let (source, source_len) = match entry.source {
        Some(IpCidr::Ipv6(src)) => (src.address(), src.prefix_len()),
        _ => (Ipv6Address::UNSPECIFIED, 0),
    };
    let gateway = match entry.gateway {
        Some(IpAddress::Ipv6(gw)) => gw,
        _ => Ipv6Address::UNSPECIFIED,
    };
    let flags = route_flags(entry, destination.address());
    let mut writer = LineWriter(line);
    // The FIB owns each entry by value. There are no external references
    // to the stored object, and Linux reports a zero use count.
    write!(
        writer,
        "{:032x} {:02x} {:032x} {source_len:02x} {:032x} {:08x} 00000001 00000000 {flags:08x} ",
        u128::from_be_bytes(destination.address().octets()),
        destination.prefix_len(),
        u128::from_be_bytes(source.octets()),
        u128::from_be_bytes(gateway.octets()),
        entry.priority,
    )
    .map_err(|_| SystemError::EOVERFLOW)?;

    let iface = netns.device_list().get(&(entry.oif as usize)).cloned();
    let mut write_name = |name: &str| {
        // Linux pads in bytes, including for multibyte interface names.
        let padding = 8usize.saturating_sub(name.len());
        writeln!(writer, "{:padding$}{name}", "")
    };
    match iface {
        Some(iface) => iface.common().with_iface_name(write_name),
        None => write_name(""),
    }
    .map_err(|_| SystemError::EOVERFLOW)?;
    Ok(MAX_LINE_SIZE - writer.0.len())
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
        proc_seq_operation(operation, data, |cursor, want, out| {
            let mut index = cursor.unwrap_or(0);
            let budget = if seek { want } else { SEQ_SLICE_MAX };
            let count = (budget / MAX_LINE_SIZE).max(1);
            let now_us = crate::time::Instant::now().total_micros();
            // Keep the raw FIB index across slices. Copy one route at a time
            // so formatting and device lookups never hold the FIB lock.
            let mut line = [0; MAX_LINE_SIZE];
            let mut rows = 0;
            while let Some(entry) = route::dump_entry(&netns, index) {
                index += 1;
                if !matches!(entry.destination, IpCidr::Ipv6(_)) || !entry.is_live_at(now_us) {
                    continue;
                }
                if rows == 0 {
                    out.try_reserve_exact(count * MAX_LINE_SIZE)
                        .map_err(|_| SystemError::ENOMEM)?;
                }
                let len = write_entry(&mut line, &netns, &entry)?;
                out.extend_from_slice(&line[..len]);
                rows += 1;
                if rows == count {
                    return Ok(Some(index));
                }
            }
            Ok(None)
        })
    }
}
