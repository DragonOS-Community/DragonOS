//! Linux-compatible mount propagation for mount namespaces.
//!
//! The implementation is split by responsibility: peer-group resources,
//! per-mount state, atomic propagation-type changes, and topology events.
//! Linux 6.6 `fs/pnode.c` and `fs/namespace.c` define the reference semantics.

mod change;
mod event;
mod group;
mod state;

#[cfg(test)]
mod tests;

pub use change::{
    change_mnt_propagation_recursive, flags_to_propagation_type, is_propagation_change,
};
pub(crate) use change::{collect_change_targets, PreparedPropagationChange};
pub(crate) use event::propagate_umount_sources;
pub use event::propagation_umount_busy;
#[allow(unused_imports)]
pub(crate) use event::{
    abort_mount_propagation, abort_moved_tree_propagation_locked, commit_mount_propagation_locked,
    commit_moved_tree_propagation_locked, ensure_subtree_shared, prepare_mount_propagation_locked,
    prepare_moved_tree_propagation_locked, PreparedPropagation, PreparedRegistrations,
};
#[cfg(test)]
pub(crate) use group::get_peers;
#[allow(unused_imports)]
pub use group::{register_peer, PropagationGroupId};
pub(crate) use state::detach_mount_propagation;
#[allow(unused_imports)]
pub use state::{inherit_bind_mount_propagation, MountPropagation, PropagationType};

#[cfg(feature = "mm_selftest")]
pub(crate) fn heap_denied_detach_selftest() -> Result<bool, system_error::SystemError> {
    use crate::{
        filesystem::{
            ramfs::RamFS,
            vfs::{
                mount::{MountFlags, MOUNT_LIFECYCLE_LOCK},
                MountFS,
            },
        },
        mm::oom::denial,
    };
    use alloc::sync::Arc;
    use system_error::SystemError;

    // Keep the superblock alive across both removals: this test covers
    // propagation, not the final filesystem shutdown worker.
    let target = MountFS::new(
        RamFS::new(),
        None,
        None,
        MountPropagation::new_shared()?,
        None,
        MountFlags::empty(),
        None,
    )?;
    let peer = target.deepcopy(None)?;
    let existing = target.deepcopy(None)?;
    let first = target.deepcopy(None)?;
    let last = target.deepcopy(None)?;
    let _topology = MOUNT_LIFECYCLE_LOCK.lock();
    for (child, parent) in [(&existing, &peer), (&first, &target), (&last, &target)] {
        child.propagation().set_private();
        child.propagation().set_master(Some(Arc::downgrade(parent)));
    }
    let mounts = [&target, &peer, &existing, &first, &last];
    // Reserve the input and registration vectors, then one reverse edge.
    // Reject the second edge and verify no prefix has been published.
    let mut scope = None;
    let mut prepared = 0;
    let failed = PreparedRegistrations::prepare_iter_with(mounts.into_iter(), || {
        prepared += 1;
        if prepared == 4 {
            scope = Some(denial::Scope::enter(true));
        }
        Ok(())
    });
    drop(scope);
    let rolled_back = matches!(failed, Err(SystemError::ENOMEM))
        && peer.propagation().slaves().is_empty()
        && target.propagation().slaves().is_empty();
    let registrations = PreparedRegistrations::prepare_iter(mounts.into_iter())?;
    for mount in mounts {
        mount.activate()?;
    }
    let migrated = {
        let _deny = denial::Scope::enter(true);
        registrations.commit();
        target.deactivate();
        denial::probe_denied()
            && target.propagation().is_private()
            && [&first, &last].iter().all(|child| {
                child
                    .propagation()
                    .master()
                    .is_some_and(|parent| Arc::ptr_eq(&peer, &parent))
            })
    };
    let slaves = peer.propagation().slaves();
    let ordered = matches!(slaves.as_slice(), [a, b, c] if Arc::ptr_eq(a, &existing)
        && Arc::ptr_eq(b, &first) && Arc::ptr_eq(c, &last));
    let orphaned = {
        let _deny = denial::Scope::enter(true);
        peer.deactivate();
        denial::probe_denied()
            && [&existing, &first, &last]
                .iter()
                .all(|child| child.propagation().is_private())
    };
    for child in [&existing, &first, &last] {
        child.deactivate();
    }
    Ok(rolled_back && migrated && ordered && orphaned)
}
