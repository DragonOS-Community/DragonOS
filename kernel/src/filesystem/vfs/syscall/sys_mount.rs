//! System call handler for sys_mount.

use crate::{
    arch::{interrupt::TrapFrame, syscall::nr::SYS_MOUNT},
    filesystem::vfs::{
        fcntl::AtFlags,
        filesystem_maker,
        mount::{
            is_mountpoint_root, with_topology_snapshot, MountFSInode, MountFlags,
            MOUNT_LIFECYCLE_LOCK,
        },
        mount_api::reconfigure::prepare_reconfigure_locked,
        produce_fs_in_context,
        utils::{user_path_at, user_path_start},
        FileType, FsCreationContext, FsReconfigureRequest, IndexNode, MountFS, MAX_PATHLEN,
        VFS_MAX_FOLLOW_SYMLINK_TIMES,
    },
    libs::casting::DowncastArc,
    mm::MemoryManagementArch,
    process::{
        cred::{ns_capable, CAPFlags},
        namespace::propagation::{
            change_mnt_propagation_recursive, flags_to_propagation_type, is_propagation_change,
        },
        ProcessManager,
    },
    syscall::{
        table::{FormattedSyscallParam, Syscall},
        user_access::{vfs_check_and_clone_cstr, UserCString},
        user_buffer::UserBuffer,
    },
};
use alloc::string::String;
use alloc::sync::Arc;
use alloc::vec::Vec;
use system_error::SystemError;

/// # Mount filesystem
///
/// Handles the Linux-compatible `mount(2)` syscall entry point.
///
/// Depending on `mountflags`, this may create a new mount, bind mount, remount,
/// move an existing mount, or change mount propagation attributes.
///
/// ## Parameters:
///
/// - `source`: source path/device string, or the mount path being moved for `MS_MOVE`
/// - `target`: target mount point path
/// - `filesystemtype`: filesystem type for new mounts; ignored by bind/move/propagation changes
/// - `mountflags`: Linux `MS_*` mount flags
/// - `data`: filesystem-specific mount data
///
/// ## Return value
/// - `Ok(0)`: mount operation completed successfully
/// - `Err(SystemError)`: mount operation failed
pub struct SysMountHandle;

impl Syscall for SysMountHandle {
    fn num_args(&self) -> usize {
        5
    }

    fn handle(&self, args: &[usize], _frame: &mut TrapFrame) -> Result<usize, SystemError> {
        // Linux copies type, device and options before resolving the target.
        let filesystemtype = Self::filesystemtype(args)
            .map(mount_parameter)
            .transpose()?;
        let source = Self::source(args).map(mount_parameter).transpose()?;
        let data = Self::raw_data(args).map(mount_options).transpose()?;
        let target = UserCString::read(Self::target(args), MAX_PATHLEN)?;
        do_mount(
            source,
            target.to_str()?,
            filesystemtype,
            data,
            Self::mountflags(args),
        )?;
        return Ok(0);
    }

    fn entry_format(&self, args: &[usize]) -> Vec<FormattedSyscallParam> {
        let flags = MountFlags::from_bits(Self::mountflags(args)).unwrap_or(MountFlags::empty());

        vec![
            FormattedSyscallParam::new("source", format!("{:?}", Self::source(args))),
            FormattedSyscallParam::new("target", format!("{:?}", Self::target(args))),
            FormattedSyscallParam::new(
                "filesystem type",
                format!("{:?}", Self::filesystemtype(args)),
            ),
            FormattedSyscallParam::new(
                "mountflags",
                format!("{:?} ({:#x})", flags, Self::mountflags(args)),
            ),
            FormattedSyscallParam::new("data", format!("{:?}", Self::raw_data(args))),
        ]
    }
}

impl SysMountHandle {
    fn source(args: &[usize]) -> Option<*const u8> {
        let source = args[0] as *const u8;
        if source.is_null() {
            None
        } else {
            Some(source)
        }
    }
    fn target(args: &[usize]) -> *const u8 {
        args[1] as *const u8
    }
    fn filesystemtype(args: &[usize]) -> Option<*const u8> {
        let p = args[2] as *const u8;
        if p.is_null() {
            None
        } else {
            Some(p)
        }
    }
    fn mountflags(args: &[usize]) -> u32 {
        args[3] as u32
    }
    fn raw_data(args: &[usize]) -> Option<*const u8> {
        let raw = args[4] as *const u8;
        if raw.is_null() {
            return None;
        }

        Some(raw)
    }
}

syscall_table_macros::declare_syscall!(SYS_MOUNT, SysMountHandle);

/// Linux `may_mount()`: modifying the current mount namespace requires
/// CAP_SYS_ADMIN in that namespace's owning user namespace.
pub(super) fn may_mount() -> bool {
    let current_mntns = ProcessManager::current_mntns();
    ns_capable(current_mntns.user_ns(), CAPFlags::CAP_SYS_ADMIN)
}

/// # do_mount - Dispatch a mount operation
///
/// Resolves `target` in the current mount namespace and dispatches the request
/// according to `mount_flags`.
///
/// ## Arguments
///
/// - `source`: source path/device string, or the mount path being moved for `MS_MOVE`.
/// - `target`: target mount point path from userspace.
/// - `filesystemtype`: filesystem type for new mounts.
/// - `data`: filesystem-specific mount data.
/// - `mount_flags`: Linux `MS_*` mount flags.
///
/// ## Return value
///
/// - `Ok(())`: mount operation completed successfully.
/// - `Err(SystemError)`: Returns an error on failure.
fn do_mount(
    source: Option<String>,
    target: &str,
    filesystemtype: Option<String>,
    data: Option<String>,
    raw_flags: u32,
) -> Result<(), SystemError> {
    if target.is_empty() {
        return Err(SystemError::ENOENT);
    }
    let current_node = user_path_start(
        &ProcessManager::current_pcb(),
        AtFlags::AT_FDCWD.bits(),
        target,
    )?;
    let inode = crate::filesystem::vfs::file::File::recover_io(|| {
        current_node.lookup_follow_symlink(target, VFS_MAX_FOLLOW_SYMLINK_TIMES)
    })?;
    let mount_flags = MountFlags::from_bits_truncate(raw_flags);
    if is_propagation_change(mount_flags) && raw_flags & !MountFlags::all().bits() != 0 {
        return Err(SystemError::EINVAL);
    }
    path_mount(source, inode, filesystemtype, data, mount_flags)
}

fn path_mount(
    source: Option<String>,
    target_inode: Arc<dyn IndexNode>,
    filesystemtype: Option<String>,
    data: Option<String>,
    mut flags: MountFlags,
) -> Result<(), SystemError> {
    if flags & MountFlags::MGC_MASK == MountFlags::MGC_VAL {
        flags.remove(MountFlags::MGC_MASK);
    }

    if flags.contains(MountFlags::NOUSER) {
        return Err(SystemError::EINVAL);
    }

    if !may_mount() {
        return Err(SystemError::EPERM);
    }

    let mut mnt_flags = MountFlags::empty();

    // Default to relatime unless overriden
    if !flags.contains(MountFlags::NOATIME) {
        mnt_flags.insert(MountFlags::RELATIME);
    }
    if flags.contains(MountFlags::NOSUID) {
        mnt_flags.insert(MountFlags::NOSUID);
    }
    if flags.contains(MountFlags::NODEV) {
        mnt_flags.insert(MountFlags::NODEV);
    }
    if flags.contains(MountFlags::NOEXEC) {
        mnt_flags.insert(MountFlags::NOEXEC);
    }
    if flags.contains(MountFlags::NOATIME) {
        mnt_flags.insert(MountFlags::NOATIME);
    }
    if flags.contains(MountFlags::NODIRATIME) {
        mnt_flags.insert(MountFlags::NODIRATIME);
    }
    if flags.contains(MountFlags::STRICTATIME) {
        mnt_flags.remove(MountFlags::RELATIME);
        mnt_flags.remove(MountFlags::NOATIME);
    }
    if flags.contains(MountFlags::RDONLY) {
        mnt_flags.insert(MountFlags::RDONLY);
    }
    if flags.contains(MountFlags::NOSYMFOLLOW) {
        mnt_flags.insert(MountFlags::NOSYMFOLLOW);
    }
    let sb_flags = flags
        & (MountFlags::RDONLY
            | MountFlags::SYNCHRONOUS
            | MountFlags::MANDLOCK
            | MountFlags::DIRSYNC
            | MountFlags::SILENT
            | MountFlags::POSIXACL
            | MountFlags::LAZYTIME
            | MountFlags::I_VERSION);

    // MS_REMOUNT|MS_BIND and MS_REMOUNT share this atime preservation logic.
    if flags.contains(MountFlags::REMOUNT)
        && !flags.intersects(
            MountFlags::NOATIME
                | MountFlags::NODIRATIME
                | MountFlags::RELATIME
                | MountFlags::STRICTATIME,
        )
    {
        let target_mfs = target_inode
            .fs()
            .downcast_arc::<MountFS>()
            .ok_or(SystemError::EINVAL)?;
        let current_atime = target_mfs.mount_flags() & MountFlags::MNT_ATIME_MASK;
        mnt_flags.remove(MountFlags::MNT_ATIME_MASK);
        mnt_flags.insert(current_atime);
    }

    if flags.intersection(MountFlags::REMOUNT | MountFlags::BIND)
        == (MountFlags::REMOUNT | MountFlags::BIND)
    {
        return do_reconfigure_bind_mount(target_inode, mnt_flags);
    }

    if flags.contains(MountFlags::REMOUNT) {
        return do_remount(target_inode, sb_flags, mnt_flags, data);
    }

    if flags.contains(MountFlags::BIND) {
        return do_bind_mount(source, target_inode, flags);
    }
    // Handle propagation type changes (mount --make-{shared,private,slave,unbindable})
    if is_propagation_change(flags) {
        return do_change_type(target_inode, flags);
    }

    if flags.contains(MountFlags::MOVE) {
        return do_move_mount(source, target_inode);
    }

    // Create a new mount
    return do_new_mount(
        source,
        target_inode,
        filesystemtype,
        data,
        sb_flags,
        mnt_flags,
    )
    .map(|_| ());
}

/// Modify the mount flags of an existing mount.
///
/// Linux has two independent paths:
/// - do_reconfigure_mnt(): MS_REMOUNT|MS_BIND, down_read(sb), only changes mount flags ← this function
/// - do_remount(): MS_REMOUNT alone, down_write(sb) + reconfigure_super() + set_mount_attributes()
fn do_reconfigure_bind_mount(
    target_inode: Arc<dyn IndexNode>,
    requested_flags: MountFlags,
) -> Result<(), SystemError> {
    if !is_mountpoint_root(&target_inode) {
        return Err(SystemError::EINVAL);
    }

    let target_mfs = target_inode
        .fs()
        .downcast_arc::<MountFS>()
        .ok_or(SystemError::EINVAL)?;

    // The target mount must belong to the current process's mount namespace.
    let current_mntns = ProcessManager::current_mntns();
    if !target_mfs.is_belongs_to_mntns(&current_mntns) {
        return Err(SystemError::EINVAL);
    }

    let superblock = target_mfs.super_block_state();
    let _umount = superblock.umount_read();
    // Preserve unmodifiable flags, only overwrite SETTABLE bits.
    let _topology = MOUNT_LIFECYCLE_LOCK.lock();
    if !target_mfs.is_live() || !target_mfs.is_belongs_to_mntns(&current_mntns) {
        return Err(SystemError::EINVAL);
    }
    if !target_mfs.can_reconfigure_mount_flags(requested_flags) {
        return Err(SystemError::EPERM);
    }
    let new_flags = (target_mfs.mount_flags() & !MountFlags::MNT_USER_SETTABLE_MASK)
        | (requested_flags & MountFlags::MNT_USER_SETTABLE_MASK);
    if new_flags.contains(MountFlags::RDONLY) && !target_mfs.is_readonly() {
        // Check this mount, not the SB total: a writable sibling bind remains
        // legal when this particular entry becomes read-only.
        target_mfs.try_hold_writers()?.commit_mount_flags(new_flags);
    } else {
        target_mfs.set_mount_flags(new_flags);
    }

    Ok(())
}

fn do_remount(
    target_inode: Arc<dyn IndexNode>,
    requested_sb_flags: MountFlags,
    requested_mnt_flags: MountFlags,
    data: Option<String>,
) -> Result<(), SystemError> {
    if !is_mountpoint_root(&target_inode) {
        return Err(SystemError::EINVAL);
    }

    let target_mfs = target_inode
        .fs()
        .downcast_arc::<MountFS>()
        .ok_or(SystemError::EINVAL)?;

    let current_mntns = ProcessManager::current_mntns();
    if !target_mfs.is_belongs_to_mntns(&current_mntns) {
        return Err(SystemError::EINVAL);
    }

    // Serialize the filesystem reconfigure operation per superblock. The
    // potentially sleeping callback stays outside the global topology lock;
    // only the final paired SB/mount flag publication is topology-atomic.
    let super_block_state = target_mfs.super_block_state();
    let _reconfigure = super_block_state.umount_write();
    {
        // Linearize admission after excluding final shutdown. If detach won
        // first, fail before invoking a stateful filesystem callback; if we
        // win, the SB write guard keeps the backend alive through commit.
        let _topology = MOUNT_LIFECYCLE_LOCK.lock();
        if !target_mfs.is_live() || !target_mfs.is_belongs_to_mntns(&current_mntns) {
            return Err(SystemError::EINVAL);
        }
        if !target_mfs.can_reconfigure_mount_flags(requested_mnt_flags) {
            return Err(SystemError::EPERM);
        }
    }
    let old_sb_flags = target_mfs.super_block_flags();
    let (data_sb_flags, data_sb_flags_mask, fs_private_data) = parse_remount_data(data.as_deref())?;
    // Linux do_remount() requires CAP_SYS_ADMIN in sb->s_user_ns before a
    // legacy remount may change shared superblock or filesystem-private state.
    if !ns_capable(super_block_state.owner_user_ns(), CAPFlags::CAP_SYS_ADMIN) {
        return Err(SystemError::EPERM);
    }
    let sb_flags_mask = MountFlags::RMT_MASK | data_sb_flags_mask;
    let requested_sb_flags = (requested_sb_flags & !data_sb_flags_mask) | data_sb_flags;
    let new_sb_flags = (old_sb_flags & !sb_flags_mask) | (requested_sb_flags & sb_flags_mask);

    let prepared = prepare_reconfigure_locked(
        &target_mfs,
        FsReconfigureRequest {
            sb_flags: new_sb_flags,
            sb_flags_mask,
            raw_data: fs_private_data.as_deref(),
            oldapi: true,
        },
    )?;

    let _topology = MOUNT_LIFECYCLE_LOCK.lock();
    // reconfigure() may already have committed filesystem-private state. A
    // concurrent lazy detach must not turn that successful operation into a
    // partial-commit error; the SB write guard keeps final shutdown out until
    // the paired flag publication completes.
    prepared.commit();
    target_mfs.update_mount_flags(|mount_flags| {
        let preserved = *mount_flags & !MountFlags::MNT_USER_SETTABLE_MASK;
        let new_settable = requested_mnt_flags & MountFlags::MNT_USER_SETTABLE_MASK;
        *mount_flags = preserved | new_settable;
    });

    Ok(())
}

fn parse_remount_data(
    data: Option<&str>,
) -> Result<(MountFlags, MountFlags, Option<String>), SystemError> {
    let Some(data) = data else {
        return Ok((MountFlags::empty(), MountFlags::empty(), None));
    };

    let mut sb_flags = MountFlags::empty();
    let mut sb_flags_mask = MountFlags::empty();
    let mut private_data = String::new();

    for opt in data.split(',').map(|s| s.trim()).filter(|s| !s.is_empty()) {
        match opt {
            "ro" => {
                sb_flags.insert(MountFlags::RDONLY);
                sb_flags_mask.insert(MountFlags::RDONLY);
            }
            "rw" => {
                sb_flags.remove(MountFlags::RDONLY);
                sb_flags_mask.insert(MountFlags::RDONLY);
            }
            "sync" => {
                sb_flags.insert(MountFlags::SYNCHRONOUS);
                sb_flags_mask.insert(MountFlags::SYNCHRONOUS);
            }
            "async" => {
                sb_flags.remove(MountFlags::SYNCHRONOUS);
                sb_flags_mask.insert(MountFlags::SYNCHRONOUS);
            }
            "lazytime" => {
                sb_flags.insert(MountFlags::LAZYTIME);
                sb_flags_mask.insert(MountFlags::LAZYTIME);
            }
            "nolazytime" => {
                sb_flags.remove(MountFlags::LAZYTIME);
                sb_flags_mask.insert(MountFlags::LAZYTIME);
            }
            "mand" => {
                sb_flags.insert(MountFlags::MANDLOCK);
                sb_flags_mask.insert(MountFlags::MANDLOCK);
            }
            "nomand" => {
                sb_flags.remove(MountFlags::MANDLOCK);
                sb_flags_mask.insert(MountFlags::MANDLOCK);
            }
            _ => {
                if !private_data.is_empty() {
                    private_data.push(',');
                }
                private_data.push_str(opt);
            }
        }
    }

    let private_data = if private_data.is_empty() {
        None
    } else {
        Some(private_data)
    };
    Ok((sb_flags, sb_flags_mask, private_data))
}

fn do_new_mount(
    source: Option<String>,
    target_inode: Arc<dyn IndexNode>,
    filesystemtype: Option<String>,
    data: Option<String>,
    superblock_flags: MountFlags,
    mount_flags: MountFlags,
) -> Result<Arc<MountFS>, SystemError> {
    let fs_type_str = filesystemtype.ok_or(SystemError::EINVAL)?;
    let creation_flags = superblock_flags | mount_flags;
    let creation = FsCreationContext::current();
    if !filesystem_maker(&fs_type_str)
        .ok_or(SystemError::ENODEV)?
        .mount_capable(&creation.cred.user_ns)
    {
        return Err(SystemError::EPERM);
    }
    loop {
        // Linux accepts a NULL source for nodev filesystems. Keep an
        // explicitly supplied empty string distinct from the display name.
        let fs = crate::filesystem::vfs::file::File::recover_io(|| {
            produce_fs_in_context(
                &fs_type_str,
                data.as_deref(),
                source.as_deref().unwrap_or(""),
                creation_flags,
                &creation,
            )
        })
        .inspect_err(|e| {
            log::warn!("Failed to produce filesystem: {:?}", e);
        })?;
        let mnt_inode = target_inode
            .clone()
            .downcast_arc::<MountFSInode>()
            .ok_or(SystemError::EINVAL)?;
        let (to_mount_fs, root_inner_inode) = fs
            .clone()
            .downcast_arc::<MountFS>()
            .map(|it| (it.inner_filesystem(), it.root_inner_inode()))
            .unwrap_or_else(|| {
                let root_inner_inode = fs.root_inode();
                (fs, root_inner_inode)
            });

        let prepared = match mnt_inode.prepare_subtree_with_root_dentry(
            to_mount_fs.clone(),
            root_inner_inode,
            None,
            creation_flags,
            None,
            None,
        ) {
            Ok(prepared) => prepared,
            Err(SystemError::ESTALE)
                if to_mount_fs
                    .shared_mount_superblock_state(creation_flags)
                    .is_some_and(|state| state.shutdown_started()) =>
            {
                // The last unmount beat this construction reservation. No
                // topology has been published. Re-enter the factory, which
                // waits for final shutdown before recovering a new instance.
                continue;
            }
            Err(error) => return Err(error),
        };
        // This construction has not been published: the SB has consumed its
        // own flags, and the mount entry must retain only entry attributes.
        prepared.set_mount_flags(mount_flags);
        prepared.set_mount_source(Some(source.clone().unwrap_or_else(|| String::from("none"))));
        if let Err(error) = mnt_inode.publish_prepared_subtree(&prepared) {
            MountFS::deactivate_disconnected_subtree(&prepared);
            return Err(error);
        }
        return Ok(prepared);
    }
}
// Device and type use strndup_user, not pathname length errors.
fn mount_parameter(raw: *const u8) -> Result<String, SystemError> {
    vfs_check_and_clone_cstr(raw, Some(MAX_PATHLEN))
        .map_err(|err| match err {
            SystemError::ENAMETOOLONG => SystemError::EINVAL,
            other => other,
        })?
        .into_string()
        .map_err(|_| SystemError::EINVAL)
}

// Linux accepts a readable prefix of the options page and reserves the last
// byte for NUL. DragonOS filesystems consume only the text before that NUL.
fn mount_options(raw: *const u8) -> Result<String, SystemError> {
    let page = crate::arch::MMArch::PAGE_SIZE;
    let mut bytes = Vec::new();
    let mut chunk = [0u8; 128];
    while bytes.len() < page - 1 {
        let ptr = raw.wrapping_add(bytes.len());
        let size = (page - 1 - bytes.len())
            .min(page - (ptr as usize & (page - 1)))
            .min(chunk.len());
        let copied = match UserBuffer::new_protected(ptr.cast_mut(), size, true)
            .and_then(|buf| buf.read_prefix_from_user(0, &mut chunk[..size]))
        {
            Ok(n) => n,
            Err(SystemError::EFAULT) if !bytes.is_empty() => break,
            Err(err) => return Err(err),
        };
        let len = chunk[..copied]
            .iter()
            .position(|&b| b == 0)
            .unwrap_or(copied);
        bytes.try_reserve(len).map_err(|_| SystemError::ENOMEM)?;
        bytes.extend_from_slice(&chunk[..len]);
        if len < size {
            break;
        }
    }
    String::from_utf8(bytes).map_err(|_| SystemError::EINVAL)
}

/// Perform a bind mount operation.
///
/// Bind mount makes a directory subtree visible at another location.
/// The source and target will share the same underlying filesystem content.
///
/// # Arguments
/// * `source` - The source path to bind from
/// * `target_inode` - The target mount point inode
/// * `flags` - Mount flags (MS_BIND, optionally MS_REC)
///
/// # Returns
/// * `Ok(())` on success
/// * `Err(SystemError)` on failure
fn do_bind_mount(
    source: Option<String>,
    target_inode: Arc<dyn IndexNode>,
    flags: MountFlags,
) -> Result<(), SystemError> {
    let source_path = source
        .filter(|path| !path.is_empty())
        .ok_or(SystemError::EINVAL)?;

    // log::debug!(
    //     "do_bind_mount: source={}, recursive={}",
    //     source_path,
    //     flags.contains(MountFlags::REC)
    // );

    // Resolve the source path to get the source inode
    let (current_node, rest_path) = user_path_at(
        &ProcessManager::current_pcb(),
        AtFlags::AT_FDCWD.bits(),
        &source_path,
    )?;
    let source_inode = crate::filesystem::vfs::file::File::recover_io(|| {
        current_node.lookup_follow_symlink(&rest_path, VFS_MAX_FOLLOW_SYMLINK_TIMES)
    })?;

    let source_is_dir = source_inode.metadata()?.file_type == FileType::Dir;
    let target_is_dir = target_inode.metadata()?.file_type == FileType::Dir;
    if source_is_dir != target_is_dir {
        return Err(SystemError::ENOTDIR);
    }

    let source_mount_inode = source_inode
        .clone()
        .downcast_arc::<MountFSInode>()
        .ok_or(SystemError::EINVAL)?;

    let source_mfs = source_inode
        .fs()
        .downcast_arc::<MountFS>()
        .ok_or(SystemError::EINVAL)?;

    let target_mountpoint = target_inode
        .clone()
        .downcast_arc::<crate::filesystem::vfs::mount::MountFSInode>()
        .ok_or(SystemError::EINVAL)?;
    let target_mount_fs = target_mountpoint.mount_fs();
    let current_mntns = ProcessManager::current_mntns();

    // Linux holds namespace_lock across check_mnt(), clone_mnt(root), and
    // copy_tree(children). Take one mount+dentry snapshot for the equivalent
    // source validation and complete detached clone so root and descendants
    // cannot observe different lifecycle or propagation states.
    let target_mfs = with_topology_snapshot(|| {
        if !source_mfs.is_live()
            || !source_mfs.is_belongs_to_mntns(&current_mntns)
            || !target_mount_fs.is_live()
            || !target_mount_fs.is_belongs_to_mntns(&current_mntns)
        {
            return Err(SystemError::EINVAL);
        }
        if source_mfs.propagation().is_unbindable() {
            return Err(SystemError::EINVAL);
        }
        if !flags.contains(MountFlags::REC)
            && MountFS::has_locked_children_in_view_locked(&source_mfs, &source_mount_inode)?
        {
            return Err(SystemError::EINVAL);
        }

        let root_inner_inode = if is_mountpoint_root(&source_inode) {
            source_mfs.root_inner_inode()
        } else {
            source_mount_inode.underlying_inode()
        };
        let target_mfs = target_mountpoint.prepare_subtree_with_root_dentry_prevalidated(
            source_mfs.inner_filesystem(),
            root_inner_inode,
            Some(source_mount_inode.shared_dentry()),
            source_mfs.mount_flags(),
            Some(source_mfs.super_block_state()),
            Some(&source_mfs),
        )?;
        target_mfs.set_mount_source(Some(source_path.clone()));

        // The root edge is the publication point, so lookup never observes a
        // half-copied recursive bind tree.
        if flags.contains(MountFlags::REC) {
            if let Err(error) = MountFS::copy_visible_submounts_locked(&source_mfs, &target_mfs) {
                MountFS::abandon_unpublished_tree(&target_mfs);
                return Err(error);
            }
        }
        Ok(target_mfs)
    })?;

    if let Err(error) = target_mountpoint.publish_prepared_subtree(&target_mfs) {
        MountFS::deactivate_disconnected_subtree(&target_mfs);
        return Err(error);
    }

    Ok(())
}

/// Change the propagation type of a mount point.
///
/// This implements the kernel path for `mount --make-{shared,private,slave,unbindable}`.
///
/// # Arguments
/// * `target_inode` - The mount point to change
/// * `flags` - Mount flags containing the propagation type
///
/// # Returns
/// * `Ok(())` on success
/// * `Err(SystemError)` on failure
///
/// Namespace isolation is implicitly guaranteed by VFS path lookup.
fn do_change_type(target_inode: Arc<dyn IndexNode>, flags: MountFlags) -> Result<(), SystemError> {
    // Target must be a mount root
    if !is_mountpoint_root(&target_inode) {
        return Err(SystemError::EINVAL);
    }

    let prop_type = flags_to_propagation_type(flags)?;

    // Check if recursive flag is set
    let recursive = flags.contains(MountFlags::REC);

    // Get the MountFS from the inode
    let mount_fs = target_inode.fs().downcast_arc::<MountFS>().ok_or_else(|| {
        log::warn!("do_change_type: target is not a mounted filesystem");
        SystemError::EINVAL
    })?;

    // log::debug!(
    //     "do_change_type: changing propagation to {:?}, recursive={}",
    //     prop_type,
    //     recursive
    // );

    // Change the propagation type
    change_mnt_propagation_recursive(&mount_fs, prop_type, recursive)?;

    Ok(())
}

/// Implement mount(MS_MOVE): move an already-mounted mount (along with its entire subtree) to a new mount point.
///
/// Aligns with Linux `do_move_mount` (fs/namespace.c). The calling convention is
/// `mount(source, target, NULL, MS_MOVE, NULL)`, where `source` is the path of the
/// mount being moved (not a device name). `MS_REC` is meaningless for move, as move
/// inherently moves the entire subtree.
///
/// # Arguments
/// * `source` - The source path of the mount being moved.
/// * `target_inode` - The target inode of the new mount point.
///
/// # Returns
/// * `Ok(())` on success
/// * `Err(SystemError)` on failure
fn do_move_mount(
    source: Option<String>,
    target_inode: Arc<dyn IndexNode>,
) -> Result<(), SystemError> {
    let source_path = source.ok_or(SystemError::EINVAL)?;
    if source_path.is_empty() {
        return Err(SystemError::EINVAL);
    }

    // Resolve source path → inode.
    let (begin, rest) = user_path_at(
        &ProcessManager::current_pcb(),
        AtFlags::AT_FDCWD.bits(),
        &source_path,
    )?;
    let source_inode = crate::filesystem::vfs::file::File::recover_io(|| {
        begin.lookup_follow_symlink(&rest, VFS_MAX_FOLLOW_SYMLINK_TIMES)
    })?;

    let current_mntns = ProcessManager::current_mntns();

    // path_mounted(old_path): source must be a mount root, not an ordinary subdirectory within a mount.
    if !is_mountpoint_root(&source_inode) {
        return Err(SystemError::EINVAL);
    }

    // Resolve the mount object. Namespace membership, lifecycle, locking,
    // propagation constraints and cycle prevention are validated atomically by
    // MntNamespace::move_mount() under the topology lock.
    let source_mfs = source_inode
        .fs()
        .downcast_arc::<MountFS>()
        .ok_or(SystemError::EINVAL)?;

    // d_is_dir(new) != d_is_dir(old): source and target types must match.
    let source_is_dir = source_inode.metadata()?.file_type == FileType::Dir;
    let target_is_dir = target_inode.metadata()?.file_type == FileType::Dir;
    if source_is_dir != target_is_dir {
        return Err(SystemError::EINVAL);
    }

    // Target mount point inode (for topology attachment and propagation).
    let target_mountpoint = target_inode
        .clone()
        .downcast_arc::<MountFSInode>()
        .ok_or(SystemError::EINVAL)?;
    current_mntns.move_mount(&source_mfs, &target_mountpoint)?;

    Ok(())
}
