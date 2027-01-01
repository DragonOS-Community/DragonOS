use crate::time::PosixTimeSpec;

use super::{
    fcntl::AtFlags, file::FileFlags, mount::MountFlags, utils::OpenHowResolve, InodeMode,
    SuperBlock,
};
mod dup2;
mod faccessat2;
mod link_utils;
mod mknod_utils;
mod newfstat;
mod open_utils;
mod pread_common;
use super::read_buffer;
mod readlink_at;
mod rename_utils;
mod sys_chdir;
mod sys_chroot;
mod sys_close;
mod sys_close_range;
mod sys_dup;
mod sys_dup3;
#[cfg(target_arch = "x86_64")]
mod sys_eventfd;
mod sys_eventfd2;
mod sys_faccessat;
mod sys_faccessat2;
mod sys_fallocate;
mod sys_fchdir;
mod sys_fchmod;
mod sys_fchmodat;
mod sys_fchmodat2;
mod sys_fchown;
mod sys_fchownat;
mod sys_fcntl;
mod sys_flock;
mod sys_fstatfs;
mod sys_ftruncate;
mod sys_getcwd;
mod sys_getdents;
mod sys_ioctl;
mod sys_linkat;
mod sys_lseek;
mod sys_memfd_create;
mod sys_mkdirat;
pub mod sys_mknodat;
mod sys_openat;
mod sys_openat2;
mod sys_pivot_root;
#[cfg(target_arch = "x86_64")]
mod sys_poll;
mod sys_ppoll;
mod sys_pread64;
mod sys_preadv;
mod sys_preadv2;
mod sys_pselect6;
mod sys_pwrite64;
mod sys_pwritev;
mod sys_pwritev2;
mod sys_read;
mod sys_readlinkat;
mod sys_readv;
mod sys_renameat2;
mod sys_select;
mod sys_statfs;
mod sys_statx;
mod sys_symlinkat;
mod sys_timerfd;
mod sys_truncate;
mod sys_unlinkat;
#[cfg(target_arch = "x86_64")]
mod sys_utime;
mod sys_utimensat;
mod sys_write;
mod sys_writev;
mod transfer_offset;
mod utimensat;

mod epoll_utils;
mod sys_epoll_create1;
mod sys_epoll_ctl;
mod sys_epoll_pwait;
mod sys_epoll_pwait2;

pub mod symlink_utils;
mod sys_copy_file_range;
#[cfg(any(target_arch = "x86_64", target_arch = "riscv64"))]
mod sys_fstat;
mod sys_fsync;
pub mod sys_mount;
mod sys_mount_api;
mod sys_mount_attributes;
mod sys_sendfile;
mod sys_splice;
mod sys_sync;
mod sys_sync_file_range;
mod sys_tee;
pub mod sys_umount2;

#[cfg(target_arch = "x86_64")]
mod sys_access;
#[cfg(target_arch = "x86_64")]
mod sys_chmod;
#[cfg(target_arch = "x86_64")]
mod sys_chown;
#[cfg(target_arch = "x86_64")]
mod sys_dup2;
#[cfg(target_arch = "x86_64")]
mod sys_epoll_create;
#[cfg(target_arch = "x86_64")]
mod sys_epoll_wait;

#[cfg(target_arch = "x86_64")]
mod sys_creat;
#[cfg(target_arch = "x86_64")]
mod sys_futimesat;
#[cfg(target_arch = "x86_64")]
mod sys_lchown;
#[cfg(target_arch = "x86_64")]
mod sys_link;
#[cfg(target_arch = "x86_64")]
mod sys_lstat;
#[cfg(target_arch = "x86_64")]
mod sys_mkdir;
#[cfg(target_arch = "x86_64")]
mod sys_mknod;
#[cfg(any(target_arch = "x86_64", target_arch = "riscv64"))]
mod sys_newfstatat;
#[cfg(target_arch = "x86_64")]
mod sys_open;
#[cfg(target_arch = "x86_64")]
mod sys_readlink;
#[cfg(target_arch = "x86_64")]
mod sys_rename;
#[cfg(target_arch = "x86_64")]
mod sys_renameat;
#[cfg(target_arch = "x86_64")]
mod sys_rmdir;
#[cfg(target_arch = "x86_64")]
mod sys_stat;
#[cfg(target_arch = "x86_64")]
mod sys_symlink;
#[cfg(target_arch = "x86_64")]
mod sys_unlink;
#[cfg(target_arch = "x86_64")]
mod sys_utimes;

mod sys_fgetxattr;
mod sys_flistxattr;
mod sys_fremovexattr;
mod sys_fsetxattr;
mod sys_getxattr;
mod sys_lgetxattr;
mod sys_listxattr;
mod sys_llistxattr;
mod sys_lremovexattr;
mod sys_lsetxattr;
mod sys_removexattr;
mod sys_setxattr;
mod xattr_utils;

pub const SEEK_SET: u32 = 0;
pub const SEEK_CUR: u32 = 1;
pub const SEEK_END: u32 = 2;
pub const SEEK_DATA: u32 = 3;
pub const SEEK_HOLE: u32 = 4;
pub const SEEK_MAX: u32 = SEEK_HOLE;

bitflags! {
    /// Flags used in the `renameat2` system call.
    ///
    /// Reference: <https://elixir.bootlin.com/linux/v6.16.3/source/include/uapi/linux/fcntl.h#L140-L143>.
    ///
    /// Reference: <https://man7.org/linux/man-pages/man2/renameat.2.html>.
    pub struct RenameFlags: u32 {
        const NOREPLACE = 1 << 0;
        const EXCHANGE  = 1 << 1;
        const WHITEOUT  = 1 << 2;
    }
}

#[repr(C)]
#[derive(Clone, Copy)]
/// # 文件信息结构体X
pub struct PosixStatx {
    /* 0x00 */
    pub stx_mask: PosixStatxMask,
    /// 文件系统块大小
    pub stx_blksize: u32,
    /// Flags conveying information about the file [uncond]
    pub stx_attributes: StxAttributes,
    /* 0x10 */
    /// 硬链接数
    pub stx_nlink: u32,
    /// 所有者用户ID
    pub stx_uid: u32,
    /// 所有者组ID
    pub stx_gid: u32,
    /// 文件权限
    pub stx_mode: InodeMode,

    /* 0x20 */
    /// inode号
    pub stx_inode: u64,
    /// 文件大小
    pub stx_size: i64,
    /// 分配的512B块数
    pub stx_blocks: u64,
    /// Mask to show what's supported in stx_attributes
    pub stx_attributes_mask: StxAttributes,

    /* 0x40 */
    /// 最后访问时间
    pub stx_atime: PosixTimeSpec,
    /// 文件创建时间
    pub stx_btime: PosixTimeSpec,
    /// 最后状态变化时间
    pub stx_ctime: PosixTimeSpec,
    /// 最后修改时间
    pub stx_mtime: PosixTimeSpec,

    /* 0x80 */
    /// 主设备ID
    pub stx_rdev_major: u32,
    /// 次设备ID
    pub stx_rdev_minor: u32,
    /// 主硬件设备ID
    pub stx_dev_major: u32,
    /// 次硬件设备ID
    pub stx_dev_minor: u32,

    /* 0x90 */
    pub stx_mnt_id: u64,
    pub stx_dio_mem_align: u32,
    pub stx_dio_offset_align: u32,
}

impl PosixStatx {
    #[inline(never)]
    pub(super) fn new() -> Self {
        Self {
            stx_mask: PosixStatxMask::STATX_BASIC_STATS,
            stx_blksize: 0,
            stx_attributes: StxAttributes::STATX_ATTR_APPEND,
            stx_nlink: 0,
            stx_uid: 0,
            stx_gid: 0,
            stx_mode: InodeMode { bits: 0 },
            stx_inode: 0,
            stx_size: 0,
            stx_blocks: 0,
            stx_attributes_mask: StxAttributes::STATX_ATTR_APPEND,
            stx_atime: PosixTimeSpec {
                tv_sec: 0,
                tv_nsec: 0,
            },
            stx_btime: PosixTimeSpec {
                tv_sec: 0,
                tv_nsec: 0,
            },
            stx_ctime: PosixTimeSpec {
                tv_sec: 0,
                tv_nsec: 0,
            },
            stx_mtime: PosixTimeSpec {
                tv_sec: 0,
                tv_nsec: 0,
            },
            stx_rdev_major: 0,
            stx_rdev_minor: 0,
            stx_dev_major: 0,
            stx_dev_minor: 0,
            stx_mnt_id: 0,
            stx_dio_mem_align: 0,
            stx_dio_offset_align: 0,
        }
    }
}

bitflags! {
    pub struct PosixStatxMask: u32{
        ///  Want stx_mode & S_IFMT
        const STATX_TYPE = 0x00000001;

        /// Want stx_mode & ~S_IFMT
        const STATX_MODE = 0x00000002;

        /// Want stx_nlink
        const STATX_NLINK = 0x00000004;

        /// Want stx_uid
        const STATX_UID = 0x00000008;

        /// Want stx_gid
        const STATX_GID = 0x00000010;

        /// Want stx_atime
        const STATX_ATIME = 0x00000020;

        /// Want stx_mtime
        const STATX_MTIME = 0x00000040;

        /// Want stx_ctime
        const STATX_CTIME = 0x00000080;

        /// Want stx_ino
        const STATX_INO = 0x00000100;

        /// Want stx_size
        const STATX_SIZE = 0x00000200;

        /// Want stx_blocks
        const STATX_BLOCKS = 0x00000400;

        /// [All of the above]
        const STATX_BASIC_STATS = 0x000007ff;

        /// Want stx_btime
        const STATX_BTIME = 0x00000800;

        /// The same as STATX_BASIC_STATS | STATX_BTIME.
        /// It is deprecated and should not be used.
        const STATX_ALL = 0x00000fff;

        /// Want stx_mnt_id (since Linux 5.8)
        const STATX_MNT_ID = 0x00001000;

        /// Want stx_dio_mem_align and stx_dio_offset_align
        /// (since Linux 6.1; support varies by filesystem)
        const STATX_DIOALIGN = 0x00002000;

        /// Reserved for future struct statx expansion
        const STATX_RESERVED = 0x80000000;

        /// Want/got stx_change_attr
        const STATX_CHANGE_COOKIE = 0x40000000;
    }
}

bitflags! {
    pub struct StxAttributes: u64 {
        /// 文件被文件系统压缩
        const STATX_ATTR_COMPRESSED = 0x00000004;
        /// 文件被标记为不可修改
        const STATX_ATTR_IMMUTABLE = 0x00000010;
        /// 文件是只追加写入的
        const STATX_ATTR_APPEND = 0x00000020;
        /// 文件不会被备份
        const STATX_ATTR_NODUMP = 0x00000040;
        /// 文件需要密钥才能在文件系统中解密
        const STATX_ATTR_ENCRYPTED = 0x00000800;
        /// 目录是自动挂载触发器
        const STATX_ATTR_AUTOMOUNT = 0x00001000;
        /// 目录是挂载点的根目录
        const STATX_ATTR_MOUNT_ROOT = 0x00002000;
        /// 文件受到 Verity 保护
        const STATX_ATTR_VERITY = 0x00100000;
        /// 文件当前处于 DAX 状态 CPU直接访问
        const STATX_ATTR_DAX = 0x00200000;
        /// version monotonically increases
        const STATX_ATTR_CHANGE_MONOTONIC = 0x8000000000000000;
    }
}

bitflags! {
    pub struct UtimensFlags: u32 {
        /// 不需要解释符号链接
        const AT_SYMLINK_NOFOLLOW = 0x100;
    }
}

bitflags! {
    /// Flags reported in `statfs(2)`'s `f_flags`.
    ///
    /// Values are the Linux UAPI ones from `include/linux/statfs.h`. They are
    /// not reusable copies of `MountFlags`: the kernel translates mount and
    /// superblock flags before exposing them, and several values differ
    /// (`MS_NOSYMFOLLOW` is 0x100 while `ST_NOSYMFOLLOW` is 0x2000).
    pub struct StatFsFlags: u64 {
        const RDONLY = 0x0001;
        const NOSUID = 0x0002;
        const NODEV = 0x0004;
        const NOEXEC = 0x0008;
        const SYNCHRONOUS = 0x0010;
        const VALID = 0x0020;
        const MANDLOCK = 0x0040;
        const NOATIME = 0x0400;
        const NODIRATIME = 0x0800;
        const RELATIME = 0x1000;
        const NOSYMFOLLOW = 0x2000;
    }
}

impl StatFsFlags {
    /// Translate the VFS flag word returned in `SuperBlock::flags`.
    ///
    /// `MountFS` fills that field with the merged per-mount and superblock
    /// flags, so this mirrors Linux's `calculate_f_flags()`. The superblock
    /// having provided a statfs view is what `ST_VALID` advertises, so it is
    /// always set. Only flags with a `ST_*` representation are exposed;
    /// `MS_DIRSYNC` is intentionally omitted because Linux does not translate
    /// it either (0x0080 belongs to `ST_WRITE`).
    fn from_vfs_flags(flags: u64) -> Self {
        let flags = MountFlags::from_bits_truncate(flags as u32);
        let mut f_flags = StatFsFlags::VALID;
        if flags.contains(MountFlags::RDONLY) {
            f_flags |= StatFsFlags::RDONLY;
        }
        if flags.contains(MountFlags::NOSUID) {
            f_flags |= StatFsFlags::NOSUID;
        }
        if flags.contains(MountFlags::NODEV) {
            f_flags |= StatFsFlags::NODEV;
        }
        if flags.contains(MountFlags::NOEXEC) {
            f_flags |= StatFsFlags::NOEXEC;
        }
        if flags.contains(MountFlags::SYNCHRONOUS) {
            f_flags |= StatFsFlags::SYNCHRONOUS;
        }
        if flags.contains(MountFlags::MANDLOCK) {
            f_flags |= StatFsFlags::MANDLOCK;
        }
        if flags.contains(MountFlags::NOATIME) {
            f_flags |= StatFsFlags::NOATIME;
        }
        if flags.contains(MountFlags::NODIRATIME) {
            f_flags |= StatFsFlags::NODIRATIME;
        }
        if flags.contains(MountFlags::RELATIME) {
            f_flags |= StatFsFlags::RELATIME;
        }
        if flags.contains(MountFlags::NOSYMFOLLOW) {
            f_flags |= StatFsFlags::NOSYMFOLLOW;
        }
        f_flags
    }
}

#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct PosixStatfs {
    f_type: u64,
    f_bsize: u64,
    f_blocks: u64,
    f_bfree: u64,
    f_bavail: u64,
    f_files: u64,
    f_ffree: u64,
    f_fsid: u64,
    f_namelen: u64,
    f_frsize: u64,
    f_flags: u64,
    f_spare: [u64; 4],
}

impl From<SuperBlock> for PosixStatfs {
    fn from(super_block: SuperBlock) -> Self {
        Self {
            f_type: super_block.magic.bits,
            f_bsize: super_block.bsize,
            f_blocks: super_block.blocks,
            f_bfree: super_block.bfree,
            f_bavail: super_block.bavail,
            f_files: super_block.files,
            f_ffree: super_block.ffree,
            f_fsid: super_block.fsid,
            f_namelen: super_block.namelen,
            // Match Linux statfs_by_dentry(): fall back to f_bsize when f_frsize is unset.
            f_frsize: if super_block.frsize == 0 {
                super_block.bsize
            } else {
                super_block.frsize
            },
            f_flags: StatFsFlags::from_vfs_flags(super_block.flags).bits(),
            f_spare: [0u64; 4],
        }
    }
}
///
///  Arguments for how openat2(2) should open the target path. If only @flags and
///  @mode are non-zero, then openat2(2) operates very similarly to openat(2).
///
///  However, unlike openat(2), unknown or invalid bits in @flags result in
///  -EINVAL rather than being silently ignored. @mode must be zero unless one of
///  {O_CREAT, O_TMPFILE} are set.
///
/// ## 成员变量
///
/// - flags: O_* flags.
/// - mode: O_CREAT/O_TMPFILE file mode.
/// - resolve: RESOLVE_* flags.
#[derive(Debug, Clone, Copy)]
#[repr(C)]
pub struct PosixOpenHow {
    pub flags: u64,
    pub mode: u64,
    pub resolve: u64,
}

impl PosixOpenHow {
    #[allow(dead_code)]
    pub fn new(flags: u64, mode: u64, resolve: u64) -> Self {
        Self {
            flags,
            mode,
            resolve,
        }
    }
}

#[allow(dead_code)]
#[derive(Debug, Clone, Copy)]
pub struct OpenHow {
    pub o_flags: FileFlags,
    pub mode: InodeMode,
    pub resolve: OpenHowResolve,
}

impl OpenHow {
    pub fn new(mut o_flags: FileFlags, mut mode: InodeMode, resolve: OpenHowResolve) -> Self {
        if !o_flags.intersects(FileFlags::O_CREAT | FileFlags::__O_TMPFILE) {
            mode = InodeMode::empty();
        }

        if o_flags.contains(FileFlags::O_PATH) {
            o_flags = o_flags.intersection(FileFlags::O_PATH_FLAGS);
        }

        Self {
            o_flags,
            mode,
            resolve,
        }
    }
}

bitflags! {
    /// splice 系统调用的标志位
    /// 参考: linux/include/uapi/linux/splice.h
    pub struct SpliceFlags: u32 {
        /// 尝试移动页面而非复制（当前阶段忽略，为未来零拷贝预留）
        const SPLICE_F_MOVE = 0x01;
        /// 非阻塞模式：不要在管道拼接时阻塞
        const SPLICE_F_NONBLOCK = 0x02;
        /// 预期更多数据（当前阶段忽略）
        const SPLICE_F_MORE = 0x04;
        /// 传递页面无需释放（当前阶段忽略）
        const SPLICE_F_GIFT = 0x08;
    }
}

#[cfg(all(
    feature = "mm_selftest",
    any(target_arch = "x86_64", target_arch = "riscv64")
))]
pub(crate) use xattr_utils::selftest_report as xattr_syscall_selftest_report;

#[cfg(all(
    feature = "mm_selftest",
    any(target_arch = "x86_64", target_arch = "riscv64")
))]
pub(crate) use read_buffer::selftest_report as read_buffer_selftest_report;

#[cfg(feature = "mm_selftest")]
pub(crate) use sys_read::count_selftest as read_count_selftest;
