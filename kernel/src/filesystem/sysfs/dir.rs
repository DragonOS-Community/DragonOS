#![allow(dead_code)]
use alloc::{
    string::{String, ToString},
    sync::{Arc, Weak},
    vec::Vec,
};
use system_error::SystemError;

use crate::{
    driver::base::kobject::KObject,
    filesystem::{
        kernfs::{callback::KernInodePrivateData, KernFSInode},
        vfs::{FileType, IndexNode, InodeMode},
    },
    libs::casting::DowncastArc,
};

use super::{SysFS, SysFSKernPrivateData};

#[derive(Debug)]
pub struct SysKernDirPriv {
    /// 该目录对应的kobject
    /// use weak reference to avoid cyclic reference
    kobj: Weak<dyn KObject>,
    // attribute_group: Option<&'static dyn AttributeGroup>,
}

impl SysKernDirPriv {
    pub fn new(kobj: Arc<dyn KObject>) -> Self {
        // let attribute_group = kobj.kobj_type().map(|kobj_type| kobj_type.attribute_groups()).flatten();
        Self {
            kobj: Arc::downgrade(&kobj),
            // attribute_group,
        }
    }

    pub fn kobj(&self) -> Option<Arc<dyn KObject>> {
        self.kobj.upgrade()
    }

    // pub fn attribute_group(&self) -> Option<&'static dyn AttributeGroup> {
    //     self.attribute_group
    // }
}

impl SysFS {
    /// 在sysfs中创建一个目录
    ///
    /// 如果kobj的parent为None，则会在根目录下创建一个目录。
    ///
    /// ## 参数
    ///
    /// - `kobj`: 要创建的目录对应的kobject
    ///
    /// ## 返回
    ///
    /// 返回创建的目录对应的inode
    pub fn create_dir(&self, kobj: Arc<dyn KObject>) -> Result<Arc<KernFSInode>, SystemError> {
        // 如果kobj的parent为None，则会在/sys目录下创建一个目录。
        let parent = kobj
            .parent()
            .map(|p| p.upgrade().unwrap().inode())
            .unwrap_or_else(|| Some(self.root_inode.clone()))
            .ok_or(SystemError::ENOENT)?;

        let sysfs_dir_priv = SysFSKernPrivateData::Dir(SysKernDirPriv::new(kobj.clone()));
        // 在kernfs里面创建一个目录
        let dir: Arc<KernFSInode> = parent.add_dir(
            kobj.name(),
            InodeMode::from_bits_truncate(0o755),
            Some(KernInodePrivateData::SysFS(sysfs_dir_priv)),
            None,
        )?;

        kobj.set_inode(Some(dir.clone()));

        return Ok(dir);
    }

    pub fn create_dir_ns(
        &self,
        kobj: Arc<dyn KObject>,
        namespace: crate::filesystem::kernfs::KernFSNamespaceTag,
    ) -> Result<Arc<KernFSInode>, SystemError> {
        let parent = kobj
            .parent()
            .and_then(|parent| parent.upgrade())
            .and_then(|parent| parent.inode())
            .ok_or(SystemError::ENOENT)?;
        let private = SysFSKernPrivateData::Dir(SysKernDirPriv::new(kobj.clone()));
        let dir = parent.add_dir_ns(
            kobj.name(),
            InodeMode::from_bits_truncate(0o755),
            Some(KernInodePrivateData::SysFS(private)),
            None,
            namespace,
        )?;
        kobj.set_inode(Some(dir.clone()));
        Ok(dir)
    }

    pub fn ensure_mount_point_path(
        &self,
        components: &[&str],
        mode: InodeMode,
    ) -> Result<Arc<KernFSInode>, SystemError> {
        let mut current = self.root_inode.clone();

        for component in components {
            current = self.ensure_mount_point_component(&current, component, mode)?;
        }

        Ok(current)
    }

    fn ensure_mount_point_component(
        &self,
        parent: &Arc<KernFSInode>,
        name: &str,
        mode: InodeMode,
    ) -> Result<Arc<KernFSInode>, SystemError> {
        Self::validate_mount_point_component(name)?;

        match parent.add_dir(name.to_string(), mode, None, None) {
            Ok(inode) => Ok(inode),
            Err(SystemError::EEXIST) => Self::existing_mount_point_dir(parent, name),
            Err(err) => Err(err),
        }
    }

    fn validate_mount_point_component(name: &str) -> Result<(), SystemError> {
        if name.is_empty() || name == "." || name == ".." || name.contains('/') {
            return Err(SystemError::EINVAL);
        }

        Ok(())
    }

    fn existing_mount_point_dir(
        parent: &Arc<KernFSInode>,
        name: &str,
    ) -> Result<Arc<KernFSInode>, SystemError> {
        let inode = parent.find(name)?;
        if inode.metadata()?.file_type != FileType::Dir {
            return Err(SystemError::ENOTDIR);
        }

        inode
            .downcast_arc::<KernFSInode>()
            .ok_or(SystemError::EINVAL)
    }

    /// 获取指定的kernfs inode在sysfs中的路径（不包含`/sys`）
    ///
    /// ## 参数
    ///
    /// - `parent`: inode的父目录
    /// - `name`: inode的名称
    ///
    /// ## 返回
    ///
    /// 返回inode在sysfs中的路径
    pub(super) fn kernfs_path(&self, parent: &Arc<KernFSInode>) -> String {
        let mut p = parent.clone();
        let mut parts = Vec::new();
        let sys_root_inode = self.root_inode();
        let mut not_reach_sys_root = false;
        while !Arc::ptr_eq(&p, sys_root_inode) {
            parts.push(p.name().to_string());
            if let Some(parent) = p.parent() {
                p = parent;
            } else {
                not_reach_sys_root = true;
                break;
            }
        }

        let mut path = String::new();
        if not_reach_sys_root {
            path.push_str("(null)");
        };

        for part in parts.iter().rev() {
            path.push('/');
            path.push_str(part);
        }

        return path;
    }

    /// Builds the absolute path cached by a sysfs symlink before a child is
    /// renamed. All fallible allocation belongs to the prepare phase.
    pub(crate) fn child_absolute_path(
        &self,
        parent: &Arc<KernFSInode>,
        child_name: &str,
    ) -> Result<String, SystemError> {
        let parent_path = self.try_kernfs_path(parent)?;
        let mut path = String::new();
        let capacity = "/sys"
            .len()
            .checked_add(parent_path.len())
            .and_then(|length| length.checked_add(1))
            .and_then(|length| length.checked_add(child_name.len()))
            .ok_or(SystemError::ENOMEM)?;
        path.try_reserve_exact(capacity)
            .map_err(|_| SystemError::ENOMEM)?;
        path.push_str("/sys");
        path.push_str(&parent_path);
        path.push('/');
        path.push_str(child_name);
        Ok(path)
    }

    /// Build a mount-independent relative link from `from_dir` to a child of
    /// `target_parent`. Namespace-aware class links must not embed the boot
    /// mount's `/sys` path because they are also exposed by later sysfs mounts.
    pub(crate) fn child_relative_path(
        &self,
        from_dir: &Arc<KernFSInode>,
        target_parent: &Arc<KernFSInode>,
        child_name: &str,
    ) -> Result<String, SystemError> {
        let from_path = self.try_kernfs_path(from_dir)?;
        let target_path = self.try_kernfs_path(target_parent)?;
        if from_path.starts_with("(null)") || target_path.starts_with("(null)") {
            return Err(SystemError::ENOENT);
        }

        // Walk only to the nearest common ancestor, as kernfs_get_target_path
        // does. A link must stay inside its sysfs mount even after a chroot.
        let mut from = from_path.trim_start_matches('/');
        let mut target = target_path.trim_start_matches('/');
        while !from.is_empty() && !target.is_empty() {
            let (a, rest_a) = from.split_once('/').unwrap_or((from, ""));
            let (b, rest_b) = target.split_once('/').unwrap_or((target, ""));
            if a != b {
                break;
            }
            from = rest_a;
            target = rest_b;
        }
        let parent_depth = from.split_terminator('/').count();
        let capacity =
            parent_depth * 3 + target.len() + usize::from(!target.is_empty()) + child_name.len();
        if capacity >= crate::filesystem::vfs::MAX_PATHLEN {
            return Err(SystemError::ENAMETOOLONG);
        }
        let mut path = String::new();
        path.try_reserve_exact(capacity)
            .map_err(|_| SystemError::ENOMEM)?;
        for _ in 0..parent_depth {
            path.push_str("../");
        }
        if !target.is_empty() {
            path.push_str(target);
            path.push('/');
        }
        path.push_str(child_name);
        Ok(path)
    }

    /// Fallible counterpart used by prepared control-plane transactions.
    /// Existing display-only callers retain `kernfs_path`; mutation prepare
    /// must be able to report ENOMEM rather than enter the allocator handler.
    pub(crate) fn try_kernfs_path(&self, inode: &Arc<KernFSInode>) -> Result<String, SystemError> {
        let mut current = inode.clone();
        let mut names = Vec::new();
        let root = self.root_inode();
        let mut detached = false;
        while !Arc::ptr_eq(&current, root) {
            names.try_reserve(1).map_err(|_| SystemError::ENOMEM)?;
            names.push(current.try_name()?);
            let Some(parent) = current.parent() else {
                detached = true;
                break;
            };
            current = parent;
        }

        let mut length = if detached { "(null)".len() } else { 0 };
        for name in &names {
            length = length
                .checked_add(1)
                .and_then(|value| value.checked_add(name.len()))
                .ok_or(SystemError::ENOMEM)?;
        }
        let mut path = String::new();
        path.try_reserve_exact(length)
            .map_err(|_| SystemError::ENOMEM)?;
        if detached {
            path.push_str("(null)");
        }
        for name in names.iter().rev() {
            path.push('/');
            path.push_str(name);
        }
        Ok(path)
    }

    /// 从sysfs中删除一个kobject对应的目录（包括目录自身以及目录下的所有文件、文件夹）
    pub fn remove_dir(&self, kobj: &Arc<dyn KObject>) {
        let kobj_inode = kobj.inode();
        kobj.set_inode(None);

        if let Some(inode) = kobj_inode {
            inode.remove_inode_include_self()
        }
    }
}
