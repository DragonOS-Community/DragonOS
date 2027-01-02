use super::inode::OvlInode;
use crate::filesystem::fuse::inode::FuseNode;
use crate::filesystem::vfs::mount::MountFSInode;
use crate::filesystem::vfs::{FileType, IndexNode};
use crate::libs::casting::DowncastArc;
use crate::process::{
    cred::Cred,
    pid::{Pid, PidType},
    ProcessManager,
};
use alloc::sync::{Arc, Weak};
use alloc::vec::Vec;
use system_error::SystemError;

/// A shared name binding with caller-specific hints for absent lower layers.
#[derive(Debug, Default)]
pub(super) struct CachedLookup {
    child: Weak<OvlInode>,
    misses: Vec<(LookupContext, u64)>,
}

#[derive(Debug)]
pub(super) struct LookupContext {
    parent: Weak<OvlInode>,
    caller: Weak<Pid>,
    cred: Weak<Cred>,
}

impl LookupContext {
    fn current(parent: &OvlInode) -> Option<Self> {
        // Only live FUSE lowers in representable slots can publish hints.
        if !parent
            .lower_inodes
            .iter()
            .take(u64::BITS as usize)
            .any(|lower| lower.as_any_ref().is::<FuseNode>())
        {
            return None;
        }
        let caller = ProcessManager::current_pcb().task_pid_ptr(PidType::TGID)?;
        Some(Self {
            parent: parent.self_ref.clone(),
            caller: Arc::downgrade(&caller),
            cred: Arc::downgrade(&ProcessManager::current_cred()),
        })
    }

    fn matches(&self, other: &Self) -> bool {
        self.parent.ptr_eq(&other.parent)
            && self.caller.ptr_eq(&other.caller)
            && self.cred.ptr_eq(&other.cred)
    }

    fn is_live(&self) -> bool {
        self.parent.strong_count() != 0
            && self.caller.strong_count() != 0
            && self.cred.strong_count() != 0
    }
}

impl CachedLookup {
    pub(super) fn weight(&self) -> usize {
        self.misses.capacity().max(1)
    }

    pub(super) fn for_context(&self, context: Option<&LookupContext>) -> (Weak<OvlInode>, u64) {
        let slots = context
            .and_then(|ctx| self.misses.iter().find(|(owner, _)| owner.matches(ctx)))
            .map_or(0, |(_, slots)| *slots);
        (self.child.clone(), slots)
    }

    pub(super) fn update(
        &mut self,
        child: Weak<OvlInode>,
        context: Option<LookupContext>,
        slots: u64,
    ) {
        self.child = child;
        if let Some(context) = context {
            self.misses
                .retain(|(owner, _)| owner.is_live() && !owner.matches(&context));
            if slots != 0 {
                if self.misses.capacity() == 0 {
                    self.misses.reserve_exact(1);
                }
                self.misses.push((context, slots));
            }
        }
    }
}

/// Only skip a name probe on a live FUSE lower, in the same lookup context.
/// Other filesystems may resolve names from a caller-specific mount view.
fn reusable_lower_miss(parent: &Arc<dyn IndexNode>) -> bool {
    parent
        .as_any_ref()
        .downcast_ref::<FuseNode>()
        .is_some_and(|node| node.check_not_stale().is_ok() && node.conn().permits_cached_lookup())
}

/// Backing layers use a dentry lookup, never a pathname walk through mounts.
pub(super) fn lookup_backing(
    parent: &Arc<dyn IndexNode>,
    name: &str,
) -> Result<Arc<dyn IndexNode>, SystemError> {
    lookup_backing_name(parent, name)?.ok_or(SystemError::ENOENT)
}

fn lookup_backing_name(
    parent: &Arc<dyn IndexNode>,
    name: &str,
) -> Result<Option<Arc<dyn IndexNode>>, SystemError> {
    match parent.clone().downcast_arc::<MountFSInode>() {
        Some(mounted) => mounted.lookup_backing_name(name),
        None => parent.find(name).map(Some),
    }
}

pub(super) fn lookup_backing_path(
    root: &Arc<dyn IndexNode>,
    path: &str,
) -> Result<Arc<dyn IndexNode>, SystemError> {
    let mut current = root.clone();
    for component in path.split('/').filter(|component| !component.is_empty()) {
        current = lookup_backing(&current, component)?;
    }
    Ok(current)
}

impl OvlInode {
    pub(super) fn lower_positive(&self, name: &str) -> bool {
        for lower in &self.lower_inodes {
            match lookup_backing(lower, name) {
                Ok(found) => {
                    // A metadata failure must not turn a possibly positive lower entry into a
                    // pure-upper decision. Linux makes the same conservative choice for lower
                    // lookup errors in ovl_lower_positive().
                    return match Self::is_whiteout_inode_checked(&found) {
                        Ok(is_whiteout) => !is_whiteout,
                        Err(_) => true,
                    };
                }
                Err(SystemError::ENOENT) | Err(SystemError::ENAMETOOLONG) => continue,
                Err(_) => return true,
            }
        }
        false
    }
}

pub(super) fn find(
    inode: &OvlInode,
    name: &str,
) -> Result<Arc<dyn IndexNode>, system_error::SystemError> {
    // Dot denotes this object, including after its old pathname is replaced.
    // Never recover inode identity by walking the historical redirect path.
    if inode.is_dir() {
        match name {
            "" | "." => {
                return inode
                    .self_ref
                    .upgrade()
                    .map(|inode| inode as Arc<dyn IndexNode>)
                    .ok_or(SystemError::ESTALE)
            }
            ".." => return inode.parent(),
            _ => {}
        }
    }
    let state = inode.dir_state()?;
    state.lookup(name, || find_locked(inode, name, &state))
}

/// Requires the directory write lock, or its read lock and this name's lookup lock.
pub(super) fn find_locked(
    inode: &OvlInode,
    name: &str,
    state: &super::inode::DirState,
) -> Result<Arc<dyn IndexNode>, system_error::SystemError> {
    find_locked_revalidated(inode, name, state, false)
}

fn find_locked_revalidated(
    inode: &OvlInode,
    name: &str,
    state: &super::inode::DirState,
    replace_stale: bool,
) -> Result<Arc<dyn IndexNode>, system_error::SystemError> {
    let generation = state.lookup_generation();
    let child_redirect = inode.child_redirect(name);
    let mut upper_inode = None;
    let mut upper_file_type = None;
    let mut lower_visible_file_type = None;
    let mut visible_nlinks = None;
    if let Some(ref upper) = *inode.upper_inode.lock() {
        match lookup_backing(upper, name) {
            Ok(found) => {
                let metadata = found.metadata()?;
                if OvlInode::is_whiteout_metadata(&metadata) {
                    return Err(SystemError::ENOENT);
                }
                upper_file_type = Some(metadata.file_type);
                visible_nlinks = Some(metadata.nlinks);
                upper_inode = Some(found);
            }
            Err(SystemError::ENOENT) => {}
            Err(err) => return Err(err),
        }
    }

    // A non-directory upper entry already determines which object is visible.
    // Only refresh directory versions when the lookup can consult lower layers.
    let consult_lower = matches!(upper_file_type, None | Some(FileType::Dir));
    let (version, context) = if consult_lower {
        (Some(inode.dir_version()?), LookupContext::current(inode))
    } else {
        (None, None)
    };
    let (cached, previous_slots, publication) =
        state.cached_lookup(generation, version.as_deref(), name, context.as_ref());

    let mut missing_slots = 0;
    let mut lower_inodes = Vec::new();
    if consult_lower {
        let mut merge_dirs = upper_file_type == Some(FileType::Dir);
        for (slot, lower) in inode.lower_inodes.iter().enumerate() {
            // A bounded hint; additional layers always follow the normal path.
            let bit = if slot < u64::BITS as usize {
                1u64 << slot
            } else {
                0
            };
            if previous_slots & bit != 0 && reusable_lower_miss(lower) {
                missing_slots |= bit;
                continue;
            }
            match lookup_backing_name(lower, name) {
                Ok(Some(found)) => {
                    let metadata = found.metadata()?;
                    if OvlInode::is_whiteout_metadata(&metadata) {
                        if upper_inode.is_none() {
                            return Err(SystemError::ENOENT);
                        }
                        break;
                    }
                    let lower_file_type = metadata.file_type;
                    if upper_inode.is_none() && visible_nlinks.is_none() {
                        lower_visible_file_type = Some(lower_file_type);
                        visible_nlinks = Some(metadata.nlinks);
                    }
                    if merge_dirs {
                        if lower_file_type == FileType::Dir {
                            lower_inodes.push(found);
                            continue;
                        }
                        break;
                    }

                    lower_inodes.push(found);
                    if lower_file_type == FileType::Dir {
                        merge_dirs = true;
                    } else {
                        break;
                    }
                }
                Ok(None) => {
                    if bit != 0 && reusable_lower_miss(lower) {
                        missing_slots |= bit;
                    }
                }
                Err(SystemError::ENOENT) => {}
                Err(err) => return Err(err),
            }
        }
    }

    if upper_inode.is_none() && lower_inodes.is_empty() {
        if missing_slots != previous_slots || cached.strong_count() != 0 {
            state.cache_lookup(publication, name, Weak::new(), context, missing_slots);
        }
        return Err(SystemError::ENOENT);
    }

    let file_type = upper_file_type
        .or(lower_visible_file_type)
        .ok_or(SystemError::EIO)?;

    if let Some(cached) = cached.upgrade() {
        if cached.redirect == child_redirect
            && cached.file_type == file_type
            && same_backing_set(&cached, upper_inode.as_ref(), &lower_inodes)?
        {
            if missing_slots != previous_slots {
                state.cache_lookup(
                    publication,
                    name,
                    Arc::downgrade(&cached),
                    context,
                    missing_slots,
                );
            }
            return Ok(cached);
        }
    }

    let fs = inode.overlay_fs()?;
    let initial_nlinks = visible_nlinks.ok_or(SystemError::EIO)?;
    let child = fs.intern_inode(
        child_redirect.clone(),
        file_type,
        upper_inode,
        lower_inodes,
        replace_stale,
        initial_nlinks,
    )?;
    let Some(child) = child else {
        // Serialize the refreshed backing lookup with both direct copy-up and
        // publication of this object as an ancestor of another copy-up.
        // Both lock domains are independent, and every dual acquisition uses
        // leaf-before-ancestor order.
        let _copy_up_guard = fs.copy_up_lock(&child_redirect).lock();
        let _ancestor_guard = fs.ancestor_copy_up_lock(&child_redirect).lock();
        return find_locked_revalidated(inode, name, state, true);
    };

    state.cache_lookup(
        publication,
        name,
        Arc::downgrade(&child),
        context,
        missing_slots,
    );

    Ok(child)
}

fn same_backing_set(
    cached: &OvlInode,
    upper: Option<&Arc<dyn IndexNode>>,
    lowers: &[Arc<dyn IndexNode>],
) -> Result<bool, SystemError> {
    let cached_upper = cached.upper_inode.lock().clone();
    if !same_optional_inode(cached_upper.as_ref(), upper)?
        || cached.lower_inodes.len() != lowers.len()
    {
        return Ok(false);
    }
    for (cached, current) in cached.lower_inodes.iter().zip(lowers) {
        if !same_inode(cached, current)? {
            return Ok(false);
        }
    }
    Ok(true)
}

fn same_optional_inode(
    left: Option<&Arc<dyn IndexNode>>,
    right: Option<&Arc<dyn IndexNode>>,
) -> Result<bool, SystemError> {
    match (left, right) {
        (None, None) => Ok(true),
        (Some(left), Some(right)) => same_inode(left, right),
        _ => Ok(false),
    }
}

fn same_inode(left: &Arc<dyn IndexNode>, right: &Arc<dyn IndexNode>) -> Result<bool, SystemError> {
    // The current backing has already passed metadata revalidation in this
    // lookup. A fresh mount wrapper can still refer to the exact cached path.
    if Arc::ptr_eq(left, right) {
        return Ok(true);
    }
    if let (Some(left), Some(right)) = (
        (left.as_ref() as &dyn core::any::Any).downcast_ref::<MountFSInode>(),
        (right.as_ref() as &dyn core::any::Any).downcast_ref::<MountFSInode>(),
    ) {
        if left.same_path_ref(right) {
            return Ok(true);
        }
    }
    if !Arc::ptr_eq(&left.fs(), &right.fs()) {
        return Ok(false);
    }
    let left = left.metadata()?;
    let right = right.metadata()?;
    Ok(left.dev_id == right.dev_id && left.inode_id == right.inode_id)
}

#[cfg(test)]
mod dot_lookup_tests {
    use super::*;
    use crate::filesystem::vfs::SharedInodeState;

    #[test]
    fn dot_keeps_object_identity_without_resolving_an_old_path() {
        let inode = OvlInode::new(
            "old/name".into(),
            FileType::Dir,
            None,
            Vec::new(),
            super::super::inode::OverlayIdentity::Inode(Arc::new(SharedInodeState::new())),
            None,
        );
        let weak = Arc::downgrade(&inode);
        let expected: Arc<dyn IndexNode> = inode.clone();
        for name in [".", ""] {
            let dot = find(&inode, name).unwrap();
            assert!(Arc::ptr_eq(&dot, &expected));
        }
        drop(expected);
        drop(inode);
        assert!(weak.upgrade().is_none());
    }
}
