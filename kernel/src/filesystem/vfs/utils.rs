use core::borrow::Borrow;
use core::cmp::Ordering;
use core::fmt::{self, Debug};
use core::hash::Hash;

use alloc::{string::String, sync::Arc};
use system_error::SystemError;

use crate::process::cred::{Cred, Kgid};
use crate::process::ProcessControlBlock;

use super::{
    fcntl::AtFlags,
    inode_lifecycle::{InodeRetentionGuard, InodeRetentionKind},
    mount::{MountExternalGuard, MountFSInode},
    FileType, IndexNode, InodeMode,
};
use crate::libs::casting::DowncastArc;

bitflags! {
    /// Path-walk restrictions shared by openat2 and the VFS resolver.
    pub struct OpenHowResolve: u64 {
        const RESOLVE_NO_XDEV = 0x01;
        const RESOLVE_NO_MAGICLINKS = 0x02;
        const RESOLVE_NO_SYMLINKS = 0x04;
        const RESOLVE_BENEATH = 0x08;
        const RESOLVE_IN_ROOT = 0x10;
        const RESOLVE_CACHED = 0x20;
    }
}

/// A resolved inode plus the mount and operation ownership required while a
/// syscall performs permission, truncate, and open work on it.
#[derive(Debug)]
pub struct ResolvedPath {
    inode: Arc<dyn IndexNode>,
    // Publish final inode eviction before the mount pin can trigger shutdown.
    _operation_guard: InodeRetentionGuard,
    mount_guard: Option<MountExternalGuard>,
}

/// Result of a pathname walk that may stop at a missing final component.
///
/// `MissingFinal` retains the resolved parent, including its mount ownership,
/// so create-style operations act on the final pathname after symlink
/// expansion instead of reparsing the original userspace string.
#[derive(Debug)]
pub enum OwnedLookupOutcome {
    Found(ResolvedPath),
    MissingFinal {
        parent: ResolvedPath,
        name: String,
        must_be_dir: bool,
    },
}

/// Optional pathname-walk constraints. Ordinary VFS lookups retain their
/// existing fast path when no constraints are requested.
#[derive(Debug)]
pub struct PathWalkOptions {
    pub resolve: OpenHowResolve,
    pub scope_root: Option<ResolvedPath>,
    /// Suppress a new automount at the final component, not existing mounts
    /// or traversal needed for an intermediate component/trailing slash.
    pub(crate) no_automount: bool,
    epoch: usize,
}

impl PathWalkOptions {
    pub fn new(resolve: OpenHowResolve, scope_root: Option<ResolvedPath>) -> Self {
        let epoch = if scope_root.is_some() {
            super::mount::topology_epoch_snapshot()
        } else {
            0
        };
        Self {
            resolve,
            scope_root,
            no_automount: false,
            epoch,
        }
    }

    pub fn validate_inode(&self, inode: &Arc<dyn IndexNode>) -> Result<(), SystemError> {
        if let Some(root) = &self.scope_root {
            let root = root
                .inode()
                .downcast_arc::<MountFSInode>()
                .ok_or(SystemError::ESTALE)?;
            let inode = inode
                .clone()
                .downcast_arc::<MountFSInode>()
                .ok_or(SystemError::ESTALE)?;
            if !super::mount::validate_scoped_path(&root, &inode, self.epoch)? {
                return Err(SystemError::EXDEV);
            }
        }
        Ok(())
    }

    pub fn validate_path(&self, path: &ResolvedPath) -> Result<(), SystemError> {
        self.validate_inode(&path.inode())
    }

    pub fn is_scope_root(&self, inode: &Arc<dyn IndexNode>) -> bool {
        let Some(root) = &self.scope_root else {
            return false;
        };
        match (
            root.inode().downcast_arc::<MountFSInode>(),
            inode.clone().downcast_arc::<MountFSInode>(),
        ) {
            (Some(root), Some(inode)) => inode.same_path_ref(&root),
            _ => false,
        }
    }
}

impl ResolvedPath {
    pub fn new(inode: Arc<dyn IndexNode>) -> Result<Self, SystemError> {
        let mount_guard = inode
            .clone()
            .downcast_arc::<MountFSInode>()
            .map(|inode| inode.mount_fs().try_pin_external())
            .transpose()?;
        let operation_guard =
            InodeRetentionGuard::new(inode.clone(), InodeRetentionKind::Operation)?;
        Ok(Self {
            inode,
            mount_guard,
            _operation_guard: operation_guard,
        })
    }

    pub(crate) fn from_existing_mount(
        inode: Arc<dyn IndexNode>,
        mount_guard: Option<MountExternalGuard>,
    ) -> Result<Self, SystemError> {
        let operation_guard =
            InodeRetentionGuard::new(inode.clone(), InodeRetentionKind::Operation)?;
        Ok(Self {
            inode,
            mount_guard,
            _operation_guard: operation_guard,
        })
    }

    pub fn inode(&self) -> Arc<dyn IndexNode> {
        self.inode.clone()
    }

    pub fn derive(&self) -> Result<Self, SystemError> {
        let mount_guard = self
            .mount_guard
            .as_ref()
            .map(MountExternalGuard::derive)
            .transpose()?;
        Self::from_existing_mount(self.inode.clone(), mount_guard)
    }

    /// Infallibly derive another operation owner from this live resolved path.
    /// This does not perform initial mount-pin admission and therefore never
    /// acquires the global mount topology lock.
    pub(crate) fn derive_existing_owner(&self) -> Self {
        Self {
            inode: self.inode.clone(),
            mount_guard: self
                .mount_guard
                .as_ref()
                .map(MountExternalGuard::derive_existing),
            _operation_guard: self
                ._operation_guard
                .derive_existing(InodeRetentionKind::Operation),
        }
    }

    pub fn into_parts(
        self,
    ) -> (
        Arc<dyn IndexNode>,
        Option<MountExternalGuard>,
        InodeRetentionGuard,
    ) {
        (self.inode.clone(), self.mount_guard, self._operation_guard)
    }
}

/// @brief 切分路径字符串，返回最左侧那一级的目录名和剩余的部分。
///
/// 举例：对于 /123/456/789/   本函数返回的第一个值为123, 第二个值为456/789
#[allow(dead_code)]
pub fn split_path(path: &str) -> (&str, Option<&str>) {
    let mut path_split: core::str::SplitN<&str> = path.trim_matches('/').splitn(2, "/");
    let comp = path_split.next().unwrap_or("");
    let rest_opt = path_split.next();

    return (comp, rest_opt);
}

/// @brief 切分路径字符串，返回最右侧那一级的目录名和剩余的部分。
///
/// 举例：对于 /123/456/789/   本函数返回的第一个值为789, 第二个值为123/456
pub fn rsplit_path(path: &str) -> (&str, Option<&str>) {
    let mut path_split: core::str::RSplitN<&str> = path.trim_matches('/').rsplitn(2, "/");
    let comp = path_split.next().unwrap_or("");
    let rest_opt = path_split.next();

    return (comp, rest_opt);
}

/// Byte-oriented readlink output. A full buffer is a successful short read.
pub struct ProcFdLink<'a> {
    buf: &'a mut [u8],
    written: usize,
}

impl<'a> ProcFdLink<'a> {
    pub fn new(buf: &'a mut [u8]) -> Self {
        Self { buf, written: 0 }
    }

    pub fn push_bytes(&mut self, bytes: &[u8]) {
        let dst = &mut self.buf[self.written..];
        let count = dst.len().min(bytes.len());
        dst[..count].copy_from_slice(&bytes[..count]);
        self.written += count;
    }

    pub fn written(&self) -> usize {
        self.written
    }
}

impl fmt::Write for ProcFdLink<'_> {
    fn write_str(&mut self, s: &str) -> fmt::Result {
        self.push_bytes(s.as_bytes());
        Ok(())
    }
}

/// 根据dirfd和path，计算接下来开始lookup的inode和剩余的path
///
/// ## 返回值
///
/// 返回值为(需要执行lookup的inode, 剩余的path)
pub fn user_path_at(
    pcb: &Arc<ProcessControlBlock>,
    dirfd: i32,
    path: &str,
) -> Result<(Arc<dyn IndexNode>, String), SystemError> {
    Ok((user_path_start(pcb, dirfd, path)?, String::from(path)))
}

/// Resolve only the starting inode when the caller already owns the pathname.
pub(super) fn user_path_start(
    pcb: &Arc<ProcessControlBlock>,
    dirfd: i32,
    path: &str,
) -> Result<Arc<dyn IndexNode>, SystemError> {
    // Linux 语义：
    // - 绝对路径从进程的 fs root 开始解析（chroot 会改变它）
    // - 相对路径默认从进程的 cwd(pwd inode) 开始解析
    // - dirfd != AT_FDCWD 时，从对应目录 fd 开始解析

    // 空路径：交由上层 syscall 自己决定（open/chroot 等对空串语义不同）
    if path.is_empty() {
        return Ok(pcb.pwd_inode());
    }

    // 绝对路径：从进程 root 开始
    if path.as_bytes()[0] == b'/' {
        return Ok(pcb.fs_struct().root());
    }

    // 相对路径：dirfd 优先，否则用 cwd
    if dirfd != AtFlags::AT_FDCWD.bits() {
        let binding = pcb.fd_table();
        let fd_table_guard = binding.read();
        let file = fd_table_guard
            .get_file_by_fd(dirfd)
            .ok_or(SystemError::EBADF)?;

        // drop guard 以避免无法调度的问题
        drop(fd_table_guard);

        // 如果dirfd不是目录，则返回错误码ENOTDIR
        if file.file_type() != FileType::Dir {
            return Err(SystemError::ENOTDIR);
        }
        return Ok(file.inode());
    }

    Ok(pcb.pwd_inode())
}

/// Resolve the starting point while retaining its mount for the complete path walk.
pub fn user_resolved_path_at(
    pcb: &Arc<ProcessControlBlock>,
    dirfd: i32,
    path: &str,
) -> Result<(ResolvedPath, String), SystemError> {
    let ret_path = String::from(path);
    if path.is_empty() {
        return Ok((pcb.fs_struct().pwd_resolved()?, ret_path));
    }
    if path.as_bytes()[0] == b'/' {
        return Ok((pcb.fs_struct().root_resolved()?, ret_path));
    }
    if dirfd != AtFlags::AT_FDCWD.bits() {
        let binding = pcb.fd_table();
        let fd_table = binding.read();
        let file = fd_table.get_file_by_fd(dirfd).ok_or(SystemError::EBADF)?;
        if file.file_type() != FileType::Dir {
            return Err(SystemError::ENOTDIR);
        }
        return Ok((file.resolved_path()?, ret_path));
    }
    Ok((pcb.fs_struct().pwd_resolved()?, ret_path))
}

pub fn is_ancestor(ancestor: &Arc<dyn IndexNode>, node: &Arc<dyn IndexNode>) -> bool {
    let ancestor_id = match ancestor.metadata() {
        Ok(m) => m.inode_id,
        Err(_) => return false,
    };

    let mut next_node: Option<Arc<dyn IndexNode>> = Some(node.clone());
    while let Some(current) = next_node {
        let cur_id = match current.metadata() {
            Ok(m) => m.inode_id,
            Err(_) => break,
        };

        if cur_id == ancestor_id {
            return true;
        }

        let parent = match current.parent() {
            Ok(p) => p,
            Err(_) => break, // 没有父节点，到达根或错误，停止循环
        };

        let parent_id = match parent.metadata() {
            Ok(m) => m.inode_id,
            Err(_) => break,
        };

        if parent_id == cur_id {
            break;
        }
        next_node = Some(parent);
    }

    false
}

/// Directory Name
/// 可以用来作为原地提取目录名及比较的
/// Dentry的对标（x
///
/// 简单的生成一个新的DName，以实现简单的RCU
#[derive(Debug)]
pub struct DName(pub Arc<String>);

impl PartialEq for DName {
    fn eq(&self, other: &Self) -> bool {
        return *self.0 == *other.0;
    }
}
impl Eq for DName {}

impl Hash for DName {
    fn hash<H: core::hash::Hasher>(&self, state: &mut H) {
        self.0.hash(state)
    }
}

impl PartialOrd for DName {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for DName {
    fn cmp(&self, other: &Self) -> Ordering {
        return self.0.cmp(&other.0);
    }
}

impl Default for DName {
    fn default() -> Self {
        Self(Arc::new(String::new()))
    }
}

impl From<String> for DName {
    fn from(value: String) -> Self {
        Self(Arc::from(value))
    }
}

impl From<&str> for DName {
    fn from(value: &str) -> Self {
        Self(Arc::from(String::from(value)))
    }
}

impl Clone for DName {
    fn clone(&self) -> Self {
        Self(self.0.clone())
    }
}

impl fmt::Display for DName {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.0)
    }
}

impl AsRef<str> for DName {
    fn as_ref(&self) -> &str {
        self.0.as_str()
    }
}

impl Borrow<str> for DName {
    fn borrow(&self) -> &str {
        self.as_ref()
    }
}

/// 检查调用者是否在指定的组内
///
/// # 参数
///
/// - `cred`: 调用者的凭证
/// - `gid`: 要检查的组 ID
///
/// # 返回值
///
/// 如果调用者在指定组内，返回 `true`；否则返回 `false`
pub fn is_caller_in_group(cred: &Arc<Cred>, gid: usize) -> bool {
    let kgid = Kgid::from(gid);
    let in_group = cred.fsgid.data() == gid
        || cred.gid.data() == gid
        || cred.egid.data() == gid
        || cred.getgroups().contains(&kgid);

    in_group
}

/// 判断是否应该清除 sgid 位（遵循 Linux setattr_should_drop_sgid 语义）
///
/// # 参数
///
/// - `mode`: 文件的权限模式
/// - `gid`: 要检查的组 ID
/// - `cred`: 调用者的凭证
///
/// # 返回值
///
/// 如果应该清除 sgid 位，返回 `true`；否则返回 `false`
///
/// # Linux 语义
///
/// - 若 S_IXGRP 置位：无条件清除（这是"真正的"SGID 可执行文件）
/// - 否则（mandatory locking 语义）：仅当调用者不在文件所属组时清除
pub fn should_remove_sgid(mode: InodeMode, gid: usize, cred: &Arc<Cred>) -> bool {
    if !mode.contains(InodeMode::S_ISGID) {
        return false;
    }

    if mode.contains(InodeMode::S_IXGRP) {
        // S_IXGRP 置位：无条件清除 sgid
        return true;
    }

    // mandatory locking 语义：仅当调用者不在文件所属组时清除
    !is_caller_in_group(cred, gid)
}

/// 判断 chown 操作中是否应该清除 sgid 位
///
/// # 参数
///
/// - `mode`: 文件的权限模式
/// - `old_gid`: chown 前的原组 ID
/// - `current_gid`: 当前调用者的 gid
/// - `cred`: 调用者的凭证
///
/// # 返回值
///
/// 如果应该清除 sgid 位，返回 `true`；否则返回 `false`
///
/// # Linux 语义
///
/// - 若 S_IXGRP 置位：无条件清除 sgid
/// - 否则（mandatory locking 语义）：仅当调用者不在原文件所属组且无 CAP_FSETID 时清除
pub fn should_remove_sgid_on_chown(
    mode: InodeMode,
    old_gid: usize,
    cred: &Arc<Cred>,
    has_cap_fsetid: bool,
) -> bool {
    if !mode.contains(InodeMode::S_ISGID) {
        return false;
    }

    if mode.contains(InodeMode::S_IXGRP) {
        // S_IXGRP 置位：无条件清除 sgid
        return true;
    }

    // 注意：Linux 这里检查的是"原 inode gid"，在 notify_change 前尚未更新。
    let kgid = Kgid::from(old_gid);
    let in_group =
        cred.fsgid.data() == old_gid || cred.getgroups().contains(&kgid) || has_cap_fsetid;

    // 仅当调用者不在原文件所属组且无 CAP_FSETID 时清除
    !in_group
}
