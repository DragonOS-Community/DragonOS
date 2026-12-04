//! Inode-identity notifications, independent of open file descriptions.

use alloc::sync::Arc;
use core::sync::atomic::Ordering;

use crate::{
    cgroup::{memory::MemoryAccount, CgroupNode},
    filesystem::{
        fsnotify::{fsnotify_targets, FsEvent},
        vfs::IndexNode,
    },
    mm::memory_notify::weak_registry::WeakRegistry,
};

use super::inode::Cgroup2Inode;

pub(super) static INODES: WeakRegistry<Cgroup2Inode> = WeakRegistry::new();

pub(super) struct Delivery {
    pub(super) sequence: u64,
    pub(super) name: &'static str,
    pub(super) file: Option<Arc<Cgroup2Inode>>,
    pub(super) directory: Option<Arc<Cgroup2Inode>>,
}

#[derive(Debug, Clone)]
pub(super) enum EventSource {
    Memory {
        account: Arc<MemoryAccount>,
        local: bool,
    },
    Core(Arc<CgroupNode>),
    Pids {
        node: Arc<CgroupNode>,
        generation: u64,
    },
}

impl EventSource {
    pub(super) fn sequence(&self) -> u64 {
        match self {
            Self::Memory { account, local } => account.event_sequence(*local),
            Self::Core(node) => node.core_events_sequence(),
            Self::Pids { node, .. } => node.pids_events_max(),
        }
    }

    pub(super) fn is_online(&self) -> bool {
        match self {
            Self::Memory { account, .. } => account.is_online(),
            Self::Core(node) => crate::cgroup::cgroup_root().is_online(node),
            Self::Pids { node, generation } => super::files::check_live_file(
                node,
                super::files::CgroupCoreFile::PidsEvents,
                *generation,
            )
            .is_ok(),
        }
    }

    pub(super) fn name(&self) -> &'static str {
        match self {
            Self::Memory { local: false, .. } => "memory.events",
            Self::Memory { local: true, .. } => "memory.events.local",
            Self::Core(_) => "cgroup.events",
            Self::Pids { .. } => "pids.events",
        }
    }
}

pub(crate) fn has_watchers() -> bool {
    INODES.has_registrations()
}

pub(crate) fn notify() {
    INODES.for_each(
        |inode| {
            let Some(fs) = inode.event_filesystem() else {
                return;
            };
            let Some(delivery) = inode.event_delivery() else {
                return;
            };
            // Watch registration goes through MountFSInode, so bare dev_id=0
            // is not its object identity. This exact backend owns the same
            // canonical SB used by every bind/namespace projection.
            let target = |inode: Arc<Cgroup2Inode>| {
                let inode: Arc<dyn IndexNode> = inode;
                fs.event_target(&inode)
            };
            let Ok(file) = delivery.file.map(target).transpose() else {
                return;
            };
            let directory = delivery.directory.and_then(|inode| target(inode).ok());
            if file.is_none() && directory.is_none() {
                return;
            }
            fsnotify_targets(
                FsEvent::MODIFY,
                directory.as_ref().map(|parent| (parent, delivery.name)),
                file.as_ref(),
                0,
                false,
            );
            // A producer during delivery remains pending for the next pass.
            inode.event_seen.store(delivery.sequence, Ordering::Release);
        },
        |inode| inode.event_registration.load(Ordering::Acquire) != 0,
    );
}
