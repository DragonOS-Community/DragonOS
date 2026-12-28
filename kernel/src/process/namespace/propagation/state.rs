//! Per-mount propagation state and master/slave relationship maintenance.

use alloc::boxed::Box;
use alloc::sync::{Arc, Weak};
use alloc::vec::Vec;

use system_error::SystemError;

use crate::filesystem::vfs::MountFS;
use crate::libs::spinlock::SpinLock;

use super::group::{choose_slave_master, unregister_peer, PropagationGroup, PropagationGroupId};

/// Each reverse edge owns its link, not the slave. Keeping the link alive
/// independently of the weak target lets us prune expired entries without
/// losing their successors. Prepare links before publishing a topology change.
#[derive(Default)]
pub(super) struct SlaveList(Option<Box<SlaveLink>>);

struct SlaveLink {
    mount: Weak<MountFS>,
    next: Option<Box<SlaveLink>>,
}

impl SlaveList {
    pub(super) fn prepare(
        mounts: impl IntoIterator<Item = Weak<MountFS>>,
        before_reserve: &mut impl FnMut() -> Result<(), SystemError>,
    ) -> Result<Self, SystemError> {
        let mut list = Self::default();
        let mut tail = &mut list.0;
        for mount in mounts {
            before_reserve()?;
            let link =
                Box::try_new(SlaveLink { mount, next: None }).map_err(|_| SystemError::ENOMEM)?;
            tail = &mut tail.insert(link).next;
        }
        Ok(list)
    }

    fn iter(&self) -> impl Iterator<Item = &Weak<MountFS>> {
        core::iter::successors(self.0.as_deref(), |link| link.next.as_deref())
            .map(|link| &link.mount)
    }

    // Retain order and return the insertion point in the same pass.
    fn retain(
        &mut self,
        mut keep: impl FnMut(&Weak<MountFS>) -> bool,
    ) -> &mut Option<Box<SlaveLink>> {
        let mut slot = &mut self.0;
        while let Some(link) = slot.as_ref() {
            if keep(&link.mount) {
                slot = &mut slot.as_mut().unwrap().next;
            } else {
                *slot = slot.take().unwrap().next.take();
            }
        }
        slot
    }
}

impl Drop for SlaveList {
    fn drop(&mut self) {
        // Never recurse on the kernel stack, including failed preparations.
        while let Some(mut link) = self.0.take() {
            self.0 = link.next.take();
        }
    }
}

/// Linux change_mnt_propagation(MS_PRIVATE) first reparents the slaves
/// through do_make_slave(), then removes the retiring mount. Skip publishing
/// its transient slave edge. MOUNT_LIFECYCLE_LOCK serializes topology writers.
pub(crate) fn detach_mount_propagation(mount: &Arc<MountFS>) {
    let propagation = mount.propagation();
    // Take all edges in one critical section. Keep the group ID owned
    // until its registry entry has been removed outside the mount lock.
    let (group, old_master, mut slaves) = {
        let mut inner = propagation.inner.lock();
        inner.flags = PropagationFlags::empty();
        (
            inner.peer_group.take(),
            inner.master.take().and_then(|master| master.upgrade()),
            core::mem::take(&mut inner.slaves),
        )
    };
    let peer = group.and_then(|group| {
        let peer = slaves
            .0
            .as_ref()
            .and_then(|_| choose_slave_master(group.id(), mount));
        unregister_peer(group.id(), mount);
        peer
    });
    if let Some(master) = &old_master {
        master.propagation().remove_slave(&Arc::downgrade(mount));
    }
    if slaves.0.is_none() {
        return;
    }
    let master = peer.or(old_master);
    // Update forward edges without nesting the master and slave locks.
    slaves.retain(|entry| {
        let Some(slave) = entry.upgrade() else {
            return false;
        };
        let propagation = slave.propagation();
        let mut inner = propagation.inner.lock();
        if !inner
            .master
            .as_ref()
            .is_some_and(|old| core::ptr::eq(old.as_ptr(), Arc::as_ptr(mount)))
        {
            return false;
        }
        inner.master = master.as_ref().map(Arc::downgrade);
        true
    });
    if let Some(master) = master {
        let propagation = master.propagation();
        let mut inner = propagation.inner.lock();
        *inner.slaves.retain(|entry| entry.strong_count() != 0) = slaves.0.take();
    }
}

bitflags! {
    /// Mount propagation flags.
    ///
    /// Linux treats shared and slave as orthogonal state: shared is a flag,
    /// while slave is represented by the presence of a master mount.  Keep the
    /// same model here so a mount can be both shared and slave.
    pub(super) struct PropagationFlags: u32 {
        /// Mount events propagate bidirectionally with peers.
        const SHARED = 1 << 0;
        /// Mount cannot be bind mounted.
        const UNBINDABLE = 1 << 1;
    }
}

/// Defines requested propagation type for mount point change operations.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum PropagationType {
    /// Mount events do not propagate to or from this mount (default)
    #[default]
    Private,
    /// Mount events propagate bidirectionally with other mounts in the same peer group
    Shared,
    /// Mount events propagate from the master mount to this slave mount (one-way)
    Slave,
    /// Mount cannot be bind mounted and events do not propagate
    Unbindable,
}

/// Manages mount propagation state and relationships for a single mount point.
///
/// This struct tracks how mount events (mount, unmount, remount) propagate between
/// mount points according to their propagation types.
pub struct MountPropagation {
    inner: SpinLock<MountPropagationInner>,
}

/// Inner state protected by lock
struct MountPropagationInner {
    /// Propagation flags. Slave state is represented by `master`.
    flags: PropagationFlags,
    /// Ref-counted peer group ownership for shared mounts.
    peer_group: Option<Arc<PropagationGroup>>,
    /// Reference to the master mount for slave mounts
    master: Option<Weak<MountFS>>,
    /// List of slave mounts that receive events from this mount
    slaves: SlaveList,
}

/// Fallible graph-capture snapshot. Strong references are acquired while the
/// source state is locked so stale weak entries and object lifetimes match the
/// pre-refactor capture semantics.
pub(super) struct CapturedMountPropagationState {
    pub(super) flags: PropagationFlags,
    pub(super) peer_group: Option<Arc<PropagationGroup>>,
    pub(super) master: Option<Arc<MountFS>>,
    pub(super) candidate_slaves: Vec<Arc<MountFS>>,
}

/// Fully allocated final state published by a propagation change transaction.
pub(super) struct PreparedMountPropagationState {
    pub(super) flags: PropagationFlags,
    pub(super) peer_group: Option<Arc<PropagationGroup>>,
    pub(super) master: Option<Weak<MountFS>>,
    pub(super) slaves: SlaveList,
}

impl MountPropagation {
    /// Create a new private propagation (default)
    pub fn new_private() -> Arc<Self> {
        Arc::new(Self {
            inner: SpinLock::new(MountPropagationInner {
                flags: PropagationFlags::empty(),
                peer_group: None,
                master: None,
                slaves: SlaveList::default(),
            }),
        })
    }

    /// Create a new shared propagation with a newly allocated group ID
    pub fn new_shared() -> Result<Arc<Self>, SystemError> {
        Ok(Arc::new(Self {
            inner: SpinLock::new(MountPropagationInner {
                flags: PropagationFlags::SHARED,
                peer_group: Some(PropagationGroup::alloc()?),
                master: None,
                slaves: SlaveList::default(),
            }),
        }))
    }

    /// Create a new shared propagation with an existing group owner.
    #[cfg(test)]
    pub(crate) fn new_shared_with_group(group: Arc<PropagationGroup>) -> Arc<Self> {
        Arc::new(Self {
            inner: SpinLock::new(MountPropagationInner {
                flags: PropagationFlags::SHARED,
                peer_group: Some(group),
                master: None,
                slaves: SlaveList::default(),
            }),
        })
    }

    /// Create a new slave propagation
    pub fn new_slave(master: Weak<MountFS>) -> Arc<Self> {
        Arc::new(Self {
            inner: SpinLock::new(MountPropagationInner {
                flags: PropagationFlags::empty(),
                peer_group: None,
                master: Some(master),
                slaves: SlaveList::default(),
            }),
        })
    }

    /// Create a new unbindable propagation
    pub fn new_unbindable() -> Arc<Self> {
        Arc::new(Self {
            inner: SpinLock::new(MountPropagationInner {
                flags: PropagationFlags::UNBINDABLE,
                peer_group: None,
                master: None,
                slaves: SlaveList::default(),
            }),
        })
    }

    pub(super) fn try_snapshot_for_graph<R>(
        &self,
        before_reserve: &mut R,
    ) -> Result<CapturedMountPropagationState, SystemError>
    where
        R: FnMut() -> Result<(), SystemError>,
    {
        let inner = self.inner.lock();
        let master = inner.master.as_ref().and_then(Weak::upgrade);
        let mut candidate_slaves = Vec::new();
        let count = inner.slaves.iter().count();
        if count != 0 {
            before_reserve()?;
            candidate_slaves
                .try_reserve(count)
                .map_err(|_| SystemError::ENOMEM)?;
        }
        candidate_slaves.extend(inner.slaves.iter().filter_map(Weak::upgrade));
        Ok(CapturedMountPropagationState {
            flags: inner.flags,
            peer_group: inner.peer_group.clone(),
            master,
            candidate_slaves,
        })
    }

    pub(super) fn replace_state(
        &self,
        prepared: PreparedMountPropagationState,
    ) -> PreparedMountPropagationState {
        let replacement = MountPropagationInner {
            flags: prepared.flags,
            peer_group: prepared.peer_group,
            master: prepared.master,
            slaves: prepared.slaves,
        };
        let old = core::mem::replace(&mut *self.inner.lock(), replacement);
        PreparedMountPropagationState {
            flags: old.flags,
            peer_group: old.peer_group,
            master: old.master,
            slaves: old.slaves,
        }
    }

    /// Get the current propagation type
    pub fn prop_type(&self) -> PropagationType {
        let inner = self.inner.lock();
        if inner.flags.contains(PropagationFlags::UNBINDABLE) {
            PropagationType::Unbindable
        } else if inner.flags.contains(PropagationFlags::SHARED) {
            PropagationType::Shared
        } else if inner.master.is_some() {
            PropagationType::Slave
        } else {
            PropagationType::Private
        }
    }

    /// Get the peer group ID (0 if not in a shared group)
    pub fn peer_group_id(&self) -> PropagationGroupId {
        self.inner
            .lock()
            .peer_group
            .as_ref()
            .map_or(PropagationGroupId::NONE, |group| group.id())
    }

    pub(crate) fn peer_group(&self) -> Option<Arc<PropagationGroup>> {
        self.inner.lock().peer_group.clone()
    }

    /// Check if this mount is shared
    pub fn is_shared(&self) -> bool {
        self.inner.lock().flags.contains(PropagationFlags::SHARED)
    }

    /// Check if this mount is private
    pub fn is_private(&self) -> bool {
        let inner = self.inner.lock();
        !inner.flags.contains(PropagationFlags::SHARED)
            && !inner.flags.contains(PropagationFlags::UNBINDABLE)
            && inner.master.is_none()
    }

    /// Check if this mount is a slave
    pub fn is_slave(&self) -> bool {
        self.inner.lock().master.is_some()
    }

    /// Check if this mount is unbindable
    pub fn is_unbindable(&self) -> bool {
        self.inner
            .lock()
            .flags
            .contains(PropagationFlags::UNBINDABLE)
    }

    /// Get the master mount reference (for slave mounts)
    pub fn master(&self) -> Option<Arc<MountFS>> {
        self.inner.lock().master.as_ref().and_then(|w| w.upgrade())
    }

    /// Change propagation type to shared
    ///
    /// Allocates a new peer group ID if not already shared.
    pub fn set_shared(&self) -> Result<(), SystemError> {
        let mut inner = self.inner.lock();
        let new_group = if inner.peer_group.is_none() {
            Some(PropagationGroup::alloc()?)
        } else {
            None
        };
        inner.flags.remove(PropagationFlags::UNBINDABLE);
        if let Some(group) = new_group {
            inner.peer_group = Some(group);
        }
        inner.flags.insert(PropagationFlags::SHARED);
        Ok(())
    }

    /// Set shared with an existing group owner (used for propagation).
    pub(crate) fn set_shared_with_group(&self, group: Arc<PropagationGroup>) {
        let mut inner = self.inner.lock();
        inner.flags.remove(PropagationFlags::UNBINDABLE);
        inner.peer_group = Some(group);
        inner.flags.insert(PropagationFlags::SHARED);
    }

    /// Clear the shared flag without changing slave/master relationships.
    pub fn clear_shared(&self) {
        self.inner.lock().flags.remove(PropagationFlags::SHARED);
    }

    /// Clear the peer group ID.
    pub fn clear_group_id(&self) {
        self.inner.lock().peer_group = None;
    }

    /// Set the master mount. `Some` makes this mount a slave.
    pub fn set_master(&self, master: Option<Weak<MountFS>>) {
        self.inner.lock().master = master;
    }

    /// Change propagation type to private
    ///
    /// Disconnects from peer group and master relationships.
    pub fn set_private(&self) {
        let mut inner = self.inner.lock();
        inner
            .flags
            .remove(PropagationFlags::SHARED | PropagationFlags::UNBINDABLE);
        inner.peer_group = None;
        inner.master = None;
    }

    /// Change propagation type to slave
    ///
    /// If currently shared, becomes a slave of the peer group.
    /// This is typically used when doing `mount --make-slave`.
    pub fn set_slave(&self, master: Option<Weak<MountFS>>) {
        self.inner.lock().master = master;
    }

    /// Change propagation type to unbindable
    pub fn set_unbindable(&self) {
        let mut inner = self.inner.lock();
        inner.flags.remove(PropagationFlags::SHARED);
        inner.flags.insert(PropagationFlags::UNBINDABLE);
        inner.peer_group = None;
        inner.master = None;
    }

    pub(super) fn register_slave(&self, slave: &Arc<MountFS>, mut link: SlaveList) {
        let mut inner = self.inner.lock();
        let tail = inner.slaves.retain(|entry| {
            entry.strong_count() != 0 && !core::ptr::eq(entry.as_ptr(), Arc::as_ptr(slave))
        });
        *tail = link.0.take();
    }

    #[cfg(test)]
    pub fn add_slave(&self, slave: Weak<MountFS>) {
        if let Some(mount) = slave.upgrade() {
            let link = SlaveList::prepare([slave], &mut || Ok(())).unwrap();
            self.register_slave(&mount, link);
        }
    }

    pub fn remove_slave(&self, slave: &Weak<MountFS>) {
        self.inner
            .lock()
            .slaves
            .retain(|entry| entry.strong_count() != 0 && !Weak::ptr_eq(entry, slave));
    }

    pub fn slaves(&self) -> Vec<Arc<MountFS>> {
        let mut inner = self.inner.lock();
        inner.slaves.retain(|entry| entry.strong_count() != 0);
        let live = inner.slaves.iter().filter_map(Weak::upgrade).collect();
        live
    }

    /// Clone the propagation state for a new mount copy.
    ///
    /// When copying a mount (e.g., for namespace cloning), the new mount
    /// should inherit the propagation type but may need different relationships.
    pub fn clone_for_copy(&self) -> Arc<Self> {
        let inner = self.inner.lock();
        Arc::new(Self {
            inner: SpinLock::new(MountPropagationInner {
                flags: inner.flags,
                peer_group: inner.peer_group.clone(),
                master: inner.master.clone(),
                slaves: SlaveList::default(), // New copy starts with no slaves
            }),
        })
    }

    /// Get propagation info string for /proc/self/mountinfo format
    ///
    /// Returns a string like "shared:1" or "master:2" or empty for private.
    pub fn info_string(&self) -> alloc::string::String {
        self.proc_mountinfo_tags()
    }

    /// Optional mountinfo fields: `shared:N`, `master:N`, `propagate_from:N`, `unbindable`.
    pub fn proc_mountinfo_tags(&self) -> alloc::string::String {
        let inner = self.inner.lock();
        let mut parts = Vec::new();
        if inner.flags.contains(PropagationFlags::SHARED) {
            if let Some(group) = &inner.peer_group {
                parts.push(alloc::format!("shared:{}", group.id().data()));
            }
        }
        if let Some(master) = inner.master.as_ref().and_then(|w| w.upgrade()) {
            let master_group = master.propagation().peer_group_id();
            if master_group.is_valid() {
                parts.push(alloc::format!("master:{}", master_group.data()));
                if let Some(dom) = dominating_peer_group_id(&master) {
                    if dom != master_group.data() {
                        parts.push(alloc::format!("propagate_from:{dom}"));
                    }
                }
            }
        }
        if inner.flags.contains(PropagationFlags::UNBINDABLE) {
            parts.push("unbindable".into());
        }
        parts.join(" ")
    }
}

fn dominating_peer_group_id(immediate_master: &Arc<MountFS>) -> Option<usize> {
    let mut dominating = None;
    let mut current = immediate_master.propagation().master();
    while let Some(master) = current {
        let group = master.propagation().peer_group_id();
        if group.is_valid() {
            dominating = Some(group.data());
        }
        current = master.propagation().master();
    }
    dominating
}

/// Apply Linux bind-clone propagation inheritance before the clone is
/// propagated from the destination parent.
///
/// This only prepares the clone's propagation flags and master pointer. Peer
/// and slave registration is intentionally deferred until after destination
/// parent propagation, otherwise the new child could be observed as a peer of
/// its own parent when both happen to use the same peer group.
pub fn inherit_bind_mount_propagation(source: &Arc<MountFS>, clone: &Arc<MountFS>) {
    let source_prop = source.propagation();
    if !source_prop.is_shared() && !source_prop.is_slave() {
        return;
    }

    let clone_prop = clone.propagation();
    if source_prop.is_shared() {
        if clone_prop.is_shared() {
            unregister_peer(clone_prop.peer_group_id(), clone);
        }
        let group = source_prop
            .peer_group()
            .expect("shared mount must own a propagation group");
        clone_prop.set_shared_with_group(group);
    }

    if source_prop.is_slave() {
        clone_prop.set_slave(source_prop.master().map(|master| Arc::downgrade(&master)));
    }
}
