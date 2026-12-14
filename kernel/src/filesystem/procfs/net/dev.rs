//! Per-interface link statistics for /proc/net/dev.

use alloc::{
    string::String,
    sync::{Arc, Weak},
};
use core::fmt::Write;
use system_error::SystemError;

use crate::{
    filesystem::{
        procfs::{
            template::{configure_seq_file, Builder, FileOps, ProcFileBuilder, ProcfsSeekKind},
            utils::{proc_seq_operation, ProcfsSeqOperation},
        },
        vfs::{file::FileFlags, FilePrivateData, IndexNode, InodeMode, OpenFileBehavior},
    },
    libs::mutex::MutexGuard,
};

const HEADER: &str = concat!(
    "Inter-|   Receive                                                |  Transmit\n",
    " face |bytes    packets errs drop fifo frame compressed multicast|",
    "bytes    packets errs drop fifo colls carrier compressed\n",
);

#[derive(Debug)]
pub(super) struct DevFileOps(super::NetDirOps);

impl DevFileOps {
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

impl FileOps for DevFileOps {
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
        proc_seq_operation(operation, data, |cursor, _, out| {
            let Some(first_ifindex) = cursor else {
                out.try_reserve(HEADER.len())
                    .map_err(|_| SystemError::ENOMEM)?;
                out.extend_from_slice(HEADER.as_bytes());
                return Ok(Some(0));
            };
            // Resume by ifindex so removing an earlier device cannot skip a
            // surviving device. Keep the device alive after dropping the lock.
            let next = netns
                .device_list()
                .range(first_ifindex..)
                .next()
                .map(|(&ifindex, iface)| (ifindex, iface.clone()));
            let Some((ifindex, iface)) = next else {
                return Ok(None);
            };
            let stats = iface.common().link_stats();
            let mut line = String::new();
            iface.common().with_iface_name(|name| {
                // Linux pads device names to at least six bytes. A u64
                // occupies at most twenty decimal digits.
                let name_width = name.len().max(6);
                line.try_reserve(name_width + 2 + 16 * 21)
                    .map_err(|_| SystemError::ENOMEM)?;
                let padding = name_width - name.len();
                // The remaining ABI columns have no device counters yet.
                writeln!(
                    line,
                    "{:padding$}{name}: {:7} {:7} {:4} {:4} {:4} {:5} {:10} {:9} {:8} {:7} {:4} {:4} {:4} {:5} {:7} {:10}",
                    "",
                    stats.rx_bytes,
                    stats.rx_packets,
                    0,
                    stats.rx_dropped,
                    0,
                    0,
                    0,
                    0,
                    stats.tx_bytes,
                    stats.tx_packets,
                    0,
                    0,
                    0,
                    0,
                    0,
                    0,
                )
                .map_err(|_| SystemError::EIO)
            })?;
            out.try_reserve(line.len())
                .map_err(|_| SystemError::ENOMEM)?;
            out.extend_from_slice(line.as_bytes());
            Ok(ifindex.checked_add(1))
        })
    }
}
