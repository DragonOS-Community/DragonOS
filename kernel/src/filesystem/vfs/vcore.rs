use core::sync::atomic::Ordering;

use crate::filesystem::fsnotify::{self, FsEvent};
use alloc::{string::ToString, sync::Arc, vec::Vec};
use log::{error, info, warn};
use system_error::SystemError;

use crate::libs::casting::DowncastArc;
use crate::{
    driver::base::block::{gendisk::GenDisk, manager::block_dev_manager},
    filesystem::{
        devfs::devfs_init,
        devpts::devpts_init,
        ext4::filesystem::{Ext4DaxMode, Ext4ErrorsBehavior, Ext4FileSystem, Ext4MountOptions},
        fat::fs::FATFileSystem,
        procfs::procfs_init,
        sysfs::sysfs_init,
        vfs::{
            file::{File, FileMode, FilePrivateData},
            mount::{MountFSInode, MountFlags, MOUNT_LIFECYCLE_LOCK},
            permission::PermissionMask,
            AtomicInodeId, FileSystem, FileType, InodeFlags, InodeMode, Metadata, MountFS,
            OpenTruncateContext, SetMetadataMask,
        },
    },
    init::cmdline::kenrel_cmdline_param_manager,
    ipc::signal::send_signal_to_current_thread,
    libs::mutex::MutexGuard,
    process::{
        cred::{CAPFlags, Cred},
        namespace::mnt::{mnt_namespace_init, RootMountAttachment},
        resource::RLimitID,
        ProcessManager,
    },
    unsafe_define_event_trace,
};

use crate::arch::ipc::signal::Signal;

use super::{
    stat::LookUpFlags,
    utils::{rsplit_path, should_remove_sgid, user_path_at},
    IndexNode, InodeId, VFS_MAX_FOLLOW_SYMLINK_TIMES,
};

/// 当没有指定根文件系统时，尝试的根文件系统列表
const ROOTFS_TRY_LIST: [&str; 6] = [
    "/dev/sda1",
    "/dev/sda",
    "/dev/vda1",
    "/dev/vda",
    "/dev/pmem0",
    "/dev/sdio1",
];
kernel_cmdline_param_kv!(ROOTFS_PATH_PARAM, root, "");
kernel_cmdline_param_arg!(ROOTFS_RO_PARAM, ro, false, false);
kernel_cmdline_param_arg!(ROOTFS_RW_PARAM, rw, false, false);
kernel_cmdline_param_kv!(ROOTFS_TYPE_PARAM, rootfstype, "");
kernel_cmdline_param_kv!(ROOTFS_FLAGS_PARAM, rootflags, "");

/// @brief 原子地生成新的Inode号。
/// 请注意，所有的inode号都需要通过该函数来生成.全局的inode号，除了以下两个特殊的以外，都是唯一的
/// 特殊的两个inode号：
/// [0]: 对应'.'目录项
/// [1]: 对应'..'目录项
pub fn generate_inode_id() -> InodeId {
    static INO: AtomicInodeId = AtomicInodeId::new(InodeId::new(1));
    return INO.fetch_add(InodeId::new(1), Ordering::SeqCst);
}

/// 初始化虚拟文件系统
#[inline(never)]
pub fn vfs_init() -> Result<(), SystemError> {
    // Initialize global append lock manager before any file write path uses it.
    super::append_lock::init_append_lock_manager();
    super::posix_lock::init_posix_lock_manager();
    super::flock::init_flock_manager();

    mnt_namespace_init();

    procfs_init().expect("Failed to initialize procfs");

    devfs_init().expect("Failed to initialize devfs");

    sysfs_init().expect("Failed to initialize sysfs");

    let root_entries = ProcessManager::current_mntns()
        .root_inode()
        .list()
        .expect("VFS init failed");
    if !root_entries.is_empty() {
        info!("Successfully initialized VFS!");
    }
    return Ok(());
}

/// @brief 迁移伪文件系统的inode
/// 请注意，为了避免删掉了伪文件系统内的信息，因此没有在原root inode那里调用unlink.
fn migrate_virtual_filesystem(
    new_fs: Arc<dyn FileSystem>,
    root_mount_flags: MountFlags,
    root_attachment: RootMountAttachment,
) -> Result<(), SystemError> {
    info!("VFS: Migrating filesystems...");

    let current_mntns = ProcessManager::current_mntns();
    let old_root_inode = current_mntns.root_inode();
    let old_mntfs = current_mntns.root_mntfs();
    assert!(
        old_mntfs.propagation().is_private(),
        "the boot root must remain private until rootfs migration"
    );
    let new_fs = MountFS::new(
        new_fs,
        None,
        None,
        crate::process::namespace::propagation::MountPropagation::new_private(),
        Some(&current_mntns),
        root_mount_flags,
        old_mntfs.mount_source(),
    )?;

    // Normal inode mutations require a live mount to retain their writer pin.
    // Activate the initialized replacement before creating missing mountpoints;
    // this does not publish it as the namespace root. Do not retain the topology
    // lock across mkdir/mount_from, which acquire their own lifecycle guards.
    {
        let _topology = MOUNT_LIFECYCLE_LOCK.lock();
        new_fs.activate()?;
    }

    // 获取新的根文件系统的根节点的引用
    let new_root_inode = new_fs.root_inode();
    // ==== 在这里获取要被迁移的文件系统的inode并迁移 ===
    // 因为是换根所以路径没有变化
    // 不需要重新注册挂载目录
    new_root_inode
        .mkdir("proc", InodeMode::from_bits_truncate(0o755))
        .expect("Unable to create /proc")
        .mount_from(old_root_inode.find("proc").expect("proc not mounted!"))
        .expect("Failed to migrate filesystem of proc");
    new_root_inode
        .mkdir("dev", InodeMode::from_bits_truncate(0o755))
        .expect("Unable to create /dev")
        .mount_from(old_root_inode.find("dev").expect("dev not mounted!"))
        .expect("Failed to migrate filesystem of dev");
    new_root_inode
        .mkdir("sys", InodeMode::from_bits_truncate(0o755))
        .expect("Unable to create /sys")
        .mount_from(old_root_inode.find("sys").expect("sys not mounted!"))
        .expect("Failed to migrate filesystem of sys");

    {
        let _topology = MOUNT_LIFECYCLE_LOCK.lock();
        current_mntns.force_change_root_mountfs(new_fs, root_attachment);
    }

    // 换根后需要同步更新“当前进程”的 fs root/pwd。
    // 我们的路径解析（绝对路径）以进程 fs root 为起点；若不更新，后续诸如 /dev/pts 的挂载、
    // 以及 init stdio 的 /dev/hvc0 查找都会仍在旧 root 上执行，导致找不到设备节点。
    let new_root_inode = current_mntns.root_inode();
    let pcb = ProcessManager::current_pcb();
    pcb.fs_struct().set_root(new_root_inode.clone());
    // init 通常 cwd 为 "/"，将 pwd 同步到新根，避免落在旧根造成后续语义混乱
    pcb.fs_struct().set_pwd(new_root_inode.clone());

    // WARNING: mount devpts after devfs has been mounted,
    devpts_init().expect("Failed to initialize devpts");

    info!("VFS: Migrate filesystems done!");

    return Ok(());
}

pub(crate) fn try_find_gendisk(path: &str) -> Option<Arc<GenDisk>> {
    if let Some(gd) = block_dev_manager().lookup_gendisk_by_path(path) {
        // info!("Use {} as rootfs", path);
        return Some(gd);
    }
    return None;
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RootFsKind {
    Ext4,
    Fat,
}

impl RootFsKind {
    fn from_cmdline_name(name: &str) -> Option<Self> {
        match name {
            "ext4" => Some(Self::Ext4),
            "fat" | "vfat" => Some(Self::Fat),
            _ => None,
        }
    }

    fn name(self) -> &'static str {
        match self {
            Self::Ext4 => "ext4",
            Self::Fat => "fat",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RootMountMode {
    ReadOnly,
    ReadWrite,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct RootMountOptions {
    mount_flags: MountFlags,
    ext4_options: Ext4MountOptions,
}

impl RootMountOptions {
    fn has_ext4_specific_options(&self) -> bool {
        self.ext4_options != Ext4MountOptions::default()
    }
}

fn root_mount_mode() -> RootMountMode {
    if ROOTFS_RO_PARAM.was_supplied() && ROOTFS_RW_PARAM.was_supplied() {
        warn!("rootfs: both ro and rw are supplied; using the last pre-`--` option");
    }

    match kenrel_cmdline_param_manager()
        .last_bare_option_before_init_args(&["ro", "rw"])
        .as_deref()
    {
        Some("rw") => RootMountMode::ReadWrite,
        _ => RootMountMode::ReadOnly,
    }
}

fn rootfstype_candidates() -> Result<Vec<RootFsKind>, SystemError> {
    let Some(rootfstype) = ROOTFS_TYPE_PARAM.value_str() else {
        return Ok(Vec::new());
    };
    if rootfstype.is_empty() {
        return Ok(Vec::new());
    }

    let mut result = Vec::new();
    for name in rootfstype
        .split(',')
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())
    {
        let Some(kind) = RootFsKind::from_cmdline_name(name) else {
            error!("rootfs: unsupported rootfstype '{}'", name);
            return Err(SystemError::EINVAL);
        };
        result.push(kind);
    }

    if result.is_empty() {
        return Err(SystemError::EINVAL);
    }
    Ok(result)
}

fn parse_ext4_dax_option(opt: &str) -> Result<Ext4DaxMode, SystemError> {
    match opt {
        "dax" | "dax=always" => Ok(Ext4DaxMode::Always),
        "dax=inode" => Ok(Ext4DaxMode::Inode),
        "dax=never" => Ok(Ext4DaxMode::Never),
        _ => Err(SystemError::EINVAL),
    }
}

fn parse_ext4_errors_option(value: &str) -> Result<Ext4ErrorsBehavior, SystemError> {
    match value {
        "continue" => Ok(Ext4ErrorsBehavior::Continue),
        "remount-ro" => Ok(Ext4ErrorsBehavior::RemountRo),
        "panic" => Ok(Ext4ErrorsBehavior::Panic),
        _ => Err(SystemError::EINVAL),
    }
}

fn apply_common_rootflag(opt: &str, mount_flags: &mut MountFlags) -> bool {
    match opt {
        "defaults" => {}
        "ro" => mount_flags.insert(MountFlags::RDONLY),
        "rw" => mount_flags.remove(MountFlags::RDONLY),
        "sync" => mount_flags.insert(MountFlags::SYNCHRONOUS),
        "async" => mount_flags.remove(MountFlags::SYNCHRONOUS),
        "dirsync" => mount_flags.insert(MountFlags::DIRSYNC),
        "lazytime" => mount_flags.insert(MountFlags::LAZYTIME),
        "nolazytime" => mount_flags.remove(MountFlags::LAZYTIME),
        "mand" => mount_flags.insert(MountFlags::MANDLOCK),
        "nomand" => mount_flags.remove(MountFlags::MANDLOCK),
        "nosuid" => mount_flags.insert(MountFlags::NOSUID),
        "suid" => mount_flags.remove(MountFlags::NOSUID),
        "nodev" => mount_flags.insert(MountFlags::NODEV),
        "dev" => mount_flags.remove(MountFlags::NODEV),
        "noexec" => mount_flags.insert(MountFlags::NOEXEC),
        "exec" => mount_flags.remove(MountFlags::NOEXEC),
        "noatime" => {
            mount_flags.remove(MountFlags::RELATIME | MountFlags::STRICTATIME);
            mount_flags.insert(MountFlags::NOATIME);
        }
        "atime" | "strictatime" => {
            mount_flags.remove(MountFlags::RELATIME | MountFlags::NOATIME);
        }
        "relatime" => {
            mount_flags.remove(MountFlags::NOATIME | MountFlags::STRICTATIME);
            mount_flags.insert(MountFlags::RELATIME);
        }
        "nodiratime" => mount_flags.insert(MountFlags::NODIRATIME),
        "diratime" => mount_flags.remove(MountFlags::NODIRATIME),
        "nosymfollow" => mount_flags.insert(MountFlags::NOSYMFOLLOW),
        "symfollow" => mount_flags.remove(MountFlags::NOSYMFOLLOW),
        "iversion" => mount_flags.insert(MountFlags::I_VERSION),
        "noiversion" => mount_flags.remove(MountFlags::I_VERSION),
        _ => return false,
    }
    true
}

fn parse_rootflags(mode: RootMountMode) -> Result<RootMountOptions, SystemError> {
    let mut mount_flags = match mode {
        RootMountMode::ReadOnly => MountFlags::RDONLY | MountFlags::RELATIME,
        RootMountMode::ReadWrite => MountFlags::RELATIME,
    };
    let mut ext4_options = Ext4MountOptions::default();

    let Some(rootflags) = ROOTFS_FLAGS_PARAM.value_str() else {
        return Ok(RootMountOptions {
            mount_flags,
            ext4_options,
        });
    };
    if rootflags.is_empty() {
        return Ok(RootMountOptions {
            mount_flags,
            ext4_options,
        });
    }

    for opt in rootflags
        .split(',')
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())
    {
        if apply_common_rootflag(opt, &mut mount_flags) {
            continue;
        }

        match opt {
            _ if opt == "dax" || opt.starts_with("dax=") => {
                ext4_options.dax = Some(parse_ext4_dax_option(opt)?);
            }
            _ if opt.starts_with("errors=") => {
                let value = opt.split_once('=').ok_or(SystemError::EINVAL)?.1;
                ext4_options.errors = parse_ext4_errors_option(value)?;
            }
            _ => {
                error!("rootfs: unsupported rootflags option '{}'", opt);
                return Err(SystemError::EOPNOTSUPP_OR_ENOTSUP);
            }
        }
    }

    Ok(RootMountOptions {
        mount_flags,
        ext4_options,
    })
}

fn probe_rootfs_kind(gendisk: &Arc<GenDisk>) -> Option<RootFsKind> {
    match Ext4FileSystem::probe(gendisk) {
        Ok(true) => return Some(RootFsKind::Ext4),
        Ok(false) => {}
        Err(e) => {
            // 探测阶段不应阻塞启动；继续尝试其他 FS 探测/初始化。
            warn!("Rootfs probe: read ext superblock failed: {:?}", e);
        }
    }

    if FATFileSystem::probe(gendisk) {
        return Some(RootFsKind::Fat);
    }

    None
}

pub fn mount_root_fs() -> Result<(), SystemError> {
    info!("Try to mount root fs...");
    block_dev_manager().print_gendisks();
    let gendisk = if let Some(rootfs_dev_path) = ROOTFS_PATH_PARAM
        .value_str()
        .filter(|path| !path.is_empty())
    {
        try_find_gendisk(rootfs_dev_path)
            .unwrap_or_else(|| panic!("Failed to find rootfs device {}", rootfs_dev_path))
    } else {
        ROOTFS_TRY_LIST
            .iter()
            .find_map(|&path| try_find_gendisk(path))
            .ok_or(SystemError::ENODEV)?
    };

    let mode = root_mount_mode();
    let root_options = parse_rootflags(mode)?;
    let configured_kinds = rootfstype_candidates()?;
    let probed_kind = if configured_kinds.is_empty() {
        probe_rootfs_kind(&gendisk)
    } else {
        None
    };

    let init_rootfs = |kind: RootFsKind| -> Result<Arc<dyn FileSystem>, SystemError> {
        match kind {
            RootFsKind::Ext4 => {
                let mut ext4_options = root_options.ext4_options;
                ext4_options.read_only = root_options.mount_flags.contains(MountFlags::RDONLY);
                Ext4FileSystem::from_gendisk_with_options(gendisk.clone(), ext4_options)
            }
            RootFsKind::Fat => {
                if root_options.has_ext4_specific_options() {
                    error!("rootfs: ext4-specific rootflags cannot be used with FAT rootfs");
                    return Err(SystemError::EINVAL);
                }
                Ok(FATFileSystem::new(gendisk.clone())?)
            }
        }
    };

    let rootfs: Result<Arc<dyn FileSystem>, SystemError> = match probed_kind {
        Some(kind) => init_rootfs(kind),
        None => {
            let candidates = if configured_kinds.is_empty() {
                Vec::from([RootFsKind::Ext4, RootFsKind::Fat])
            } else {
                configured_kinds
            };

            let mut last_err = SystemError::EINVAL;
            let mut mounted = None;
            for kind in candidates {
                match init_rootfs(kind) {
                    Ok(fs) => {
                        mounted = Some(fs);
                        break;
                    }
                    Err(e) => {
                        warn!("rootfs: failed to initialize {}: {:?}", kind.name(), e);
                        last_err = e;
                    }
                }
            }
            mounted.ok_or(last_err)
        }
    };

    let rootfs = match rootfs {
        Ok(fs) => fs,
        Err(e) => {
            // Linux 语义（VFS: panic("VFS: Unable to mount root fs on ...")）：
            // 根文件系统挂载失败是致命错误。这里必须把错误向上传递，让
            // initial_kernel_thread 以带错误码的 panic 终止；不得静默忙转，
            // 否则一个可诊断的挂载错误会变成“无输出挂死”，且 panic 输出
            // 路径（含错误码）也会被跳过。
            return Err(e);
        }
    };

    let fs_name = rootfs.name().to_string();
    let r = migrate_virtual_filesystem(
        rootfs.clone(),
        root_options.mount_flags,
        RootMountAttachment::Attached,
    );
    if r.is_err() {
        error!(
            "Failed to migrate virtual filesystem to rootfs ({}).",
            fs_name
        );
        // 与 Linux 一致：根文件系统就位失败必须显式失败，不能静默忙转。
        return r;
    }
    info!("Successfully migrate rootfs to {}!", fs_name);

    return Ok(());
}

#[cfg(feature = "initram")]
pub fn change_root_fs() -> Result<(), SystemError> {
    info!("Try to change root fs to initramfs...");
    let initramfs = crate::init::initram::INIT_ROOT_INODE().fs();
    let r = migrate_virtual_filesystem(
        initramfs,
        MountFlags::empty(),
        RootMountAttachment::Unattached,
    );

    if r.is_err() {
        error!("Failed to migrate virtual filesystem to initramfs!");
        // 与 mount_root_fs 一致：显式失败，不能静默忙转。
        return r;
    }
    info!("Successfully migrate rootfs to initramfs!");

    return Ok(());
}

impl crate::tracepoint::TraceEventField for InodeMode {
    const SIZE: usize = core::mem::size_of::<u32>();
    const ALIGN: usize = core::mem::align_of::<u32>();
    const SIGNED: bool = false;
    const TYPE_NAME: &'static str = "InodeMode";

    fn write_ne(self, dst: &mut [u8]) -> bool {
        <u32 as crate::tracepoint::TraceEventField>::write_ne(self.bits(), dst)
    }

    fn read_ne(src: &[u8]) -> Option<Self> {
        let bits = <u32 as crate::tracepoint::TraceEventField>::read_ne(src)?;
        Self::from_bits(bits)
    }
}

// SAFETY: this VFS mkdir event is emitted from syscall process context and is
// not reachable from x86 NMI/MCE handlers.
unsafe_define_event_trace!(
    do_mkdir_at,
    TP_system(vfs),
    TP_PROTO(path:&str, mode: InodeMode),
    TP_STRUCT__entry {
        fmode: InodeMode,
        path: [u8;64],
    },
    TP_fast_assign {
        fmode: mode,
        path: {
            let mut buf = [0u8; 64];
            let path = path.as_bytes();
            let len = path.len().min(63);
            buf[..len].copy_from_slice(&path[..len]);
            buf[len] = 0; // null-terminate
            buf
        },
    },
    TP_ident(__entry),
    TP_printk({
        let path = core::str::from_utf8(&__entry.path).unwrap_or("invalid utf8");
        let mode = __entry.fmode;
        format!("mkdir at {} with mode {:?}", path, mode)
    })
);

/// @brief 创建文件/文件夹
pub fn do_mkdir_at(
    dirfd: i32,
    path: &str,
    mode: InodeMode,
) -> Result<Arc<dyn IndexNode>, SystemError> {
    trace_do_mkdir_at(path, mode);
    if path.is_empty() {
        return Err(SystemError::ENOENT);
    }
    let (mut current_inode, path) =
        user_path_at(&ProcessManager::current_pcb(), dirfd, path.trim())?;
    // Linux 返回 EEXIST
    let path = path.trim_end_matches('/');
    if path.is_empty() {
        return Err(SystemError::EEXIST);
    }
    let (name, parent) = rsplit_path(path);
    if name == "." || name == ".." {
        return Err(SystemError::EEXIST);
    }
    // 检查文件名长度
    if name.len() > super::NAME_MAX {
        return Err(SystemError::ENAMETOOLONG);
    }
    if let Some(parent) = parent {
        current_inode = crate::filesystem::vfs::file::File::recover_io(|| {
            current_inode.lookup_follow_symlink(parent, VFS_MAX_FOLLOW_SYMLINK_TIMES)
        })?;
    }
    let parent_md = current_inode.metadata()?;
    // 确保父节点是目录
    if parent_md.file_type != FileType::Dir {
        return Err(SystemError::ENOTDIR);
    }
    let pcb = ProcessManager::current_pcb();

    // Linux 语义：目录执行权限控制能否遍历（查找子项）
    // 先检查执行权限，再检查文件是否存在，最后检查写权限
    // 顺序很重要：无执行权限 → EACCES；有执行权限且已存在 → EEXIST；有执行权限无写权限 → EACCES
    crate::filesystem::vfs::permission::check_inode_permission(
        &current_inode,
        &parent_md,
        PermissionMask::MAY_EXEC,
    )?;

    // 已确认有执行权限，可以查找子项
    if current_inode.find(name).is_ok() {
        return Err(SystemError::EEXIST);
    }

    // 创建目录还需要对父目录拥有写权限
    crate::filesystem::vfs::permission::check_inode_permission(
        &current_inode,
        &parent_md,
        PermissionMask::MAY_WRITE,
    )?;

    let mut final_mode_bits = mode.bits() & InodeMode::S_IRWXUGO.bits();
    if (parent_md.mode.bits() & InodeMode::S_ISGID.bits()) != 0 {
        final_mode_bits |= InodeMode::S_ISGID.bits();
    }
    let umask = pcb.fs_struct().umask();
    let final_mode = InodeMode::from_bits_truncate(final_mode_bits) & !umask;
    let notify = || {
        fsnotify::fsnotify(
            FsEvent::CREATE | FsEvent::ISDIR,
            Some((&current_inode, name)),
            None,
            0,
        );
    };
    if let Some(mounted) = current_inode.clone().downcast_arc::<MountFSInode>() {
        super::file::File::recover_io(|| {
            mounted.mkdir_with_post_commit(name, final_mode, mode, notify)
        })
    } else {
        let context = super::permission::InodeOpContext::legacy().with_creation_mode(mode);
        let inode = super::file::File::recover_io(|| {
            current_inode.mkdir_with_context(name, final_mode, &context)
        })?;
        notify();
        Ok(inode)
    }
}

/// 解析父目录inode
///
/// 当 `parent_path` 为 `None` 时，使用当前 inode；
/// 否则查找父目录路径
///
/// # 参数
///
/// * `inode_begin` - 起始 inode
/// * `parent_path` - 父目录路径（可选）
///
/// # 返回值
///
/// 返回解析后的父目录 inode
pub(super) fn resolve_parent_inode(
    inode_begin: Arc<dyn IndexNode>,
    parent_path: Option<&str>,
) -> Result<Arc<dyn IndexNode>, SystemError> {
    match parent_path {
        None => Ok(inode_begin),
        Some(path) => crate::filesystem::vfs::file::File::recover_io(|| {
            inode_begin.lookup_follow_symlink(path, VFS_MAX_FOLLOW_SYMLINK_TIMES)
        }),
    }
}

/// 检查父目录权限（写+执行权限），并尊重文件系统权限策略（如 FUSE remote 模型）。
pub(super) fn check_parent_dir_permission_inode(
    parent_inode: &Arc<dyn IndexNode>,
    parent_md: &super::Metadata,
) -> Result<(), SystemError> {
    crate::filesystem::vfs::permission::check_inode_permission(
        parent_inode,
        parent_md,
        PermissionMask::MAY_WRITE | PermissionMask::MAY_EXEC,
    )
}

/// @brief 删除文件夹
pub fn do_remove_dir(dirfd: i32, path: &str) -> Result<u64, SystemError> {
    let path = path.trim();

    if path == "/" {
        return Err(SystemError::EBUSY);
    }
    if path.is_empty() {
        return Err(SystemError::ENOENT);
    }

    let pcb = ProcessManager::current_pcb();
    let (inode_begin, remain_path) = user_path_at(&pcb, dirfd, path)?;
    let (filename, parent_path) = rsplit_path(&remain_path);

    // 最后一项文件项为.时返回EINVAL
    if filename == "." {
        return Err(SystemError::EINVAL);
    }

    let parent_inode: Arc<dyn IndexNode> = resolve_parent_inode(inode_begin, parent_path)?;
    let parent_md = parent_inode.metadata()?;

    if parent_md.file_type != FileType::Dir {
        return Err(SystemError::ENOTDIR);
    }

    // Linux 语义：删除目录需要对父目录拥有 W+X（写+搜索）权限
    // 注意：权限检查必须在 find 之前进行，否则当目录不存在时会返回 ENOENT 而不是 EACCES
    check_parent_dir_permission_inode(&parent_inode, &parent_md)?;

    // 在目标点为symlink时也返回ENOTDIR
    let target_inode = parent_inode.find(filename)?;

    if target_inode.metadata()?.file_type != FileType::Dir {
        return Err(SystemError::ENOTDIR);
    }

    let notify = || {
        // DELETE_SELF is emitted later when the disconnected dentry finally
        // detaches from the inode.
        fsnotify::fsnotify(
            FsEvent::DELETE,
            Some((&parent_inode, filename)),
            Some(&target_inode),
            0,
        );
    };
    if let Some(mounted) = parent_inode.clone().downcast_arc::<MountFSInode>() {
        super::file::File::recover_io(|| mounted.rmdir_with_post_commit(filename, notify))?;
    } else {
        super::file::File::recover_io(|| parent_inode.rmdir(filename))?;
        notify();
    }

    return Ok(0);
}

/// @brief 删除文件
pub fn do_unlink_at(dirfd: i32, path: &str) -> Result<u64, SystemError> {
    let path = path.trim();
    if path.is_empty() {
        return Err(SystemError::ENOENT);
    }
    let pcb = ProcessManager::current_pcb();
    let (inode_begin, remain_path) = user_path_at(&pcb, dirfd, path)?;
    if remain_path.ends_with('/') {
        return Err(SystemError::ENOTDIR);
    }
    // 分离父路径和文件名
    let (filename, parent_path) = rsplit_path(&remain_path);

    let parent_inode: Arc<dyn IndexNode> = resolve_parent_inode(inode_begin, parent_path)?;
    let parent_md = parent_inode.metadata()?;

    if parent_md.file_type != FileType::Dir {
        return Err(SystemError::ENOTDIR);
    }

    // Linux 语义：删除文件需要对父目录拥有 W+X（写+搜索）权限
    // 注意：权限检查必须在 find 之前进行，否则当文件不存在时会返回 ENOENT 而不是 EACCES
    check_parent_dir_permission_inode(&parent_inode, &parent_md)?;

    // Linux 语义：unlink(2)/unlinkat(2) 删除目录项本身，不跟随最后一个符号链接。
    // 我们已解析到父目录，因此这里必须用 find() 直接取目录项对应 inode，
    // 避免触发 symlink 解析（否则可能得到 ELOOP 或删错目标）。
    let target_inode = parent_inode.find(filename)?;

    // 如果目标是目录，则返回 EISDIR
    if target_inode.metadata()?.file_type == FileType::Dir {
        return Err(SystemError::EISDIR);
    }

    let notify = || {
        // Linux publishes the link-count ATTRIB before the parent DELETE
        // record. DELETE_SELF remains deferred to final dentry detach.
        fsnotify::fsnotify(FsEvent::ATTRIB, None, Some(&target_inode), 0);
        fsnotify::fsnotify(
            FsEvent::DELETE,
            Some((&parent_inode, filename)),
            Some(&target_inode),
            0,
        );
    };
    if let Some(mounted) = parent_inode.clone().downcast_arc::<MountFSInode>() {
        super::file::File::recover_io(|| mounted.unlink_with_post_commit(filename, notify))?;
    } else {
        super::file::File::recover_io(|| parent_inode.unlink(filename))?;
        notify();
    }
    return Ok(0);
}

pub(super) fn do_file_lookup_at(
    dfd: i32,
    path: &str,
    lookup_flags: LookUpFlags,
) -> Result<Arc<dyn IndexNode>, SystemError> {
    let (inode, path) = user_path_at(&ProcessManager::current_pcb(), dfd, path)?;
    let follow_final = lookup_flags.contains(LookUpFlags::FOLLOW);
    return crate::filesystem::vfs::file::File::recover_io(|| {
        inode.lookup_follow_symlink2(&path, VFS_MAX_FOLLOW_SYMLINK_TIMES, follow_final)
    });
}

#[inline]
pub fn current_file_lock_owner_id() -> u64 {
    let binding = ProcessManager::current_pcb().fd_table();
    let fd_table_guard = binding.read();
    fd_table_guard.lock_owner_id() as u64
}

#[inline(never)]
fn vfs_truncate_inner<F>(
    inode: Arc<dyn IndexNode>,
    len: usize,
    do_resize: F,
) -> Result<(), crate::mm::allocation::MemoryAllocationError>
where
    F: FnOnce(
        &Arc<dyn IndexNode>,
        &Metadata,
        SetMetadataMask,
    ) -> Result<SetMetadataMask, crate::mm::allocation::MemoryAllocationError>,
{
    let md = inode.metadata()?;

    validate_truncate(&inode, &md, len)?;
    let _write_access = super::write_access::InodeWriteGuard::writer(inode.clone())?;
    let (md, mask) = prepare_write_side_effect_metadata(md, len);
    let applied = do_resize(&inode, &md, mask)?;
    let mut event = FsEvent::MODIFY;
    if applied.contains(SetMetadataMask::MODE) {
        // notify_change emits one combined event for ATTR_SIZE|ATTR_MODE.
        event |= FsEvent::ATTRIB;
    }
    fsnotify::fsnotify_inode(event, &inode);
    Ok(())
}

fn validate_truncate(
    inode: &Arc<dyn IndexNode>,
    md: &Metadata,
    len: usize,
) -> Result<(), SystemError> {
    // 防御性检查：统一拒绝超出 isize::MAX 的长度，避免后续类型转换溢出
    if len > isize::MAX as usize {
        return Err(SystemError::EINVAL);
    }

    if md.file_type == FileType::Dir {
        return Err(SystemError::EISDIR);
    }
    if md.file_type != FileType::File {
        return Err(SystemError::EINVAL);
    }

    // S_IMMUTABLE 文件不能被截断
    if md.flags.contains(InodeFlags::S_IMMUTABLE) {
        return Err(SystemError::EPERM);
    }

    // S_APPEND 文件不能被截断（只能追加）
    if md.flags.contains(InodeFlags::S_APPEND) {
        return Err(SystemError::EPERM);
    }

    // S_SWAPFILE 文件不能被截断
    if md.flags.contains(InodeFlags::S_SWAPFILE) {
        return Err(SystemError::ETXTBSY);
    }

    // 只读挂载检查：若当前 fs 是 MountFS 且带 RDONLY 标志，拒绝写
    let fs = inode.fs();
    if let Some(mfs) = fs.clone().downcast_arc::<MountFS>() {
        let mount_flags = mfs.mount_flags();
        if mount_flags.contains(crate::filesystem::vfs::mount::MountFlags::RDONLY) {
            return Err(SystemError::EROFS);
        }
    }

    Ok(())
}

pub(crate) fn prepare_write_side_effect_metadata(
    md: Metadata,
    new_size: usize,
) -> (Metadata, SetMetadataMask) {
    let cred = ProcessManager::current_cred();
    prepare_write_side_effect_metadata_with_cred(md, new_size, &cred)
}

pub(crate) fn prepare_open_truncate(metadata_before_open: Metadata) -> OpenTruncateContext {
    let (requested, mask) = prepare_write_side_effect_metadata(metadata_before_open, 0);
    OpenTruncateContext { requested, mask }
}

/// Complete Linux's post-open truncate stage for an existing regular file.
/// The open caller holds temporary inode write access across the filesystem
/// open hook and this stage, including for O_RDONLY | O_TRUNC.
pub(crate) fn vfs_open_truncate(
    file: &File,
    context: &OpenTruncateContext,
) -> Result<(), crate::mm::allocation::MemoryAllocationError> {
    let inode = file.inode();
    validate_truncate(&inode, &context.requested, 0)?;
    let applied = inode.resize_open_truncate_result(
        0,
        current_file_lock_owner_id(),
        file.private_data.lock(),
        context,
    )?;
    let mut event = FsEvent::MODIFY;
    if applied.contains(SetMetadataMask::MODE) {
        event |= FsEvent::ATTRIB;
    }
    file.notify_dentry_event(event);
    Ok(())
}

/// Derive write-side mode changes from the commit-stage snapshot, not an old
/// pathname snapshot which could restore bits changed by concurrent chmod.
pub(crate) fn prepare_backing_resize_metadata(
    context: &super::permission::InodeOpContext,
    raw: &Metadata,
    requested: &Metadata,
    mut mask: SetMetadataMask,
    len: usize,
) -> Result<(Metadata, SetMetadataMask), SystemError> {
    let view = context.view_metadata(raw);
    context.validate_size_mapping(&view)?;
    let mut requested = requested.clone();
    if mask.contains(SetMetadataMask::WRITE_SIDE_EFFECT) {
        if let Some(cred) = &context.cred {
            let (derived, derived_mask) =
                prepare_write_side_effect_metadata_with_cred(view, len, cred);
            requested.mode = derived.mode;
            if mask.contains(SetMetadataMask::MTIME) {
                requested.mtime = derived.mtime;
            }
            if mask.contains(SetMetadataMask::CTIME) {
                requested.ctime = derived.ctime;
            }
            mask.remove(SetMetadataMask::MODE);
            mask |= derived_mask & SetMetadataMask::MODE;
        }
        mask.insert(SetMetadataMask::KILL_PRIV);
    }
    let mut backing = context.backing_metadata_request(raw, &requested, mask)?;
    backing.size = len as i64;
    Ok((backing, mask))
}

/// Fallocate's internal size update is not a user ATTR_SIZE request. Only
/// actual mode/capability removal goes through notify_change mapping checks.
pub(crate) fn prepare_backing_fallocate_metadata(
    context: &super::permission::InodeOpContext,
    raw: &Metadata,
    size: usize,
    kill_capability: bool,
) -> Result<(Metadata, SetMetadataMask), SystemError> {
    let view = context.view_metadata(raw);
    let cred = context.cred.as_ref().ok_or(SystemError::EINVAL)?;
    let (requested, mut mask) =
        prepare_write_side_effect_metadata_with_cred(view.clone(), size, cred);
    if kill_capability {
        mask.insert(SetMetadataMask::KILL_PRIV);
    }
    if mask.intersects(SetMetadataMask::MODE | SetMetadataMask::KILL_PRIV) {
        context.validate_setattr_mapping(
            &view,
            &view,
            mask & (SetMetadataMask::MODE | SetMetadataMask::KILL_PRIV),
        )?;
    }
    let mut backing = raw.clone();
    super::merge_metadata_masked(&mut backing, &requested, mask);
    backing.size = size as i64;
    Ok((backing, mask))
}

pub(crate) fn prepare_write_side_effect_metadata_with_cred(
    mut md: Metadata,
    new_size: usize,
    cred: &Arc<Cred>,
) -> (Metadata, SetMetadataMask) {
    let now = crate::time::PosixTimeSpec::now();
    md.size = new_size as i64;
    md.mtime = now;
    md.ctime = now;
    let mut mask =
        SetMetadataMask::MTIME | SetMetadataMask::CTIME | SetMetadataMask::WRITE_SIDE_EFFECT;

    if !cred.has_capability_in_ns(
        &crate::process::namespace::user_namespace::INIT_USER_NAMESPACE,
        CAPFlags::CAP_FSETID,
    ) && md.file_type == FileType::File
        && md.mode.intersects(InodeMode::S_ISUID | InodeMode::S_ISGID)
    {
        let original_mode = md.mode;
        md.mode.remove(InodeMode::S_ISUID);

        if md.mode.contains(InodeMode::S_IXGRP)
            || (should_remove_sgid(md.mode, md.gid, cred)
                && !cred.has_capability_wrt_inode_uidgid(&md, CAPFlags::CAP_FSETID))
        {
            md.mode.remove(InodeMode::S_ISGID);
        }

        if md.mode != original_mode {
            mask.insert(SetMetadataMask::MODE);
        }
    }
    (md, mask)
}

/// 统一的 VFS 截断封装：对 inode 进行基本检查并调用 resize
/// - 目录返回 EISDIR
/// - 非普通文件返回 EINVAL
/// - 只读挂载返回 EROFS
#[inline(never)]
pub fn vfs_truncate(
    inode: Arc<dyn IndexNode>,
    len: usize,
) -> Result<(), crate::mm::allocation::MemoryAllocationError> {
    let lock_owner = current_file_lock_owner_id();
    vfs_truncate_inner(inode, len, |inode, metadata, mask| {
        inode.resize_with_metadata_result(len, lock_owner, metadata, mask)
    })
}

/// 基于已打开文件执行 VFS 截断，保留公共检查，并把 fd 私有数据传给文件系统。
#[inline(never)]
pub fn vfs_truncate_file<'a>(
    inode: Arc<dyn IndexNode>,
    len: usize,
    lock_owner: u64,
    data: impl FnOnce() -> MutexGuard<'a, FilePrivateData>,
) -> Result<(), crate::mm::allocation::MemoryAllocationError> {
    vfs_truncate_inner(inode, len, |inode, metadata, mask| {
        inode.resize_file_with_metadata_result(len, lock_owner, data(), metadata, mask)
    })
}

pub fn check_file_size_limit(new_size: usize) -> Result<(), SystemError> {
    check_file_size_limit_if(new_size, || Ok(true))
}

/// Check a user truncate against the EOF protected by the filesystem's size lock.
/// Only obtain EOF when it can change the limit decision.
pub(crate) fn check_truncate_size_limit(
    len: usize,
    mask: SetMetadataMask,
    current_size: impl FnOnce() -> Result<u64, SystemError>,
) -> Result<(), SystemError> {
    if mask.contains(SetMetadataMask::WRITE_SIDE_EFFECT) {
        check_file_size_limit_if(len, || Ok(len as u64 > current_size()?))?;
    }
    Ok(())
}

fn check_file_size_limit_if(
    new_size: usize,
    applies: impl FnOnce() -> Result<bool, SystemError>,
) -> Result<(), SystemError> {
    let limit = ProcessManager::current_pcb()
        .get_rlimit(RLimitID::Fsize)
        .rlim_cur;
    if new_size as u64 > limit && applies()? {
        return Err(file_size_limit_error());
    }
    Ok(())
}

/// Report an RLIMIT_FSIZE violation to the thread performing the operation.
pub(super) fn file_size_limit_error() -> SystemError {
    let _ = send_signal_to_current_thread(Signal::SIGXFSZ);
    SystemError::EFBIG
}

/// Generic resize-backed `fallocate(mode=0)` for real local regular files.
///
/// This helper provides DragonOS' compatibility guarantee that mode=0 makes the
/// file size at least `offset + len`. It is intentionally opt-in: pseudo
/// filesystems and protocol filesystems must keep returning EOPNOTSUPP or
/// provide their own fallocate implementation.
pub fn resize_based_fallocate(
    inode: &dyn IndexNode,
    mode: i32,
    offset: usize,
    len: usize,
    lock_owner: u64,
    attrib: &mut super::AttribStageObserver<'_>,
) -> Result<(), crate::mm::allocation::MemoryAllocationError> {
    resize_based_fallocate_with_context(
        inode,
        mode,
        offset,
        len,
        lock_owner,
        attrib,
        &super::permission::InodeOpContext::legacy(),
    )
}

pub fn resize_based_fallocate_with_context(
    inode: &dyn IndexNode,
    mode: i32,
    offset: usize,
    len: usize,
    lock_owner: u64,
    attrib: &mut super::AttribStageObserver<'_>,
    context: &super::permission::InodeOpContext,
) -> Result<(), crate::mm::allocation::MemoryAllocationError> {
    if mode != 0 {
        return Err(SystemError::EOPNOTSUPP_OR_ENOTSUP.into());
    }

    if len == 0 {
        return Err(SystemError::EINVAL.into());
    }

    let new_size = offset.checked_add(len).ok_or(SystemError::EFBIG)?;
    if new_size > isize::MAX as usize {
        return Err(SystemError::EFBIG.into());
    }

    let md = inode.metadata()?;
    if md.file_type != FileType::File {
        return Err(SystemError::EOPNOTSUPP_OR_ENOTSUP.into());
    }

    // The filesystem re-reads size and metadata inside its native mutation
    // lock. A VFS snapshot cannot safely decide whether a concurrent grow has
    // already satisfied the request or which privilege bits remain to clear.
    let mask =
        inode.fallocate_resize_atomic_with_inode_context(offset, new_size, lock_owner, context)?;
    if mask.contains(SetMetadataMask::MODE) {
        attrib.commit();
    }
    Ok(())
}

/// 基于已打开文件执行 VFS fallocate 公共检查，再分派给具体文件系统。
#[inline(never)]
pub fn vfs_fallocate_file(
    file: Arc<File>,
    mode: i32,
    offset: usize,
    len: usize,
) -> Result<(), crate::mm::allocation::MemoryAllocationError> {
    const FALLOC_FL_KEEP_SIZE: u32 = 0x01;
    const FALLOC_FL_PUNCH_HOLE: u32 = 0x02;
    const FALLOC_FL_COLLAPSE_RANGE: u32 = 0x08;
    const FALLOC_FL_ZERO_RANGE: u32 = 0x10;
    const FALLOC_FL_INSERT_RANGE: u32 = 0x20;
    const FALLOC_FL_UNSHARE_RANGE: u32 = 0x40;
    const FALLOC_FL_SUPPORTED_MASK: u32 = FALLOC_FL_KEEP_SIZE
        | FALLOC_FL_PUNCH_HOLE
        | FALLOC_FL_COLLAPSE_RANGE
        | FALLOC_FL_ZERO_RANGE
        | FALLOC_FL_INSERT_RANGE
        | FALLOC_FL_UNSHARE_RANGE;

    if len == 0 || offset > isize::MAX as usize || len > isize::MAX as usize {
        return Err(SystemError::EINVAL.into());
    }
    // VFS-layer s_maxbytes upper-bound guard (aligned with Linux do_fallocate): offset+len must not overflow or exceed isize::MAX.
    // Each filesystem implementation re-validates on its own, but the VFS layer should not leave a gap.
    let new_size = offset.checked_add(len).ok_or(SystemError::EFBIG)?;
    if new_size > isize::MAX as usize {
        return Err(SystemError::EFBIG.into());
    }

    let mode_bits = mode as u32;
    if mode < 0 || (mode_bits & !FALLOC_FL_SUPPORTED_MASK) != 0 {
        return Err(SystemError::EOPNOTSUPP_OR_ENOTSUP.into());
    }
    if (mode_bits & (FALLOC_FL_PUNCH_HOLE | FALLOC_FL_ZERO_RANGE))
        == (FALLOC_FL_PUNCH_HOLE | FALLOC_FL_ZERO_RANGE)
    {
        return Err(SystemError::EOPNOTSUPP_OR_ENOTSUP.into());
    }
    if (mode_bits & FALLOC_FL_PUNCH_HOLE) != 0 && (mode_bits & FALLOC_FL_KEEP_SIZE) == 0 {
        return Err(SystemError::EOPNOTSUPP_OR_ENOTSUP.into());
    }
    if (mode_bits & FALLOC_FL_COLLAPSE_RANGE) != 0 && (mode_bits & !FALLOC_FL_COLLAPSE_RANGE) != 0 {
        return Err(SystemError::EINVAL.into());
    }
    if (mode_bits & FALLOC_FL_INSERT_RANGE) != 0 && (mode_bits & !FALLOC_FL_INSERT_RANGE) != 0 {
        return Err(SystemError::EINVAL.into());
    }
    if (mode_bits & FALLOC_FL_UNSHARE_RANGE) != 0
        && (mode_bits & !(FALLOC_FL_UNSHARE_RANGE | FALLOC_FL_KEEP_SIZE)) != 0
    {
        return Err(SystemError::EINVAL.into());
    }

    let mode_flags = file.mode();
    if mode_flags.contains(FileMode::FMODE_PATH) {
        return Err(SystemError::EBADF.into());
    }
    if !mode_flags.contains(FileMode::FMODE_WRITE) || !mode_flags.can_write() {
        return Err(SystemError::EBADF.into());
    }

    let inode = file.inode();
    let md = inode.metadata()?;
    if md.flags.contains(InodeFlags::S_APPEND) && (mode_bits & !FALLOC_FL_KEEP_SIZE) != 0 {
        return Err(SystemError::EPERM.into());
    }
    if md.flags.contains(InodeFlags::S_IMMUTABLE) {
        return Err(SystemError::EPERM.into());
    }
    if md.flags.contains(InodeFlags::S_SWAPFILE) {
        return Err(SystemError::ETXTBSY.into());
    }

    let fs = inode.fs();
    if let Some(mfs) = fs.clone().downcast_arc::<MountFS>() {
        if mfs
            .mount_flags()
            .contains(crate::filesystem::vfs::mount::MountFlags::RDONLY)
        {
            return Err(SystemError::EROFS.into());
        }
    }

    match md.file_type {
        FileType::File | FileType::BlockDevice => {}
        FileType::Dir => return Err(SystemError::EISDIR.into()),
        FileType::Pipe => return Err(SystemError::ESPIPE.into()),
        _ => return Err(SystemError::ENODEV.into()),
    }

    let mut publish_attrib = || file.notify_dentry_event(FsEvent::ATTRIB);
    let mut attrib = super::AttribStageObserver::new(&mut publish_attrib);
    let r = inode.fallocate_file(
        mode,
        offset,
        len,
        current_file_lock_owner_id(),
        &mut attrib,
        file.private_data.lock(),
    );
    if r.is_ok() {
        file.notify_fs_event(FsEvent::MODIFY);
    }
    r
}
