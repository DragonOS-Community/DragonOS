use crate::{
    filesystem::vfs::{
        mount::{
            lock_mount_lifecycle, DetachedMountComponent, DetachedMountTree, MountFSInode,
            MountFlags, MountId, MountTopologyGuard, MOUNT_LIFECYCLE_LOCK,
        },
        FileSystem, IndexNode, MountFS,
    },
    libs::{casting::DowncastArc, once::Once, rwsem::RwSem},
    process::{fork::CloneFlags, namespace::NamespaceType, ProcessManager},
};
use alloc::collections::VecDeque;
use alloc::sync::{Arc, Weak};
use alloc::vec::Vec;
use core::sync::atomic::{AtomicU32, Ordering};

use system_error::SystemError;

use super::{
    nsproxy::NsCommon,
    propagation::{
        abort_moved_tree_propagation_locked, commit_moved_tree_propagation_locked,
        prepare_moved_tree_propagation_locked, MountPropagation, PreparedRegistrations,
    },
    user_namespace::UserNamespace,
    NamespaceOps,
};

static mut INIT_MNT_NAMESPACE: Option<Arc<MntNamespace>> = None;

const DEFAULT_MOUNT_MAX: u32 = 100_000;
static MOUNT_MAX: AtomicU32 = AtomicU32::new(DEFAULT_MOUNT_MAX);

#[cfg(test)]
static FAIL_COPY_REGISTRATION_PREPARE: core::sync::atomic::AtomicBool =
    core::sync::atomic::AtomicBool::new(false);

#[cfg(test)]
const FAIL_PIVOT_PREPARE_NONE: u8 = 0;
#[cfg(test)]
const FAIL_PIVOT_PREPARE_NEW_EDGE: u8 = 1;
#[cfg(test)]
const FAIL_PIVOT_PREPARE_PUT_OLD_EDGE: u8 = 2;
#[cfg(test)]
static FAIL_PIVOT_PREPARE: core::sync::atomic::AtomicU8 =
    core::sync::atomic::AtomicU8::new(FAIL_PIVOT_PREPARE_NONE);

pub fn mount_max() -> u32 {
    MOUNT_MAX.load(Ordering::Relaxed)
}

pub fn set_mount_max(value: u32) -> Result<(), SystemError> {
    if value == 0 || value > i32::MAX as u32 {
        return Err(SystemError::EINVAL);
    }
    MOUNT_MAX.store(value, Ordering::Relaxed);
    Ok(())
}

#[derive(Debug)]
struct MountCountState {
    mounts: Arc<AtomicU32>,
    pending_mounts: u32,
}

impl MountCountState {
    fn new(mounts: Arc<AtomicU32>) -> Self {
        Self {
            mounts,
            pending_mounts: 0,
        }
    }

    fn committed(&self) -> u32 {
        self.mounts.load(Ordering::Acquire)
    }

    fn ensure_capacity(&self, amount: u32, limit: u32) -> Result<(), SystemError> {
        let used = self
            .committed()
            .checked_add(self.pending_mounts)
            .ok_or(SystemError::ENOSPC)?;
        let remaining = limit.checked_sub(used).ok_or(SystemError::ENOSPC)?;
        if amount > remaining {
            return Err(SystemError::ENOSPC);
        }
        Ok(())
    }

    fn reserve(&mut self, amount: u32, limit: u32) -> Result<(), SystemError> {
        self.ensure_capacity(amount, limit)?;
        self.pending_mounts = self
            .pending_mounts
            .checked_add(amount)
            .ok_or(SystemError::ENOSPC)?;
        Ok(())
    }

    fn commit(&mut self, amount: u32) {
        self.pending_mounts = self
            .pending_mounts
            .checked_sub(amount)
            .expect("mount reservation commit exceeds pending count");
        self.mounts
            .fetch_update(Ordering::AcqRel, Ordering::Acquire, |count| {
                count.checked_add(amount)
            })
            .expect("committed mount count overflow after validated reservation");
    }

    fn abort(&mut self, amount: u32) {
        self.pending_mounts = self
            .pending_mounts
            .checked_sub(amount)
            .expect("mount reservation rollback exceeds pending count");
    }

    #[cfg(test)]
    fn release(&mut self, amount: u32) {
        self.mounts
            .fetch_update(Ordering::AcqRel, Ordering::Acquire, |count| {
                count.checked_sub(amount)
            })
            .expect("mount teardown exceeds committed count");
    }
}

/// Initialize the root mount namespace
pub fn mnt_namespace_init() {
    static ONCE: Once = Once::new();
    ONCE.call_once(|| unsafe {
        INIT_MNT_NAMESPACE = Some(MntNamespace::new_root());
    });
}

/// Get the global root mount namespace
pub fn root_mnt_namespace() -> Arc<MntNamespace> {
    unsafe {
        INIT_MNT_NAMESPACE
            .as_ref()
            .expect("Mount namespace not initialized")
            .clone()
    }
}

enum MountNamespaceKind {
    Regular,
    // Single-mount trees need no connected-component handoff.
    Anonymous(Option<Arc<DetachedMountComponent>>),
}

pub struct MntNamespace {
    ns_common: NsCommon,
    self_ref: Weak<MntNamespace>,
    _user_ns: Arc<UserNamespace>,
    kind: MountNamespaceKind,
    /// Mount membership can outlive the last strong namespace reference while
    /// Drop waits for MOUNT_LIFECYCLE_LOCK. Keep its committed count alive too.
    committed_mounts: Arc<AtomicU32>,
    inner: RwSem<InnerMntNamespace>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum RootMountAttachment {
    /// Linux's initial rootfs has no parent and cannot be pivoted.
    #[cfg(feature = "initram")]
    Unattached,
    /// The visible root is mounted on the hidden initial rootfs anchor.
    Attached,
}

pub struct InnerMntNamespace {
    _dead: bool,
    root_mountfs: Arc<MountFS>,
    /// Identity of the hidden parent attachment of the namespace root.
    ///
    /// DragonOS removes the boot rootfs object when the real root is
    /// installed, so that hidden parent edge cannot be represented by
    /// `MountFS::self_mountpoint`. Keep its semantic state explicitly: the
    /// initial rootfs is unattached and cannot be pivoted, while the real boot
    /// root and namespace copies retain the old rootfs mount ID as the
    /// conceptual parent exposed by mountinfo.
    root_parent_mount_id: Option<MountId>,
    mount_count: MountCountState,
    /// Exact old-mount to copied-mount projection used to rebind fs_struct
    /// root/pwd after CLONE_NEWNS. This is object identity, never a pathname.
    copy_sources: Vec<(Weak<MountFS>, Weak<MountFS>)>,
}

pub(crate) struct MountCountReservation {
    namespace: Arc<MntNamespace>,
    mounts: Vec<Arc<MountFS>>,
    pending: bool,
}

impl MountCountReservation {
    pub(crate) fn commit(mut self) {
        for mount in &self.mounts {
            assert!(
                mount.can_mark_namespace_accounted(&self.namespace),
                "mount reservation ownership changed before commit"
            );
        }

        let amount = u32::try_from(self.mounts.len())
            .expect("validated mount reservation length remains representable");
        self.namespace.inner.write().mount_count.commit(amount);
        for mount in &self.mounts {
            mount.mark_namespace_accounted(&self.namespace);
        }
        self.pending = false;
    }
}

impl Drop for MountCountReservation {
    fn drop(&mut self) {
        if !self.pending {
            return;
        }
        let amount = u32::try_from(self.mounts.len())
            .expect("validated mount reservation length remains representable");
        self.namespace.inner.write().mount_count.abort(amount);
    }
}

fn tree_contains_unbindable(root: &Arc<MountFS>) -> bool {
    if root.propagation().is_unbindable() {
        return true;
    }

    let mut pending = root.mount_children();
    while let Some(mount) = pending.pop() {
        if mount.propagation().is_unbindable() {
            return true;
        }
        pending.extend(mount.mount_children());
    }
    false
}

impl NamespaceOps for MntNamespace {
    fn ns_common(&self) -> &NsCommon {
        &self.ns_common
    }
}

impl MntNamespace {
    fn new_root() -> Arc<Self> {
        let ramfs = crate::filesystem::ramfs::RamFS::new();
        let ramfs = MountFS::new(
            ramfs,
            None,
            None,
            MountPropagation::new_private(),
            None,
            MountFlags::empty(),
            None,
        )
        .expect("a fresh mount namespace root has a unique superblock");

        let committed_mounts = Arc::new(AtomicU32::new(0));
        let result = Arc::new_cyclic(|self_ref| Self {
            ns_common: NsCommon::new(0, NamespaceType::Mount),
            self_ref: self_ref.clone(),
            _user_ns: super::user_namespace::INIT_USER_NAMESPACE.clone(),
            kind: MountNamespaceKind::Regular,
            committed_mounts: committed_mounts.clone(),
            inner: RwSem::new(InnerMntNamespace {
                root_mountfs: ramfs.clone(),
                root_parent_mount_id: None,
                mount_count: MountCountState::new(committed_mounts.clone()),
                copy_sources: Vec::new(),
                _dead: false,
            }),
        });

        {
            let _topology = MOUNT_LIFECYCLE_LOCK.lock();
            result
                .add_mount(None, None, ramfs)
                .expect("Failed to add root mount");
        }

        return result;
    }

    /// The Linux new-mount API gives a detached tree a real anonymous mount
    /// namespace. Its ownership and accounting remain explicit while mount
    /// propagation skips the tree until it is attached to a visible namespace.
    pub(crate) fn new_anonymous(
        root: Arc<MountFS>,
        members: Vec<Arc<MountFS>>,
        user_ns: Arc<UserNamespace>,
    ) -> Result<Arc<Self>, SystemError> {
        let count = u32::try_from(members.len()).map_err(|_| SystemError::ENOSPC)?;
        // Propagation skips anonymous targets. Only recursive trees can
        // need a connected component when the last namespace owner exits.
        let component = if count > 1 {
            Some(
                Arc::try_new(DetachedMountComponent::new(&root))
                    .map_err(|_| SystemError::ENOMEM)?,
            )
        } else {
            None
        };
        let committed_mounts = Arc::new(AtomicU32::new(count));
        let namespace = Arc::new_cyclic(|self_ref| Self {
            ns_common: NsCommon::new(0, NamespaceType::Mount),
            self_ref: self_ref.clone(),
            _user_ns: user_ns,
            kind: MountNamespaceKind::Anonymous(component),
            committed_mounts: committed_mounts.clone(),
            inner: RwSem::new(InnerMntNamespace {
                root_mountfs: root,
                root_parent_mount_id: None,
                mount_count: MountCountState::new(committed_mounts.clone()),
                copy_sources: Vec::new(),
                _dead: false,
            }),
        });
        for mount in members {
            mount.set_namespace(Arc::downgrade(&namespace));
            mount.mark_namespace_accounted(&namespace);
        }
        Ok(namespace)
    }

    pub fn user_ns(&self) -> &Arc<UserNamespace> {
        &self._user_ns
    }

    pub(crate) fn is_anonymous(&self) -> bool {
        matches!(self.kind, MountNamespaceKind::Anonymous(_))
    }

    pub(crate) fn committed_mounts(&self) -> Arc<AtomicU32> {
        self.committed_mounts.clone()
    }

    /// Forcibly replace the root mount filesystem of this MountNamespace.
    ///
    /// This method is only for use during DragonOS initialization.
    pub(crate) fn force_change_root_mountfs(
        &self,
        new_root: Arc<MountFS>,
        attachment: RootMountAttachment,
    ) {
        let mut inner_guard = self.inner.write();
        new_root.set_namespace(self.self_ref.clone());
        let old_root = core::mem::replace(&mut inner_guard.root_mountfs, new_root);
        inner_guard.root_parent_mount_id =
            (attachment == RootMountAttachment::Attached).then_some(old_root.mount_id());
        assert!(
            old_root.take_namespace_accounted(&self.self_ref),
            "the old namespace root must own one committed mount slot"
        );
        inner_guard
            .root_mountfs
            .mark_namespace_accounted_weak(&self.self_ref, self.committed_mounts());
        drop(inner_guard);

        assert!(
            old_root.mount_children().is_empty(),
            "initial root replacement requires every child mount to be migrated"
        );
        old_root.clear_namespace();
        old_root.deactivate();
    }

    pub(crate) fn pivot_root(
        &self,
        old_root_path: Arc<MountFSInode>,
        new_root_path: Arc<MountFSInode>,
        put_old_mountpoint: Arc<MountFSInode>,
    ) -> Result<MountTopologyGuard, SystemError> {
        let lifecycle = lock_mount_lifecycle();
        let namespace = self.self_ref.upgrade().ok_or(SystemError::EINVAL)?;

        // Linux lock_mount(&old) follows any mount stacked on put_old while
        // holding namespace topology serialization.
        let put_old_mountpoint = put_old_mountpoint.overlaid_inode();
        let old_root = old_root_path.mount_fs();
        let new_root = new_root_path.mount_fs();
        let put_old_mnt = put_old_mountpoint.mount_fs();
        // The namespace writer precedes dentry gates in the canonical order.
        // Keeping it across the edge commit also pins the namespace root
        // identity throughout admission and mutation.
        let mut namespace_inner = self.inner.write();
        let namespace_root = namespace_inner.root_mountfs.clone();
        let old_is_namespace_root = Arc::ptr_eq(&old_root, &namespace_root);
        let old_root_mountpoint = old_root.self_mountpoint();
        let root_parent = old_root_mountpoint
            .as_ref()
            .map(|mountpoint| mountpoint.mount_fs())
            .unwrap_or_else(|| old_root.clone());
        let new_root_mountpoint = new_root.self_mountpoint();
        let new_root_parent = new_root_mountpoint
            .as_ref()
            .map(|mountpoint| mountpoint.mount_fs())
            .unwrap_or_else(|| new_root.clone());
        let gates = [
            new_root_mountpoint.clone(),
            if old_is_namespace_root {
                None
            } else {
                old_root_mountpoint.clone()
            },
            Some(put_old_mountpoint.clone()),
        ];

        lifecycle.commit_mount_edges(gates, |gate_token| {
            // Repeat every admission check only after both dentry aliases and
            // all affected edge gates have been frozen. This is the atomic
            // validation point for the transaction.
            if put_old_mountpoint.is_disconnected() {
                return Err(SystemError::ENOENT);
            }
            // lock_mount(&old) rejects a path whose containing mount was
            // lazily detached after pathname resolution.
            if !put_old_mnt.is_live() || !put_old_mnt.is_belongs_to_mntns(&namespace) {
                return Err(SystemError::ENOENT);
            }
            if put_old_mnt.propagation().is_shared()
                || new_root_parent.propagation().is_shared()
                || (!old_is_namespace_root && root_parent.propagation().is_shared())
                || !old_root.is_live()
                || !new_root.is_live()
                || !old_root.is_belongs_to_mntns(&namespace)
                || !new_root.is_belongs_to_mntns(&namespace)
                || new_root.is_locked()
                || !Arc::ptr_eq(&namespace_inner.root_mountfs, &namespace_root)
            {
                return Err(SystemError::EINVAL);
            }
            if new_root_path.is_disconnected() {
                return Err(SystemError::ENOENT);
            }
            if Arc::ptr_eq(&new_root, &old_root) || Arc::ptr_eq(&put_old_mnt, &old_root) {
                return Err(SystemError::EBUSY);
            }
            if old_is_namespace_root && namespace_inner.root_parent_mount_id.is_none() {
                return Err(SystemError::EINVAL);
            }
            let old_root_mountpoint = old_root_mountpoint.as_ref();
            if !old_is_namespace_root && old_root_mountpoint.is_none() {
                return Err(SystemError::EINVAL);
            }
            let Some(new_root_mountpoint) = new_root_mountpoint.as_ref() else {
                return Err(SystemError::EINVAL);
            };
            if !old_root_path.same_path_ref(&old_root.mountpoint_root_inode())
                || !new_root_path.same_path_ref(&new_root.mountpoint_root_inode())
                || (!old_is_namespace_root
                    && old_root
                        .self_mountpoint()
                        .as_ref()
                        .is_none_or(|mountpoint| {
                            !Arc::ptr_eq(
                                mountpoint,
                                old_root_mountpoint
                                    .expect("validated attached root must retain its mountpoint"),
                            )
                        }))
                || new_root
                    .self_mountpoint()
                    .as_ref()
                    .is_none_or(|mountpoint| !Arc::ptr_eq(mountpoint, new_root_mountpoint))
                || put_old_mountpoint
                    .relative_path_from_snapshot(&new_root_path)?
                    .is_none()
                || new_root_path
                    .relative_path_from_snapshot(&old_root_path)?
                    .is_none()
            {
                return Err(SystemError::EINVAL);
            }

            // Prepare every allocation before changing an edge. The
            // reservations keep the original new-root key alive and
            // guarantee one put-old slot.
            #[cfg(test)]
            if FAIL_PIVOT_PREPARE
                .compare_exchange(
                    FAIL_PIVOT_PREPARE_NEW_EDGE,
                    FAIL_PIVOT_PREPARE_NONE,
                    Ordering::AcqRel,
                    Ordering::Acquire,
                )
                .is_ok()
            {
                return Err(SystemError::ENOMEM);
            }
            let _new_edge = new_root_parent.reserve_mount_edge(new_root_mountpoint, 0)?;
            #[cfg(test)]
            if FAIL_PIVOT_PREPARE
                .compare_exchange(
                    FAIL_PIVOT_PREPARE_PUT_OLD_EDGE,
                    FAIL_PIVOT_PREPARE_NONE,
                    Ordering::AcqRel,
                    Ordering::Acquire,
                )
                .is_ok()
            {
                return Err(SystemError::ENOMEM);
            }
            let _put_old_edge = put_old_mnt.reserve_mount_edge(&put_old_mountpoint, 1)?;

            new_root_parent
                .detach_exact_keep_slot_with_token(&new_root, gate_token)
                .expect("validated pivot new-root edge must exist");
            if old_is_namespace_root {
                new_root.relocate_mountpoint(None);
            } else {
                let old_root_mountpoint = old_root_mountpoint
                    .expect("validated attached root must retain its mountpoint");
                new_root.relocate_mountpoint(Some(old_root_mountpoint.clone()));
                root_parent
                    .replace_exact_edge_prepared_with_token(&old_root, new_root.clone(), gate_token)
                    .expect("validated pivot old-root edge must remain exact");
            }
            old_root.relocate_mountpoint(Some(put_old_mountpoint.clone()));
            put_old_mnt
                .attach_new_top_prelocked(&put_old_mountpoint, old_root.clone(), gate_token)
                .expect("reserved pivot put-old edge must attach without allocation");

            // Linux transfers MNT_LOCKED from the old root to the new root at
            // commit. The old root now lives below put_old, outside the
            // boundary that the lock protected before pivot_root.
            if old_root.is_locked() {
                old_root.unlock_mount();
                new_root.lock_mount();
            }
            if old_is_namespace_root {
                namespace_inner.root_mountfs = new_root.clone();
            }
            Ok(())
        })
    }

    /// Move a complete mount subtree onto an exact shared dentry.
    ///
    /// Aligns with Linux `attach_recursive_mnt(MNT_TREE_MOVE)`: detaches `source_mfs`
    /// (along with its entire child mount subtree) from the old parent mount and attaches
    /// it to the target parent mount where `target_mountpoint` resides.
    ///
    /// Child edges remain unchanged. Paths are rendered from the resulting object
    /// topology, so the move never rewrites pathname records.
    ///
    /// On attach failure, rolls back to the original mount position, ensuring all-or-nothing.
    /// Propagation is handled by the caller after success.
    ///
    /// Path and inode type checks are performed by the syscall layer. Topology-dependent
    /// admission checks are repeated here while holding `MOUNT_LIFECYCLE_LOCK`, so a concurrent
    /// move or detach cannot invalidate the decision before the edge mutation commits.
    pub fn move_mount(
        &self,
        source_mfs: &Arc<MountFS>,
        target_mountpoint: &Arc<MountFSInode>,
    ) -> Result<(), SystemError> {
        let _topology = MOUNT_LIFECYCLE_LOCK.lock();
        self.move_mount_locked(source_mfs, target_mountpoint)
    }

    fn move_mount_locked(
        &self,
        source_mfs: &Arc<MountFS>,
        target_mountpoint: &Arc<MountFSInode>,
    ) -> Result<(), SystemError> {
        let namespace = self.self_ref.upgrade().ok_or(SystemError::EINVAL)?;
        let target_parent = target_mountpoint.mount_fs();
        if !source_mfs.is_live()
            || !target_parent.accepts_topology_edges()
            || !source_mfs.is_belongs_to_mntns(&namespace)
            || !target_parent.is_belongs_to_mntns(&namespace)
            || source_mfs.is_locked()
        {
            return Err(SystemError::EINVAL);
        }

        let old_mountpoint = source_mfs.self_mountpoint().ok_or(SystemError::EINVAL)?;
        let old_tucked_under = source_mfs.is_tucked_under();
        let old_parent = old_mountpoint.mount_fs();
        if !old_parent.is_live()
            || !old_parent.is_belongs_to_mntns(&namespace)
            || old_parent.propagation().is_shared()
        {
            return Err(SystemError::EINVAL);
        }

        if target_parent.propagation().is_shared() && tree_contains_unbindable(source_mfs) {
            return Err(SystemError::EINVAL);
        }

        let mut ancestor = target_parent.clone();
        loop {
            if Arc::ptr_eq(&ancestor, source_mfs) {
                return Err(SystemError::ELOOP);
            }
            match ancestor.self_mountpoint() {
                Some(mountpoint) => ancestor = mountpoint.mount_fs(),
                None => break,
            }
        }

        // Keep the old stack allocation alive until the move either commits
        // or restores this exact edge. Successful moves drop the token and
        // remove the now-empty key; rollback reuses the original Vec.
        let _old_edge_reservation = old_parent.reserve_mount_edge(&old_mountpoint, 0)?;

        // Match Linux attach_recursive_mnt(MNT_TREE_MOVE): allocate group IDs
        // and clone every propagation target while the source still occupies
        // its old edge. Resource failure therefore cannot expose a transient
        // move and needs no topology rollback.
        let prepared_propagation = if target_parent.propagation().is_shared() {
            Some(prepare_moved_tree_propagation_locked(
                &target_parent,
                source_mfs,
                target_mountpoint,
            )?)
        } else {
            None
        };
        // Shared destinations reserve this edge as part of propagation
        // prepare. A private destination still needs the same guarantee:
        // attaching the moved root after detaching its old edge must not be
        // the first operation that tries to grow the target stack.
        let _private_target_reservation = if prepared_propagation.is_none() {
            Some(target_parent.reserve_mount_edge(target_mountpoint, 1)?)
        } else {
            None
        };

        if let Err(error) = old_parent.detach_exact_keep_slot(source_mfs) {
            if let Some(prepared) = prepared_propagation {
                abort_moved_tree_propagation_locked(prepared);
            }
            return Err(error);
        }
        source_mfs.relocate_mountpoint(Some(target_mountpoint.clone()));
        if let Err(error) = target_parent.attach_new_top(target_mountpoint, source_mfs.clone()) {
            source_mfs.relocate_mountpoint(Some(old_mountpoint));
            source_mfs.restore_tucked_under(old_tucked_under);
            old_parent
                .attach_top(
                    &source_mfs
                        .self_mountpoint()
                        .expect("move rollback restored the old mountpoint"),
                    source_mfs.clone(),
                )
                .expect("move rollback must restore the exact detached edge");
            if let Some(prepared) = prepared_propagation {
                abort_moved_tree_propagation_locked(prepared);
            }
            return Err(error);
        }

        if let Some(prepared) = prepared_propagation {
            if let Err(error) = commit_moved_tree_propagation_locked(prepared) {
                target_parent
                    .detach_exact(source_mfs)
                    .expect("failed move propagation must detach the target edge");
                source_mfs.relocate_mountpoint(Some(old_mountpoint.clone()));
                source_mfs.restore_tucked_under(old_tucked_under);
                old_parent
                    .attach_top(&old_mountpoint, source_mfs.clone())
                    .expect("failed move propagation must restore the old edge");
                return Err(error);
            }
        }

        Ok(())
    }

    /// Publish an anonymous tree into this namespace.  All fallible capacity,
    /// propagation, and edge preparation happens before the ownership change.
    /// If publication fails, the fd still owns the same usable detached tree.
    pub fn attach_detached_tree(
        &self,
        tree: &Arc<DetachedMountTree>,
        target_mountpoint: &Arc<MountFSInode>,
    ) -> Result<(), SystemError> {
        let _topology = MOUNT_LIFECYCLE_LOCK.lock();
        let root = tree.root();
        let Some(anonymous_ns) = tree.anonymous_namespace() else {
            // An open_tree/fsmount fd remains a path handle after its first
            // successful attachment. Linux permits moving that mount again.
            return self.move_mount_locked(&root, target_mountpoint);
        };
        let namespace = self.self_ref.upgrade().ok_or(SystemError::EINVAL)?;
        let target_parent = target_mountpoint.mount_fs();
        if !root.is_live()
            || root.self_mountpoint().is_some()
            || !root.is_belongs_to_mntns(&anonymous_ns)
            || !target_parent.is_live()
            || !target_parent.is_belongs_to_mntns(&namespace)
            || target_mountpoint.is_disconnected()
            || root.is_locked()
        {
            return Err(SystemError::EINVAL);
        }
        if target_parent.propagation().is_shared() && tree_contains_unbindable(&root) {
            return Err(SystemError::EINVAL);
        }

        let members = MountFS::collect_detached_tree(&root)?;
        if members
            .iter()
            .any(|mount| !mount.is_live() || !mount.is_belongs_to_mntns(&anonymous_ns))
        {
            return Err(SystemError::EINVAL);
        }
        anonymous_ns.validate_anonymous_members(members.len())?;
        let count_reservation = self.reserve_mounts(members.clone())?;
        let prepared_propagation = if target_parent.propagation().is_shared() {
            Some(prepare_moved_tree_propagation_locked(
                &target_parent,
                &root,
                target_mountpoint,
            )?)
        } else {
            None
        };
        let _target_reservation = if prepared_propagation.is_none() {
            Some(target_parent.reserve_mount_edge(target_mountpoint, 1)?)
        } else {
            None
        };

        root.relocate_mountpoint(Some(target_mountpoint.clone()));
        for mount in &members {
            mount.transfer_anonymous_namespace(&anonymous_ns, &namespace);
        }
        if let Err(error) = target_parent.attach_new_top(target_mountpoint, root.clone()) {
            for mount in members.iter().rev() {
                mount.restore_anonymous_namespace(&anonymous_ns, &namespace);
            }
            root.relocate_mountpoint(None);
            if let Some(prepared) = prepared_propagation {
                abort_moved_tree_propagation_locked(prepared);
            }
            return Err(error);
        }
        if let Some(prepared) = prepared_propagation {
            if let Err(error) = commit_moved_tree_propagation_locked(prepared) {
                target_parent
                    .detach_exact(&root)
                    .expect("prepared detached-tree rollback must remove its exact edge");
                for mount in members.iter().rev() {
                    mount.restore_anonymous_namespace(&anonymous_ns, &namespace);
                }
                root.relocate_mountpoint(None);
                return Err(error);
            }
        }
        count_reservation.commit();
        anonymous_ns.disarm_anonymous_members(members.len());
        let owned_namespace = tree
            .take_anonymous_namespace()
            .expect("attached tree must own exactly its anonymous namespace");
        debug_assert!(Arc::ptr_eq(&owned_namespace, &anonymous_ns));
        drop(_topology);
        drop(owned_namespace);
        Ok(())
    }

    fn validate_anonymous_members(&self, count: usize) -> Result<(), SystemError> {
        if !self.is_anonymous() {
            return Err(SystemError::EINVAL);
        }
        let inner = self.inner.read();
        if inner._dead
            || inner.mount_count.pending_mounts != 0
            || inner.mount_count.committed()
                != u32::try_from(count).map_err(|_| SystemError::ENOSPC)?
        {
            return Err(SystemError::EBUSY);
        }
        Ok(())
    }

    fn disarm_anonymous_members(&self, count: usize) {
        let mut inner = self.inner.write();
        assert!(self.is_anonymous() && !inner._dead);
        assert_eq!(inner.mount_count.pending_mounts, 0);
        assert_eq!(inner.mount_count.committed() as usize, count);
        inner.mount_count.mounts.store(0, Ordering::Release);
        inner._dead = true;
    }

    /// Creates a copy of the mount namespace for process cloning.
    ///
    /// This function is called during process creation to determine whether to create
    /// a new mount namespace or share the existing one based on the clone flags.
    ///
    /// # Arguments
    /// * `clone_flags` - Flags that control namespace creation behavior
    /// * `user_ns` - The user namespace to associate with the new mount namespace
    ///
    /// # Returns
    /// * `Ok(Arc<MntNamespace>)` - The appropriate mount namespace for the new process
    /// * `Err(SystemError)` - If namespace creation fails
    ///
    /// # Behavior
    /// - If `CLONE_NEWNS` is not set, returns the current mount namespace
    /// - If `CLONE_NEWNS` is set, copies the complete ordered mount topology
    #[inline(never)]
    pub fn copy_mnt_ns(
        &self,
        clone_flags: &CloneFlags,
        user_ns: Arc<UserNamespace>,
    ) -> Result<Arc<MntNamespace>, SystemError> {
        if !clone_flags.contains(CloneFlags::CLONE_NEWNS) {
            // Return the current mount namespace if CLONE_NEWNS is not set
            return Ok(self.self_ref.upgrade().unwrap());
        }
        // Keep the global topology lock outside the namespace lock. All other
        // topology mutations use the same order, so namespace copy cannot
        // deadlock with move_mount() or namespace teardown.
        let _topology = MOUNT_LIFECYCLE_LOCK.lock();
        let inner = self.inner.read();
        let cross_user_namespace = !Arc::ptr_eq(&self._user_ns, &user_ns);

        if inner.mount_count.pending_mounts != 0 {
            return Err(SystemError::EBUSY);
        }

        let old_root_mntfs = Self::root_mntfs_locked(&inner);
        let new_root_mntfs = old_root_mntfs.deepcopy(None)?;
        restrict_cross_user_propagation(&old_root_mntfs, &new_root_mntfs, cross_user_namespace);
        let mut copied_mounts = vec![(old_root_mntfs.clone(), new_root_mntfs.clone())];
        let mut queue = VecDeque::from([(old_root_mntfs, new_root_mntfs.clone())]);

        // Build the complete detached tree first. Every copied edge retains the
        // exact shared dentry, and each shadow stack is replayed bottom-to-top.
        // Consequently any projection failure leaves only constructing mounts,
        // with no namespace or lifecycle state to roll back.
        let copy_result = (|| {
            while let Some((old_parent, new_parent)) = queue.pop_front() {
                let child_stacks: Vec<Vec<Arc<MountFS>>> =
                    old_parent.mountpoints().values().cloned().collect();
                for child_stack in child_stacks {
                    for old_child in child_stack {
                        let old_mountpoint =
                            old_child.self_mountpoint().ok_or(SystemError::EINVAL)?;
                        let new_mountpoint =
                            new_parent.wrapper_for_existing_edge(old_mountpoint.shared_dentry());
                        let new_child = old_child.deepcopy(Some(new_mountpoint.clone()))?;
                        restrict_cross_user_propagation(
                            &old_child,
                            &new_child,
                            cross_user_namespace,
                        );
                        if let Err(error) =
                            new_parent.attach_top(&new_mountpoint, new_child.clone())
                        {
                            MountFS::deactivate_disconnected_subtree(&new_child);
                            return Err(error);
                        }
                        copied_mounts.push((old_child.clone(), new_child.clone()));
                        queue.push_back((old_child, new_child));
                    }
                }
            }
            Ok(())
        })();
        if let Err(error) = copy_result {
            MountFS::deactivate_disconnected_subtree(&new_root_mntfs);
            return Err(error);
        }

        let prepared_metadata = (|| {
            let copied_count =
                u32::try_from(copied_mounts.len()).map_err(|_| SystemError::ENOSPC)?;
            assert_eq!(
                copied_count,
                inner.mount_count.committed(),
                "namespace copy topology must match the source committed count"
            );

            let mut copy_sources = Vec::new();
            copy_sources
                .try_reserve(copied_mounts.len())
                .map_err(|_| SystemError::ENOMEM)?;
            copy_sources.extend(
                copied_mounts
                    .iter()
                    .map(|(old, new)| (Arc::downgrade(old), Arc::downgrade(new))),
            );
            Ok::<_, SystemError>((copied_count, copy_sources))
        })();
        let (copied_count, copy_sources) = match prepared_metadata {
            Ok(metadata) => metadata,
            Err(error) => {
                MountFS::deactivate_disconnected_subtree(&new_root_mntfs);
                return Err(error);
            }
        };

        #[cfg(test)]
        if FAIL_COPY_REGISTRATION_PREPARE.swap(false, Ordering::AcqRel) {
            MountFS::deactivate_disconnected_subtree(&new_root_mntfs);
            return Err(SystemError::ENOMEM);
        }
        let prepared_registrations =
            match PreparedRegistrations::prepare_iter(copied_mounts.iter().map(|(_, copy)| copy)) {
                Ok(registrations) => registrations,
                Err(error) => {
                    MountFS::deactivate_disconnected_subtree(&new_root_mntfs);
                    return Err(error);
                }
            };

        let committed_mounts = Arc::new(AtomicU32::new(copied_count));
        let new_mntns = Arc::new_cyclic(|self_ref| Self {
            ns_common: NsCommon::new(self.ns_common.level() + 1, NamespaceType::Mount),
            self_ref: self_ref.clone(),
            _user_ns: user_ns,
            kind: MountNamespaceKind::Regular,
            committed_mounts: committed_mounts.clone(),
            inner: RwSem::new(InnerMntNamespace {
                _dead: false,
                root_mountfs: new_root_mntfs,
                // Linux copy_tree() clones the hidden parent together with the
                // visible root, so the copied namespace must not expose the
                // source namespace's parent mount identity in mountinfo.
                root_parent_mount_id: inner
                    .root_parent_mount_id
                    .map(|_| MountId::alloc_conceptual()),
                // Linux copy_mnt_ns() initializes the copied namespace's
                // existing mount count directly. mount-max only admits new
                // mount trees; it must not reject cloning existing topology.
                mount_count: MountCountState::new(committed_mounts.clone()),
                copy_sources,
            }),
        });

        // Publication is infallible and occurs only after the detached copy is
        // complete, so observers can never see a partially copied namespace.
        for (_old_mount, new_mount) in copied_mounts {
            new_mount.set_namespace(Arc::downgrade(&new_mntns));
            new_mount.mark_namespace_accounted(&new_mntns);
            new_mount
                .activate()
                .expect("a detached namespace copy is published exactly once");
        }
        prepared_registrations.commit();

        Ok(new_mntns)
    }

    fn root_mntfs_locked(inner: &InnerMntNamespace) -> Arc<MountFS> {
        inner.root_mountfs.clone()
    }

    pub fn root_mntfs(&self) -> Arc<MountFS> {
        Self::root_mntfs_locked(&self.inner.read())
    }

    /// Return the (possibly invisible) parent mount ID of an attached namespace
    /// root. Linux exposes this ID in mountinfo even when the parent is outside
    /// the process's visible root.
    pub(crate) fn root_parent_mount_id(&self) -> Option<MountId> {
        self.inner.read().root_parent_mount_id
    }

    /// Get the root inode of this mount namespace
    pub fn root_inode(&self) -> Arc<dyn IndexNode> {
        let root = self.root_mntfs();
        root.root_inode()
    }

    /// Linux current_chrooted(): compare the task's root with the visible
    /// mount-namespace root, following mounts stacked on the namespace root.
    /// The caller retains this namespace outside the lifecycle lock so its
    /// final destructor cannot reenter mount teardown while the lock is held.
    pub(crate) fn is_chrooted(&self, fs: &crate::filesystem::fs::FsStruct) -> bool {
        let lifecycle = lock_mount_lifecycle();
        let namespace_root = self.root_mntfs().mountpoint_root_inode().overlaid_inode();
        // This is only an Arc observer of an already-owned process path;
        // deriving an external mount pin here would reacquire lifecycle.
        let fs_root = fs.root();
        // as_any_ref() intentionally exposes the backing inode, whereas Arc
        // downcasting identifies the outer mount wrapper needed for path identity.
        let mounted_root = fs_root.clone().downcast_arc::<MountFSInode>();
        let chrooted = mounted_root
            .as_ref()
            .is_none_or(|root| !root.same_path_ref(&namespace_root));
        // Keep both path observers alive until after lifecycle is released.
        drop(lifecycle);
        chrooted
    }

    /// Project a path inode from the namespace that was copied to create this
    /// namespace. The mount context changes, while the shared dentry identity
    /// is retained exactly (including hard-link aliases and renamed parents).
    pub fn project_copy_source_inode(
        &self,
        inode: &Arc<dyn IndexNode>,
    ) -> Result<Arc<dyn IndexNode>, SystemError> {
        let old_inode = inode
            .clone()
            .downcast_arc::<MountFSInode>()
            .ok_or(SystemError::EXDEV)?;
        let old_mount = old_inode.mount_fs();
        let new_mount = self
            .inner
            .read()
            .copy_sources
            .iter()
            .find_map(|(source, copy)| {
                source
                    .upgrade()
                    .filter(|source| Arc::ptr_eq(source, &old_mount))
                    .and_then(|_| copy.upgrade())
            })
            .ok_or(SystemError::EXDEV)?;
        Ok(new_mount.wrapper_for_existing_edge(old_inode.shared_dentry()) as Arc<dyn IndexNode>)
    }

    pub fn add_mount(
        &self,
        parent: Option<&Arc<MountFS>>,
        mountpoint: Option<&Arc<MountFSInode>>,
        mntfs: Arc<MountFS>,
    ) -> Result<(), SystemError> {
        // Publication is only valid for a freshly constructed mount. Moving a
        // live mount uses `move_mount`; accepting one here could silently move
        // namespace ownership while leaving its old topology edge connected.
        if mntfs.is_live() {
            return Err(SystemError::EBUSY);
        }
        let count_reservation = self.reserve_mounts(vec![mntfs.clone()])?;
        // Initialize namespace ownership before publishing the edge. Path
        // lookup reads mount edges without taking the global topology lock, so
        // it must never observe an attached mount with missing ownership.
        mntfs.set_namespace(self.self_ref.clone());
        let attached_parent = match (parent, mountpoint) {
            (None, None) => {
                if !Arc::ptr_eq(&self.root_mntfs(), &mntfs) || mntfs.self_mountpoint().is_some() {
                    mntfs.clear_namespace();
                    return Err(SystemError::EINVAL);
                }
                None
            }
            (Some(parent), Some(mountpoint)) => {
                if !Arc::ptr_eq(&mountpoint.mount_fs(), parent)
                    || mntfs
                        .self_mountpoint()
                        .as_ref()
                        .is_none_or(|child_mountpoint| !Arc::ptr_eq(child_mountpoint, mountpoint))
                {
                    mntfs.clear_namespace();
                    return Err(SystemError::EINVAL);
                }
                if let Err(error) = parent.attach_new_top(mountpoint, mntfs.clone()) {
                    mntfs.clear_namespace();
                    return Err(error);
                }
                Some(parent)
            }
            _ => {
                mntfs.clear_namespace();
                return Err(SystemError::EINVAL);
            }
        };

        if let Err(error) = mntfs.activate() {
            if let Some(parent) = attached_parent {
                parent
                    .detach_exact(&mntfs)
                    .expect("failed mount publication must roll back its exact edge");
            }
            mntfs.clear_namespace();
            return Err(error);
        }
        count_reservation.commit();
        Ok(())
    }

    /// Publish a completely prepared mount tree. Every descendant is made
    /// live and namespace-owned before the root edge becomes reachable, so a
    /// concurrent lookup can only observe either the old topology or the
    /// complete new tree.
    pub fn add_mount_tree(
        &self,
        parent: &Arc<MountFS>,
        mountpoint: &Arc<MountFSInode>,
        root: Arc<MountFS>,
    ) -> Result<(), SystemError> {
        if root.is_live()
            || !Arc::ptr_eq(&mountpoint.mount_fs(), parent)
            || root
                .self_mountpoint()
                .as_ref()
                .is_none_or(|root_mp| !Arc::ptr_eq(root_mp, mountpoint))
        {
            return Err(SystemError::EINVAL);
        }

        let namespace = self.self_ref.clone();
        let mut mounts: Vec<Arc<MountFS>> = Vec::new();
        let mut pending = vec![root.clone()];
        while let Some(mount) = pending.pop() {
            if mount.is_live() {
                for published in mounts.into_iter().rev() {
                    published.clear_namespace();
                    published.deactivate();
                }
                return Err(SystemError::EBUSY);
            }
            pending.extend(mount.mount_children());
            mount.set_namespace(namespace.clone());
            if let Err(error) = mount.activate() {
                mount.clear_namespace();
                for published in mounts.into_iter().rev() {
                    published.clear_namespace();
                    published.deactivate();
                }
                return Err(error);
            }
            mounts.push(mount);
        }

        if let Err(error) = parent.attach_new_top(mountpoint, root) {
            for mount in mounts.into_iter().rev() {
                mount.clear_namespace();
                mount.deactivate();
            }
            return Err(error);
        }
        Ok(())
    }

    /// Fail early when a known lower bound cannot fit in this namespace.
    ///
    /// This is only a preflight optimization; the later reservation remains
    /// authoritative and closes any race with a concurrent limit change.
    pub(crate) fn ensure_mount_capacity(&self, amount: usize) -> Result<(), SystemError> {
        let amount = u32::try_from(amount).map_err(|_| SystemError::ENOSPC)?;
        self.inner
            .read()
            .mount_count
            .ensure_capacity(amount, mount_max())
    }

    pub(crate) fn reserve_mounts(
        &self,
        mut mounts: Vec<Arc<MountFS>>,
    ) -> Result<MountCountReservation, SystemError> {
        if mounts.is_empty() {
            return Err(SystemError::EINVAL);
        }
        mounts.sort_unstable_by_key(|mount| mount.mount_id().data());
        if mounts
            .windows(2)
            .any(|pair| pair[0].mount_id() == pair[1].mount_id())
        {
            return Err(SystemError::EINVAL);
        }
        let amount = u32::try_from(mounts.len()).map_err(|_| SystemError::ENOSPC)?;
        let namespace = self.self_ref.upgrade().ok_or(SystemError::EINVAL)?;
        self.inner
            .write()
            .mount_count
            .reserve(amount, mount_max())?;
        Ok(MountCountReservation {
            namespace,
            mounts,
            pending: true,
        })
    }
}

fn restrict_cross_user_propagation(
    source: &Arc<MountFS>,
    copy: &Arc<MountFS>,
    cross_user_namespace: bool,
) {
    if !cross_user_namespace {
        return;
    }
    copy.lock_cross_user_mount();
    if !source.propagation().is_shared() {
        return;
    }
    let propagation = copy.propagation();
    propagation.set_private();
    propagation.set_slave(Some(Arc::downgrade(source)));
}

impl ProcessManager {
    /// Get the mount namespace of the current process
    pub fn current_mntns() -> Arc<MntNamespace> {
        if Self::initialized() {
            ProcessManager::current_pcb().nsproxy().mnt_ns.clone()
        } else {
            root_mnt_namespace()
        }
    }
}

/// Keep the source superblock live so the test isolates namespace teardown
/// from the separate last-superblock shutdown worker.
#[cfg(any(test, feature = "mm_selftest"))]
pub(crate) fn selftest_private_mount_drop() -> Result<bool, SystemError> {
    let source = MntNamespace::new_root();
    let root = source.root_mntfs();
    {
        let _topology = MOUNT_LIFECYCLE_LOCK.lock();
        let attach = |parent: &Arc<MountFS>| {
            let point = parent.mountpoint_root_inode();
            let child = root.deepcopy(Some(point.clone()))?;
            if let Err(err) = source.add_mount(Some(parent), Some(&point), child.clone()) {
                child.deactivate();
                return Err(err);
            }
            Ok(child)
        };
        // Exercise both a shadow stack and a nested mount beneath it.
        let lower = attach(&root)?;
        attach(&lower)?;
        attach(&root)?;
    }
    let copy = source.copy_mnt_ns(&CloneFlags::CLONE_NEWNS, source.user_ns().clone())?;
    let count = copy.committed_mounts();
    let mounts = copy.inner.read().copy_sources.clone();
    {
        #[cfg(feature = "mm_selftest")]
        let _scope = crate::mm::oom::denial::Scope::enter(true);
        drop(copy);
    }
    Ok(mounts.len() == 4
        && count.load(Ordering::Acquire) == 0
        && mounts.iter().all(|(original, copied)| {
            copied.upgrade().is_none() && original.upgrade().is_some_and(|mount| mount.is_live())
        }))
}

/// Keep an anonymous child reachable from a path pin after the fd's
/// namespace disappears, then retire the whole tree on the last unpin.
#[cfg(feature = "mm_selftest")]
pub(crate) fn selftest_anonymous_mount_drop() -> Result<bool, SystemError> {
    use crate::{
        exception::workqueue::{schedule_work, Work},
        mm::oom::denial,
        sched::completion::Completion,
        time::clocksource::HZ,
    };

    let source = MntNamespace::new_root();
    let root = source.root_mntfs().deepcopy(None)?;
    let (namespace, child) = {
        let _topology = MOUNT_LIFECYCLE_LOCK.lock();
        let prepared = (|| {
            let point = root.mountpoint_root_inode();
            let child = root.deepcopy(Some(point.clone()))?;
            if let Err(error) = root.attach_top(&point, child.clone()) {
                child.deactivate();
                return Err(error);
            }
            root.activate()?;
            child.activate()?;
            let namespace = MntNamespace::new_anonymous(
                root.clone(),
                vec![root.clone(), child.clone()],
                source.user_ns().clone(),
            )?;
            Ok((namespace, child))
        })();
        if prepared.is_err() {
            MountFS::abandon_unpublished_tree(&root);
        }
        prepared?
    };
    let count = namespace.committed_mounts();
    let pin = root.try_pin_external()?;
    let connected = {
        let _scope = denial::Scope::enter(true);
        drop(namespace);
        let child_pin = child.try_pin_external()?;
        drop(pin);
        let connected = child.parent_mount().is_some_and(|p| Arc::ptr_eq(&p, &root))
            && count.load(Ordering::Acquire) == 0;
        drop(child_pin);
        connected
    };
    // A marker on the same serial queue observes the actual cleanup.
    let done = Arc::new(Completion::new());
    let marker = done.clone();
    schedule_work(Work::try_new(move || marker.complete())?);
    if done.wait_for_completion_timeout(5 * HZ as i64)? == 0 {
        return Ok(false);
    }
    let disconnected = root.mountpoints().is_empty();
    Ok(connected
        && disconnected
        && child.parent_mount().is_none()
        && matches!(root.try_pin_external(), Err(SystemError::ESTALE)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::filesystem::ramfs::RamFS;
    use crate::process::namespace::{
        propagation::{get_peers, register_peer},
        user_namespace::INIT_USER_NAMESPACE,
    };

    fn new_private_mount(mountpoint: Arc<MountFSInode>) -> Arc<MountFS> {
        MountFS::new(
            RamFS::new(),
            None,
            Some(mountpoint),
            MountPropagation::new_private(),
            None,
            MountFlags::empty(),
            None,
        )
        .unwrap()
    }

    #[test]
    fn namespace_drop_releases_shadowed_and_nested_mounts() {
        assert!(selftest_private_mount_drop().unwrap());
    }

    #[test]
    fn anonymous_tree_failed_attach_preserves_owner_and_success_transfers_accounting() {
        mnt_namespace_init();
        let destination = MntNamespace::new_root();
        let foreign = MntNamespace::new_root();
        let tree = MountFS::create_detached_tree(
            RamFS::new(),
            MountFlags::empty(),
            MountFlags::empty(),
            None,
            INIT_USER_NAMESPACE.clone(),
        )
        .unwrap();
        let tree_root = tree.root();
        let anonymous = tree.anonymous_namespace().unwrap();
        assert!(anonymous.is_anonymous());
        assert!(tree_root.is_belongs_to_mntns(&anonymous));
        assert_eq!(anonymous.inner.read().mount_count.committed(), 1);
        assert_eq!(destination.inner.read().mount_count.committed(), 1);

        let foreign_target = foreign.root_mntfs().mountpoint_root_inode();
        assert_eq!(
            destination.attach_detached_tree(&tree, &foreign_target),
            Err(SystemError::EINVAL)
        );
        assert!(tree_root.is_belongs_to_mntns(&anonymous));
        assert_eq!(anonymous.inner.read().mount_count.committed(), 1);
        assert_eq!(destination.inner.read().mount_count.committed(), 1);

        let target = destination.root_mntfs().mountpoint_root_inode();
        destination.attach_detached_tree(&tree, &target).unwrap();
        assert!(tree.anonymous_namespace().is_none());
        assert!(tree_root.is_belongs_to_mntns(&destination));
        assert!(anonymous.inner.read()._dead);
        assert_eq!(anonymous.inner.read().mount_count.committed(), 0);
        assert_eq!(destination.inner.read().mount_count.committed(), 2);
        drop(tree);
        assert!(tree_root.is_live());
        assert!(destination
            .root_mntfs()
            .children_at(&target)
            .iter()
            .any(|child| Arc::ptr_eq(child, &tree_root)));
    }

    fn install_attached_root(namespace: &Arc<MntNamespace>) -> Arc<MountFS> {
        let root = MountFS::new(
            RamFS::new(),
            None,
            None,
            MountPropagation::new_private(),
            Some(namespace),
            MountFlags::empty(),
            None,
        )
        .unwrap();
        root.activate().unwrap();
        namespace.force_change_root_mountfs(root.clone(), RootMountAttachment::Attached);
        root
    }

    fn assert_failed_pivot_unchanged(
        namespace: &Arc<MntNamespace>,
        namespace_root: &Arc<MountFS>,
        old_root: &Arc<MountFS>,
        new_root: &Arc<MountFS>,
        old_root_mountpoint: &Arc<MountFSInode>,
        new_root_mountpoint: &Arc<MountFSInode>,
    ) {
        assert!(Arc::ptr_eq(&namespace.root_mntfs(), namespace_root));
        assert_eq!(namespace.inner.read().mount_count.committed(), 3);
        assert!(namespace_root
            .children_at(old_root_mountpoint)
            .iter()
            .any(|mount| Arc::ptr_eq(mount, old_root)));
        assert!(old_root
            .children_at(new_root_mountpoint)
            .iter()
            .any(|mount| Arc::ptr_eq(mount, new_root)));
        assert!(new_root
            .children_at(&new_root.mountpoint_root_inode())
            .is_empty());
        assert!(old_root
            .self_mountpoint()
            .as_ref()
            .is_some_and(|mountpoint| Arc::ptr_eq(mountpoint, old_root_mountpoint)));
        assert!(new_root
            .self_mountpoint()
            .as_ref()
            .is_some_and(|mountpoint| Arc::ptr_eq(mountpoint, new_root_mountpoint)));
        assert!(old_root.is_locked());
        assert!(!new_root.is_locked());
    }

    #[test]
    fn registration_prepare_failure_cleans_namespace_copy() {
        let namespace = MntNamespace::new_root();
        let root = namespace.root_mntfs();
        root.propagation().set_shared().unwrap();
        let group_id = root.propagation().peer_group_id();
        register_peer(group_id, &root);
        let peers_before = get_peers(group_id, &root).len();
        let slaves_before = root.propagation().slaves().len();
        let pins_before = root.superblock_external_pin_count();
        let mount_count_before = namespace.inner.read().mount_count.committed();

        FAIL_COPY_REGISTRATION_PREPARE.store(true, Ordering::Release);
        let result = namespace.copy_mnt_ns(&CloneFlags::CLONE_NEWNS, INIT_USER_NAMESPACE.clone());

        assert!(matches!(result, Err(SystemError::ENOMEM)));
        assert_eq!(root.superblock_external_pin_count(), pins_before);
        assert_eq!(get_peers(group_id, &root).len(), peers_before);
        assert_eq!(root.propagation().slaves().len(), slaves_before);
        assert_eq!(
            namespace.inner.read().mount_count.committed(),
            mount_count_before
        );
        assert!(root.is_live());
        assert!(root.is_belongs_to_mntns(&namespace));
    }

    #[test]
    fn initial_rootfs_pivot_is_rejected() {
        let namespace = MntNamespace::new_root();
        let root = namespace.root_mntfs();
        let new_root_mountpoint = root.mountpoint_root_inode();
        let new_root = new_private_mount(new_root_mountpoint.clone());
        {
            let _topology = MOUNT_LIFECYCLE_LOCK.lock();
            namespace
                .add_mount(Some(&root), Some(&new_root_mountpoint), new_root.clone())
                .unwrap();
        }

        let result = namespace.pivot_root(
            root.mountpoint_root_inode(),
            new_root.mountpoint_root_inode(),
            new_root.mountpoint_root_inode(),
        );

        assert!(matches!(result, Err(SystemError::EINVAL)));
        assert!(Arc::ptr_eq(&namespace.root_mntfs(), &root));
        assert!(root
            .children_at(&new_root_mountpoint)
            .iter()
            .any(|mount| Arc::ptr_eq(mount, &new_root)));
    }

    #[test]
    fn attached_namespace_root_can_be_pivoted() {
        let namespace = MntNamespace::new_root();
        let old_root = install_attached_root(&namespace);
        let new_root_mountpoint = old_root.mountpoint_root_inode();
        let new_root = new_private_mount(new_root_mountpoint.clone());
        {
            let _topology = MOUNT_LIFECYCLE_LOCK.lock();
            namespace
                .add_mount(
                    Some(&old_root),
                    Some(&new_root_mountpoint),
                    new_root.clone(),
                )
                .unwrap();
        }

        namespace
            .pivot_root(
                old_root.mountpoint_root_inode(),
                new_root.mountpoint_root_inode(),
                new_root.mountpoint_root_inode(),
            )
            .unwrap();

        assert!(Arc::ptr_eq(&namespace.root_mntfs(), &new_root));
        assert!(new_root.self_mountpoint().is_none());
        assert!(old_root
            .self_mountpoint()
            .as_ref()
            .is_some_and(|mountpoint| Arc::ptr_eq(mountpoint, &new_root.mountpoint_root_inode())));
        assert!(namespace.inner.read().root_parent_mount_id.is_some());
    }

    #[test]
    fn namespace_copy_preserves_root_attachment() {
        let initial = MntNamespace::new_root();
        let initial_copy = initial
            .copy_mnt_ns(&CloneFlags::CLONE_NEWNS, INIT_USER_NAMESPACE.clone())
            .unwrap();
        assert!(initial_copy.inner.read().root_parent_mount_id.is_none());

        let attached = MntNamespace::new_root();
        install_attached_root(&attached);
        let attached_copy = attached
            .copy_mnt_ns(&CloneFlags::CLONE_NEWNS, INIT_USER_NAMESPACE.clone())
            .unwrap();
        let attached_parent = attached.inner.read().root_parent_mount_id.unwrap();
        let copied_parent = attached_copy.inner.read().root_parent_mount_id.unwrap();
        assert_ne!(attached_parent, copied_parent);
        assert_ne!(copied_parent, attached_copy.root_mntfs().mount_id());
    }

    #[test]
    fn pivot_prepare_failures_leave_topology_and_locks_unchanged() {
        let namespace = MntNamespace::new_root();
        let namespace_root = namespace.root_mntfs();
        let old_root_mountpoint = namespace_root.mountpoint_root_inode();
        let old_root = new_private_mount(old_root_mountpoint.clone());
        let new_root_mountpoint = old_root.mountpoint_root_inode();
        let new_root = new_private_mount(new_root_mountpoint.clone());
        {
            let _topology = MOUNT_LIFECYCLE_LOCK.lock();
            namespace
                .add_mount(
                    Some(&namespace_root),
                    Some(&old_root_mountpoint),
                    old_root.clone(),
                )
                .unwrap();
            namespace
                .add_mount(
                    Some(&old_root),
                    Some(&new_root_mountpoint),
                    new_root.clone(),
                )
                .unwrap();
        }
        old_root.lock_mount();

        for failure_point in [FAIL_PIVOT_PREPARE_NEW_EDGE, FAIL_PIVOT_PREPARE_PUT_OLD_EDGE] {
            FAIL_PIVOT_PREPARE.store(failure_point, Ordering::Release);
            let result = namespace.pivot_root(
                old_root.mountpoint_root_inode(),
                new_root.mountpoint_root_inode(),
                new_root.mountpoint_root_inode(),
            );
            assert!(matches!(result, Err(SystemError::ENOMEM)));
            assert_eq!(
                FAIL_PIVOT_PREPARE.load(Ordering::Acquire),
                FAIL_PIVOT_PREPARE_NONE
            );
            assert_failed_pivot_unchanged(
                &namespace,
                &namespace_root,
                &old_root,
                &new_root,
                &old_root_mountpoint,
                &new_root_mountpoint,
            );
        }
    }
}

impl Drop for MntNamespace {
    fn drop(&mut self) {
        // Namespace destruction is a topology teardown, not filesystem I/O.
        // Deactivation only updates explicit counters and schedules the final
        // superblock worker when the last mount/path reference is gone.
        let _topology = MOUNT_LIFECYCLE_LOCK.lock();
        let inner = self.inner.read();
        assert_eq!(inner.mount_count.pending_mounts, 0);
        if !inner._dead {
            let root = inner.root_mountfs.clone();
            let connected = inner.mount_count.committed() > 1;
            drop(inner);
            match &self.kind {
                MountNamespaceKind::Anonymous(Some(component)) if connected => {
                    MountFS::release_anonymous_tree_locked(&root, component);
                }
                _ => MountFS::deactivate_disconnected_subtree(&root),
            }
        }
        assert_eq!(self.committed_mounts.load(Ordering::Acquire), 0);
    }
}

#[cfg(test)]
mod mount_count_tests {
    use super::{Arc, AtomicU32, MountCountState};
    use system_error::SystemError;

    #[test]
    fn exact_limit_succeeds_and_next_reservation_fails() {
        let mut state = MountCountState {
            mounts: Arc::new(AtomicU32::new(3)),
            pending_mounts: 2,
        };
        state.reserve(5, 10).unwrap();
        assert_eq!(state.pending_mounts, 7);
        assert_eq!(state.reserve(1, 10), Err(SystemError::ENOSPC));
        assert_eq!(state.pending_mounts, 7);
    }

    #[test]
    fn rollback_and_commit_transfer_only_their_own_pending_count() {
        let mut state = MountCountState::new(Arc::new(AtomicU32::new(4)));
        state.reserve(3, 10).unwrap();
        state.reserve(2, 10).unwrap();
        state.abort(3);
        assert_eq!(state.committed(), 4);
        assert_eq!(state.pending_mounts, 2);
        state.commit(2);
        assert_eq!(state.committed(), 6);
        assert_eq!(state.pending_mounts, 0);
        state.release(2);
        assert_eq!(state.committed(), 4);
    }

    #[test]
    fn arithmetic_overflow_and_lowered_limit_leave_state_unchanged() {
        let mut overflow = MountCountState {
            mounts: Arc::new(AtomicU32::new(u32::MAX)),
            pending_mounts: 1,
        };
        assert_eq!(overflow.reserve(1, u32::MAX), Err(SystemError::ENOSPC));
        assert_eq!(overflow.committed(), u32::MAX);
        assert_eq!(overflow.pending_mounts, 1);

        let mut lowered = MountCountState::new(Arc::new(AtomicU32::new(20)));
        assert_eq!(lowered.reserve(1, 10), Err(SystemError::ENOSPC));
        assert_eq!(lowered.committed(), 20);
        assert_eq!(lowered.pending_mounts, 0);
    }
}
