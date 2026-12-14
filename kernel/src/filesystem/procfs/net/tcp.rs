//! Namespace-local TCP descriptor tables.
use super::{LineWriter, NetDirOps};
use crate::{
    filesystem::{
        procfs::{
            template::{configure_seq_file, Builder, FileOps, ProcFileBuilder, ProcfsSeekKind},
            utils::{proc_seq_operation, ProcfsSeqOperation},
        },
        vfs::{file::FileFlags, FilePrivateData, IndexNode, InodeMode, OpenFileBehavior},
    },
    libs::mutex::MutexGuard,
    net::socket::inet::stream::TcpRow,
    process::{cred::Kuid, namespace::user_namespace::from_kuid_munged},
};
use alloc::sync::{Arc, Weak};
use core::fmt::{self, Write};
use smoltcp::wire::{IpAddress, IpEndpoint, IpVersion};
use system_error::SystemError;

#[derive(Debug)]
pub(super) struct TcpFileOps {
    view: NetDirOps,
    version: IpVersion,
}

impl TcpFileOps {
    pub(super) fn new_inode(
        view: &NetDirOps,
        parent: Weak<dyn IndexNode>,
        version: IpVersion,
    ) -> Arc<dyn IndexNode> {
        ProcFileBuilder::new(
            Self {
                view: view.clone(),
                version,
            },
            InodeMode::S_IRUGO,
        )
        .parent(parent)
        .build()
        .unwrap()
    }
}

struct Address(Option<IpEndpoint>, IpVersion);

impl fmt::Display for Address {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let Some(endpoint) = self.0 else {
            let width = if self.1 == IpVersion::Ipv4 { 8 } else { 32 };
            return write!(f, "{:0width$}:0000", 0);
        };
        // Linux prints each network-order address word as a native integer.
        let address = match (self.1, endpoint.addr) {
            (IpVersion::Ipv6, IpAddress::Ipv4(ip)) => IpAddress::Ipv6(ip.to_ipv6_mapped()),
            (_, ip) => ip,
        };
        match address {
            IpAddress::Ipv4(ip) => write!(f, "{:08X}", u32::from_ne_bytes(ip.octets()))?,
            IpAddress::Ipv6(ip) => {
                for word in ip.octets().as_chunks::<4>().0 {
                    write!(f, "{:08X}", u32::from_ne_bytes(*word))?;
                }
            }
        }
        write!(f, ":{:04X}", endpoint.port)
    }
}

const V4_HEADER: &str = concat!(
    "  sl  local_address rem_address   st tx_queue rx_queue tr tm->when ",
    "retrnsmt   uid  timeout inode"
);
const V6_HEADER: &str = concat!(
    "  sl  local_address                         remote_address                        ",
    "st tx_queue rx_queue tr tm->when retrnsmt   uid  timeout inode"
);
// No registry slot can have this index. Zero is a real resume cursor.
const FIRST_ROW: usize = usize::MAX;
const LINE_CAPACITY: usize = 256;
const V4_WIDTH: usize = 149;

fn append_row(
    out: &mut alloc::vec::Vec<u8>,
    version: IpVersion,
    slot: usize,
    row: TcpRow,
    uid: u32,
) -> Result<(), SystemError> {
    let mut line = [b' '; LINE_CAPACITY];
    let mut writer = LineWriter(&mut line);
    // Timer and congestion statistics are unavailable in this view.
    // Keep the pointer field masked for every reader.
    write!(
        writer,
        "{slot:4}: {} {} {:02X} {:08X}:{:08X} 00:00000000 00000000 {uid:5}        0 {} 0 0000000000000000 0 0 0 0 0",
        Address(Some(row.local), version),
        Address(row.peer, version),
        row.state,
        row.tx,
        row.rx,
        row.inode
    ).map_err(|_| SystemError::EOVERFLOW)?;
    let used = LINE_CAPACITY - writer.0.len();
    let width = if version == IpVersion::Ipv4 {
        used.max(V4_WIDTH)
    } else {
        used
    };
    out.try_reserve(width + 1)
        .map_err(|_| SystemError::ENOMEM)?;
    out.extend_from_slice(&line[..width]);
    out.push(b'\n');
    Ok(())
}

impl FileOps for TcpFileOps {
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
        pdata.net_ns = Some(self.view.namespace()?);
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
        let net = pdata.net_ns.clone().ok_or(SystemError::EINVAL)?;
        let user_ns = pdata.open_cred.user_ns.clone();
        let version = self.version;
        proc_seq_operation(operation, data, |cursor, want, out| {
            if cursor.is_none() {
                let header = match version {
                    IpVersion::Ipv4 => V4_HEADER,
                    IpVersion::Ipv6 => V6_HEADER,
                };
                out.try_reserve(V4_WIDTH.max(header.len()) + 1)
                    .map_err(|_| SystemError::ENOMEM)?;
                out.extend_from_slice(header.as_bytes());
                if version == IpVersion::Ipv4 {
                    out.resize(V4_WIDTH, b' ');
                }
                out.push(b'\n');
                // A seek to the header boundary must not sample any sockets.
                return Ok(Some(FIRST_ROW));
            }
            let cursor = cursor.filter(|&index| index != FIRST_ROW);
            net.tcp_stack()
                .visit_tcp_rows(cursor, version, |slot, row| {
                    let uid = from_kuid_munged(&user_ns, Kuid::new(row.uid));
                    append_row(out, version, slot, row, uid)?;
                    Ok(out.len() + LINE_CAPACITY < want)
                })
        })
    }
}
