use super::{
    file::{CreatedFile, File, FileFlags, PreopenedFile},
    utils::DName,
    DelegatedWriteResult, DirectoryEntry, FilePrivateData, FileSystem, FileType, IndexNode,
    InodeId, InodeMode, InodeRetentionKind, LinkRemovalOutcome, PollableInode, RenameOutcome,
    SetMetadataMask, SuperBlock, VmaOpenRollback, WriteSyncIntent,
};
use crate::{
    driver::base::device::device_number::{DeviceNumber, Major},
    exception::workqueue::{schedule_embedded, EmbeddedWork, WorkLink},
    filesystem::{
        fsnotify::{
            self, FsNotifyObjectId, FsNotifyObjectState, FsNotifyTarget, MountedFsNotifyPresence,
        },
        page_cache::PageCache,
        vfs::{fcntl::AtFlags, syscall::RenameFlags, vcore::do_mkdir_at},
    },
    libs::{
        casting::DowncastArc,
        errseq::{ErrSeq, ErrSeqValue},
        mutex::{Mutex, MutexGuard},
        resource_wait::{ResourceMutex, ResourceMutexGuard},
        rwsem::{ResourceRwSem, RwSem, RwSemReadGuard, RwSemWriteGuard},
        spinlock::SpinLock,
        wait_queue::WaitQueue,
    },
    mm::{fault::PageFaultMessage, VirtRegion, VmFaultReason, VmFlags},
    process::{
        namespace::{
            mnt::MntNamespace,
            propagation::{
                abort_mount_propagation, commit_mount_propagation_locked, detach_mount_propagation,
                ensure_subtree_shared, inherit_bind_mount_propagation,
                prepare_mount_propagation_locked, propagate_umount_sources,
                propagation_umount_busy, MountPropagation, PreparedRegistrations,
            },
            user_namespace::UserNamespace,
        },
        ProcessManager,
    },
};
use alloc::{
    boxed::Box,
    collections::BTreeMap,
    string::{String, ToString},
    sync::{Arc, Weak},
    vec::Vec,
};
use core::{
    any::Any,
    cell::RefCell,
    fmt::Debug,
    hash::Hash,
    sync::atomic::{compiler_fence, AtomicBool, AtomicU32, AtomicUsize, Ordering},
};
use hashbrown::HashMap;
use ida::IdAllocator;
use lazy_static::lazy_static;
use system_error::SystemError;

pub mod attributes;
mod filecaps;
pub mod idmap;
mod operations;
mod selftest;
mod superblock_lifecycle;
pub(crate) use superblock_lifecycle::SuperBlockActiveGuard;
pub mod writer;
pub(crate) use selftest::run_mount_wrapper_cache_debug_selftest;
#[cfg(feature = "mm_selftest")]
pub(crate) use selftest::{run_cached_lookup_debug_selftest, run_forced_readonly_debug_selftest};

/// Serializes mount pin admission against multi-mount busy preflight and
/// detach, including propagation peers in other namespaces.
///
/// Mount topology and propagation code acquires locks in this order:
/// lifecycle -> namespace -> dentry mount gates (ordered by dentry ID) ->
/// dentry topology snapshot -> parent mountpoints -> peer registry -> one
/// mount's propagation state -> propagation group allocator.
/// A lower layer must never acquire the lifecycle/topology layers in reverse.
pub(crate) static MOUNT_LIFECYCLE_LOCK: ResourceMutex<()> = ResourceMutex::new(());
static NEXT_SUPERBLOCK_FSNOTIFY_ID: AtomicUsize = AtomicUsize::new(1);
/// Changes only for committed dentry/mount topology writes. Scoped pathname
/// walks compare snapshots while holding both topology locks; ordinary lookup
/// and mount pin admission must not advance it.
static TOPOLOGY_EPOCH: AtomicUsize = AtomicUsize::new(0);

#[inline]
fn advance_topology_epoch() {
    TOPOLOGY_EPOCH.fetch_add(1, Ordering::Release);
}

pub(crate) fn topology_epoch_snapshot() -> usize {
    let _topology = lock_mount_topology();
    TOPOLOGY_EPOCH.load(Ordering::Acquire)
}

/// Validate a scoped path against the same mount/dentry snapshot as the epoch.
pub(crate) fn validate_scoped_path(
    root: &Arc<MountFSInode>,
    path: &Arc<MountFSInode>,
    epoch: usize,
) -> Result<bool, SystemError> {
    let _topology = lock_mount_topology();
    if TOPOLOGY_EPOCH.load(Ordering::Acquire) != epoch {
        return Err(SystemError::EAGAIN_OR_EWOULDBLOCK);
    }
    path.is_descendant_of_snapshot(root)
}

lazy_static! {
    /// Serializes pathname rendering against alias rename/disconnect. Mount
    /// topology is protected separately by `MOUNT_LIFECYCLE_LOCK`; readers
    /// acquire it first when both are needed.
    static ref DENTRY_TOPOLOGY_LOCK: RwSem<()> = RwSem::new(());
}

/// Stable snapshot of both mount edges and dentry parent/name relationships.
///
/// Keep the field order in sync with the required release order: Rust drops
/// fields in declaration order, so the dentry reader is released before the
/// outer mount-lifecycle mutex.
pub struct MountTopologyGuard {
    _dentries: RwSemReadGuard<'static, ()>,
    _mounts: ResourceMutexGuard<'static, ()>,
}

/// First stage of a mount-topology transaction.
///
/// Edge commits which also need dentry mount gates use this capability to
/// acquire those gates before completing the dentry topology snapshot.
pub(crate) struct MountLifecycleGuard {
    mounts: ResourceMutexGuard<'static, ()>,
}

/// Proof that every dentry gate used by one mount-edge commit is held.
/// The fields are private so only the gate-set helper can construct it.
pub(crate) struct MountEdgeCommitToken {
    dentries: [Option<DentryId>; 3],
}

impl MountEdgeCommitToken {
    fn covers(&self, mountpoint: &MountFSInode) -> bool {
        let id = mountpoint.dentry.id;
        self.dentries.iter().flatten().any(|entry| *entry == id)
    }
}

pub(crate) fn lock_mount_lifecycle() -> MountLifecycleGuard {
    MountLifecycleGuard {
        mounts: MOUNT_LIFECYCLE_LOCK.lock(),
    }
}

/// Acquire the complete VFS topology snapshot in the canonical lock order.
pub(crate) fn lock_mount_topology() -> MountTopologyGuard {
    lock_mount_lifecycle().complete()
}

impl MountLifecycleGuard {
    fn complete(self) -> MountTopologyGuard {
        let dentries = DENTRY_TOPOLOGY_LOCK.read();
        MountTopologyGuard {
            _dentries: dentries,
            _mounts: self.mounts,
        }
    }

    /// Lock every dentry gate touched by an exact edge commit before taking
    /// the dentry snapshot. Directory mutations hold the same gate while
    /// acquiring the topology writer, so waiting for a gate under a read
    /// snapshot would invert that order.
    pub(crate) fn commit_mount_edges(
        self,
        mountpoints: [Option<Arc<MountFSInode>>; 3],
        operation: impl FnOnce(&MountEdgeCommitToken) -> Result<(), SystemError>,
    ) -> Result<MountTopologyGuard, SystemError> {
        let mounts = self.mounts;
        let dentries = mountpoints.map(|mountpoint| mountpoint.map(|inode| inode.dentry.clone()));
        with_dentry_mount_gate_set(dentries, |token| {
            let snapshot = DENTRY_TOPOLOGY_LOCK.read();
            operation(token)?;
            Ok(MountTopologyGuard {
                _dentries: snapshot,
                _mounts: mounts,
            })
        })
    }
}

fn with_dentry_mount_gate_set<T>(
    mut dentries: [Option<Arc<VfsDentry>>; 3],
    operation: impl FnOnce(&MountEdgeCommitToken) -> T,
) -> T {
    dentries.sort_unstable_by_key(|entry| {
        entry
            .as_ref()
            .map(|dentry| dentry.id.0)
            .unwrap_or(usize::MAX)
    });

    let mut unique: [Option<Arc<VfsDentry>>; 3] = [None, None, None];
    let mut count = 0;
    for dentry in dentries.into_iter().flatten() {
        if count == 0
            || unique[count - 1]
                .as_ref()
                .is_none_or(|previous| previous.id != dentry.id)
        {
            unique[count] = Some(dentry);
            count += 1;
        }
    }
    let token = MountEdgeCommitToken {
        dentries: unique
            .each_ref()
            .map(|entry| entry.as_ref().map(|dentry| dentry.id)),
    };

    match count {
        0 => operation(&token),
        1 => {
            let _first = unique[0].as_ref().unwrap().mount_gate.lock();
            operation(&token)
        }
        2 => {
            let _first = unique[0].as_ref().unwrap().mount_gate.lock();
            let _second = unique[1].as_ref().unwrap().mount_gate.lock();
            operation(&token)
        }
        3 => {
            let _first = unique[0].as_ref().unwrap().mount_gate.lock();
            let _second = unique[1].as_ref().unwrap().mount_gate.lock();
            let _third = unique[2].as_ref().unwrap().mount_gate.lock();
            operation(&token)
        }
        _ => unreachable!(),
    }
}

/// Capability for one layered directory mutation to acquire the global dentry
/// topology write lock exactly once.  Acquisition is deliberately lazy:
/// layered filesystems may prepare a copy-up before the innermost backing
/// filesystem reaches its namespace commit, avoiding both a copy-up/global-lock
/// inversion and holding a system-wide lock across file-data I/O.
pub struct DentryMutationContext<'a> {
    guard: RefCell<Option<RwSemWriteGuard<'a, ()>>>,
    writers: RefCell<Vec<writer::MountWriteGuard>>,
}

type RenamePreCommit<'a> =
    dyn FnMut(&Arc<dyn IndexNode>, Option<&Arc<dyn IndexNode>>) -> Result<(), SystemError> + 'a;
type RenamePostCommit<'a> = dyn FnMut(&FsNotifyTarget, Option<&FsNotifyTarget>) + 'a;

#[derive(Default)]
struct RenameCommitHooks<'a> {
    pre_commit: Option<&'a mut RenamePreCommit<'a>>,
    post_commit: Option<&'a mut RenamePostCommit<'a>>,
}

#[derive(Clone, Copy)]
struct RenameNotifyTargetSeed {
    id: FsNotifyObjectId,
    is_dir: bool,
}

struct RegisteredDentryLookup {
    dentry: Option<Arc<VfsDentry>>,
    inode: InodeId,
    generation: u64,
    file_type: FileType,
}

impl DentryMutationContext<'static> {
    fn new() -> Self {
        Self {
            guard: RefCell::new(None),
            writers: RefCell::new(Vec::new()),
        }
    }
}

impl DentryMutationContext<'_> {
    fn admit_mount(&self, mount: &Arc<MountFS>) -> Result<(), SystemError> {
        if self
            .writers
            .borrow()
            .iter()
            .any(|writer| writer.covers(mount))
        {
            // An existing token prevents a successful mount hold. Recheck
            // readonly for emergency/forced superblock transitions.
            return if mount.is_readonly() {
                Err(SystemError::EROFS)
            } else {
                Ok(())
            };
        }
        assert!(
            self.guard.borrow().is_none(),
            "new mount writer after topology commit"
        );
        let writer = mount.want_write()?;
        let mut writers = self.writers.borrow_mut();
        writers.try_reserve(1).map_err(|_| SystemError::ENOMEM)?;
        writers.push(writer);
        Ok(())
    }
    /// Enter the namespace commit phase.  The guard remains owned by this
    /// context until the outermost mount wrapper has updated every alias.
    pub(crate) fn ensure_locked(&self) {
        let mut guard = self.guard.borrow_mut();
        if guard.is_none() {
            *guard = Some(DENTRY_TOPOLOGY_LOCK.write());
        }
    }

    fn release_locked(&self) {
        if let Some(guard) = self.guard.borrow_mut().take() {
            advance_topology_epoch();
            drop(guard);
        }
    }
}

impl Drop for DentryMutationContext<'_> {
    fn drop(&mut self) {
        // Many successful paths let the context's field drop release the
        // writer implicitly. Publish before that unlock, not afterwards.
        if self.guard.get_mut().is_some() {
            advance_topology_epoch();
        }
    }
}

pub(crate) fn with_topology_snapshot<T>(f: impl FnOnce() -> T) -> T {
    let _topology = lock_mount_topology();
    f()
}

bitflags! {
    /// Mount flags for filesystem independent mount options
    /// These flags correspond to the MS_* constants in Linux
    ///
    /// Reference: https://code.dragonos.org.cn/xref/linux-6.6.21/include/uapi/linux/mount.h#13
    pub struct MountFlags: u32 {
        /// Mount read-only (MS_RDONLY)
        const RDONLY = 1;
        /// Ignore suid and sgid bits (MS_NOSUID)
        const NOSUID = 2;
        /// Disallow access to device special files (MS_NODEV)
        const NODEV = 4;
        /// Disallow program execution (MS_NOEXEC)
        const NOEXEC = 8;
        /// Writes are synced at once (MS_SYNCHRONOUS)
        const SYNCHRONOUS = 16;
        /// Alter flags of a mounted FS (MS_REMOUNT)
        const REMOUNT = 32;
        /// Allow mandatory locks on an FS (MS_MANDLOCK)
        const MANDLOCK = 64;
        /// Directory modifications are synchronous (MS_DIRSYNC)
        const DIRSYNC = 128;
        /// Do not follow symlinks (MS_NOSYMFOLLOW)
        const NOSYMFOLLOW = 256;
        /// Do not update access times (MS_NOATIME)
        const NOATIME = 1024;
        /// Do not update directory access times (MS_NODIRATIME)
        const NODIRATIME = 2048;
        /// Bind mount (MS_BIND)
        const BIND = 4096;
        /// Move mount (MS_MOVE)
        const MOVE = 8192;
        /// Recursive mount (MS_REC)
        const REC = 16384;
        /// Silent mount (MS_SILENT, deprecated MS_VERBOSE)
        const SILENT = 32768;
        /// VFS does not apply the umask (MS_POSIXACL)
        const POSIXACL = 1 << 16;
        /// Change to unbindable (MS_UNBINDABLE)
        const UNBINDABLE = 1 << 17;
        /// Change to private (MS_PRIVATE)
        const PRIVATE = 1 << 18;
        /// Change to slave (MS_SLAVE)
        const SLAVE = 1 << 19;
        /// Change to shared (MS_SHARED)
        const SHARED = 1 << 20;
        /// Update atime relative to mtime/ctime (MS_RELATIME)
        const RELATIME = 1 << 21;
        /// This is a kern_mount call (MS_KERNMOUNT)
        const KERNMOUNT = 1 << 22;
        /// Update inode I_version field (MS_I_VERSION)
        const I_VERSION = 1 << 23;
        /// Always perform atime updates (MS_STRICTATIME)
        const STRICTATIME = 1 << 24;
        /// Update the on-disk [acm]times lazily (MS_LAZYTIME)
        const LAZYTIME = 1 << 25;
        /// This is a submount (MS_SUBMOUNT)
        const SUBMOUNT = 1 << 26;
        /// Do not allow remote locking (MS_NOREMOTELOCK)
        const NOREMOTELOCK = 1 << 27;
        /// Do not perform security checks (MS_NOSEC)
        const NOSEC = 1 << 28;
        /// This mount has been created by the kernel (MS_BORN)
        const BORN = 1 << 29;
        /// This mount is active (MS_ACTIVE)
        const ACTIVE = 1 << 30;
        /// Mount flags not allowed from userspace (MS_NOUSER)
        const NOUSER = 1 << 31;

        /// Superblock flags that can be altered by MS_REMOUNT
        const RMT_MASK = MountFlags::RDONLY.bits() |
            MountFlags::SYNCHRONOUS.bits() |
            MountFlags::MANDLOCK.bits() |
            MountFlags::I_VERSION.bits() |
            MountFlags::LAZYTIME.bits();

        const SB_SETTABLE_MASK = MountFlags::RDONLY.bits()
            | MountFlags::SYNCHRONOUS.bits()
            | MountFlags::MANDLOCK.bits()
            | MountFlags::DIRSYNC.bits()
            | MountFlags::SILENT.bits()
            | MountFlags::POSIXACL.bits()
            | MountFlags::I_VERSION.bits()
            | MountFlags::LAZYTIME.bits();

        /// Old magic mount flag and mask
        const MGC_VAL = 0xC0ED0000; // Magic value for mount flags
        const MGC_MASK = 0xFFFF0000; // Mask for magic mount flags

        /// Set of mount flags that userspace can modify via MS_REMOUNT.
        const MNT_USER_SETTABLE_MASK = MountFlags::RDONLY.bits()
            | MountFlags::NOSUID.bits()
            | MountFlags::NODEV.bits()
            | MountFlags::NOEXEC.bits()
            | MountFlags::NOATIME.bits()
            | MountFlags::NODIRATIME.bits()
            | MountFlags::RELATIME.bits()
            | MountFlags::NOSYMFOLLOW.bits();

        const MNT_ATIME_MASK = MountFlags::NOATIME.bits()
            | MountFlags::NODIRATIME.bits()
            | MountFlags::RELATIME.bits();
    }
}

impl MountFlags {
    /// `ro` or `rw` token for proc mount options.
    pub fn proc_rw_token(&self) -> &'static str {
        if self.contains(MountFlags::RDONLY) {
            "ro"
        } else {
            "rw"
        }
    }

    /// Per-mount options excluding rw and super-block flags.
    pub fn proc_per_mount_options(&self) -> String {
        let mut options = Vec::new();

        if self.contains(MountFlags::NOSUID) {
            options.push("nosuid");
        }
        if self.contains(MountFlags::NODEV) {
            options.push("nodev");
        }
        if self.contains(MountFlags::NOEXEC) {
            options.push("noexec");
        }
        if self.contains(MountFlags::NOSYMFOLLOW) {
            options.push("nosymfollow");
        }
        if self.contains(MountFlags::NOATIME) {
            options.push("noatime");
        }
        if self.contains(MountFlags::NODIRATIME) {
            options.push("nodiratime");
        }
        if self.contains(MountFlags::RELATIME) {
            options.push("relatime");
        }
        if self.contains(MountFlags::STRICTATIME) {
            options.push("strictatime");
        }

        options.join(",")
    }

    /// Super-block options excluding rw and per-mount flags.
    pub fn proc_super_block_options(&self) -> String {
        let mut options = Vec::new();

        if self.contains(MountFlags::SYNCHRONOUS) {
            options.push("sync");
        }
        if self.contains(MountFlags::MANDLOCK) {
            options.push("mand");
        }
        if self.contains(MountFlags::DIRSYNC) {
            options.push("dirsync");
        }
        if self.contains(MountFlags::LAZYTIME) {
            options.push("lazytime");
        }

        options.join(",")
    }

    /// Convert mount flags to a comma-separated string representation
    ///
    /// This function converts MountFlags to a string format similar to /proc/mounts,
    /// such as "rw,nosuid,nodev,noexec,relatime".
    #[inline(never)]
    pub fn options_string(&self) -> String {
        let mut options = self.proc_rw_token().to_string();
        append_comma_options(&mut options, self.proc_per_mount_options());
        append_comma_options(&mut options, self.proc_super_block_options());
        options
    }
}

bitflags! {
    /// Internal per-mount locks corresponding to Linux `MNT_LOCK_*` flags.
    ///
    /// These are deliberately separate from userspace-visible `MS_*` flags:
    /// topology locking and attribute locking have different lifetimes. In
    /// particular, a mount propagated across a user-namespace boundary may
    /// have its topology lock cleared while retaining all attribute locks.
    struct MountLockFlags: u32 {
        const TOPOLOGY = 1 << 0;
        const ATIME = 1 << 1;
        const READONLY = 1 << 2;
        const NODEV = 1 << 3;
        const NOSUID = 1 << 4;
        const NOEXEC = 1 << 5;
    }
}

pub(crate) fn append_comma_options(base: &mut String, extra: String) {
    if extra.is_empty() {
        return;
    }
    if !base.is_empty() {
        base.push(',');
    }
    base.push_str(&extra);
}

// MountId type
int_like!(MountId, usize);

static NEXT_MOUNT_ID: AtomicUsize = AtomicUsize::new(0);

static NEXT_DENTRY_ID: AtomicUsize = AtomicUsize::new(1);

/// Linux `unnamed_dev_ida` 的 DragonOS 等价物。minor 0 保留为“尚未分配”，
/// 上界传入 `MINOR_MASK + 1` 是因为 `IdAllocator` 的 max_id 为开区间。
static UNNAMED_DEV_ID_ALLOCATOR: Mutex<IdAllocator> =
    Mutex::new(IdAllocator::new(1, DeviceNumber::MINOR_MASK as usize + 1).unwrap());

lazy_static! {
    static ref MOUNTED_SUPERBLOCKS: SpinLock<Vec<Weak<MountFS>>> = SpinLock::new(Vec::new());
}

impl MountId {
    /// Allocate the identity a mount reports in `/proc/[pid]/mountinfo`.
    ///
    /// Ids are handed out in strictly increasing order and are never reused,
    /// which makes them a total order over the mounts that exist at any point
    /// in time: a mount created later always sorts above every mount that
    /// already exists. The mount tables rely on that, because an fd resumes a
    /// partially read table from the id it reached. Linux gets the same effect
    /// from a list position (`ns->list` plus the cursor node an fd links into
    /// it) even though `ida_alloc()` may hand a freed id out again.
    fn alloc() -> Self {
        let id = NEXT_MOUNT_ID
            .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |id| id.checked_add(1))
            .expect("mount ID space exhausted");
        MountId(id)
    }

    /// Allocate an ID for a mount object represented only by namespace
    /// metadata, such as DragonOS's hidden initial-root anchor.
    pub(crate) fn alloc_conceptual() -> Self {
        Self::alloc()
    }
}

/// Root boundary for a parent step, including mount-root ascent. This is a
/// borrowed pathname-walk policy, not a new owner of the mount or dentry.
#[derive(Clone, Copy)]
pub(crate) struct MountWalkRoot<'a> {
    pub inode: &'a MountFSInode,
    pub reject_parent: bool,
}

/// Cache-only path walking must not fall back to waiting on identity locks.
#[derive(Clone, Copy)]
enum LookupLockPolicy {
    Wait,
    Cached,
}

impl LookupLockPolicy {
    fn lock_resource<'a, T>(
        &self,
        lock: &'a ResourceMutex<T>,
    ) -> Result<ResourceMutexGuard<'a, T>, SystemError> {
        match self {
            Self::Wait => Ok(lock.lock()),
            Self::Cached => lock
                .try_lock()
                .map_err(|_| SystemError::EAGAIN_OR_EWOULDBLOCK),
        }
    }

    fn lock<'a, T>(&self, lock: &'a Mutex<T>) -> Result<MutexGuard<'a, T>, SystemError> {
        match self {
            Self::Wait => Ok(lock.lock()),
            Self::Cached => lock
                .try_lock()
                .map_err(|_| SystemError::EAGAIN_OR_EWOULDBLOCK),
        }
    }
}

/// Dead weak entries can outlive a contended last drop. Sweep periodically on
/// births, including replacement births, to avoid unbounded lookup churn.
/// A sweep is O(entries), not a constant-work incremental collector.
#[derive(Default)]
struct MountWrapperCache {
    entries: BTreeMap<DentryId, Weak<MountFSInode>>,
    births_since_sweep: usize,
}

impl MountWrapperCache {
    const SWEEP_INTERVAL: usize = 64;

    fn insert(&mut self, id: DentryId, inode: Weak<MountFSInode>) {
        self.births_since_sweep += 1;
        if self.births_since_sweep == Self::SWEEP_INTERVAL {
            self.entries.retain(|_, inode| inode.strong_count() != 0);
            self.births_since_sweep = 0;
        }
        self.entries.insert(id, inode);
    }
}

/// @brief Mount filesystem
/// When mounting a filesystem, a MountFS wrapper layer is applied to support recursive mounting.
pub struct MountFS {
    // The inner filesystem wrapped by MountFS
    inner_filesystem: Arc<dyn FileSystem>,
    /// The root inode exposed by this mount. For bind-mount subdirectories, this is not the global root of the underlying filesystem.
    root_inner_inode: Arc<dyn IndexNode>,
    /// Shared alias identity of `root_inner_inode`. Bind mounts and namespace
    /// copies retain this exact object instead of reconstructing an alias from
    /// an inode number or a pathname.
    root_dentry: Arc<VfsDentry>,
    /// Stable VFS wrapper for the root of this mount. Besides avoiding needless
    /// allocations, this keeps the root dentry's child cache shared by all
    /// lookups that enter the mount.
    root_inode: Mutex<Weak<MountFSInode>>,
    /// Per-mount projections of shared dentries. The values are weak because
    /// paths and topology edges own the semantic references.
    wrapper_cache: Mutex<MountWrapperCache>,
    /// Ordered shadow stack for every exact `(parent mount, dentry)` edge.
    /// The last element is the visible/top mount.
    mountpoints: ResourceMutex<HashMap<DentryId, Vec<Arc<MountFS>>>>,
    /// Marks a covered topper reparented onto a propagated underlay root.
    /// The edge role is copied with the mount object.
    tucked_under: AtomicBool,
    /// Kernel automount origin, equivalent to Linux MNT_SHRINKABLE. This is
    /// entry state, not a userspace MS_SUBMOUNT flag or a superblock property.
    /// Set before publication and retained by mount clones.
    shrinkable: AtomicBool,
    /// The inode of the mount point where this filesystem is mounted
    self_mountpoint: ResourceRwSem<Option<Arc<MountFSInode>>>,
    /// Weak reference to this MountFS
    self_ref: Weak<MountFS>,

    namespace: ResourceRwSem<MountNamespaceMembership>,
    propagation: Arc<MountPropagation>,
    mount_id: MountId,

    mount_flags: RwSem<MountFlags>,
    /// Ownership projection belongs to a mount view, never its shared inode.
    mount_idmap: spin::Once<Arc<idmap::MountIdmap>>,
    // Accessed only under super_block_state.writer_gate.
    writer_count: AtomicUsize,
    writer_hold: AtomicBool,
    super_block_state: Arc<SuperBlockState>,
    mount_source: RwSem<Option<String>>,
    /// Internal `MNT_LOCK_*` state; never exposed as userspace `MS_*` bits.
    mount_locks: AtomicU32,
    lifecycle: ResourceMutex<MountLifecycle>,
}

#[derive(Debug, Default)]
struct MountNamespaceMembership {
    owner: Option<Weak<MntNamespace>>,
    link: MountNamespaceLink,
}

/// A disconnected tree no longer needs its namespace count. Reuse that
/// slot to link mounts during teardown, just as Linux reuses mnt_list.
#[derive(Debug, Default)]
enum MountNamespaceLink {
    #[default]
    Unaccounted,
    Accounted(Arc<AtomicU32>),
    Next(Arc<MountFS>),
}

impl MountNamespaceMembership {
    fn accounted(&self) -> bool {
        matches!(self.link, MountNamespaceLink::Accounted(_))
    }

    fn release(&mut self) {
        if let MountNamespaceLink::Accounted(count) = &self.link {
            count
                .fetch_update(Ordering::AcqRel, Ordering::Acquire, |count| {
                    count.checked_sub(1)
                })
                .expect("mount teardown exceeds committed count");
            self.link = MountNamespaceLink::Unaccounted;
        }
    }
}

/// Capacity reserved for one future mount edge. Creating an empty map entry is
/// topology-neutral; if prepare aborts before the slot is consumed, Drop
/// removes that entry so failed events leave no mountpoint residue.
pub(crate) struct MountEdgeReservation {
    parent: Arc<MountFS>,
    mountpoint: Arc<MountFSInode>,
}

impl Drop for MountEdgeReservation {
    fn drop(&mut self) {
        let mut mountpoints = self.parent.mountpoints.lock();
        let dentry_id = self.mountpoint.dentry.id;
        if mountpoints
            .get(&dentry_id)
            .is_some_and(|stack| stack.is_empty())
        {
            mountpoints.remove(&dentry_id);
        }
    }
}

impl MountEdgeReservation {
    pub(crate) fn mountpoint(&self) -> &Arc<MountFSInode> {
        &self.mountpoint
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum MountLifecycleState {
    Constructing,
    Live,
    Detaching,
    DetachedConnected,
    Detached,
}

#[derive(Debug)]
struct MountLifecycle {
    state: MountLifecycleState,
    external_pins: usize,
    construction_reserved: bool,
    propagation_attached: bool,
    detached_component: Option<Arc<DetachedMountComponent>>,
}

#[derive(Debug)]
pub(crate) struct DetachedMountComponent {
    root: Weak<MountFS>,
    pins: AtomicUsize,
    work: WorkLink,
}

impl DetachedMountComponent {
    const INITIALIZING: usize = 1usize << (usize::BITS - 1);

    pub(crate) fn new(root: &Arc<MountFS>) -> Self {
        Self {
            root: Arc::downgrade(root),
            pins: AtomicUsize::new(Self::INITIALIZING),
            work: WorkLink::new(),
        }
    }

    fn attach(self: &Arc<Self>, member: &MountFS) {
        let mut lifecycle = member.lifecycle.lock();
        self.pins
            .fetch_add(lifecycle.external_pins, Ordering::Relaxed);
        lifecycle.state = MountLifecycleState::DetachedConnected;
        lifecycle.detached_component = Some(self.clone());
    }

    /// Transfer cleanup to the last pin, or keep it with the caller if
    /// every pin was already released during the handoff.
    fn finish_initialization(&self) -> bool {
        self.pins.fetch_and(!Self::INITIALIZING, Ordering::AcqRel) == Self::INITIALIZING
    }

    fn try_pin(&self) -> bool {
        let mut current = self.pins.load(Ordering::Acquire);
        loop {
            if current & !Self::INITIALIZING == 0 && current & Self::INITIALIZING == 0 {
                return false;
            }
            match self.pins.compare_exchange_weak(
                current,
                current + 1,
                Ordering::AcqRel,
                Ordering::Acquire,
            ) {
                Ok(_) => return true,
                Err(observed) => current = observed,
            }
        }
    }

    fn unpin(self: &Arc<Self>) {
        let previous = self.pins.fetch_sub(1, Ordering::AcqRel);
        debug_assert_ne!(previous & !Self::INITIALIZING, 0);
        if previous == 1 {
            schedule_embedded(self.clone());
        }
    }
}

impl EmbeddedWork for DetachedMountComponent {
    fn link(&self) -> &WorkLink {
        &self.work
    }

    fn execute(self: Arc<Self>) {
        let _topology = MOUNT_LIFECYCLE_LOCK.lock();
        // A zero count closes admission. Leave the component installed
        // until deactivate() changes each mount's state under its lock.
        if let Some(root) = self.root.upgrade() {
            MountFS::deactivate_disconnected_subtree(&root);
        }
    }
}

/// A semantic reference to a path or open file description on one mount.
///
/// Unlike an `Arc<MountFS>`, this reference participates in ordinary umount's
/// busy decision. It is intentionally not `Clone`: every independently owned
/// path must explicitly acquire its own pin.
#[derive(Debug)]
pub struct MountExternalGuard {
    mount: Arc<MountFS>,
}

/// A detached mount tree is owned by one open file description.  Duplicated
/// descriptors share this Arc; dropping its last owner releases the tree, but
/// attaching the tree transfers lifetime to the destination namespace.
pub struct DetachedMountTree {
    root: Arc<MountFS>,
    anonymous_ns: Mutex<Option<Arc<MntNamespace>>>,
}

impl Debug for DetachedMountTree {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("DetachedMountTree")
            .field("root", &self.root)
            .finish()
    }
}

impl DetachedMountTree {
    pub fn root(&self) -> Arc<MountFS> {
        self.root.clone()
    }

    pub fn root_inode(&self) -> Arc<MountFSInode> {
        self.root.mountpoint_root_inode()
    }

    pub(crate) fn anonymous_namespace(&self) -> Option<Arc<MntNamespace>> {
        self.anonymous_ns.lock().clone()
    }

    pub(crate) fn take_anonymous_namespace(&self) -> Option<Arc<MntNamespace>> {
        self.anonymous_ns.lock().take()
    }
}

/// Keeps the superblock backend alive while a topology snapshot is rendered,
/// without making ordinary umount report the mount busy.
#[derive(Debug)]
pub(crate) struct MountSnapshotGuard {
    mount: Arc<MountFS>,
}

unsafe impl Send for MountSnapshotGuard {}
unsafe impl Sync for MountSnapshotGuard {}

// SAFETY: MountExternalGuard only owns an Arc<MountFS>. Every mutable MountFS
// field reachable from the guard is protected by Mutex/RwSem/SpinLock or is
// atomic. These explicit impls break the recursive auto-trait proof cycle
// MountFS -> MountFSInode/File -> MountExternalGuard -> MountFS, which some
// cross-target rustc builds cannot normalize within the default recursion
// limit; they do not weaken the synchronization requirements of MountFS.
unsafe impl Send for MountExternalGuard {}
unsafe impl Sync for MountExternalGuard {}

#[derive(Debug)]
pub struct SuperBlockState {
    /// Monotonic identity used by fsnotify; unlike an Arc address it cannot be
    /// confused after allocator address reuse.
    fsnotify_id: usize,
    fsnotify_object_locks: ResourceMutex<FsNotifyObjectLocks>,
    fsnotify_object_epoch: AtomicUsize,
    fsnotify_presence: Arc<MountedFsNotifyPresence>,
    /// Fixed, allocation-free mutation epochs. They are used only by the cold
    /// first-watch path to validate a metadata snapshot without holding an
    /// fsnotify lock across filesystem/FUSE I/O.
    fsnotify_link_epochs: [AtomicUsize; 64],
    /// User namespace that owns this superblock, matching Linux `s_user_ns`.
    /// Bind mounts and mount-namespace copies retain the same owner.
    owner_user_ns: Arc<UserNamespace>,
    flags: RwSem<MountFlags>,
    /// Backend error protection is terminal for this superblock lifetime.
    /// Every flags publisher merges this bit while holding writer_gate.
    forced_readonly: AtomicBool,
    synchronous: AtomicBool,
    writer_gate: Mutex<writer::WriterAdmissionState>,
    writer_wait: WaitQueue,
    pending_removals: AtomicUsize,
    wb_error: ErrSeq,
    umount_lock: ResourceRwSem<()>,
    unnamed_dev_minor: AtomicU32,
    /// Shared by all mounts of this superblock, including bind mounts.
    dentry_namespace_lock: RwSem<()>,
    dentry_registry: Mutex<BTreeMap<DentryRegistryKey, Weak<VfsDentry>>>,
    lifecycle: SpinLock<SuperBlockLifecycle>,
    shutdown_wait: crate::libs::resource_wait::ResourceWaitQueue,
    shutdown_work: WorkLink,
    #[cfg(feature = "mm_selftest")]
    deny_shutdown_heap: core::sync::atomic::AtomicBool,
}

type FsNotifyObjectLocks = HashMap<(InodeId, u64), Weak<FsNotifyObjectState>>;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SuperBlockLifecycleState {
    Active,
    Dying,
    Dead,
}

#[derive(Debug)]
struct SuperBlockLifecycle {
    active_mounts: usize,
    external_pins: usize,
    state: SuperBlockLifecycleState,
    shutdown_owner: Option<superblock_lifecycle::ShutdownOwner>,
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
struct DentryRegistryKey {
    parent: Option<DentryId>,
    child: InodeId,
    child_generation: u64,
    name: Option<DName>,
}

enum LookupName<'a> {
    Owned(Option<DName>),
    Component(&'a str),
}

int_like!(DentryId, usize);

impl DentryId {
    fn alloc() -> Self {
        Self(NEXT_DENTRY_ID.fetch_add(1, Ordering::Relaxed))
    }
}

/// Minimal superblock-wide dentry identity.
///
/// This deliberately does not implement a complete dcache. It only owns the
/// alias state that must be observed consistently by every bind mount and
/// mount-namespace copy of the same superblock.
#[derive(Debug)]
pub struct VfsDentry {
    id: DentryId,
    inode: Arc<dyn IndexNode>,
    registry_child: InodeId,
    /// Generation captured when this alias entered the registry.  It must not
    /// follow later FUSE invalidations, otherwise the original key could no
    /// longer be removed deterministically.
    registry_generation: u64,
    fsnotify_superblock: usize,
    file_type: FileType,
    /// Serializes exact-edge attach/detach against rename/unlink/rmdir of this
    /// alias without holding a global mount lock across filesystem I/O.
    mount_gate: Mutex<()>,
    /// Orders child lookup and alias publication against directory mutations.
    /// Lookups may share this gate when the backing inode coordinates names.
    /// Layered copy-up may run while this per-directory gate is held.
    children_gate: ChildrenGate,
    /// Global fast-path hint; namespace-local checks still inspect topology.
    mount_edges: AtomicUsize,
    automount_gate: Mutex<()>,
    /// True for a magic-link target that has identity but no directory edge.
    anonymous: bool,
    /// Validated epoch at which neither this object nor its current parent had
    /// a watch. Zero means unvalidated; MAX disables caching after saturation.
    negative_fsnotify_interest_epoch: AtomicUsize,
    state: Mutex<VfsDentryState>,
}

#[derive(Debug, Default)]
struct VfsDentryState {
    name: Option<DName>,
    parent: Option<Arc<VfsDentry>>,
    disconnected: bool,
    fsnotify_object_state: Option<Arc<FsNotifyObjectState>>,
    /// Last object-registry publication epoch checked by the event fast path.
    /// A matching epoch makes an empty slot a valid negative cache entry.
    fsnotify_checked_epoch: usize,
}

impl Drop for VfsDentryState {
    fn drop(&mut self) {
        // VfsDentry's detach notification and inode-reference drop happen
        // before its state reaches here.
        // Consume dead parent links without a stack frame per ancestor. Unlike
        // try_unwrap followed by dropping Err, into_inner cannot recursively
        // destroy the value after a competing owner releases its final pin.
        let mut parent = self.parent.take();
        while let Some(ancestor) = parent {
            let Some(ancestor) = Arc::into_inner(ancestor) else {
                break;
            };
            parent = ancestor.state.lock().parent.take();
            // No state guard may span the ancestor's notification/inode drop.
            // Its state Drop now sees no parent; shared ancestors stay intact.
            drop(ancestor);
        }
    }
}

impl VfsDentry {
    pub fn id(&self) -> DentryId {
        self.id
    }

    fn is_disconnected(&self) -> bool {
        self.state.lock().disconnected
    }

    fn invalidate_fsnotify_interest_cache(&self) {
        self.negative_fsnotify_interest_epoch
            .store(0, Ordering::Release);
    }

    fn is_local_mountpoint(&self) -> bool {
        if self.mount_edges.load(Ordering::Acquire) == 0 {
            return false;
        }
        let current_namespace = ProcessManager::current_mntns();
        let mounts = {
            let mut registry = MOUNTED_SUPERBLOCKS.lock_irqsave();
            registry.retain(|mount| mount.strong_count() != 0);
            registry.clone()
        };
        mounts.iter().filter_map(Weak::upgrade).any(|mount| {
            mount.is_belongs_to_mntns(&current_namespace)
                && mount
                    .self_mountpoint()
                    .is_some_and(|mountpoint| mountpoint.dentry.id == self.id)
        })
    }

    /// Create a connected dentry without a directory edge.
    ///
    /// Magic-link targets use this to retain a mount projection for open and
    /// bind mount. Anonymous dentries deliberately never enter the ordinary
    /// dentry registry and therefore cannot participate in lookup or rename.
    fn new_anonymous(
        inode: Arc<dyn IndexNode>,
        dname: DName,
        fsnotify_superblock: usize,
        fsnotify_object_state: Option<Arc<FsNotifyObjectState>>,
    ) -> Result<Arc<Self>, SystemError> {
        let metadata = inode.metadata()?;
        let generation = inode.inode_generation();
        Ok(Arc::new(Self {
            id: DentryId::alloc(),
            inode,
            registry_child: metadata.inode_id,
            registry_generation: generation,
            fsnotify_superblock,
            file_type: metadata.file_type,
            mount_gate: Mutex::new(()),
            children_gate: ChildrenGate::Serial(Mutex::new(())),
            mount_edges: AtomicUsize::new(0),
            automount_gate: Mutex::new(()),
            anonymous: true,
            negative_fsnotify_interest_epoch: AtomicUsize::new(0),
            state: Mutex::new(VfsDentryState {
                name: Some(dname),
                parent: None,
                disconnected: false,
                fsnotify_object_state,
                fsnotify_checked_epoch: 0,
            }),
        }))
    }

    /// An O_TMPFILE dentry has a parent for path rendering, but no namespace
    /// edge: lookup must never discover it before linkat publishes a name.
    fn new_tmpfile(
        inode: Arc<dyn IndexNode>,
        parent: Arc<VfsDentry>,
        fsnotify_superblock: usize,
        fsnotify_object_state: Option<Arc<FsNotifyObjectState>>,
    ) -> Result<Arc<Self>, SystemError> {
        let metadata = inode.metadata()?;
        let generation = inode.inode_generation();
        Ok(Arc::new(Self {
            id: DentryId::alloc(),
            inode,
            registry_child: metadata.inode_id,
            registry_generation: generation,
            fsnotify_superblock,
            file_type: metadata.file_type,
            mount_gate: Mutex::new(()),
            children_gate: ChildrenGate::Serial(Mutex::new(())),
            mount_edges: AtomicUsize::new(0),
            automount_gate: Mutex::new(()),
            anonymous: false,
            negative_fsnotify_interest_epoch: AtomicUsize::new(0),
            state: Mutex::new(VfsDentryState {
                name: Some(DName::from(format!("#{}", metadata.inode_id.data()))),
                parent: Some(parent),
                disconnected: true,
                fsnotify_object_state,
                fsnotify_checked_epoch: 0,
            }),
        }))
    }
}

impl Drop for VfsDentry {
    fn drop(&mut self) {
        let object_state = {
            let state = self.state.lock();
            if !state.disconnected {
                return;
            }
            state.fsnotify_object_state.clone()
        };
        let Some(object_state) = object_state else {
            return;
        };
        let mut lifecycle = object_state.delete.lock();
        fsnotify::notify_dentry_detach(
            FsNotifyObjectId {
                superblock: self.fsnotify_superblock,
                inode: self.registry_child,
                generation: self.registry_generation,
            },
            &object_state,
            &mut lifecycle,
        );
    }
}

fn dentry_is_descendant_of(dentry: &Arc<VfsDentry>, ancestor: &Arc<VfsDentry>) -> bool {
    let mut current = Some(dentry.clone());
    let mut visited = hashbrown::HashSet::new();
    while let Some(dentry) = current {
        if dentry.id == ancestor.id {
            return true;
        }
        if !visited.insert(dentry.id) {
            log::warn!("cycle detected in shared VFS dentry ancestry");
            return false;
        }
        current = dentry.state.lock().parent.clone();
    }
    false
}

fn with_dentry_mount_gates<T, E>(
    first: Option<&Arc<VfsDentry>>,
    second: Option<&Arc<VfsDentry>>,
    operation: impl FnOnce() -> Result<T, E>,
) -> Result<T, E> {
    match (first, second) {
        (None, None) => operation(),
        (Some(dentry), None) | (None, Some(dentry)) => {
            let _guard = dentry.mount_gate.lock();
            operation()
        }
        (Some(left), Some(right)) if left.id == right.id => {
            let _guard = left.mount_gate.lock();
            operation()
        }
        (Some(left), Some(right)) if left.id < right.id => {
            let _left = left.mount_gate.lock();
            let _right = right.mount_gate.lock();
            operation()
        }
        (Some(left), Some(right)) => {
            let _right = right.mount_gate.lock();
            let _left = left.mount_gate.lock();
            operation()
        }
    }
}

#[derive(Debug)]
enum ChildrenGate {
    Serial(Mutex<()>),
    Parallel(Box<RwSem<()>>),
}

enum ChildrenGuard<'a> {
    Serial(#[allow(dead_code)] MutexGuard<'a, ()>),
    Shared(#[allow(dead_code)] RwSemReadGuard<'a, ()>),
    Exclusive(#[allow(dead_code)] RwSemWriteGuard<'a, ()>),
}

impl ChildrenGate {
    fn lock(&self) -> ChildrenGuard<'_> {
        match self {
            Self::Serial(lock) => ChildrenGuard::Serial(lock.lock()),
            Self::Parallel(lock) => ChildrenGuard::Exclusive(lock.write()),
        }
    }

    fn lock_for_lookup(&self) -> ChildrenGuard<'_> {
        match self {
            Self::Serial(lock) => ChildrenGuard::Serial(lock.lock()),
            Self::Parallel(lock) => ChildrenGuard::Shared(lock.read()),
        }
    }

    fn try_lock(&self) -> Option<ChildrenGuard<'_>> {
        match self {
            Self::Serial(lock) => lock.try_lock().ok().map(ChildrenGuard::Serial),
            Self::Parallel(lock) => lock.try_write().map(ChildrenGuard::Exclusive),
        }
    }
}

fn with_dentry_children_gates<T>(
    first: &Arc<VfsDentry>,
    second: &Arc<VfsDentry>,
    operation: impl FnOnce() -> Result<T, crate::mm::allocation::MemoryAllocationError>,
) -> Result<T, crate::mm::allocation::MemoryAllocationError> {
    if first.id == second.id {
        let _guard = first.children_gate.lock();
        operation()
    } else if first.id < second.id {
        let _first = first.children_gate.lock();
        let _second = second.children_gate.lock();
        operation()
    } else {
        let _second = second.children_gate.lock();
        let _first = first.children_gate.lock();
        operation()
    }
}

struct MountStateInit {
    super_block_state: Arc<SuperBlockState>,
    mount_source: Option<String>,
    construction_reserved: bool,
}

impl SuperBlockState {
    pub fn new(flags: MountFlags) -> Self {
        Self::new_with_owner(flags, ProcessManager::current_user_ns())
    }

    pub fn new_with_owner(flags: MountFlags, owner_user_ns: Arc<UserNamespace>) -> Self {
        let flags = flags & MountFlags::SB_SETTABLE_MASK;
        Self {
            fsnotify_id: NEXT_SUPERBLOCK_FSNOTIFY_ID.fetch_add(1, Ordering::Relaxed),
            fsnotify_object_locks: ResourceMutex::new(HashMap::new()),
            fsnotify_object_epoch: AtomicUsize::new(0),
            fsnotify_presence: Arc::new(MountedFsNotifyPresence::default()),
            fsnotify_link_epochs: core::array::from_fn(|_| AtomicUsize::new(0)),
            owner_user_ns,
            flags: RwSem::new(flags),
            forced_readonly: AtomicBool::new(false),
            synchronous: AtomicBool::new(flags.contains(MountFlags::SYNCHRONOUS)),
            writer_gate: Mutex::new(writer::WriterAdmissionState::default()),
            writer_wait: WaitQueue::default(),
            pending_removals: AtomicUsize::new(0),
            wb_error: ErrSeq::new(),
            umount_lock: RwSem::new_resource(()),
            unnamed_dev_minor: AtomicU32::new(0),
            dentry_namespace_lock: RwSem::new(()),
            dentry_registry: Mutex::new(BTreeMap::new()),
            lifecycle: SpinLock::new(SuperBlockLifecycle {
                active_mounts: 0,
                external_pins: 0,
                state: SuperBlockLifecycleState::Active,
                shutdown_owner: None,
            }),
            shutdown_wait: crate::libs::resource_wait::ResourceWaitQueue::new(),
            shutdown_work: WorkLink::new(),
            #[cfg(feature = "mm_selftest")]
            deny_shutdown_heap: core::sync::atomic::AtomicBool::new(false),
        }
    }

    pub fn owner_user_ns(&self) -> &Arc<UserNamespace> {
        &self.owner_user_ns
    }

    #[inline]
    fn fsnotify_link_epoch(&self, inode: InodeId, generation: u64) -> &AtomicUsize {
        let mixed = inode.data() ^ (generation as usize).rotate_left(17);
        &self.fsnotify_link_epochs[mixed % self.fsnotify_link_epochs.len()]
    }

    #[inline]
    fn note_fsnotify_link_mutation(&self, inode: InodeId, generation: u64) -> usize {
        self.fsnotify_link_epoch(inode, generation)
            .fetch_add(1, Ordering::AcqRel)
            .wrapping_add(1)
    }

    fn ensure_dentry_fsnotify_state(
        &self,
        dentry: &Arc<VfsDentry>,
    ) -> Result<Arc<FsNotifyObjectState>, SystemError> {
        {
            let state = dentry.state.lock();
            if let Some(object) = state.fsnotify_object_state.as_ref() {
                return Ok(object.clone());
            }
        }
        // A disconnected alias may predate the final removal of a different
        // hard-link name. Prefer the canonical inode's mutation fact. Before
        // the first mutation, validate the cold metadata sample against its
        // revision without taking the coordinator across filesystem/FUSE I/O.
        let coordinator = dentry.inode.shared_inode_state();
        let fallback_epoch =
            self.fsnotify_link_epoch(dentry.registry_child, dentry.registry_generation);
        let object = loop {
            if let Some(existing) =
                self.fsnotify_object_state(dentry.registry_child, dentry.registry_generation)
            {
                break existing;
            }
            let (sampled_epoch, known_zero_links) = coordinator
                .map(|coordinator| coordinator.snapshot())
                .unwrap_or_else(|| (fallback_epoch.load(Ordering::Acquire), None));
            let disconnected = {
                let state = dentry.state.lock();
                state.disconnected
            };
            let delete_pending = if !disconnected {
                false
            } else if let Some(zero_links) = known_zero_links {
                zero_links
            } else {
                dentry.inode.metadata()?.nlinks == 0
            };
            let current_epoch = coordinator
                .map(|coordinator| coordinator.snapshot().0)
                .unwrap_or_else(|| fallback_epoch.load(Ordering::Acquire));
            if current_epoch != sampled_epoch {
                continue;
            }
            // Allocate outside the shared registry lock. Publication happens
            // only after the typed-mutation epoch is revalidated under that
            // short lock; an in-flight mutation that commits later will find
            // and update the newly published object in its post-commit pass.
            let candidate = Arc::try_new(FsNotifyObjectState::new(
                delete_pending,
                sampled_epoch,
                self.fsnotify_presence.clone(),
                dentry.file_type == FileType::Dir,
            ))
            .map_err(|_| SystemError::ENOMEM)?;
            let mut locks = self.fsnotify_object_locks.lock();
            if let Some(existing) = locks
                .get(&(dentry.registry_child, dentry.registry_generation))
                .and_then(Weak::upgrade)
            {
                break existing;
            }
            let current_epoch = coordinator
                .map(|coordinator| coordinator.snapshot().0)
                .unwrap_or_else(|| fallback_epoch.load(Ordering::Acquire));
            if current_epoch != sampled_epoch {
                drop(locks);
                continue;
            }
            locks.try_reserve(1).map_err(|_| SystemError::ENOMEM)?;
            locks.insert(
                (dentry.registry_child, dentry.registry_generation),
                Arc::downgrade(&candidate),
            );
            if locks.len().is_multiple_of(256) {
                locks.retain(|_, lock| lock.strong_count() != 0);
            }
            break candidate;
        };
        let mut state = dentry.state.lock();
        if let Some(current) = state.fsnotify_object_state.as_ref() {
            debug_assert!(Arc::ptr_eq(current, &object));
            return Ok(current.clone());
        }
        state.fsnotify_object_state = Some(object.clone());
        Ok(object)
    }

    fn fsnotify_object_state(
        &self,
        inode: InodeId,
        generation: u64,
    ) -> Option<Arc<FsNotifyObjectState>> {
        self.fsnotify_object_locks
            .lock()
            .get(&(inode, generation))
            .and_then(Weak::upgrade)
    }

    /// Final-unmount drain for mounted object-local mark snapshots. The
    /// superblock is already under umount_write, so no new watch can publish.
    /// Taking ownership keeps this path allocation-free and ensures no
    /// registry lock is held while dispatch retires marks.
    fn drain_fsnotify_objects_for_unmount(&self) {
        let objects = {
            let mut registry = self.fsnotify_object_locks.lock();
            core::mem::take(&mut *registry)
        };
        for object in objects.into_values() {
            if let Some(object) = object.upgrade() {
                fsnotify::notify_unmount_object(&object);
            }
        }
    }

    /// Resolve an already-published fsnotify object state for an alias.
    ///
    /// Ordinary lookup deliberately does not create fsnotify state. An alias
    /// that predates the first watch can therefore have an empty local slot
    /// even though another hard-link alias has published the shared object
    /// state. Event production uses this allocation-free slow path once to
    /// inherit that state; subsequent events use the cached slot.
    fn resolve_dentry_fsnotify_state(
        &self,
        dentry: &Arc<VfsDentry>,
    ) -> Option<Arc<FsNotifyObjectState>> {
        let published_epoch = self.fsnotify_object_epoch.load(Ordering::Acquire);
        {
            let state = dentry.state.lock();
            if let Some(object) = state.fsnotify_object_state.as_ref() {
                return Some(object.clone());
            }
            if state.fsnotify_checked_epoch == published_epoch {
                return None;
            }
        }

        let object = self.fsnotify_object_state(dentry.registry_child, dentry.registry_generation);
        let mut state = dentry.state.lock();
        if let Some(current) = state.fsnotify_object_state.as_ref() {
            if let Some(object) = object.as_ref() {
                debug_assert!(Arc::ptr_eq(current, object));
            }
            return Some(current.clone());
        }
        state.fsnotify_checked_epoch = published_epoch;
        if let Some(object) = object {
            state.fsnotify_object_state = Some(object.clone());
            Some(object)
        } else {
            None
        }
    }

    /// Resolve lifecycle state for a namespace mutation without creating it.
    /// Mutations use typed outcomes and must never fail merely because
    /// fsnotify bookkeeping cannot allocate.
    fn existing_dentry_fsnotify_state(
        &self,
        dentry: &Arc<VfsDentry>,
    ) -> Option<Arc<FsNotifyObjectState>> {
        self.resolve_dentry_fsnotify_state(dentry)
    }

    /// Capture the metadata already resolved by the locked rename lookup.
    /// Notification bookkeeping must not issue another metadata request or
    /// turn a successful filesystem mutation into an error.
    fn rename_notify_target_seed(
        &self,
        inode: InodeId,
        generation: u64,
        file_type: FileType,
    ) -> RenameNotifyTargetSeed {
        RenameNotifyTargetSeed {
            id: FsNotifyObjectId {
                superblock: self.fsnotify_id,
                inode,
                generation,
            },
            is_dir: file_type == FileType::Dir,
        }
    }

    fn resolve_rename_notify_target(&self, seed: RenameNotifyTargetSeed) -> FsNotifyTarget {
        let object_state = self.fsnotify_object_state(seed.id.inode, seed.id.generation);
        FsNotifyTarget {
            id: seed.id,
            is_dir: seed.is_dir,
            disconnected: false,
            watched: object_state
                .as_ref()
                .is_some_and(|object| object.has_watches()),
            object_state,
        }
    }

    /// Kernel-originated backend events must use the mounted object's exact
    /// superblock identity. Resolve existing marks only; never allocate an
    /// object state or manufacture a dentry for notification bookkeeping.
    pub(crate) fn fsnotify_existing_inode_target(
        &self,
        inode: InodeId,
        generation: u64,
        file_type: FileType,
    ) -> FsNotifyTarget {
        self.resolve_rename_notify_target(
            self.rename_notify_target_seed(inode, generation, file_type),
        )
    }

    fn activate_mount(&self, construction_reserved: bool) -> Result<(), SystemError> {
        let mut lifecycle = self.lifecycle.lock_irqsave();
        if lifecycle.state != SuperBlockLifecycleState::Active {
            return Err(SystemError::ESTALE);
        }
        lifecycle.active_mounts += 1;
        if construction_reserved {
            debug_assert!(lifecycle.external_pins > 0);
            lifecycle.external_pins -= 1;
        }
        Ok(())
    }

    fn try_add_external_pin(&self) -> bool {
        let mut lifecycle = self.lifecycle.lock_irqsave();
        if lifecycle.state != SuperBlockLifecycleState::Active {
            return false;
        }
        lifecycle.external_pins += 1;
        true
    }

    fn remove_external_pin(&self) -> bool {
        let mut lifecycle = self.lifecycle.lock_irqsave();
        debug_assert!(lifecycle.external_pins > 0);
        lifecycle.external_pins -= 1;
        Self::try_begin_shutdown(&mut lifecycle)
    }

    fn remove_mount(&self) -> bool {
        let mut lifecycle = self.lifecycle.lock_irqsave();
        debug_assert!(lifecycle.active_mounts > 0);
        lifecycle.active_mounts -= 1;
        Self::try_begin_shutdown(&mut lifecycle)
    }

    fn try_begin_shutdown(lifecycle: &mut SuperBlockLifecycle) -> bool {
        if lifecycle.state == SuperBlockLifecycleState::Active
            && lifecycle.active_mounts == 0
            && lifecycle.external_pins == 0
        {
            lifecycle.state = SuperBlockLifecycleState::Dying;
            true
        } else {
            false
        }
    }

    fn finish_shutdown(&self) {
        let mut lifecycle = self.lifecycle.lock_irqsave();
        debug_assert_eq!(lifecycle.state, SuperBlockLifecycleState::Dying);
        lifecycle.state = SuperBlockLifecycleState::Dead;
        drop(lifecycle);
        self.shutdown_wait.notify_all();
    }

    /// A fresh mount must not revive a superblock whose final teardown won
    /// the construction-pin race. Dead instances may be replaced by a factory.
    pub(crate) fn shutdown_started(&self) -> bool {
        self.lifecycle.lock_irqsave().state != SuperBlockLifecycleState::Active
    }

    /// Wait only when this unmount started the final superblock shutdown.
    /// A still-active shared superblock needs no shutdown completion wait.
    pub(crate) fn wait_for_shutdown_if_started(&self) {
        self.shutdown_wait
            .wait_uninterruptible(|| {
                let state = self.lifecycle.lock_irqsave().state;
                (state != SuperBlockLifecycleState::Dying).then_some(())
            })
            .expect("an exiting task cannot wait for shutdown");
    }

    fn get_or_create_dentry(
        &self,
        parent: Option<&Arc<VfsDentry>>,
        inode: Arc<dyn IndexNode>,
        name: Option<DName>,
    ) -> Result<Arc<VfsDentry>, SystemError> {
        let metadata = inode.metadata()?;
        self.get_or_create_dentry_with_metadata(parent, inode, name, &metadata)
    }

    fn get_or_create_dentry_with_metadata(
        &self,
        parent: Option<&Arc<VfsDentry>>,
        inode: Arc<dyn IndexNode>,
        name: Option<DName>,
        metadata: &super::Metadata,
    ) -> Result<Arc<VfsDentry>, SystemError> {
        self.get_or_create_dentry_with_policy(
            parent,
            inode,
            LookupName::Owned(name),
            metadata,
            LookupLockPolicy::Wait,
        )
    }

    fn get_or_create_dentry_with_policy(
        &self,
        parent: Option<&Arc<VfsDentry>>,
        inode: Arc<dyn IndexNode>,
        name: LookupName<'_>,
        metadata: &super::Metadata,
        policy: LookupLockPolicy,
    ) -> Result<Arc<VfsDentry>, SystemError> {
        let child = metadata.inode_id;
        let child_generation = inode.inode_generation();
        let mut key = DentryRegistryKey {
            parent: parent.map(|dentry| dentry.id),
            child,
            child_generation,
            name: None,
        };
        let connected = |entry: Option<&Weak<VfsDentry>>| -> Result<_, SystemError> {
            if let Some(dentry) = entry.and_then(Weak::upgrade) {
                if !policy.lock(&dentry.state)?.disconnected {
                    return Ok(Some(dentry));
                }
            }
            Ok(None)
        };
        let exact_lookup = match name {
            LookupName::Owned(name) => {
                key.name = name;
                true
            }
            LookupName::Component(component) => {
                // Names sort last. Probe only the first alias of this inode
                // under this parent before allocating a name for the walk.
                let other_alias = {
                    let registry = policy.lock(&self.dentry_registry)?;
                    match registry.range(key.clone()..).next() {
                        Some((k, entry))
                            if k.parent == key.parent
                                && k.child == child
                                && k.child_generation == child_generation =>
                        {
                            if k.name.as_ref().map(DName::as_ref) == Some(component) {
                                if let Some(dentry) = connected(Some(entry))? {
                                    return Ok(dentry);
                                }
                                false
                            } else {
                                true
                            }
                        }
                        _ => false,
                    }
                };
                key.name = Some(DName::from(component));
                other_alias
            }
        };
        if exact_lookup {
            let registry = policy.lock(&self.dentry_registry)?;
            if let Some(dentry) = connected(registry.get(&key))? {
                return Ok(dentry);
            }
        }

        // Ordinary lookup never allocates fsnotify state. If this object has
        // already participated in a link-count mutation or has a watch, the
        // new alias inherits that shared lifecycle fact.
        let checked_epoch = self.fsnotify_object_epoch.load(Ordering::Acquire);
        let object_state = policy
            .lock_resource(&self.fsnotify_object_locks)?
            .get(&(child, child_generation))
            .and_then(Weak::upgrade);
        let mut registry = policy.lock(&self.dentry_registry)?;
        if let Some(dentry) = connected(registry.get(&key))? {
            return Ok(dentry);
        }
        let name = key.name.clone();
        if !registry.is_empty() && registry.len().is_multiple_of(256) {
            registry.retain(|_, dentry| dentry.strong_count() != 0);
        }
        let children_gate =
            if metadata.file_type == FileType::Dir && inode.supports_parallel_lookup() {
                ChildrenGate::Parallel(Box::new(RwSem::new(())))
            } else {
                ChildrenGate::Serial(Mutex::new(()))
            };
        let dentry = Arc::new(VfsDentry {
            id: DentryId::alloc(),
            inode,
            registry_child: child,
            registry_generation: child_generation,
            fsnotify_superblock: self.fsnotify_id,
            file_type: metadata.file_type,
            mount_gate: Mutex::new(()),
            children_gate,
            mount_edges: AtomicUsize::new(0),
            automount_gate: Mutex::new(()),
            anonymous: false,
            negative_fsnotify_interest_epoch: AtomicUsize::new(0),
            state: Mutex::new(VfsDentryState {
                name,
                parent: parent.cloned(),
                disconnected: false,
                fsnotify_object_state: object_state,
                fsnotify_checked_epoch: checked_epoch,
            }),
        });
        registry.insert(key, Arc::downgrade(&dentry));
        Ok(dentry)
    }

    fn remove_dentry_key(&self, dentry: &Arc<VfsDentry>) {
        let state = dentry.state.lock();
        let key = DentryRegistryKey {
            parent: state.parent.as_ref().map(|parent| parent.id),
            child: dentry.registry_child,
            child_generation: dentry.registry_generation,
            name: state.name.clone(),
        };
        drop(state);
        self.dentry_registry.lock().remove(&key);
    }

    fn get_registered_dentry(
        &self,
        parent: &Arc<VfsDentry>,
        name: &DName,
        metadata: &super::Metadata,
        generation: u64,
    ) -> RegisteredDentryLookup {
        let child = metadata.inode_id;
        let key = DentryRegistryKey {
            parent: Some(parent.id),
            child,
            child_generation: generation,
            name: Some(name.clone()),
        };
        let registry = self.dentry_registry.lock();
        RegisteredDentryLookup {
            dentry: registry.get(&key).and_then(Weak::upgrade),
            inode: child,
            generation,
            file_type: metadata.file_type,
        }
    }

    fn disconnect_dentry(&self, dentry: &Arc<VfsDentry>) {
        self.remove_dentry_key(dentry);
        let mut state = dentry.state.lock();
        dentry.invalidate_fsnotify_interest_cache();
        state.disconnected = true;
    }

    /// Update the alias registry after a successful rename while the caller
    /// holds `dentry_namespace_lock` for writing.
    ///
    /// All old keys are removed before any new key is published.  This is
    /// essential for rename-over and RENAME_EXCHANGE: incrementally rekeying
    /// one alias can otherwise overwrite the other alias' key and the second
    /// removal would then delete the freshly published entry.
    #[allow(clippy::too_many_arguments)]
    fn commit_rename_dentries(
        &self,
        source_parent: &Arc<VfsDentry>,
        old_name: DName,
        target_parent: &Arc<VfsDentry>,
        new_name: DName,
        moved: Option<Arc<VfsDentry>>,
        replaced: Option<Arc<VfsDentry>>,
        exchange: bool,
    ) {
        if moved
            .as_ref()
            .zip(replaced.as_ref())
            .is_some_and(|(left, right)| Arc::ptr_eq(left, right))
        {
            return;
        }

        let moved_child = moved.as_ref().map(|dentry| dentry.registry_child);
        let replaced_child = replaced.as_ref().map(|dentry| dentry.registry_child);

        let mut registry = self.dentry_registry.lock();
        if let Some(child) = moved_child {
            registry.remove(&DentryRegistryKey {
                parent: Some(source_parent.id),
                child,
                child_generation: moved
                    .as_ref()
                    .expect("moved generation requires moved dentry")
                    .registry_generation,
                name: Some(old_name.clone()),
            });
        }
        if let Some(child) = replaced_child {
            registry.remove(&DentryRegistryKey {
                parent: Some(target_parent.id),
                child,
                child_generation: replaced
                    .as_ref()
                    .expect("replacement generation requires replacement dentry")
                    .registry_generation,
                name: Some(new_name.clone()),
            });
        }

        if let (Some(dentry), Some(child)) = (moved, moved_child) {
            {
                let mut state = dentry.state.lock();
                dentry.invalidate_fsnotify_interest_cache();
                state.parent = Some(target_parent.clone());
                state.name = Some(new_name.clone());
                state.disconnected = false;
            }
            registry.insert(
                DentryRegistryKey {
                    parent: Some(target_parent.id),
                    child,
                    child_generation: dentry.registry_generation,
                    name: Some(new_name),
                },
                Arc::downgrade(&dentry),
            );
        }

        if let (Some(dentry), Some(child)) = (replaced, replaced_child) {
            if exchange {
                {
                    let mut state = dentry.state.lock();
                    dentry.invalidate_fsnotify_interest_cache();
                    state.parent = Some(source_parent.clone());
                    state.name = Some(old_name.clone());
                    state.disconnected = false;
                }
                registry.insert(
                    DentryRegistryKey {
                        parent: Some(source_parent.id),
                        child,
                        child_generation: dentry.registry_generation,
                        name: Some(old_name),
                    },
                    Arc::downgrade(&dentry),
                );
            } else {
                let mut state = dentry.state.lock();
                dentry.invalidate_fsnotify_interest_cache();
                state.disconnected = true;
            }
        }
    }

    pub fn flags(&self) -> MountFlags {
        *self.flags.read()
    }

    pub fn set_flags(&self, flags: MountFlags) {
        let _gate = self.writer_gate.lock();
        self.set_flags_under_writer_gate(flags);
    }

    /// Publish a backend's terminal read-only state without waiting for the
    /// writer reporting the error. Backend I/O must be stopped separately;
    /// this prevents new VFS writers and late remount commits clearing RDONLY.
    pub(crate) fn force_readonly(&self) {
        {
            let _gate = self.writer_gate.lock();
            self.forced_readonly.store(true, Ordering::Relaxed);
            let flags = self.flags();
            self.set_flags_under_writer_gate(flags | MountFlags::RDONLY);
        }
        self.writer_wait.wake_all();
    }

    fn set_flags_under_writer_gate(&self, flags: MountFlags) {
        let mut flags = flags & MountFlags::SB_SETTABLE_MASK;
        if self.forced_readonly.load(Ordering::Relaxed) {
            flags |= MountFlags::RDONLY;
        }
        let mut current = self.flags.write();
        *current = flags;
        self.synchronous
            .store(flags.contains(MountFlags::SYNCHRONOUS), Ordering::Release);
    }

    pub fn is_synchronous(&self) -> bool {
        self.synchronous.load(Ordering::Acquire)
    }

    pub fn sample_wb_error(&self) -> ErrSeqValue {
        self.wb_error.sample()
    }

    pub fn check_and_advance_wb_error(&self, since: &mut ErrSeqValue) -> Option<SystemError> {
        self.wb_error.check_and_advance(since)
    }

    pub fn record_wb_error(&self, error: SystemError) {
        self.wb_error.set(error);
    }

    pub fn umount_read(&self) -> crate::libs::rwsem::ResourceReadGuard<'_, ()> {
        self.umount_lock.read()
    }

    pub fn try_umount_read(&self) -> Option<crate::libs::rwsem::ResourceReadGuard<'_, ()>> {
        self.umount_lock.try_read()
    }

    pub fn umount_write(&self) -> crate::libs::rwsem::ResourceWriteGuard<'_, ()> {
        self.umount_lock.write()
    }

    fn cached_unnamed_dev(&self) -> Option<DeviceNumber> {
        let minor = self.unnamed_dev_minor.load(Ordering::Acquire);
        (minor != 0).then(|| DeviceNumber::new(Major::UNNAMED_MAJOR, minor))
    }

    pub fn unnamed_dev(&self) -> Result<DeviceNumber, SystemError> {
        if let Some(dev) = self.cached_unnamed_dev() {
            return Ok(dev);
        }

        // The allocator serializes first publication across all mount views.
        // Zero remains reserved so a failed allocation can be retried.
        let mut allocator = UNNAMED_DEV_ID_ALLOCATOR.lock();
        if let Some(dev) = self.cached_unnamed_dev() {
            return Ok(dev);
        }
        let minor = allocator.alloc().ok_or(SystemError::EMFILE)? as u32;
        self.unnamed_dev_minor.store(minor, Ordering::Release);
        Ok(DeviceNumber::new(Major::UNNAMED_MAJOR, minor))
    }
}

impl Drop for SuperBlockState {
    fn drop(&mut self) {
        let minor = *self.unnamed_dev_minor.get_mut();
        if minor != 0 {
            UNNAMED_DEV_ID_ALLOCATOR.lock().free(minor as usize);
        }
    }
}

impl Debug for MountFS {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("MountFS")
            .field("mount_id", &self.mount_id)
            .finish()
    }
}

impl PartialEq for MountFS {
    fn eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.self_ref(), &other.self_ref())
    }
}

impl Hash for MountFS {
    fn hash<H: core::hash::Hasher>(&self, state: &mut H) {
        self.mount_id.hash(state);
    }
}

impl Eq for MountFS {}

#[derive(Clone, Copy, PartialEq, Eq)]
enum MountLookupPolicy {
    Follow,
    FollowNoAutomount,
    Reject,
    Backing,
}

/// @brief The Index Node of MountFS. Note that this IndexNode is merely an intermediary layer.
/// Its purpose is to connect the concrete filesystem's Inode with the mount mechanism.
#[derive(Debug)]
#[cast_to([sync] IndexNode)]
pub struct MountFSInode {
    /// Superblock-wide alias identity shared by every mount projection.
    dentry: Arc<VfsDentry>,
    /// The MountFS this Inode belongs to
    mount_fs: Arc<MountFS>,
    /// Weak reference to self
    self_ref: Weak<MountFSInode>,
}

/// A pathname renderer only needs existing mount/dentry edges. Using an inode
/// wrapper as its cursor would populate the wrapper cache on ordinary misses.
#[derive(Clone)]
struct PathCursor {
    mount: Arc<MountFS>,
    dentry: Arc<VfsDentry>,
}

impl PathCursor {
    fn from_inode(inode: &MountFSInode) -> Self {
        Self {
            mount: inode.mount_fs.clone(),
            dentry: inode.dentry.clone(),
        }
    }

    fn same_path(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.mount, &other.mount) && Arc::ptr_eq(&self.dentry, &other.dentry)
    }

    /// Caller holds the mount/dentry topology snapshot. Crossing a bind or
    /// stacked mount root emits no backend-root name and follows its existing
    /// mountpoint, rather than the backend dentry's parent.
    #[expect(
        clippy::type_complexity,
        reason = "A parent step optionally emits a name while retaining its cursor"
    )]
    fn parent_step(
        &self,
        namespace_root: Option<&Arc<MountFS>>,
    ) -> Result<Option<(Self, Option<Arc<String>>)>, SystemError> {
        if self.dentry.id == self.mount.root_dentry.id {
            if namespace_root.is_some_and(|root| Arc::ptr_eq(&self.mount, root)) {
                return Ok(None);
            }
            return Ok(self
                .mount
                .self_mountpoint()
                .map(|inode| (Self::from_inode(&inode), None)));
        }
        let state = self.dentry.state.lock();
        let name = state.name.as_ref().ok_or(SystemError::ENOENT)?.0.clone();
        let parent = state.parent.clone().ok_or(SystemError::ENOENT)?;
        Ok(Some((
            Self {
                mount: self.mount.clone(),
                dentry: parent,
            },
            Some(name),
        )))
    }
}

impl Drop for MountFSInode {
    fn drop(&mut self) {
        // The final reference may retire during a cache-only lookup's error
        // unwind. A missed cleanup retains only a dead Weak, swept on births.
        let Ok(mut cache) = self.mount_fs.wrapper_cache.try_lock() else {
            return;
        };
        // Another lookup can replace this dead weak entry before its final
        // strong owner's destructor obtains the lock. Remove only our own
        // projection, never the concurrently created replacement.
        if cache
            .entries
            .get(&self.dentry.id)
            .is_some_and(|entry| Weak::ptr_eq(entry, &self.self_ref))
        {
            cache.entries.remove(&self.dentry.id);
        }
    }
}

impl MountFS {
    /// Resolve one mount's superblock identity without performing backend I/O.
    /// Bind/copy callers supply their state explicitly; ordinary mounts may
    /// opt into a canonical state through the filesystem's narrow hook.
    fn new_mount_superblock_state(
        inner: &Arc<dyn FileSystem>,
        flags: MountFlags,
    ) -> Result<Arc<SuperBlockState>, SystemError> {
        Self::new_mount_superblock_state_in_owner(inner, flags, ProcessManager::current_user_ns())
    }

    fn new_mount_superblock_state_in_owner(
        inner: &Arc<dyn FileSystem>,
        flags: MountFlags,
        owner_user_ns: Arc<UserNamespace>,
    ) -> Result<Arc<SuperBlockState>, SystemError> {
        let flags = flags | inner.required_superblock_flags();
        if let Some(state) = inner.shared_mount_superblock_state(flags) {
            if state.shutdown_started() {
                return Err(SystemError::ESTALE);
            }
            // sget_fc checks ownership, while device-specific factories (for
            // example ext4/get_tree_bdev) validate incompatible SB options.
            // A new entry's read-only attribute is independent of this SB.
            if !Arc::ptr_eq(
                state.owner_user_ns(),
                inner.mount_context_user_ns(&owner_user_ns),
            ) {
                return Err(SystemError::EBUSY);
            }
            return Ok(state);
        }
        let owner = inner.mount_owner_user_ns().unwrap_or(owner_user_ns);
        Ok(Arc::new(SuperBlockState::new_with_owner(flags, owner)))
    }

    pub fn new(
        inner_filesystem: Arc<dyn FileSystem>,
        root_inner_inode: Option<Arc<dyn IndexNode>>,
        self_mountpoint: Option<Arc<MountFSInode>>,
        propagation: Arc<MountPropagation>,
        mnt_ns: Option<&Arc<MntNamespace>>,
        mount_flags: MountFlags,
        mount_source: Option<String>,
    ) -> Result<Arc<Self>, SystemError> {
        let super_block_state = Self::new_mount_superblock_state(&inner_filesystem, mount_flags)?;
        if let Some(domain) = inner_filesystem.page_cache_writeback_domain() {
            domain.bind(&inner_filesystem, &super_block_state)?;
        }
        if !super_block_state.try_add_external_pin() {
            return Err(SystemError::ESTALE);
        }
        Ok(Self::new_with_super_block_state(
            inner_filesystem,
            root_inner_inode,
            None,
            self_mountpoint,
            propagation,
            mnt_ns,
            mount_flags,
            MountStateInit {
                super_block_state,
                mount_source,
                construction_reserved: true,
            },
        ))
    }

    #[allow(clippy::too_many_arguments)]
    fn new_with_super_block_state(
        inner_filesystem: Arc<dyn FileSystem>,
        root_inner_inode: Option<Arc<dyn IndexNode>>,
        root_dentry: Option<Arc<VfsDentry>>,
        self_mountpoint: Option<Arc<MountFSInode>>,
        propagation: Arc<MountPropagation>,
        mnt_ns: Option<&Arc<MntNamespace>>,
        mount_flags: MountFlags,
        state_init: MountStateInit,
    ) -> Arc<Self> {
        if let Some(domain) = inner_filesystem.page_cache_writeback_domain() {
            domain
                .bind(&inner_filesystem, &state_init.super_block_state)
                .expect("MountFS domain identity must be validated before construction");
        }
        let root_inner_inode = root_inner_inode.unwrap_or_else(|| inner_filesystem.root_inode());
        let root_dentry = root_dentry.unwrap_or_else(|| {
            state_init
                .super_block_state
                .get_or_create_dentry(None, root_inner_inode.clone(), None)
                .expect("a mounted filesystem root requires readable inode metadata")
        });
        let result = Arc::new_cyclic(|self_ref| MountFS {
            inner_filesystem,
            root_inner_inode,
            root_dentry,
            root_inode: Mutex::new(Weak::new()),
            wrapper_cache: Mutex::new(MountWrapperCache::default()),
            mountpoints: ResourceMutex::new(HashMap::new()),
            tucked_under: AtomicBool::new(false),
            shrinkable: AtomicBool::new(false),
            self_mountpoint: RwSem::new_resource(self_mountpoint),
            self_ref: self_ref.clone(),
            namespace: RwSem::new_resource(MountNamespaceMembership::default()),
            propagation,
            mount_id: MountId::alloc(),
            mount_flags: RwSem::new(mount_flags),
            mount_idmap: spin::Once::new(),
            writer_count: AtomicUsize::new(0),
            writer_hold: AtomicBool::new(false),
            super_block_state: state_init.super_block_state,
            mount_source: RwSem::new(state_init.mount_source),
            mount_locks: AtomicU32::new(0),
            lifecycle: ResourceMutex::new(MountLifecycle {
                state: MountLifecycleState::Constructing,
                external_pins: 0,
                construction_reserved: state_init.construction_reserved,
                propagation_attached: true,
                detached_component: None,
            }),
        });

        if let Some(mnt_ns) = mnt_ns {
            result.set_namespace(Arc::downgrade(mnt_ns));
        }

        register_mounted_superblock(&result);
        result
    }

    pub fn deepcopy(
        &self,
        self_mountpoint: Option<Arc<MountFSInode>>,
    ) -> Result<Arc<Self>, SystemError> {
        self.deepcopy_with_root(
            self_mountpoint,
            self.root_inner_inode.clone(),
            self.root_dentry.clone(),
        )
    }

    fn deepcopy_with_root(
        &self,
        self_mountpoint: Option<Arc<MountFSInode>>,
        root_inner_inode: Arc<dyn IndexNode>,
        root_dentry: Arc<VfsDentry>,
    ) -> Result<Arc<Self>, SystemError> {
        if let Some(domain) = self.inner_filesystem.page_cache_writeback_domain() {
            domain.bind(&self.inner_filesystem, &self.super_block_state)?;
        }
        if !self.super_block_state.try_add_external_pin() {
            return Err(SystemError::ESTALE);
        }
        // Clone propagation state for the new mount copy
        let new_propagation = self.propagation.clone_for_copy();
        let mount_source = self.mount_source();

        let mountfs = Arc::new_cyclic(|self_ref| MountFS {
            inner_filesystem: self.inner_filesystem.clone(),
            root_inner_inode,
            root_dentry,
            root_inode: Mutex::new(Weak::new()),
            wrapper_cache: Mutex::new(MountWrapperCache::default()),
            mountpoints: ResourceMutex::new(HashMap::new()),
            tucked_under: AtomicBool::new(self.tucked_under.load(Ordering::Acquire)),
            shrinkable: AtomicBool::new(self.shrinkable.load(Ordering::Acquire)),
            self_mountpoint: RwSem::new_resource(self_mountpoint),
            self_ref: self_ref.clone(),
            namespace: RwSem::new_resource(MountNamespaceMembership::default()),
            propagation: new_propagation,
            mount_id: MountId::alloc(),
            mount_flags: RwSem::new(self.mount_flags()),
            mount_idmap: self
                .idmap()
                .map_or_else(spin::Once::new, spin::Once::initialized),
            writer_count: AtomicUsize::new(0),
            writer_hold: AtomicBool::new(false),
            super_block_state: self.super_block_state.clone(),
            mount_source: RwSem::new(mount_source),
            mount_locks: AtomicU32::new(self.mount_locks.load(Ordering::Acquire)),
            lifecycle: ResourceMutex::new(MountLifecycle {
                state: MountLifecycleState::Constructing,
                external_pins: 0,
                construction_reserved: true,
                propagation_attached: true,
                detached_component: None,
            }),
        });

        register_mounted_superblock(&mountfs);
        Ok(mountfs)
    }

    /// Clone exactly the visible child mounts below this mount's selected
    /// root.  The caller holds the combined mount/dentry topology snapshot;
    /// the same helper is used by recursive bind and open_tree(CLONE|RECURSIVE).
    pub(crate) fn copy_visible_submounts_locked(
        source: &Arc<Self>,
        target: &Arc<Self>,
    ) -> Result<(), SystemError> {
        let mut pending = vec![(source.clone(), target.clone())];
        while let Some((source_parent, target_parent)) = pending.pop() {
            for source_child in source_parent.mount_children() {
                let source_mountpoint =
                    source_child.self_mountpoint().ok_or(SystemError::EINVAL)?;
                let target_mountpoint =
                    match target_parent.wrapper_for_dentry(source_mountpoint.shared_dentry()) {
                        Ok(mountpoint) => mountpoint,
                        Err(SystemError::EXDEV) => continue,
                        Err(error) => return Err(error),
                    };
                if source_child.propagation().is_unbindable() {
                    if source_child.is_locked() {
                        return Err(SystemError::EPERM);
                    }
                    continue;
                }
                let target_child = source_child.deepcopy(Some(target_mountpoint.clone()))?;
                if let Err(error) =
                    target_parent.attach_top(&target_mountpoint, target_child.clone())
                {
                    Self::abandon_unpublished_tree(&target_child);
                    return Err(error);
                }
                pending.push((source_child, target_child));
            }
        }
        Ok(())
    }

    /// Linux's has_locked_children() rule: a nonrecursive clone must not
    /// expose a locked mount below the selected source dentry.
    pub(crate) fn has_locked_children_in_view_locked(
        source: &Arc<Self>,
        selected: &Arc<MountFSInode>,
    ) -> Result<bool, SystemError> {
        for child in source.mount_children() {
            let mountpoint = child.self_mountpoint().ok_or(SystemError::EINVAL)?;
            if mountpoint.relative_path_from_snapshot(selected)?.is_some() && child.is_locked() {
                return Ok(true);
            }
        }
        Ok(false)
    }

    fn collect_tree(root: &Arc<Self>) -> Vec<Arc<Self>> {
        let mut mounts = Vec::new();
        let mut pending = vec![root.clone()];
        while let Some(mount) = pending.pop() {
            pending.extend(mount.mount_children());
            mounts.push(mount);
        }
        mounts
    }

    /// Tear down a cloned tree whose peer/slave registrations have not yet
    /// been committed. Running normal propagation detach on those copied
    /// flags would mutate the still-live source group by mistake.
    pub(crate) fn abandon_unpublished_tree(root: &Arc<Self>) {
        if Self::deactivate_tree(root, false) {
            Self::schedule_final_shutdown(root.clone());
        }
    }

    pub(crate) fn collect_detached_tree(root: &Arc<Self>) -> Result<Vec<Arc<Self>>, SystemError> {
        let mut mounts = Vec::new();
        let mut pending = vec![root.clone()];
        while let Some(mount) = pending.pop() {
            let children = mount.try_mount_children()?;
            pending
                .try_reserve(children.len())
                .map_err(|_| SystemError::ENOMEM)?;
            pending.extend(children);
            mounts.try_reserve(1).map_err(|_| SystemError::ENOMEM)?;
            mounts.push(mount);
        }
        Ok(mounts)
    }

    /// A newly made filesystem becomes usable through a detached mount fd.
    pub fn create_detached_tree(
        inner_fs: Arc<dyn FileSystem>,
        superblock_flags: MountFlags,
        mount_flags: MountFlags,
        source: Option<String>,
        owner_user_ns: Arc<UserNamespace>,
    ) -> Result<Arc<DetachedMountTree>, SystemError> {
        // Filesystem construction and dentry metadata must stay outside the
        // mount-topology lock.
        // Some legacy makers return an already wrapped MountFS.  As with
        // mount(2), make a new mount object for its underlying filesystem;
        // wrapping MountFS again would create a false superblock identity.
        let (inner_fs, root_inode) = inner_fs
            .clone()
            .downcast_arc::<MountFS>()
            .map(|mount| (mount.inner_filesystem(), mount.root_inner_inode()))
            .unwrap_or_else(|| {
                let root = inner_fs.root_inode();
                (inner_fs, root)
            });
        let super_block_state =
            Self::new_mount_superblock_state_in_owner(&inner_fs, superblock_flags, owner_user_ns)?;
        if let Some(domain) = inner_fs.page_cache_writeback_domain() {
            domain.bind(&inner_fs, &super_block_state)?;
        }
        if !super_block_state.try_add_external_pin() {
            return Err(SystemError::ESTALE);
        }
        let root = Self::new_with_super_block_state(
            inner_fs,
            Some(root_inode),
            None,
            None,
            MountPropagation::new_private(),
            None,
            mount_flags,
            MountStateInit {
                super_block_state,
                mount_source: source,
                construction_reserved: true,
            },
        );
        let anonymous_ns = {
            let _topology = MOUNT_LIFECYCLE_LOCK.lock();
            let prepared = root.activate().and_then(|()| {
                MntNamespace::new_anonymous(
                    root.clone(),
                    vec![root.clone()],
                    ProcessManager::current_mntns().user_ns().clone(),
                )
            });
            match prepared {
                Ok(namespace) => namespace,
                Err(error) => {
                    Self::deactivate_disconnected_subtree(&root);
                    return Err(error);
                }
            }
        };
        Ok(Arc::new(DetachedMountTree {
            root,
            anonymous_ns: Mutex::new(Some(anonymous_ns)),
        }))
    }

    /// Clone the selected dentry, not necessarily the source mount's root.
    /// The complete visible subtree is copied under one topology snapshot.
    pub fn clone_detached_tree(
        source: &Arc<MountFSInode>,
        recursive: bool,
    ) -> Result<Arc<DetachedMountTree>, SystemError> {
        with_topology_snapshot(|| {
            let source_mount = source.mount_fs();
            if !source_mount.is_live()
                || !source_mount.is_belongs_to_mntns(&ProcessManager::current_mntns())
                || source_mount.propagation().is_unbindable()
            {
                return Err(SystemError::EINVAL);
            }
            if !recursive && Self::has_locked_children_in_view_locked(&source_mount, source)? {
                return Err(SystemError::EINVAL);
            }
            let root = source_mount.deepcopy_with_root(
                None,
                source.underlying_inode(),
                source.shared_dentry(),
            )?;
            root.unlock_mount();
            let prepared = (|| {
                if recursive {
                    Self::copy_visible_submounts_locked(&source_mount, &root)?;
                }
                let members = Self::collect_tree(&root);
                let registrations = PreparedRegistrations::prepare(&members)?;
                for mount in &members {
                    mount.activate()?;
                }
                let anonymous_ns = MntNamespace::new_anonymous(
                    root.clone(),
                    members,
                    ProcessManager::current_mntns().user_ns().clone(),
                )?;
                registrations.commit();
                Ok(anonymous_ns)
            })();
            match prepared {
                Ok(anonymous_ns) => Ok(Arc::new(DetachedMountTree {
                    root,
                    anonymous_ns: Mutex::new(Some(anonymous_ns)),
                })),
                Err(error) => {
                    Self::abandon_unpublished_tree(&root);
                    Err(error)
                }
            }
        })
    }

    pub fn mount_flags(&self) -> MountFlags {
        *self.mount_flags.read()
    }

    pub fn super_block_flags(&self) -> MountFlags {
        self.super_block_state.flags()
    }

    pub fn set_super_block_flags(&self, flags: MountFlags) {
        self.super_block_state.set_flags(flags);
    }

    pub fn combined_flags(&self) -> MountFlags {
        self.mount_flags() | self.super_block_flags()
    }

    pub fn is_readonly(&self) -> bool {
        self.combined_flags().contains(MountFlags::RDONLY)
    }

    pub fn is_sb_readonly(&self) -> bool {
        self.super_block_flags().contains(MountFlags::RDONLY)
    }

    pub fn has_writers(&self) -> bool {
        self.super_block_state.has_writers()
    }

    pub fn super_block_state(&self) -> Arc<SuperBlockState> {
        self.super_block_state.clone()
    }

    pub fn set_mount_flags(&self, mount_flags: MountFlags) {
        let _gate = self.super_block_state.writer_gate.lock();
        *self.mount_flags.write() = mount_flags;
    }

    pub fn idmap(&self) -> Option<Arc<idmap::MountIdmap>> {
        self.mount_idmap.get().cloned()
    }

    /// Called only by the prepared attribute transaction with writer admission
    /// held. A mount's ownership projection can be installed once, not replaced.
    pub(crate) fn install_idmap_under_writer_gate(&self, idmap: Arc<idmap::MountIdmap>) {
        assert!(self.mount_idmap.get().is_none());
        self.mount_idmap.call_once(|| idmap);
    }

    pub fn update_mount_flags(&self, update: impl FnOnce(&mut MountFlags)) {
        let _gate = self.super_block_state.writer_gate.lock();
        let mut mount_flags = self.mount_flags.write();
        update(&mut mount_flags);
    }

    /// Attach a mount on top of the exact shared dentry. Callers publishing a
    /// live mount must additionally hold `MOUNT_LIFECYCLE_LOCK`; keeping the
    /// primitive here free of namespace policy also allows detached prepare
    /// trees to be assembled before publication.
    pub fn attach_top(
        &self,
        mountpoint: &Arc<MountFSInode>,
        mount_fs: Arc<MountFS>,
    ) -> Result<(), SystemError> {
        self.attach_top_inner(mountpoint, mount_fs, false)
    }

    pub(crate) fn attach_new_top(
        &self,
        mountpoint: &Arc<MountFSInode>,
        mount_fs: Arc<MountFS>,
    ) -> Result<(), SystemError> {
        self.attach_top_inner(mountpoint, mount_fs, true)
    }

    pub(crate) fn attach_new_top_prelocked(
        &self,
        mountpoint: &Arc<MountFSInode>,
        mount_fs: Arc<MountFS>,
        gates: &MountEdgeCommitToken,
    ) -> Result<(), SystemError> {
        assert!(
            gates.covers(mountpoint),
            "mount-edge commit token must cover the attach dentry"
        );
        self.validate_attach_top(mountpoint, &mount_fs)?;
        self.attach_top_prelocked(mountpoint, mount_fs, true)
    }

    fn attach_top_inner(
        &self,
        mountpoint: &Arc<MountFSInode>,
        mount_fs: Arc<MountFS>,
        require_connected: bool,
    ) -> Result<(), SystemError> {
        self.validate_attach_top(mountpoint, &mount_fs)?;
        let _gate = mountpoint.dentry.mount_gate.lock();
        self.attach_top_prelocked(mountpoint, mount_fs, require_connected)
    }

    fn validate_attach_top(
        &self,
        mountpoint: &Arc<MountFSInode>,
        mount_fs: &Arc<MountFS>,
    ) -> Result<(), SystemError> {
        if !Arc::ptr_eq(&mountpoint.mount_fs, &self.self_ref()) {
            return Err(SystemError::EINVAL);
        }
        if mount_fs
            .self_mountpoint()
            .as_ref()
            .is_none_or(|child_mp| !Arc::ptr_eq(child_mp, mountpoint))
        {
            return Err(SystemError::EINVAL);
        }
        Ok(())
    }

    fn attach_top_prelocked(
        &self,
        mountpoint: &Arc<MountFSInode>,
        mount_fs: Arc<MountFS>,
        require_connected: bool,
    ) -> Result<(), SystemError> {
        if require_connected && mountpoint.is_disconnected() {
            return Err(SystemError::ENOENT);
        }
        let key = mountpoint.dentry.id;
        let mut mountpoints = self.mountpoints.lock();
        let stack = mountpoints.entry(key).or_default();
        if stack.iter().any(|child| Arc::ptr_eq(child, &mount_fs)) {
            return Err(SystemError::EEXIST);
        }
        stack.push(mount_fs);
        mountpoint
            .dentry
            .mount_edges
            .fetch_add(1, Ordering::Release);
        advance_topology_epoch();
        Ok(())
    }

    /// Insert a shadow mount below the current visible mount at this dentry.
    pub fn attach_beneath(
        &self,
        mountpoint: &Arc<MountFSInode>,
        mount_fs: Arc<MountFS>,
    ) -> Result<(), SystemError> {
        let cover_mountpoint = mount_fs.mountpoint_root_inode();
        self.attach_beneath_prepared(mountpoint, mount_fs, &cover_mountpoint)
    }

    pub(crate) fn attach_beneath_prepared(
        &self,
        mountpoint: &Arc<MountFSInode>,
        mount_fs: Arc<MountFS>,
        cover_mountpoint: &Arc<MountFSInode>,
    ) -> Result<(), SystemError> {
        if !Arc::ptr_eq(&mountpoint.mount_fs, &self.self_ref())
            || !Arc::ptr_eq(&cover_mountpoint.mount_fs, &mount_fs)
            || cover_mountpoint.dentry.id != mount_fs.root_dentry.id
            || mount_fs
                .self_mountpoint()
                .as_ref()
                .is_none_or(|child_mp| !Arc::ptr_eq(child_mp, mountpoint))
        {
            return Err(SystemError::EINVAL);
        }
        with_dentry_mount_gate_set(
            [
                Some(mountpoint.dentry.clone()),
                Some(cover_mountpoint.dentry.clone()),
                None,
            ],
            |gates| self.attach_beneath_prelocked(mountpoint, mount_fs, cover_mountpoint, gates),
        )
    }

    fn attach_beneath_prelocked(
        &self,
        mountpoint: &Arc<MountFSInode>,
        mount_fs: Arc<MountFS>,
        cover_mountpoint: &Arc<MountFSInode>,
        gates: &MountEdgeCommitToken,
    ) -> Result<(), SystemError> {
        assert!(
            gates.covers(mountpoint) && gates.covers(cover_mountpoint),
            "tuck-under commit token must cover both mount edges"
        );
        let mut mountpoints = self.mountpoints.lock();
        let stack = mountpoints.entry(mountpoint.dentry.id).or_default();
        if stack.iter().any(|child| Arc::ptr_eq(child, &mount_fs)) {
            return Err(SystemError::EEXIST);
        }
        let Some(covered) = stack.pop() else {
            stack.push(mount_fs);
            mountpoint
                .dentry
                .mount_edges
                .fetch_add(1, Ordering::Release);
            advance_topology_epoch();
            return Ok(());
        };
        stack.push(mount_fs.clone());
        drop(mountpoints);

        // Linux mnt_set_mountpoint_beneath(): the propagated mount takes the
        // original edge and the previous topper is reparented onto its root.
        covered.relocate_mountpoint(Some(cover_mountpoint.clone()));
        if let Err(error) = mount_fs.attach_top_prelocked(cover_mountpoint, covered.clone(), false)
        {
            covered.relocate_mountpoint(Some(mountpoint.clone()));
            let mut mountpoints = self.mountpoints.lock();
            let stack = mountpoints
                .get_mut(&mountpoint.dentry.id)
                .expect("tuck-under rollback retains the parent stack");
            let removed = stack.pop();
            debug_assert!(removed.is_some_and(|mount| Arc::ptr_eq(&mount, &mount_fs)));
            stack.push(covered);
            advance_topology_epoch();
            return Err(error);
        }
        covered.tucked_under.store(true, Ordering::Release);
        advance_topology_epoch();
        Ok(())
    }

    /// Detach a propagated tuck-under mount and restore the covering mount to
    /// its original parent edge.
    pub(crate) fn detach_exact_restoring_cover(
        &self,
        mount_fs: &Arc<MountFS>,
    ) -> Result<Arc<MountFS>, SystemError> {
        let cover_mountpoint = mount_fs.mountpoint_root_inode();
        let covered = mount_fs
            .mountpoints
            .lock()
            .get(&cover_mountpoint.dentry.id)
            .and_then(|stack| {
                stack
                    .iter()
                    .find(|child| child.tucked_under.load(Ordering::Acquire))
                    .cloned()
            });
        let Some(covered) = covered else {
            return self.detach_exact(mount_fs);
        };
        self.restore_exact_cover(mount_fs, &cover_mountpoint, &covered)
    }

    /// Transaction rollback variant using the exact topper and root wrapper
    /// captured during prepare. It performs no discovery or allocation.
    pub(crate) fn detach_exact_restoring_prepared_cover(
        &self,
        mount_fs: &Arc<MountFS>,
        cover_mountpoint: Option<&Arc<MountFSInode>>,
        covered: Option<&Arc<MountFS>>,
    ) -> Result<Arc<MountFS>, SystemError> {
        match (cover_mountpoint, covered) {
            (None, None) => self.detach_exact(mount_fs),
            (Some(cover_mountpoint), Some(covered)) => {
                if !covered.tucked_under.load(Ordering::Acquire)
                    || !mount_fs
                        .mountpoints
                        .lock()
                        .get(&cover_mountpoint.dentry.id)
                        .is_some_and(|stack| stack.iter().any(|child| Arc::ptr_eq(child, covered)))
                {
                    return Err(SystemError::ENOENT);
                }
                self.restore_exact_cover(mount_fs, cover_mountpoint, covered)
            }
            _ => Err(SystemError::EINVAL),
        }
    }

    /// Remove one exact mount edge while moving every mount stacked on the
    /// removed mount's root back to the removed edge in chronological order.
    ///
    /// This is the `umount_list()` restoration operation used by propagated
    /// umount. Each tuple identifies whether that root child is restored to the
    /// original parent (`true`) or retained below a lazy-detached parent
    /// (`false`). Commit capacity is reserved during preflight.
    pub(crate) fn detach_exact_restoring_root_children(
        &self,
        mount_fs: &Arc<MountFS>,
        root_children: Vec<(Arc<MountFS>, bool)>,
        reservation: &MountEdgeReservation,
    ) -> Result<Arc<MountFS>, SystemError> {
        let original_mountpoint = mount_fs.self_mountpoint().ok_or(SystemError::EINVAL)?;
        if !Arc::ptr_eq(&original_mountpoint.mount_fs, &self.self_ref())
            || !Arc::ptr_eq(&reservation.parent, &self.self_ref())
            || !Arc::ptr_eq(reservation.mountpoint(), &original_mountpoint)
            || Arc::ptr_eq(&self.self_ref(), mount_fs)
        {
            return Err(SystemError::EINVAL);
        }
        let root_mountpoint = mount_fs.mountpoint_root_inode();
        let original_dentry = original_mountpoint.shared_dentry();
        let root_dentry = root_mountpoint.shared_dentry();

        with_dentry_mount_gates(Some(&original_dentry), Some(&root_dentry), || {
            fn replace_edge(
                parent_mountpoints: &mut HashMap<DentryId, Vec<Arc<MountFS>>>,
                child_mountpoints: &mut HashMap<DentryId, Vec<Arc<MountFS>>>,
                original_mountpoint: &Arc<MountFSInode>,
                root_mountpoint: &Arc<MountFSInode>,
                mount_fs: &Arc<MountFS>,
                root_children: &[(Arc<MountFS>, bool)],
            ) -> Result<(), SystemError> {
                let parent_stack = parent_mountpoints
                    .get(&original_mountpoint.dentry_id())
                    .ok_or(SystemError::ENOENT)?;
                let parent_index = parent_stack
                    .iter()
                    .position(|child| Arc::ptr_eq(child, mount_fs))
                    .ok_or(SystemError::ENOENT)?;
                let actual_root_children = child_mountpoints
                    .get(&root_mountpoint.dentry_id())
                    .map(Vec::as_slice)
                    .unwrap_or_default();
                if actual_root_children.len() != root_children.len()
                    || actual_root_children
                        .iter()
                        .zip(root_children)
                        .any(|(actual, (expected, _))| !Arc::ptr_eq(actual, expected))
                {
                    return Err(SystemError::EBUSY);
                }

                let parent_stack = parent_mountpoints
                    .get_mut(&original_mountpoint.dentry_id())
                    .expect("validated propagated-umount parent stack");
                parent_stack.remove(parent_index);
                let mut offset = 0;
                for (child, restore) in root_children {
                    if !restore {
                        continue;
                    }
                    child.relocate_mountpoint(Some(original_mountpoint.clone()));
                    child.tucked_under.store(false, Ordering::Release);
                    parent_stack.insert(parent_index + offset, child.clone());
                    offset += 1;
                }
                let remove_root_key = if root_children.is_empty() {
                    false
                } else {
                    let root_stack = child_mountpoints
                        .get_mut(&root_mountpoint.dentry_id())
                        .expect("validated propagated-umount root stack");
                    let mut index = 0;
                    root_stack.retain(|_| {
                        let retain = !root_children[index].1;
                        index += 1;
                        retain
                    });
                    root_stack.is_empty()
                };
                if remove_root_key {
                    child_mountpoints.remove(&root_mountpoint.dentry_id());
                }
                Ok(())
            }

            if self.mount_id.data() < mount_fs.mount_id.data() {
                let mut parent_mountpoints = self.mountpoints.lock();
                let mut child_mountpoints = mount_fs.mountpoints.lock();
                replace_edge(
                    &mut parent_mountpoints,
                    &mut child_mountpoints,
                    &original_mountpoint,
                    &root_mountpoint,
                    mount_fs,
                    &root_children,
                )?;
            } else {
                let mut child_mountpoints = mount_fs.mountpoints.lock();
                let mut parent_mountpoints = self.mountpoints.lock();
                replace_edge(
                    &mut parent_mountpoints,
                    &mut child_mountpoints,
                    &original_mountpoint,
                    &root_mountpoint,
                    mount_fs,
                    &root_children,
                )?;
            }

            let restored_count = root_children.iter().filter(|(_, restore)| *restore).count();
            root_dentry
                .mount_edges
                .fetch_sub(restored_count, Ordering::Release);
            if restored_count == 0 {
                original_dentry.mount_edges.fetch_sub(1, Ordering::Release);
            } else if restored_count > 1 {
                original_dentry
                    .mount_edges
                    .fetch_add(restored_count - 1, Ordering::Release);
            }
            advance_topology_epoch();
            Ok(mount_fs.clone())
        })
    }

    fn restore_exact_cover(
        &self,
        mount_fs: &Arc<MountFS>,
        cover_mountpoint: &Arc<MountFSInode>,
        covered: &Arc<MountFS>,
    ) -> Result<Arc<MountFS>, SystemError> {
        let original_mountpoint = mount_fs.self_mountpoint().ok_or(SystemError::EINVAL)?;
        // Preserve the clone-root Vec until restoration completes. This is
        // the rollback counterpart of the prepare-time cover reservation.
        let _cover_reservation = mount_fs.reserve_mount_edge(cover_mountpoint, 0)?;
        mount_fs.detach_exact_keep_slot(covered)?;
        covered.relocate_mountpoint(Some(original_mountpoint.clone()));
        let removed = match self.replace_exact_edge_prepared(mount_fs, covered.clone()) {
            Ok(removed) => removed,
            Err(error) => {
                // All objects remain owned; reconstruct the tuck-under
                // topology without allocating from the reserved cover slot.
                covered.relocate_mountpoint(Some(cover_mountpoint.clone()));
                mount_fs.attach_top(cover_mountpoint, covered.clone())?;
                covered.restore_tucked_under(true);
                return Err(error);
            }
        };
        covered.tucked_under.store(false, Ordering::Release);
        Ok(removed)
    }

    /// Replace one exact edge in place, preserving the parent stack's key,
    /// capacity, ordering and mount-edge count.
    pub(crate) fn replace_exact_edge_prepared(
        &self,
        old: &Arc<MountFS>,
        replacement: Arc<MountFS>,
    ) -> Result<Arc<MountFS>, SystemError> {
        let mountpoint = old.self_mountpoint().ok_or(SystemError::EINVAL)?;
        let _gate = mountpoint.dentry.mount_gate.lock();
        self.replace_exact_edge_prepared_prelocked(old, replacement, &mountpoint)
    }

    pub(crate) fn replace_exact_edge_prepared_with_token(
        &self,
        old: &Arc<MountFS>,
        replacement: Arc<MountFS>,
        gates: &MountEdgeCommitToken,
    ) -> Result<Arc<MountFS>, SystemError> {
        let mountpoint = old.self_mountpoint().ok_or(SystemError::EINVAL)?;
        assert!(
            gates.covers(&mountpoint),
            "mount-edge commit token must cover the replace dentry"
        );
        self.replace_exact_edge_prepared_prelocked(old, replacement, &mountpoint)
    }

    fn replace_exact_edge_prepared_prelocked(
        &self,
        old: &Arc<MountFS>,
        replacement: Arc<MountFS>,
        mountpoint: &Arc<MountFSInode>,
    ) -> Result<Arc<MountFS>, SystemError> {
        if !Arc::ptr_eq(&mountpoint.mount_fs, &self.self_ref())
            || replacement
                .self_mountpoint()
                .as_ref()
                .is_none_or(|replacement_mp| !Arc::ptr_eq(replacement_mp, mountpoint))
        {
            return Err(SystemError::EINVAL);
        }
        let mut mountpoints = self.mountpoints.lock();
        let stack = mountpoints
            .get_mut(&mountpoint.dentry.id)
            .ok_or(SystemError::ENOENT)?;
        let index = stack
            .iter()
            .position(|child| Arc::ptr_eq(child, old))
            .ok_or(SystemError::ENOENT)?;
        let removed = core::mem::replace(&mut stack[index], replacement);
        advance_topology_epoch();
        Ok(removed)
    }

    pub(crate) fn detach_exact_keep_slot(
        &self,
        mount_fs: &Arc<MountFS>,
    ) -> Result<Arc<MountFS>, SystemError> {
        let mountpoint = mount_fs.self_mountpoint().ok_or(SystemError::EINVAL)?;
        let _gate = mountpoint.dentry.mount_gate.lock();
        self.detach_exact_keep_slot_prelocked(mount_fs, &mountpoint)
    }

    pub(crate) fn detach_exact_keep_slot_with_token(
        &self,
        mount_fs: &Arc<MountFS>,
        gates: &MountEdgeCommitToken,
    ) -> Result<Arc<MountFS>, SystemError> {
        let mountpoint = mount_fs.self_mountpoint().ok_or(SystemError::EINVAL)?;
        assert!(
            gates.covers(&mountpoint),
            "mount-edge commit token must cover the detach dentry"
        );
        self.detach_exact_keep_slot_prelocked(mount_fs, &mountpoint)
    }

    fn detach_exact_keep_slot_prelocked(
        &self,
        mount_fs: &Arc<MountFS>,
        mountpoint: &Arc<MountFSInode>,
    ) -> Result<Arc<MountFS>, SystemError> {
        if !Arc::ptr_eq(&mountpoint.mount_fs, &self.self_ref()) {
            return Err(SystemError::EINVAL);
        }
        let key = mountpoint.dentry.id;
        let mut mountpoints = self.mountpoints.lock();
        let stack = mountpoints.get_mut(&key).ok_or(SystemError::ENOENT)?;
        let index = stack
            .iter()
            .position(|child| Arc::ptr_eq(child, mount_fs))
            .ok_or(SystemError::ENOENT)?;
        let removed = stack.remove(index);
        mountpoint
            .dentry
            .mount_edges
            .fetch_sub(1, Ordering::Release);
        advance_topology_epoch();
        Ok(removed)
    }

    pub fn lookup_top(&self, mountpoint: &Arc<MountFSInode>) -> Option<Arc<MountFS>> {
        self.mountpoints
            .lock()
            .get(&mountpoint.dentry.id)
            .and_then(|stack| stack.last().cloned())
    }

    pub fn children_at(&self, mountpoint: &Arc<MountFSInode>) -> Vec<Arc<MountFS>> {
        self.mountpoints
            .lock()
            .get(&mountpoint.dentry.id)
            .cloned()
            .unwrap_or_default()
    }

    pub fn detach_exact(&self, mount_fs: &Arc<MountFS>) -> Result<Arc<MountFS>, SystemError> {
        let mountpoint = mount_fs.self_mountpoint().ok_or(SystemError::EINVAL)?;
        if !Arc::ptr_eq(&mountpoint.mount_fs, &self.self_ref()) {
            return Err(SystemError::EINVAL);
        }
        let _gate = mountpoint.dentry.mount_gate.lock();
        let key = mountpoint.dentry.id;
        let mut mountpoints = self.mountpoints.lock();
        let stack = mountpoints.get_mut(&key).ok_or(SystemError::ENOENT)?;
        let index = stack
            .iter()
            .position(|child| Arc::ptr_eq(child, mount_fs))
            .ok_or(SystemError::ENOENT)?;
        let removed = stack.remove(index);
        mountpoint
            .dentry
            .mount_edges
            .fetch_sub(1, Ordering::Release);
        if stack.is_empty() {
            mountpoints.remove(&key);
        }
        advance_topology_epoch();
        Ok(removed)
    }

    pub fn mount_children(&self) -> Vec<Arc<MountFS>> {
        self.mountpoints
            .lock()
            .values()
            .flat_map(|stack| stack.iter().cloned())
            .collect()
    }

    pub(crate) fn try_mount_children(&self) -> Result<Vec<Arc<MountFS>>, SystemError> {
        let mountpoints = self.mountpoints.lock();
        let count = mountpoints.values().try_fold(0usize, |count, stack| {
            count.checked_add(stack.len()).ok_or(SystemError::ENOMEM)
        })?;
        let mut children = Vec::new();
        children
            .try_reserve(count)
            .map_err(|_| SystemError::ENOMEM)?;
        for stack in mountpoints.values() {
            children.extend(stack.iter().cloned());
        }
        Ok(children)
    }

    pub fn mountpoints(&self) -> ResourceMutexGuard<'_, HashMap<DentryId, Vec<Arc<MountFS>>>> {
        self.mountpoints.lock()
    }

    pub fn propagation(&self) -> Arc<MountPropagation> {
        self.propagation.clone()
    }

    /// Reserve the HashMap key and stack capacity needed by a future exact
    /// edge publication. Callers hold `MOUNT_LIFECYCLE_LOCK`, so no topology
    /// writer can consume the reserved slot before commit.
    pub(crate) fn reserve_mount_edge(
        &self,
        mountpoint: &Arc<MountFSInode>,
        additional: usize,
    ) -> Result<MountEdgeReservation, SystemError> {
        if !Arc::ptr_eq(&mountpoint.mount_fs, &self.self_ref()) {
            return Err(SystemError::EINVAL);
        }
        let key = mountpoint.dentry.id;
        let mut mountpoints = self.mountpoints.lock();
        if let Some(stack) = mountpoints.get_mut(&key) {
            stack
                .try_reserve(additional)
                .map_err(|_| SystemError::ENOMEM)?;
        } else {
            mountpoints
                .try_reserve(1)
                .map_err(|_| SystemError::ENOMEM)?;
            let mut stack = Vec::new();
            stack
                .try_reserve(additional)
                .map_err(|_| SystemError::ENOMEM)?;
            mountpoints.insert(key, stack);
        }
        Ok(MountEdgeReservation {
            parent: self.self_ref(),
            mountpoint: mountpoint.clone(),
        })
    }

    /// Get the mount ID
    pub fn mount_id(&self) -> MountId {
        self.mount_id
    }

    pub fn set_namespace(&self, namespace: Weak<MntNamespace>) {
        let owner = namespace
            .upgrade()
            .expect("mount ownership is assigned to a live namespace");
        let mut membership = self.namespace.write();
        assert!(
            !membership.accounted(),
            "an accounted mount cannot change namespace ownership"
        );
        if let Some(owner) = membership.owner.as_ref() {
            assert!(
                Weak::ptr_eq(owner, &namespace),
                "a constructing mount cannot be rebound to another namespace"
            );
        }
        membership.owner = Some(namespace);
        drop(membership);
        drop(owner);
    }

    pub fn namespace(&self) -> Option<Arc<MntNamespace>> {
        self.namespace.read().owner.as_ref().and_then(Weak::upgrade)
    }

    pub fn clear_namespace(&self) {
        let mut membership = self.namespace.write();
        assert!(
            !membership.accounted(),
            "namespace accounting must be released before clearing ownership"
        );
        membership.owner = None;
    }

    /// Temporarily transfer an anonymous tree member while both namespaces
    /// are serialized by the mount lifecycle lock. The destination's pending
    /// reservation becomes committed only after its root edge is published.
    pub(crate) fn transfer_anonymous_namespace(
        &self,
        from: &Arc<MntNamespace>,
        to: &Arc<MntNamespace>,
    ) {
        let mut membership = self.namespace.write();
        assert!(
            membership.accounted()
                && membership
                    .owner
                    .as_ref()
                    .is_some_and(|owner| Weak::ptr_eq(owner, &Arc::downgrade(from))),
            "anonymous tree member must be accounted in its source namespace"
        );
        membership.owner = Some(Arc::downgrade(to));
        membership.link = MountNamespaceLink::Unaccounted;
    }

    pub(crate) fn restore_anonymous_namespace(
        &self,
        from: &Arc<MntNamespace>,
        to: &Arc<MntNamespace>,
    ) {
        let mut membership = self.namespace.write();
        assert!(
            !membership.accounted()
                && membership
                    .owner
                    .as_ref()
                    .is_some_and(|owner| Weak::ptr_eq(owner, &Arc::downgrade(to))),
            "failed anonymous transfer must restore exactly its source owner"
        );
        membership.owner = Some(Arc::downgrade(from));
        membership.link = MountNamespaceLink::Accounted(from.committed_mounts());
    }

    pub(crate) fn can_mark_namespace_accounted(&self, namespace: &Arc<MntNamespace>) -> bool {
        let expected = Arc::downgrade(namespace);
        let membership = self.namespace.read();
        !membership.accounted()
            && membership
                .owner
                .as_ref()
                .is_some_and(|owner| Weak::ptr_eq(owner, &expected))
    }

    pub(crate) fn mark_namespace_accounted(&self, namespace: &Arc<MntNamespace>) {
        self.mark_namespace_accounted_weak(
            &Arc::downgrade(namespace),
            namespace.committed_mounts(),
        );
    }

    pub(crate) fn mark_namespace_accounted_weak(
        &self,
        namespace: &Weak<MntNamespace>,
        count: Arc<AtomicU32>,
    ) {
        let mut membership = self.namespace.write();
        assert!(
            !membership.accounted()
                && membership
                    .owner
                    .as_ref()
                    .is_some_and(|owner| Weak::ptr_eq(owner, namespace)),
            "mount accounting must match its namespace owner"
        );
        membership.link = MountNamespaceLink::Accounted(count);
    }

    pub(crate) fn take_namespace_accounted(&self, namespace: &Weak<MntNamespace>) -> bool {
        let mut membership = self.namespace.write();
        let owner_matches = membership
            .owner
            .as_ref()
            .is_some_and(|owner| Weak::ptr_eq(owner, namespace));
        assert!(
            !membership.accounted() || owner_matches,
            "an accounted mount cannot be released by another namespace"
        );
        if !owner_matches || !membership.accounted() {
            return false;
        }
        membership.link = MountNamespaceLink::Unaccounted;
        true
    }

    /// Release a committed mount without requiring the namespace's weak
    /// reference to upgrade. Its Drop may already be waiting for the same
    /// mount lifecycle lock held by the unmount transaction.
    pub(crate) fn release_namespace_accounted(&self) {
        self.namespace.write().release();
    }

    /// Called only for an already disconnected subtree. Replace a temporary
    /// list link, releasing the old namespace charge on the first visit.
    fn swap_teardown_link(&self, next: Option<Arc<Self>>) -> Option<Arc<Self>> {
        let mut membership = self.namespace.write();
        membership.release();
        membership.owner = None;
        let link = next.map_or(MountNamespaceLink::Unaccounted, MountNamespaceLink::Next);
        match core::mem::replace(&mut membership.link, link) {
            MountNamespaceLink::Next(next) => Some(next),
            _ => None,
        }
    }

    /// check_mnt(): Check whether the current MountFS belongs to the specified mount namespace.
    pub fn is_belongs_to_mntns(&self, mntns: &Arc<MntNamespace>) -> bool {
        self.namespace().is_some_and(|ns| Arc::ptr_eq(&ns, mntns))
    }

    pub fn fs_type(&self) -> &str {
        self.inner_filesystem.name()
    }

    pub fn mount_source(&self) -> Option<String> {
        self.mount_source.read().clone()
    }

    pub fn set_mount_source(&self, mount_source: Option<String>) {
        *self.mount_source.write() = mount_source;
    }

    pub(crate) fn lock_mount(&self) {
        self.mount_locks
            .fetch_or(MountLockFlags::TOPOLOGY.bits(), Ordering::Release);
    }

    pub(crate) fn unlock_mount(&self) {
        self.mount_locks
            .fetch_and(!MountLockFlags::TOPOLOGY.bits(), Ordering::Release);
    }

    pub(crate) fn is_locked(&self) -> bool {
        self.mount_locks.load(Ordering::Acquire) & MountLockFlags::TOPOLOGY.bits() != 0
    }

    /// Linux `lock_mnt_tree()` semantics for mounts copied across a user
    /// namespace boundary. Attribute locks snapshot per-mount flags only;
    /// superblock flags have separate ownership and reconfiguration rules.
    pub(crate) fn lock_cross_user_mount(&self) {
        let mount_flags = self.mount_flags();
        let mut locks = MountLockFlags::TOPOLOGY | MountLockFlags::ATIME;
        if mount_flags.contains(MountFlags::RDONLY) {
            locks.insert(MountLockFlags::READONLY);
        }
        if mount_flags.contains(MountFlags::NODEV) {
            locks.insert(MountLockFlags::NODEV);
        }
        if mount_flags.contains(MountFlags::NOSUID) {
            locks.insert(MountLockFlags::NOSUID);
        }
        if mount_flags.contains(MountFlags::NOEXEC) {
            locks.insert(MountLockFlags::NOEXEC);
        }
        self.mount_locks.fetch_or(locks.bits(), Ordering::Release);
    }

    /// Linux `can_change_locked_flags()` equivalent for remount admission.
    /// Locks prevent relaxing attributes that were present at lock time and
    /// prevent changing the atime policy, while still allowing stricter flags
    /// that were not locked to be added.
    pub(crate) fn can_reconfigure_mount_flags(&self, requested: MountFlags) -> bool {
        let locks = MountLockFlags::from_bits_truncate(self.mount_locks.load(Ordering::Acquire));
        if locks.contains(MountLockFlags::READONLY) && !requested.contains(MountFlags::RDONLY) {
            return false;
        }
        if locks.contains(MountLockFlags::NODEV) && !requested.contains(MountFlags::NODEV) {
            return false;
        }
        if locks.contains(MountLockFlags::NOSUID) && !requested.contains(MountFlags::NOSUID) {
            return false;
        }
        if locks.contains(MountLockFlags::NOEXEC) && !requested.contains(MountFlags::NOEXEC) {
            return false;
        }
        !locks.contains(MountLockFlags::ATIME)
            || (self.mount_flags() & MountFlags::MNT_ATIME_MASK)
                == (requested & MountFlags::MNT_ATIME_MASK)
    }

    #[inline(never)]
    pub fn self_mountpoint(&self) -> Option<Arc<MountFSInode>> {
        self.self_mountpoint.read().as_ref().cloned()
    }

    pub fn parent_mount(&self) -> Option<Arc<MountFS>> {
        self.self_mountpoint().map(|inode| inode.mount_fs.clone())
    }

    pub fn set_self_mountpoint(&self, mountpoint: Option<Arc<MountFSInode>>) {
        *self.self_mountpoint.write() = mountpoint;
    }

    /// Relocate the backlink of a live mount under the topology lock.
    pub(crate) fn relocate_mountpoint(&self, mountpoint: Option<Arc<MountFSInode>>) {
        // tucked_under describes the current parent edge, not the mount
        // object. A relocation starts a normal edge; attach_beneath marks the
        // role again only after its special topology is committed.
        self.tucked_under.store(false, Ordering::Release);
        *self.self_mountpoint.write() = mountpoint;
    }

    pub(crate) fn is_tucked_under(&self) -> bool {
        self.tucked_under.load(Ordering::Acquire)
    }

    pub(crate) fn restore_tucked_under(&self, tucked: bool) {
        self.tucked_under.store(tucked, Ordering::Release);
    }

    /// @brief Wrap a MountFS object in an Arc pointer.
    /// The main purpose of this function is to initialize the self-referencing Weak pointer within the MountFS object.
    /// This function should only be called in constructors.
    #[allow(dead_code)]
    #[deprecated]
    fn wrap(self) -> Arc<Self> {
        // Create Arc pointer
        let mount_fs: Arc<MountFS> = Arc::new(self);
        // Create weak pointer
        let weak: Weak<MountFS> = Arc::downgrade(&mount_fs);

        // Convert the Arc pointer to a raw pointer and assign to its internal self_ref field
        let ptr: *mut MountFS = mount_fs.as_ref() as *const Self as *mut Self;
        unsafe {
            (*ptr).self_ref = weak;
            // Return the initialized MountFS object
            return mount_fs;
        }
    }

    /// @brief Get the root inode of the filesystem at this mount point
    pub fn mountpoint_root_inode(&self) -> Arc<MountFSInode> {
        let mut root_inode = self.root_inode.lock();
        if let Some(inode) = root_inode.upgrade() {
            return inode;
        }

        let inode =
            MountFSInode::from_dentry(self.root_dentry.clone(), self.self_ref.upgrade().unwrap());
        *root_inode = Arc::downgrade(&inode);
        inode
    }

    pub fn inner_filesystem(&self) -> Arc<dyn FileSystem> {
        return self.inner_filesystem.clone();
    }

    pub fn root_inner_inode(&self) -> Arc<dyn IndexNode> {
        self.root_inner_inode.clone()
    }

    pub fn root_dentry(&self) -> Arc<VfsDentry> {
        self.root_dentry.clone()
    }

    /// Return the mount root as a path relative to the underlying superblock.
    /// This is the fourth field of `/proc/*/mountinfo`; unlike an ordinary
    /// absolute path it must not cross this mount's parent edge.
    pub fn root_path(&self) -> Result<String, SystemError> {
        let _path_snapshot = DENTRY_TOPOLOGY_LOCK.read();
        let _namespace_guard = self.super_block_state.dentry_namespace_lock.read();
        self.root_path_from_snapshot()
    }

    /// Snapshot-only variant of [`Self::root_path`].  The caller must hold
    /// `DENTRY_TOPOLOGY_LOCK` and the mount lifecycle snapshot.
    pub(crate) fn root_path_from_snapshot(&self) -> Result<String, SystemError> {
        // Linux nsfs reports an anonymous namespace bind root as
        // `type:[ino]`, without the slash used by ordinary filesystem paths.
        if self.root_dentry.anonymous {
            return self
                .root_dentry
                .state
                .lock()
                .name
                .clone()
                .map(|name| name.to_string())
                .ok_or(SystemError::EINVAL);
        }
        let mut current = self.root_dentry.clone();
        let mut parts: Vec<Arc<String>> = Vec::new();
        let mut deleted = false;
        loop {
            let state = current.state.lock();
            deleted |= state.disconnected;
            let parent = state.parent.clone();
            if let Some(name) = state.name.as_ref() {
                parts.push(name.0.clone());
            }
            drop(state);
            let Some(parent) = parent else {
                break;
            };
            current = parent;
            if parts.len() > 4096 {
                return Err(SystemError::ELOOP);
            }
        }
        parts.reverse();
        let mut path = String::new();
        for part in parts {
            path.push('/');
            path.push_str(&part);
        }
        if path.is_empty() {
            path.push('/');
        }
        if deleted {
            path.push_str("//deleted");
        }
        Ok(path)
    }

    pub fn wrapper_for_dentry(
        &self,
        dentry: Arc<VfsDentry>,
    ) -> Result<Arc<MountFSInode>, SystemError> {
        let _namespace_guard = self.super_block_state.dentry_namespace_lock.read();
        if !dentry_is_descendant_of(&dentry, &self.root_dentry) {
            return Err(SystemError::EXDEV);
        }
        Ok(MountFSInode::from_dentry(dentry, self.self_ref()))
    }

    /// Project an already-existing topology edge while copying a namespace.
    /// Existing hidden edges must be retained even if a cross-namespace rename
    /// moved their dentry outside this bind mount's currently reachable root.
    pub(crate) fn wrapper_for_existing_edge(&self, dentry: Arc<VfsDentry>) -> Arc<MountFSInode> {
        MountFSInode::from_dentry(dentry, self.self_ref())
    }

    pub fn self_ref(&self) -> Arc<Self> {
        self.self_ref.upgrade().unwrap()
    }

    /// Activate an initialized mount in the shared-superblock lifecycle.
    /// Namespace/topology publication is separate; detached mounts and a boot
    /// replacement root may need normal inode operations before attachment.
    /// Construction failures before this point require no counter rollback.
    pub(crate) fn activate(&self) -> Result<(), SystemError> {
        let mut lifecycle = self.lifecycle.lock();
        if lifecycle.state != MountLifecycleState::Constructing {
            return Err(SystemError::EINVAL);
        }
        self.super_block_state
            .activate_mount(lifecycle.construction_reserved)?;
        lifecycle.construction_reserved = false;
        lifecycle.state = MountLifecycleState::Live;
        Ok(())
    }

    /// Like dissolve_on_fput(UMOUNT_CONNECTED), preserve all descendant
    /// edges while a path still pins the detached tree. The anonymous
    /// namespace reserved this component before publishing a recursive tree.
    pub(crate) fn release_anonymous_tree_locked(
        root: &Arc<Self>,
        component: &Arc<DetachedMountComponent>,
    ) {
        // The lifecycle lock protects topology. Reuse the released namespace
        // accounting links as a stack without consuming the actual edges.
        let mut pending = Some(root.clone());
        while let Some(mount) = pending {
            pending = mount.swap_teardown_link(None);
            for child in mount.mountpoints.lock().values().flatten() {
                assert!(child.swap_teardown_link(pending).is_none());
                pending = Some(child.clone());
            }
            mount.detach_propagation_once();
            component.attach(&mount);
        }
        if component.finish_initialization() {
            Self::deactivate_disconnected_subtree(root);
        }
    }

    /// Remove one published mount from superblock activity exactly once.
    /// This performs no filesystem I/O; final shutdown is delegated to workqueue.
    pub(crate) fn deactivate(&self) {
        if self.deactivate_for_shutdown() {
            Self::schedule_final_shutdown(self.self_ref());
        }
    }

    /// The winner owns final shutdown and must run it outside topology locks.
    #[must_use]
    fn deactivate_for_shutdown(&self) -> bool {
        let (should_remove, release_construction, should_leave_propagation) = {
            let mut lifecycle = self.lifecycle.lock();
            let should_leave_propagation = lifecycle.propagation_attached;
            lifecycle.propagation_attached = false;
            let (should_remove, release_construction) = match lifecycle.state {
                MountLifecycleState::Constructing => {
                    lifecycle.state = MountLifecycleState::Detached;
                    let reserved = lifecycle.construction_reserved;
                    lifecycle.construction_reserved = false;
                    (false, reserved)
                }
                MountLifecycleState::Live
                | MountLifecycleState::Detaching
                | MountLifecycleState::DetachedConnected => {
                    lifecycle.state = MountLifecycleState::Detached;
                    lifecycle.detached_component = None;
                    (true, false)
                }
                MountLifecycleState::Detached => (false, false),
            };
            (
                should_remove,
                release_construction,
                should_leave_propagation,
            )
        };
        if should_leave_propagation {
            detach_mount_propagation(&self.self_ref());
        }
        (release_construction && self.super_block_state.remove_external_pin())
            || (should_remove && self.super_block_state.remove_mount())
    }

    /// Record that a prepared batch graph commit already removed this mount's
    /// propagation relationships. Later lifecycle teardown must not repeat it.
    pub(crate) fn mark_propagation_detached(&self) {
        self.lifecycle.lock().propagation_attached = false;
    }

    fn detach_propagation_once(&self) {
        let should_detach = {
            let mut lifecycle = self.lifecycle.lock();
            core::mem::replace(&mut lifecycle.propagation_attached, false)
        };
        if should_detach {
            detach_mount_propagation(&self.self_ref());
        }
    }

    pub(crate) fn has_external_pins(&self) -> bool {
        self.lifecycle.lock().external_pins != 0
    }

    #[cfg(test)]
    pub(crate) fn superblock_external_pin_count(&self) -> usize {
        self.super_block_state
            .lifecycle
            .lock_irqsave()
            .external_pins
    }

    pub(crate) fn is_live(&self) -> bool {
        self.lifecycle.lock().state == MountLifecycleState::Live
    }

    /// Whether this mount may receive topology edges while serialized by the
    /// lifecycle lock. Detached trees are assembled in `Constructing` before
    /// they are published, so both constructing and live parents are valid.
    pub(crate) fn accepts_topology_edges(&self) -> bool {
        matches!(
            self.lifecycle.lock().state,
            MountLifecycleState::Constructing | MountLifecycleState::Live
        )
    }

    pub(crate) fn try_pin_snapshot(&self) -> Result<MountSnapshotGuard, SystemError> {
        if !self.super_block_state.try_add_external_pin() {
            return Err(SystemError::ESTALE);
        }
        Ok(MountSnapshotGuard {
            mount: self.self_ref(),
        })
    }

    /// Finish lifecycle teardown for a subtree already disconnected from its
    /// parent topology (propagation and namespace destruction paths).
    pub(crate) fn deactivate_disconnected_subtree(root: &Arc<Self>) {
        if Self::deactivate_tree(root, true) {
            Self::schedule_final_shutdown(root.clone());
        }
    }

    /// Return the root's final shutdown obligation to the caller. Descendants
    /// still retire asynchronously in the original children-first order.
    #[must_use]
    fn deactivate_tree(root: &Arc<Self>, registered: bool) -> bool {
        // Drain each parent exactly once. Transfer the existing child Arcs
        // into the work list before dropping their mountpoint backlinks.
        let mut pending = Some(root.clone());
        let mut retired = None;
        while let Some(mount) = pending {
            if !registered {
                mount.mark_propagation_detached();
            }
            pending = mount.swap_teardown_link(retired);
            let edges = core::mem::take(&mut *mount.mountpoints.lock());
            for child in edges.into_values().flatten() {
                if let Some(mountpoint) = child.self_mountpoint() {
                    mountpoint
                        .dentry
                        .mount_edges
                        .fetch_sub(1, Ordering::Release);
                }
                assert!(child.swap_teardown_link(pending).is_none());
                pending = Some(child);
            }
            retired = Some(mount);
        }

        // This list is the reverse of the parent-first walk. Unlink before
        // deactivation so even deep trees never recurse through Arc::drop.
        while let Some(mount) = retired {
            retired = mount.swap_teardown_link(None);
            mount.set_self_mountpoint(None);
            if retired.is_none() {
                debug_assert!(Arc::ptr_eq(&mount, root));
                return mount.deactivate_for_shutdown();
            }
            mount.deactivate();
        }
        unreachable!("a disconnected tree always contains its root")
    }

    /// Complete an umount after the root edge has been removed. Lazy detach
    /// keeps locked descendants connected to their detached parent, matching
    /// Linux `disconnect_mount()`. Such retained Arc components are reaped by
    /// workqueue after their last external path/file pin disappears.
    pub(crate) fn finish_disconnected_umount(
        root: &Arc<Self>,
        lazy: bool,
    ) -> Result<(), SystemError> {
        if !lazy {
            Self::deactivate_disconnected_subtree(root);
            return Ok(());
        }

        fn collect(root: &Arc<MountFS>) -> Vec<Arc<MountFS>> {
            let mut mounts = Vec::new();
            let mut pending = vec![root.clone()];
            while let Some(mount) = pending.pop() {
                pending.extend(mount.mount_children());
                mounts.push(mount);
            }
            mounts
        }

        let mounts = collect(root);
        for mount in &mounts {
            let mut lifecycle = mount.lifecycle.lock();
            if lifecycle.state == MountLifecycleState::Live {
                lifecycle.state = MountLifecycleState::Detaching;
            }
        }
        let mut component_roots = vec![root.clone()];
        for mount in mounts.iter().filter(|mount| !Arc::ptr_eq(mount, root)) {
            if mount.is_locked() {
                continue;
            }
            let parent = mount
                .parent_mount()
                .expect("validated lazy-detach descendant retains its parent edge");
            parent
                .detach_exact_restoring_cover(mount)
                .expect("validated lazy-detach edge commit cannot fail");
            mount.set_self_mountpoint(None);
            component_roots.push(mount.clone());
        }

        // Every fallible topology decision is complete. Release namespace
        // capacity only after the detached graph can no longer be rolled back.
        for mount in &mounts {
            mount.release_namespace_accounted();
            mount.clear_namespace();
            mount.detach_propagation_once();
        }

        for component_root in component_roots {
            let members = collect(&component_root);
            if members.len() == 1 {
                component_root.deactivate();
                continue;
            }
            let component = Arc::new(DetachedMountComponent::new(&component_root));
            for member in &members {
                component.attach(member);
            }
            if component.finish_initialization() {
                schedule_embedded(component);
            }
        }
        Ok(())
    }

    /// Acquire an external semantic reference used by ordinary umount's busy
    /// check. Existing paths may derive another reference after lazy detach;
    /// acquisition stops once final superblock shutdown has begun.
    pub fn try_pin_external(&self) -> Result<MountExternalGuard, SystemError> {
        let _topology = MOUNT_LIFECYCLE_LOCK.lock();
        let mut lifecycle = self.lifecycle.lock();
        let component = match lifecycle.state {
            MountLifecycleState::Constructing | MountLifecycleState::Detaching => {
                return Err(SystemError::EBUSY);
            }
            MountLifecycleState::Detached if lifecycle.external_pins == 0 => {
                return Err(SystemError::ESTALE);
            }
            MountLifecycleState::DetachedConnected => lifecycle.detached_component.clone(),
            MountLifecycleState::Live | MountLifecycleState::Detached => None,
        };
        if component
            .as_ref()
            .is_some_and(|component| !component.try_pin())
        {
            return Err(SystemError::ESTALE);
        }
        if !self.super_block_state.try_add_external_pin() {
            if let Some(component) = component {
                component.unpin();
            }
            return Err(SystemError::ESTALE);
        }
        lifecycle.external_pins += 1;
        Ok(MountExternalGuard {
            mount: self.self_ref(),
        })
    }

    fn derive_external_pin(&self) -> Result<MountExternalGuard, SystemError> {
        let mut lifecycle = self.lifecycle.lock();
        self.derive_external_pin_locked(&mut lifecycle)
    }

    /// Clone a counted owner under the same short lifecycle lock used by its
    /// final release. Existing ownership prevents ordinary umount from passing
    /// busy preflight, so nested backing operations need no topology lock.
    /// The ownerless fallback is only for the outermost operation, before any
    /// dentry, topology or filesystem lock has been acquired.
    pub(crate) fn pin_operation_owner(&self) -> Result<MountExternalGuard, SystemError> {
        let mut lifecycle = self.lifecycle.lock();
        if lifecycle.external_pins != 0 {
            return self.derive_external_pin_locked(&mut lifecycle);
        }
        drop(lifecycle);
        self.try_pin_external()
    }

    fn derive_external_pin_locked(
        &self,
        lifecycle: &mut MountLifecycle,
    ) -> Result<MountExternalGuard, SystemError> {
        let component = match lifecycle.state {
            MountLifecycleState::Constructing => {
                return Err(SystemError::EBUSY);
            }
            MountLifecycleState::Detached if lifecycle.external_pins == 0 => {
                return Err(SystemError::ESTALE);
            }
            MountLifecycleState::DetachedConnected => lifecycle.detached_component.clone(),
            MountLifecycleState::Live
            | MountLifecycleState::Detaching
            | MountLifecycleState::Detached => None,
        };
        if component
            .as_ref()
            .is_some_and(|component| !component.try_pin())
        {
            return Err(SystemError::ESTALE);
        }
        if !self.super_block_state.try_add_external_pin() {
            if let Some(component) = component {
                component.unpin();
            }
            return Err(SystemError::ESTALE);
        }
        lifecycle.external_pins += 1;
        Ok(MountExternalGuard {
            mount: self.self_ref(),
        })
    }

    fn schedule_final_shutdown(mount: Arc<Self>) {
        let state = mount.super_block_state.clone();
        state.queue_shutdown(superblock_lifecycle::ShutdownOwner::Mount(mount));
    }

    /// Unmount the filesystem.
    ///
    /// Modeled after Linux `deactivate_super()` + `generic_shutdown_super()`:
    /// take the superblock write lock first, then run the sync body without
    /// trying to recursively acquire `umount_read`. All propagation clones share
    /// the same `super_block_state` (via `Arc::clone` in `deepcopy`), so a single
    /// top-level sync covers every peer.
    ///
    /// # Errors
    /// Returns `EINVAL` if this is the root filesystem.
    pub fn umount(&self) -> Result<Arc<MountFS>, SystemError> {
        Self::umount_subtree_with_mode(&self.self_ref(), false)
    }

    /// Reclaim idle kernel automounts under the topology/admission lock. Like
    /// Linux's shrink_submounts(), repeat only after a successful removal:
    /// propagation can change a previously visited sibling's leaf status.
    fn shrink_submounts_locked(
        root: &Arc<MountFS>,
        retired: &mut Vec<Vec<Arc<MountFS>>>,
    ) -> Result<(), SystemError> {
        loop {
            let mut pending = root.try_mount_children()?;
            let mut candidates = Vec::new();
            while let Some(mount) = pending.pop() {
                // Do not descend through an ordinary user mount to reclaim an
                // automount below it: that branch is busy for the parent umount.
                if !mount.shrinkable.load(Ordering::Acquire) {
                    continue;
                }
                let children = mount.try_mount_children()?;
                pending
                    .try_reserve(children.len())
                    .map_err(|_| SystemError::ENOMEM)?;
                pending.extend(children);
                candidates.try_reserve(1).map_err(|_| SystemError::ENOMEM)?;
                candidates.push(mount);
            }
            let mut progress = false;
            for mount in candidates.into_iter().rev() {
                // A propagated removal can also retire the requested root and
                // restore a cover outside it. Never continue reclaiming from
                // that stale candidate snapshot after losing the root edge.
                if !root.is_live() {
                    return Err(SystemError::EINVAL);
                }
                // A previous propagation commit can have removed another local
                // candidate. Only a current, unpinned leaf can be reclaimed.
                if !mount.is_live()
                    || mount
                        .mountpoints
                        .lock()
                        .values()
                        .any(|stack| !stack.is_empty())
                    || mount.has_external_pins()
                {
                    continue;
                }
                let mountpoint = mount.self_mountpoint().ok_or(SystemError::EINVAL)?;
                if propagation_umount_busy(&mountpoint.mount_fs(), &mountpoint) {
                    continue;
                }
                // Reserve the shutdown-owner batch before the topology commit.
                // No failure after a successful detach may lose a retired peer.
                retired.try_reserve(1).map_err(|_| SystemError::ENOMEM)?;
                mount.lifecycle.lock().state = MountLifecycleState::Detaching;
                let removed = match propagate_umount_sources(core::slice::from_ref(&mount), false) {
                    Ok(removed) => removed,
                    Err(error) => {
                        mount.lifecycle.lock().state = MountLifecycleState::Live;
                        return Err(error);
                    }
                };
                mount
                    .commit_umount_at(&mountpoint, false)
                    .expect("prepared automount edge commit cannot fail");
                retired.push(removed);
                progress = true;
            }
            if !progress {
                return Ok(());
            }
        }
    }

    /// Ordinary umount first reclaims idle automounts, then checks the remaining
    /// subtree for real owners/ordinary submounts. Like Linux, idle siblings may
    /// be reclaimed even when another busy child makes the parent return EBUSY.
    /// Lazy detach keeps its existing complete-subtree behavior.
    pub fn umount_subtree_with_mode(
        root: &Arc<MountFS>,
        lazy: bool,
    ) -> Result<Arc<MountFS>, SystemError> {
        fn collect(root: &Arc<MountFS>) -> Vec<Arc<MountFS>> {
            let mut mounts = Vec::new();
            let mut stack = vec![root.clone()];
            while let Some(mount) = stack.pop() {
                stack.extend(mount.mount_children());
                mounts.push(mount);
            }
            mounts.reverse();
            mounts
        }

        // Potentially sleeping metadata reads happen without the topology lock.
        let mounts = {
            let _topology = MOUNT_LIFECYCLE_LOCK.lock();
            collect(root)
        };
        let mut propagation_keys = Vec::with_capacity(mounts.len());
        for mount in &mounts {
            let mountpoint = mount.self_mountpoint().ok_or(SystemError::EINVAL)?;
            propagation_keys.push((mountpoint.mount_fs.clone(), mountpoint));
        }

        let mut retired = Vec::new();
        let result = (|| {
            let _topology = MOUNT_LIFECYCLE_LOCK.lock();
            let current = collect(root);
            if current.len() != mounts.len()
                || current
                    .iter()
                    .zip(mounts.iter())
                    .any(|(left, right)| left.mount_id() != right.mount_id())
            {
                return Err(SystemError::EBUSY);
            }
            if root.is_locked() {
                return Err(SystemError::EINVAL);
            }
            if !root.is_live() {
                return Err(SystemError::EINVAL);
            }
            if !lazy {
                Self::shrink_submounts_locked(root, &mut retired)?;
                if root
                    .mountpoints
                    .lock()
                    .values()
                    .any(|stack| !stack.is_empty())
                    || root.has_external_pins()
                {
                    return Err(SystemError::EBUSY);
                }
            }
            let sources = if lazy {
                &mounts[..]
            } else {
                core::slice::from_ref(root)
            };
            // collect() is deepest-first, so the original root key is last.
            let keys = if lazy {
                &propagation_keys[..]
            } else {
                &propagation_keys[propagation_keys.len() - 1..]
            };
            for (mount, (parent, mountpoint)) in sources.iter().zip(keys.iter()) {
                if !mount.is_live() {
                    return Err(SystemError::EINVAL);
                }
                if !lazy && propagation_umount_busy(parent, mountpoint) {
                    return Err(SystemError::EBUSY);
                }
            }
            retired.try_reserve(1).map_err(|_| SystemError::ENOMEM)?;
            let root_mountpoint = root.self_mountpoint().ok_or(SystemError::EINVAL)?;
            for mount in sources {
                mount.lifecycle.lock().state = MountLifecycleState::Detaching;
            }

            let removed = match propagate_umount_sources(sources, lazy) {
                Ok(removed) => removed,
                Err(error) => {
                    for mount in sources {
                        let mut lifecycle = mount.lifecycle.lock();
                        if lifecycle.state == MountLifecycleState::Detaching {
                            lifecycle.state = MountLifecycleState::Live;
                        }
                    }
                    return Err(error);
                }
            };
            let detached = root
                .detach_umount_edge(&root_mountpoint)
                .expect("prepared local umount edge commit cannot fail");
            retired.push(removed);
            if lazy {
                Self::finish_disconnected_umount(&detached, true)
                    .expect("prepared lazy umount cannot fail");
                return Ok(false);
            }
            // Ordinary umount verified a leaf under this same topology lock.
            // Keep the shutdown obligation on the caller's stack instead of
            // queueing a worker and immediately sleeping for its completion.
            Ok(Self::deactivate_tree(&detached, true))
        })();
        if matches!(result, Ok(true)) {
            superblock_lifecycle::finish_shutdown(&root.inner_filesystem, &root.super_block_state);
        }
        // Final filesystem shutdown may sleep and may itself need pathname
        // operations. Wait outside the topology lock on success AND failure:
        // an earlier idle sibling or propagated peer may already be retired.
        if !lazy {
            for batch in retired {
                for mount in batch {
                    mount.super_block_state.wait_for_shutdown_if_started();
                }
            }
        }
        result.map(|_| root.clone())
    }

    /// Detach this mount. Lazy detach skips the external-pin busy check and
    /// pre-detach sync; final shared-superblock shutdown remains deferred until
    /// every mount and external pin is gone.
    pub fn umount_with_mode(&self, lazy: bool) -> Result<Arc<MountFS>, SystemError> {
        let _topology = MOUNT_LIFECYCLE_LOCK.lock();
        let mountpoint = self.self_mountpoint().ok_or(SystemError::EINVAL)?;

        if !lazy && propagation_umount_busy(&mountpoint.mount_fs, &mountpoint) {
            return Err(SystemError::EBUSY);
        }

        {
            let mut lifecycle = self.lifecycle.lock();
            if lifecycle.state != MountLifecycleState::Live {
                return Err(SystemError::EINVAL);
            }
            if !lazy && lifecycle.external_pins != 0 {
                return Err(SystemError::EBUSY);
            }
            lifecycle.state = MountLifecycleState::Detaching;
        }
        if let Err(error) = propagate_umount_sources(core::slice::from_ref(&self.self_ref()), lazy)
        {
            self.lifecycle.lock().state = MountLifecycleState::Live;
            return Err(error);
        }
        Ok(self
            .commit_umount_at(&mountpoint, lazy)
            .expect("prepared local umount edge commit cannot fail"))
    }

    fn commit_umount_at(
        &self,
        mountpoint: &Arc<MountFSInode>,
        lazy: bool,
    ) -> Result<Arc<MountFS>, SystemError> {
        let detached = self.detach_umount_edge(mountpoint)?;
        Self::finish_disconnected_umount(&detached, lazy)?;
        Ok(detached)
    }

    fn detach_umount_edge(
        &self,
        mountpoint: &Arc<MountFSInode>,
    ) -> Result<Arc<MountFS>, SystemError> {
        let result = mountpoint.mount_fs().detach_exact(&self.self_ref());
        if result.is_ok() {
            self.self_mountpoint.write().take();
        } else {
            self.lifecycle.lock().state = MountLifecycleState::Live;
        }
        result
    }

    /// Corresponds to Linux `sync_inodes_sb()`: write back all dirty page caches under the specified mount.
    /// Page caches are registered in their filesystem's stable writeback domain.
    fn sync_inodes_of_mount(&self) -> Result<(), SystemError> {
        superblock_lifecycle::sync_inodes(&self.inner_filesystem, &self.super_block_state)
    }

    pub fn sync_inodes_with_umount_read(&self) -> Result<(), SystemError> {
        let sb_state = self.super_block_state();
        let _umount_guard = sb_state.umount_read();

        if self.is_sb_readonly() {
            return Ok(());
        }

        self.sync_inodes_of_mount()
    }

    pub fn sync_fs_with_umount_read(&self, wait: bool) -> Result<(), SystemError> {
        let sb_state = self.super_block_state();
        let _umount_guard = sb_state.umount_read();

        if self.is_sb_readonly() {
            return Ok(());
        }

        superblock_lifecycle::sync_fs(&self.inner_filesystem, &sb_state, wait)?;
        Ok(())
    }

    pub(super) fn try_periodic_writeback(&self) -> Result<bool, SystemError> {
        let sb_state = self.super_block_state();
        let Some(_umount_guard) = sb_state.try_umount_read() else {
            return Ok(false);
        };

        if self.is_sb_readonly() {
            return Ok(true);
        }

        superblock_lifecycle::record_sync_error(
            &sb_state,
            self.inner_filesystem.periodic_writeback(),
        )?;
        Ok(true)
    }

    pub fn sync_blockdev_with_umount_read(&self, wait: bool) -> Result<(), SystemError> {
        let sb_state = self.super_block_state();
        let _umount_guard = sb_state.umount_read();

        if self.is_sb_readonly() {
            return Ok(());
        }

        if let Err(e) = self.sync_blockdev(wait) {
            self.record_wb_error(e.clone());
            return Err(e);
        }

        Ok(())
    }

    /// Flush all pending filesystem metadata and cached file data to the underlying filesystem.
    ///
    /// Modeled after Linux `sync_filesystem(sb)`: the caller must already hold
    /// this mount's superblock `umount_lock`, either for read (`syncfs`) or write
    /// (`umount`).
    fn sync_filesystem_locked(&self) -> Result<(), SystemError> {
        superblock_lifecycle::sync_filesystem_locked(
            &self.inner_filesystem,
            &self.super_block_state,
        )
    }

    /// Public read-locked wrapper for callers that do not already hold the
    /// superblock `umount_lock`.
    pub fn sync_filesystem(&self) -> Result<(), SystemError> {
        let sb_state = self.super_block_state();
        let _umount_guard = sb_state.umount_read();

        self.sync_filesystem_locked()
    }

    pub fn sync_blockdev(&self, _wait: bool) -> Result<(), SystemError> {
        Ok(())
    }

    pub fn record_wb_error(&self, error: SystemError) {
        self.super_block_state.record_wb_error(error);
    }

    pub fn sample_wb_error(&self) -> ErrSeqValue {
        self.super_block_state.sample_wb_error()
    }

    pub fn check_and_advance_wb_error(&self, since: &mut ErrSeqValue) -> Option<SystemError> {
        self.super_block_state.check_and_advance_wb_error(since)
    }
}

fn register_mounted_superblock(mount: &Arc<MountFS>) {
    register_mount_ref(&mut MOUNTED_SUPERBLOCKS.lock_irqsave(), mount);
}

fn register_mount_ref(mounts: &mut Vec<Weak<MountFS>>, mount: &Arc<MountFS>) {
    // A dead Weak still owns the Arc allocation. Namespace copies can
    // otherwise retain every old mount until the next writeback scan.
    if mounts.len() == mounts.capacity() {
        mounts.retain(|entry| entry.strong_count() != 0);
        // Leave room for as many inserts as survivors. This is a no-op
        // if at least half the slots were dead, and amortizes the scan.
        mounts.reserve(mounts.len());
    }
    mounts.push(Arc::downgrade(mount));
}

/// Best-effort full filesystem sync before shutting down block devices.
///
/// Mounted filesystems can still have live writers. Keep their journals and
/// device ownership active: final unmount hooks require the separate VFS
/// quiesce/drain protocol and must not mark a live filesystem clean.
pub fn sync_mounted_filesystems_for_shutdown() {
    for mount in list_unique_mounted_superblocks() {
        let state = mount.super_block_state();
        {
            let _umount = state.umount_read();
            // A snapshot keeps the mount object alive, but does not prevent
            // final superblock shutdown from closing backend admission.
            if !state.shutdown_started() {
                if let Err(error) = mount.sync_filesystem_locked() {
                    log::warn!("shutdown: sync failed on {}: {:?}", mount.fs_type(), error);
                }
            }
        }
        // Final teardown needs the write lock; never wait while holding a reader.
        state.wait_for_shutdown_if_started();
    }
}

pub fn list_unique_mounted_superblocks() -> Vec<Arc<MountFS>> {
    let mut guard = MOUNTED_SUPERBLOCKS.lock_irqsave();
    let mut mounts: Vec<Arc<MountFS>> = Vec::new();
    guard.retain(|weak| {
        if let Some(mount) = weak.upgrade() {
            let state = mount.super_block_state();
            if !mounts
                .iter()
                .any(|existing| Arc::ptr_eq(&existing.super_block_state(), &state))
            {
                mounts.push(mount);
            }
            true
        } else {
            false
        }
    });
    mounts
}

/// Query the canonical SB_SYNCHRONOUS state for a filesystem operation which
/// runs on an unwrapped backing inode and therefore has no MountExternalGuard.
pub fn filesystem_is_synchronous(inner_fs: &Arc<dyn FileSystem>) -> bool {
    list_unique_mounted_superblocks().iter().any(|mount| {
        Arc::ptr_eq(&mount.inner_filesystem(), inner_fs) && mount.super_block_state.is_synchronous()
    })
}

impl MountExternalGuard {
    pub fn mount(&self) -> Arc<MountFS> {
        self.mount.clone()
    }

    pub fn is_synchronous(&self) -> bool {
        self.mount.super_block_state.is_synchronous()
    }

    /// Derive another owner from an already valid path. This remains legal
    /// while lazy detach is in progress, matching Linux path_get semantics.
    pub fn derive(&self) -> Result<Self, SystemError> {
        self.mount.derive_external_pin()
    }

    /// Derive ownership from a guard that is known to remain alive for this
    /// call. Final shutdown and detached-component cleanup both require the
    /// existing owner count to reach zero, so failure indicates an internal
    /// lifecycle-accounting bug rather than a recoverable pathname error.
    pub(crate) fn derive_existing(&self) -> Self {
        self.derive()
            .expect("an existing mount pin must remain derivable")
    }
}

impl Drop for MountExternalGuard {
    fn drop(&mut self) {
        let component = {
            let mut lifecycle = self.mount.lifecycle.lock();
            debug_assert!(lifecycle.external_pins > 0);
            lifecycle.external_pins -= 1;
            lifecycle.detached_component.clone()
        };
        if self.mount.super_block_state.remove_external_pin() {
            MountFS::schedule_final_shutdown(self.mount.clone());
        }
        if let Some(component) = component {
            component.unpin();
        }
    }
}

impl Drop for MountSnapshotGuard {
    fn drop(&mut self) {
        if self.mount.super_block_state.remove_external_pin() {
            MountFS::schedule_final_shutdown(self.mount.clone());
        }
    }
}

impl MountFSInode {
    fn map_inode_metadata(
        &self,
        mut metadata: super::Metadata,
    ) -> Result<super::Metadata, SystemError> {
        // Filesystems without a real device share a device number across all
        // views of the same superblock, including bind mounts.
        if metadata.dev_id == 0 {
            metadata.dev_id = self.mount_fs.super_block_state.unnamed_dev()?.data() as usize;
        }
        Ok(self.project_ownership(metadata))
    }

    fn project_ownership(&self, mut metadata: super::Metadata) -> super::Metadata {
        if let Some(idmap) = self.mount_fs.mount_idmap.get() {
            idmap.project_ownership(
                self.mount_fs.super_block_state.owner_user_ns(),
                &mut metadata,
            );
        }
        metadata
    }

    pub(crate) fn same_mount_ref(&self, other: &MountFSInode) -> bool {
        Arc::ptr_eq(&self.mount_fs, &other.mount_fs)
    }

    /// Run a rename notification after every alias is committed and the
    /// global topology writer is released, while the conflicting parent gates
    /// still preserve the order in which successful renames become visible.
    pub(crate) fn move_to_with_post_commit(
        &self,
        old_name: &str,
        target: &Arc<dyn IndexNode>,
        new_name: &str,
        flags: RenameFlags,
        pre_commit: impl FnOnce(
            &Arc<dyn IndexNode>,
            Option<&Arc<dyn IndexNode>>,
        ) -> Result<(), SystemError>,
        post_commit: impl FnOnce(&FsNotifyTarget, Option<&FsNotifyTarget>),
    ) -> Result<(), crate::mm::allocation::MemoryAllocationError> {
        let context = DentryMutationContext::new();
        let mut pre_commit = Some(pre_commit);
        let mut run_pre_commit =
            |source: &Arc<dyn IndexNode>, target: Option<&Arc<dyn IndexNode>>| {
                pre_commit
                    .take()
                    .expect("rename pre-commit callback runs once")(source, target)
            };
        let mut post_commit = Some(post_commit);
        let mut run_post_commit = |source: &FsNotifyTarget, target: Option<&FsNotifyTarget>| {
            post_commit
                .take()
                .expect("rename post-commit callback runs once")(source, target);
        };
        self.move_to_with_context_impl(
            old_name,
            target,
            new_name,
            flags,
            &context,
            RenameCommitHooks {
                pre_commit: Some(&mut run_pre_commit),
                post_commit: Some(&mut run_post_commit),
            },
        )
        .map(|_| ())
    }

    /// Publish a successful mknod while the parent gate still orders it
    /// against unlink and another create of the same name.
    pub(crate) fn mknod_with_post_commit(
        &self,
        filename: &str,
        mode: InodeMode,
        requested: InodeMode,
        dev_t: DeviceNumber,
        post_commit: impl FnOnce(),
    ) -> Result<(), crate::mm::allocation::MemoryAllocationError> {
        let _writer = self.ensure_mount_writable()?;
        let _children_guard = self.dentry.children_gate.lock();
        let operation = self.op_context().with_creation_mode(requested);
        self.dentry
            .inode
            .mknod_with_context(filename, mode, dev_t, &operation)?;
        post_commit();
        Ok(())
    }

    /// Create a regular file and publish its namespace event before another
    /// mutation of the same parent can overtake it.  Atomic create/open and
    /// the generic create fallback share this commit boundary.
    pub(crate) fn create_file_with_post_commit(
        &self,
        name: &str,
        mode: InodeMode,
        requested: InodeMode,
        flags: &FileFlags,
        post_commit: impl FnOnce(),
    ) -> Result<CreatedFile, crate::mm::allocation::MemoryAllocationError> {
        let _writer = self.ensure_mount_writable()?;
        let _children_guard = self.dentry.children_gate.lock();
        let operation = self.op_context().with_creation_mode(requested);
        let (inner_inode, preopened) = match self
            .dentry
            .inode
            .create_and_open_with_context(name, mode, flags, &operation)
        {
            Ok(opened) => (opened.inode(), Some(opened)),
            Err(crate::mm::allocation::MemoryAllocationError::System(SystemError::ENOSYS)) => (
                self.dentry
                    .inode
                    .create_with_context(name, FileType::File, mode, &operation)?,
                None,
            ),
            Err(err) => return Err(err),
        };
        // The backing namespace mutation is now committed.  Publish CREATE
        // before Mount wrapper construction, which may still fail just as a
        // later file-open step may fail on Linux after successful creation.
        post_commit();
        let wrapped = {
            let _namespace_guard = self
                .mount_fs
                .super_block_state
                .dentry_namespace_lock
                .write();
            let parent = self.self_ref.upgrade().ok_or(SystemError::ENOENT)?;
            MountFSInode::new_child(
                inner_inode,
                self.mount_fs.clone(),
                &parent,
                DName::from(name),
            )?
        };
        Ok(CreatedFile::new(wrapped, preopened, _writer))
    }

    /// Create a directory and publish its namespace event while the parent
    /// gate still orders it against rmdir and same-name mutations.
    pub(crate) fn mkdir_with_post_commit(
        &self,
        name: &str,
        mode: InodeMode,
        requested: InodeMode,
        post_commit: impl FnOnce(),
    ) -> Result<Arc<dyn IndexNode>, crate::mm::allocation::MemoryAllocationError> {
        let _writer = self.ensure_mount_writable()?;
        let _children_guard = self.dentry.children_gate.lock();
        match self.dentry.inode.find(name) {
            Ok(_) => return Err(SystemError::EEXIST.into()),
            Err(SystemError::ENOENT) => {}
            Err(error) => return Err(error.into()),
        }
        let operation = self.op_context().with_creation_mode(requested);
        let inner_inode = self
            .dentry
            .inode
            .mkdir_with_context(name, mode, &operation)?;
        post_commit();
        let _namespace_guard = self
            .mount_fs
            .super_block_state
            .dentry_namespace_lock
            .write();
        let parent = self.self_ref.upgrade().ok_or(SystemError::ENOENT)?;
        Ok(MountFSInode::new_child(
            inner_inode,
            self.mount_fs.clone(),
            &parent,
            DName::from(name),
        )?)
    }

    /// Create a symbolic link and publish its namespace event while the
    /// parent gate still serializes same-name mutations.
    pub(crate) fn symlink_with_post_commit(
        &self,
        name: &str,
        target: &str,
        post_commit: impl FnOnce(),
    ) -> Result<Arc<dyn IndexNode>, crate::mm::allocation::MemoryAllocationError> {
        let _writer = self.ensure_mount_writable()?;
        let _children_guard = self.dentry.children_gate.lock();
        let operation = self.op_context();
        let inner_inode = self
            .dentry
            .inode
            .symlink_with_context(name, target, &operation)?;
        post_commit();
        let _namespace_guard = self
            .mount_fs
            .super_block_state
            .dentry_namespace_lock
            .write();
        let parent = self.self_ref.upgrade().ok_or(SystemError::ENOENT)?;
        Ok(MountFSInode::new_child(
            inner_inode,
            self.mount_fs.clone(),
            &parent,
            DName::from(name),
        )?)
    }

    /// Publish unlink notifications after the namespace and delete lifecycle
    /// are committed, before another mutation of this parent can overtake it.
    pub(crate) fn unlink_with_post_commit(
        &self,
        name: &str,
        post_commit: impl FnOnce(),
    ) -> Result<(), crate::mm::allocation::MemoryAllocationError> {
        let context = DentryMutationContext::new();
        let mut post_commit = Some(post_commit);
        let mut run_post_commit = || {
            post_commit
                .take()
                .expect("unlink post-commit callback runs once")();
        };
        self.unlink_with_context_impl(name, &context, Some(&mut run_post_commit))
            .map(|_| ())
    }

    /// Publish rmdir notifications at the same parent-directory commit
    /// boundary used for unlink.
    pub(crate) fn rmdir_with_post_commit(
        &self,
        name: &str,
        post_commit: impl FnOnce(),
    ) -> Result<(), crate::mm::allocation::MemoryAllocationError> {
        let context = DentryMutationContext::new();
        let mut post_commit = Some(post_commit);
        let mut run_post_commit = || {
            post_commit
                .take()
                .expect("rmdir post-commit callback runs once")();
        };
        self.rmdir_with_context_impl(name, &context, Some(&mut run_post_commit))
    }

    fn unlink_with_context_impl(
        &self,
        name: &str,
        context: &DentryMutationContext<'_>,
        post_commit: Option<&mut dyn FnMut()>,
    ) -> Result<LinkRemovalOutcome, crate::mm::allocation::MemoryAllocationError> {
        context.admit_mount(&self.mount_fs)?;
        let _children_guard = self.dentry.children_gate.lock();
        // Prepare the backend identity under the parent gate before locking
        // the superblock namespace.
        let inner = self.dentry.inode.find(name)?;
        let metadata = inner.metadata()?;
        let generation = inner.inode_generation();
        let namespace_guard = self
            .mount_fs
            .super_block_state
            .dentry_namespace_lock
            .write();
        let dname = DName::from(name);
        let lookup = self.mount_fs.super_block_state.get_registered_dentry(
            &self.dentry,
            &dname,
            &metadata,
            generation,
        );
        let child = lookup.dentry;
        let child_inode = lookup.inode;
        let child_generation = lookup.generation;
        let _mount_gate = child.as_ref().map(|dentry| dentry.mount_gate.lock());
        drop(namespace_guard);

        if child
            .as_ref()
            .is_some_and(|dentry| dentry.is_local_mountpoint())
        {
            return Err(SystemError::EBUSY.into());
        }
        let mut object_state = match child.as_ref() {
            Some(child) => self
                .mount_fs
                .super_block_state
                .existing_dentry_fsnotify_state(child),
            None => self
                .mount_fs
                .super_block_state
                .fsnotify_object_state(child_inode, child_generation),
        };
        let coordinator = inner.shared_inode_state();
        let _link_mutation = coordinator.map(|coordinator| coordinator.lock());
        let outcome =
            self.dentry
                .inode
                .unlink_with_inode_context(name, context, &self.op_context())?;
        debug_assert!(
            coordinator.is_some() || outcome == LinkRemovalOutcome::LastLink,
            "multi-link filesystem must expose a canonical link coordinator"
        );
        let link_epoch = coordinator.map_or_else(
            || {
                self.mount_fs
                    .super_block_state
                    .note_fsnotify_link_mutation(child_inode, child_generation)
            },
            |coordinator| coordinator.commit_removed(outcome),
        );
        if object_state.is_none() {
            object_state = self
                .mount_fs
                .super_block_state
                .fsnotify_object_state(child_inode, child_generation);
        }
        let mut delete_lifecycle = object_state.as_ref().map(|state| state.delete.lock());
        if let Some(state) = delete_lifecycle.as_mut() {
            fsnotify::note_link_removed(state, outcome, link_epoch);
        }
        context.ensure_locked();
        let namespace_guard = self
            .mount_fs
            .super_block_state
            .dentry_namespace_lock
            .write();
        if let Some(child) = child.as_ref() {
            self.mount_fs.super_block_state.disconnect_dentry(child);
        }
        drop(namespace_guard);

        let commit_untracked_delete = child.is_none() && outcome == LinkRemovalOutcome::LastLink;
        if let Some(post_commit) = post_commit {
            context.release_locked();
            post_commit();
            if commit_untracked_delete {
                if let (Some(object), Some(state)) =
                    (object_state.as_ref(), delete_lifecycle.as_mut())
                {
                    fsnotify::notify_dentry_detach(
                        FsNotifyObjectId {
                            superblock: self.dentry.fsnotify_superblock,
                            inode: child_inode,
                            generation: child_generation,
                        },
                        object,
                        state,
                    );
                }
            }
        } else if commit_untracked_delete {
            if let (Some(object), Some(state)) = (object_state.as_ref(), delete_lifecycle.as_mut())
            {
                fsnotify::notify_dentry_detach(
                    FsNotifyObjectId {
                        superblock: self.dentry.fsnotify_superblock,
                        inode: child_inode,
                        generation: child_generation,
                    },
                    object,
                    state,
                );
            }
        }
        Ok(outcome)
    }

    fn rmdir_with_context_impl(
        &self,
        name: &str,
        context: &DentryMutationContext<'_>,
        post_commit: Option<&mut dyn FnMut()>,
    ) -> Result<(), crate::mm::allocation::MemoryAllocationError> {
        context.admit_mount(&self.mount_fs)?;
        let _children_guard = self.dentry.children_gate.lock();
        // Prepare the backend identity under the parent gate before locking
        // the superblock namespace.
        let inner = self.dentry.inode.find(name)?;
        let metadata = inner.metadata()?;
        let generation = inner.inode_generation();
        let namespace_guard = self
            .mount_fs
            .super_block_state
            .dentry_namespace_lock
            .write();
        let dname = DName::from(name);
        let lookup = self.mount_fs.super_block_state.get_registered_dentry(
            &self.dentry,
            &dname,
            &metadata,
            generation,
        );
        let child = lookup.dentry;
        let child_inode = lookup.inode;
        let child_generation = lookup.generation;
        let _mount_gate = child.as_ref().map(|dentry| dentry.mount_gate.lock());
        drop(namespace_guard);

        if child
            .as_ref()
            .is_some_and(|dentry| dentry.is_local_mountpoint())
        {
            return Err(SystemError::EBUSY.into());
        }
        let mut object_state = match child.as_ref() {
            Some(child) => self
                .mount_fs
                .super_block_state
                .existing_dentry_fsnotify_state(child),
            None => self
                .mount_fs
                .super_block_state
                .fsnotify_object_state(child_inode, child_generation),
        };
        let coordinator = inner.shared_inode_state();
        let _link_mutation = coordinator.map(|coordinator| coordinator.lock());
        self.dentry
            .inode
            .rmdir_with_inode_context(name, context, &self.op_context())?;
        let link_epoch = coordinator.map_or_else(
            || {
                self.mount_fs
                    .super_block_state
                    .note_fsnotify_link_mutation(child_inode, child_generation)
            },
            |coordinator| coordinator.commit_removed(LinkRemovalOutcome::LastLink),
        );
        if object_state.is_none() {
            object_state = self
                .mount_fs
                .super_block_state
                .fsnotify_object_state(child_inode, child_generation);
        }
        let mut delete_lifecycle = object_state.as_ref().map(|state| state.delete.lock());
        if let Some(state) = delete_lifecycle.as_mut() {
            fsnotify::note_link_removed(state, LinkRemovalOutcome::LastLink, link_epoch);
        }
        context.ensure_locked();
        let namespace_guard = self
            .mount_fs
            .super_block_state
            .dentry_namespace_lock
            .write();
        if let Some(child) = child.as_ref() {
            self.mount_fs.super_block_state.disconnect_dentry(child);
        }
        drop(namespace_guard);
        let commit_untracked_delete = child.is_none();
        if let Some(post_commit) = post_commit {
            context.release_locked();
            post_commit();
            if commit_untracked_delete {
                if let (Some(object), Some(state)) =
                    (object_state.as_ref(), delete_lifecycle.as_mut())
                {
                    fsnotify::notify_dentry_detach(
                        FsNotifyObjectId {
                            superblock: self.dentry.fsnotify_superblock,
                            inode: child_inode,
                            generation: child_generation,
                        },
                        object,
                        state,
                    );
                }
            }
        } else if commit_untracked_delete {
            if let (Some(object), Some(state)) = (object_state.as_ref(), delete_lifecycle.as_mut())
            {
                fsnotify::notify_dentry_detach(
                    FsNotifyObjectId {
                        superblock: self.dentry.fsnotify_superblock,
                        inode: child_inode,
                        generation: child_generation,
                    },
                    object,
                    state,
                );
            }
        }
        Ok(())
    }

    /// Publish a successful hard link after its link-count state is updated,
    /// while the destination parent gate still orders it against unlink and
    /// other namespace mutations in that directory.
    pub(crate) fn link_with_post_commit(
        &self,
        name: &str,
        other: &Arc<dyn IndexNode>,
        post_commit: impl FnOnce(),
    ) -> Result<(), crate::mm::allocation::MemoryAllocationError> {
        let _writer = self.ensure_mount_writable()?;
        let _children_guard = self.dentry.children_gate.lock();
        // Backing filesystems expect their own inode type rather than the
        // mount projection used by syscall paths.
        let other_mount = other.clone().downcast_arc::<MountFSInode>();
        let other_inner: Arc<dyn IndexNode> = other_mount
            .as_ref()
            .map(|mnt| mnt.dentry.inode.clone())
            .unwrap_or_else(|| other.clone());

        let mut object_state = other_mount.as_ref().and_then(|inode| {
            inode
                .mount_fs
                .super_block_state
                .existing_dentry_fsnotify_state(&inode.dentry)
        });
        let coordinator = other_inner.shared_inode_state();
        let _link_mutation = coordinator.map(|coordinator| coordinator.lock());
        let source_metadata = other.metadata()?;
        if source_metadata.uid == u32::MAX as usize || source_metadata.gid == u32::MAX as usize {
            return Err(SystemError::EPERM.into());
        }
        self.dentry
            .inode
            .link_with_inode_context(name, &other_inner, &self.op_context())?;
        debug_assert!(
            other_mount.is_none() || coordinator.is_some(),
            "link-capable mounted filesystem must expose a canonical link coordinator"
        );
        let link_epoch = other_mount.as_ref().map(|inode| {
            coordinator.map_or_else(
                || {
                    inode
                        .mount_fs
                        .super_block_state
                        .note_fsnotify_link_mutation(
                            inode.dentry.registry_child,
                            inode.dentry.registry_generation,
                        )
                },
                |coordinator| coordinator.commit_added(),
            )
        });
        if object_state.is_none() {
            object_state = other_mount.as_ref().and_then(|inode| {
                inode.mount_fs.super_block_state.fsnotify_object_state(
                    inode.dentry.registry_child,
                    inode.dentry.registry_generation,
                )
            });
        }
        let mut delete_lifecycle = object_state.as_ref().map(|state| state.delete.lock());
        if let (Some(state), Some(link_epoch)) = (delete_lifecycle.as_mut(), link_epoch) {
            fsnotify::note_link_added(state, link_epoch);
        }
        post_commit();
        Ok(())
    }

    fn move_to_with_context_impl(
        &self,
        old_name: &str,
        target: &Arc<dyn IndexNode>,
        new_name: &str,
        flags: RenameFlags,
        context: &DentryMutationContext<'_>,
        hooks: RenameCommitHooks<'_>,
    ) -> Result<RenameOutcome, crate::mm::allocation::MemoryAllocationError> {
        let RenameCommitHooks {
            pre_commit,
            post_commit,
        } = hooks;
        context.admit_mount(&self.mount_fs)?;
        // Filesystem implementations generally expect `target` to be an inode
        // of the same concrete FS (e.g. tmpfs' LockedTmpfsInode). When VFS
        // mount wrapping is enabled, unwrap it before delegating.
        let target_mount = target.clone().downcast_arc::<MountFSInode>();
        let target_inner: Arc<dyn IndexNode> = target_mount
            .as_ref()
            .map(|mnt| mnt.dentry.inode.clone())
            .unwrap_or_else(|| target.clone());
        let target_parent = target_mount
            .as_ref()
            .map(|mount| mount.dentry.clone())
            .unwrap_or_else(|| self.dentry.clone());

        with_dentry_children_gates(&self.dentry, &target_parent, || {
            // The parent gates serialize these names while the backend may
            // wait for lookup or attribute replies.
            let prepare = |inode: Arc<dyn IndexNode>| {
                let metadata = inode.metadata()?;
                let generation = inode.inode_generation();
                Ok::<_, SystemError>((inode, metadata, generation))
            };
            let operands = if let Some(target_mount) = target_mount.as_ref() {
                let source = prepare(self.dentry.inode.find(old_name)?)?;
                let target = match target_inner.find(new_name) {
                    Ok(inode) => Some(prepare(inode)?),
                    Err(SystemError::ENOENT) => None,
                    Err(error) => return Err(error.into()),
                };
                Some((target_mount, source, target))
            } else {
                None
            };
            let sb = &self.mount_fs.super_block_state;
            let namespace_guard = sb.dentry_namespace_lock.write();
            let (source_inode, source_lookup, target_child_inode, target_lookup) =
                if let Some((target_mount, (source_inode, source_metadata, generation), target)) =
                    operands
                {
                    let source_lookup = sb.get_registered_dentry(
                        &self.dentry,
                        &DName::from(old_name),
                        &source_metadata,
                        generation,
                    );
                    let (target_child_inode, target_lookup) =
                        if let Some((inode, metadata, generation)) = target {
                            let lookup = sb.get_registered_dentry(
                                &target_mount.dentry,
                                &DName::from(new_name),
                                &metadata,
                                generation,
                            );
                            (Some(inode), Some(lookup))
                        } else {
                            (None, None)
                        };
                    (
                        Some(source_inode),
                        Some(source_lookup),
                        target_child_inode,
                        target_lookup,
                    )
                } else {
                    (None, None, None, None)
                };
            let source_dentry = source_lookup
                .as_ref()
                .and_then(|lookup| lookup.dentry.clone());
            let target_dentry = target_lookup
                .as_ref()
                .and_then(|lookup| lookup.dentry.clone());
            with_dentry_mount_gates(source_dentry.as_ref(), target_dentry.as_ref(), || {
                // The parent directory gates keep both positive and negative
                // names stable while the per-superblock registry lock is
                // released for potentially long layered copy-up I/O.
                drop(namespace_guard);
                if source_dentry
                    .as_ref()
                    .is_some_and(|dentry| dentry.is_local_mountpoint())
                    || target_dentry
                        .as_ref()
                        .is_some_and(|dentry| dentry.is_local_mountpoint())
                {
                    return Err(SystemError::EBUSY.into());
                }
                if flags.contains(RenameFlags::NOREPLACE) && target_child_inode.is_some() {
                    return Err(SystemError::EEXIST.into());
                }
                if let (Some(source_lookup), Some(target_lookup)) =
                    (source_lookup.as_ref(), target_lookup.as_ref())
                {
                    if (source_lookup.inode, source_lookup.generation)
                        == (target_lookup.inode, target_lookup.generation)
                    {
                        return Ok(RenameOutcome::NoOp);
                    }
                }
                // Preserve Linux may_delete(source) -> may_delete(target)
                // error order before syscall-specific hooks. Backends repeat
                // these checks under their parent metadata locks at commit.
                let operation = self.op_context();
                let source_metadata = source_inode
                    .as_ref()
                    .ok_or(SystemError::ENOENT)?
                    .metadata()?;
                super::permission::check_inode_delete_with_acl(
                    &self.dentry.inode.metadata()?,
                    &source_metadata,
                    source_metadata.file_type == FileType::Dir,
                    &operation,
                    || self.dentry.inode.access_acl(),
                )?;
                if let Some(target) = target_child_inode.as_ref() {
                    let metadata = target.metadata()?;
                    let directory = if flags.contains(RenameFlags::EXCHANGE) {
                        metadata.file_type == FileType::Dir
                    } else {
                        source_metadata.file_type == FileType::Dir
                    };
                    super::permission::check_inode_delete_with_acl(
                        &target_inner.metadata()?,
                        &metadata,
                        directory,
                        &operation,
                        || target_inner.access_acl(),
                    )?;
                } else {
                    super::permission::check_parent_create_with_acl(
                        &target_inner.metadata()?,
                        &operation,
                        false,
                        || target_inner.access_acl(),
                    )?;
                }
                if let Some(pre_commit) = pre_commit {
                    pre_commit(
                        source_inode
                            .as_ref()
                            .expect("mounted rename resolves its source under the parent gates"),
                        target_child_inode.as_ref(),
                    )?;
                }
                let notify_targets = if post_commit.is_some() {
                    let source = source_lookup
                        .as_ref()
                        .expect("mounted rename resolves its source under the parent gates");
                    let source = self.mount_fs.super_block_state.rename_notify_target_seed(
                        source.inode,
                        source.generation,
                        source.file_type,
                    );
                    let target = target_lookup.as_ref().map(|target| {
                        self.mount_fs.super_block_state.rename_notify_target_seed(
                            target.inode,
                            target.generation,
                            target.file_type,
                        )
                    });
                    Some((source, target))
                } else {
                    None
                };
                let mut object_state = match target_lookup.as_ref() {
                    Some(RegisteredDentryLookup {
                        dentry: Some(target),
                        ..
                    }) => self
                        .mount_fs
                        .super_block_state
                        .existing_dentry_fsnotify_state(target),
                    Some(lookup) => self
                        .mount_fs
                        .super_block_state
                        .fsnotify_object_state(lookup.inode, lookup.generation),
                    None => None,
                };
                let coordinator = target_child_inode
                    .as_ref()
                    .and_then(|inode| inode.shared_inode_state());
                let _link_mutation = coordinator.map(|coordinator| coordinator.lock());
                let operation = self.op_context();
                let outcome = self.dentry.inode.move_to_with_inode_context(
                    old_name,
                    &target_inner,
                    new_name,
                    flags,
                    context,
                    &operation,
                )?;
                // The destination may have become a hard-link alias of the
                // source after the syscall's optimistic lookup but before the
                // parent gates were acquired. The filesystem's locked result
                // is authoritative: a no-op has no dentry or notification
                // commit to publish.
                if outcome == RenameOutcome::NoOp {
                    return Ok(outcome);
                }
                debug_assert!(
                    !matches!(
                        outcome,
                        RenameOutcome::Moved {
                            replaced: Some(LinkRemovalOutcome::StillLinked)
                        }
                    ) || coordinator.is_some(),
                    "multi-link rename victim must expose a canonical link coordinator"
                );
                let link_epoch = match (outcome, target_lookup.as_ref()) {
                    (
                        RenameOutcome::Moved {
                            replaced: Some(replaced),
                        },
                        Some(lookup),
                    ) => Some(coordinator.map_or_else(
                        || {
                            self.mount_fs
                                .super_block_state
                                .note_fsnotify_link_mutation(lookup.inode, lookup.generation)
                        },
                        |coordinator| coordinator.commit_removed(replaced),
                    )),
                    _ => None,
                };
                if object_state.is_none() {
                    object_state = target_lookup.as_ref().and_then(|lookup| {
                        self.mount_fs
                            .super_block_state
                            .fsnotify_object_state(lookup.inode, lookup.generation)
                    });
                }
                let mut delete_lifecycle = object_state.as_ref().map(|state| state.delete.lock());
                if let (
                    RenameOutcome::Moved {
                        replaced: Some(replaced),
                    },
                    Some(state),
                    Some(link_epoch),
                ) = (outcome, delete_lifecycle.as_mut(), link_epoch)
                {
                    fsnotify::note_link_removed(state, replaced, link_epoch);
                }
                context.ensure_locked();
                let namespace_guard = self
                    .mount_fs
                    .super_block_state
                    .dentry_namespace_lock
                    .write();
                if let (Some(source), Some(target)) =
                    (self.self_ref.upgrade(), target_mount.clone())
                {
                    Self::update_move_dentries(
                        &source,
                        DName::from(old_name),
                        &target,
                        DName::from(new_name),
                        flags.contains(RenameFlags::EXCHANGE),
                        source_dentry.clone(),
                        target_dentry.clone(),
                    );
                }
                drop(namespace_guard);
                let untracked_delete = match (outcome, target_lookup.as_ref()) {
                    (
                        RenameOutcome::Moved {
                            replaced: Some(LinkRemovalOutcome::LastLink),
                        },
                        Some(RegisteredDentryLookup {
                            dentry: None,
                            inode,
                            generation,
                            ..
                        }),
                    ) => Some((*inode, *generation)),
                    _ => None,
                };
                if let Some(post_commit) = post_commit {
                    // Alias publication is complete. Release the system-wide
                    // topology writer before work proportional to watch count,
                    // while the two parent gates still serialize conflicting
                    // renames and therefore their notification order.
                    context.release_locked();
                    if fsnotify::has_any_watch() {
                        let (source, target) = notify_targets
                            .as_ref()
                            .expect("rename post-commit target seeds were prepared");
                        let source = self
                            .mount_fs
                            .super_block_state
                            .resolve_rename_notify_target(*source);
                        let target = target.map(|target| {
                            self.mount_fs
                                .super_block_state
                                .resolve_rename_notify_target(target)
                        });
                        post_commit(&source, target.as_ref());
                    }
                    if let (Some((inode, generation)), Some(object), Some(state)) = (
                        untracked_delete,
                        object_state.as_ref(),
                        delete_lifecycle.as_mut(),
                    ) {
                        fsnotify::notify_dentry_detach(
                            FsNotifyObjectId {
                                superblock: self.dentry.fsnotify_superblock,
                                inode,
                                generation,
                            },
                            object,
                            state,
                        );
                    }
                } else if let (Some((inode, generation)), Some(object), Some(state)) = (
                    untracked_delete,
                    object_state.as_ref(),
                    delete_lifecycle.as_mut(),
                ) {
                    fsnotify::notify_dentry_detach(
                        FsNotifyObjectId {
                            superblock: self.dentry.fsnotify_superblock,
                            inode,
                            generation,
                        },
                        object,
                        state,
                    );
                }
                Ok(outcome)
            })
        })
    }

    pub(crate) fn same_path_ref(&self, other: &MountFSInode) -> bool {
        self.same_mount_ref(other) && self.dentry.id == other.dentry.id
    }

    pub(crate) fn is_disconnected(&self) -> bool {
        self.dentry.is_disconnected()
    }

    /// Render this path relative to an exact `(mount, dentry)` root. Returns
    /// `None` when the path is outside that root's mount-tree view.
    pub(crate) fn relative_path_from_snapshot(
        &self,
        root: &Arc<MountFSInode>,
    ) -> Result<Option<String>, SystemError> {
        let mut current = self.self_ref.upgrade().ok_or(SystemError::ENOENT)?;
        let mut parts: Vec<Arc<String>> = Vec::new();
        for _ in 0..=4096 {
            if current.same_path_ref(root) {
                parts.reverse();
                let mut result = String::from("/");
                for (index, part) in parts.iter().enumerate() {
                    if index != 0 {
                        result.push('/');
                    }
                    result.push_str(part.as_str());
                }
                return Ok(Some(result));
            }
            if current.dentry.id == current.mount_fs.root_dentry.id {
                let Some(mountpoint) = current.mount_fs.self_mountpoint() else {
                    return Ok(None);
                };
                current = mountpoint;
                continue;
            }
            let state = current.dentry.state.lock();
            if state.disconnected {
                return Ok(None);
            }
            let name = state.name.as_ref().ok_or(SystemError::ENOENT)?.0.clone();
            let parent = state.parent.clone().ok_or(SystemError::ENOENT)?;
            drop(state);
            parts.push(name);
            current = current.mount_fs.wrapper_for_existing_edge(parent);
        }
        Err(SystemError::ELOOP)
    }

    /// Render authoritative FsStruct paths without creating inode wrappers.
    pub(crate) fn cwd_path_from(&self, root: &Arc<MountFSInode>) -> Result<String, SystemError> {
        loop {
            // A temporary namespace upgrade can be its final strong pin. Its
            // destructor takes MOUNT_LIFECYCLE_LOCK, so acquire this pin before
            // the topology snapshot and retire it only after that guard.
            let namespace = self.mount_fs.namespace();
            let _topology = lock_mount_topology();
            let membership = self.mount_fs.namespace.read();
            let owner = membership.owner.as_ref().and_then(|owner| {
                // A Weak with zero strong refs cannot resurrect its namespace.
                (owner.strong_count() != 0).then_some(owner.as_ptr())
            });
            let captured = namespace.as_ref().map(Arc::as_ptr);
            let stable = owner == captured;
            drop(membership);
            if !stable {
                // A concurrent mount move won before the snapshot. Drop the
                // guard before the stale namespace pin, then capture again.
                continue;
            }
            let namespace_root = namespace.as_ref().map(|ns| ns.root_mntfs());
            return self.cwd_path_from_snapshot(root, namespace_root.as_ref());
        }
    }

    fn cwd_path_from_snapshot(
        &self,
        root: &Arc<MountFSInode>,
        namespace_root: Option<&Arc<MountFS>>,
    ) -> Result<String, SystemError> {
        if self.dentry.is_disconnected() {
            return Err(SystemError::ENOENT);
        }
        let mut current = PathCursor::from_inode(self);
        let root = PathCursor::from_inode(root);
        let mut fast = Some(current.clone());
        let mut parts: Vec<Arc<String>> = Vec::new();
        let mut bytes = 1usize;
        let reachable = loop {
            // The exact fs root wins even at a namespace or bind-mount root.
            if current.same_path(&root) {
                break true;
            }
            let Some((parent, name)) = current.parent_step(namespace_root)? else {
                break false;
            };
            if let Some(name) = name {
                bytes = bytes
                    .checked_add(name.len())
                    .and_then(|n| n.checked_add(usize::from(!parts.is_empty())))
                    .ok_or(SystemError::ENAMETOOLONG)?;
                if bytes >= super::MAX_PATHLEN {
                    return Err(SystemError::ENAMETOOLONG);
                }
                parts.try_reserve(1).map_err(|_| SystemError::ENOMEM)?;
                parts.push(name);
            }
            current = parent;
            fast = match fast {
                Some(cursor) => match cursor.parent_step(namespace_root)? {
                    Some((parent, _)) => parent
                        .parent_step(namespace_root)?
                        .map(|(parent, _)| parent),
                    None => None,
                },
                None => None,
            };
            if fast
                .as_ref()
                .is_some_and(|cursor| current.same_path(cursor))
            {
                return Err(SystemError::ELOOP);
            }
        };
        const PREFIX: &str = "(unreachable)";
        if !reachable {
            bytes = bytes
                .checked_add(PREFIX.len())
                .ok_or(SystemError::ENAMETOOLONG)?;
        }
        if bytes >= super::MAX_PATHLEN {
            return Err(SystemError::ENAMETOOLONG);
        }
        let mut result = String::new();
        result
            .try_reserve_exact(bytes)
            .map_err(|_| SystemError::ENOMEM)?;
        if !reachable {
            result.push_str(PREFIX);
        }
        result.push('/');
        for (index, part) in parts.iter().rev().enumerate() {
            if index != 0 {
                result.push('/');
            }
            result.push_str(part);
        }
        Ok(result)
    }

    /// Check ancestry without rendering a pathname. The caller holds the
    /// mount/dentry topology snapshot, so every parent edge is stable here.
    fn is_descendant_of_snapshot(&self, root: &Arc<MountFSInode>) -> Result<bool, SystemError> {
        let mut slow = self.self_ref.upgrade().ok_or(SystemError::ENOENT)?;
        let mut fast = Some(slow.clone());
        loop {
            if slow.same_path_ref(root) {
                return Ok(true);
            }
            slow = match Self::ancestor_step_from_snapshot(&slow)? {
                Some(parent) => parent,
                None => return Ok(false),
            };
            fast = match fast {
                Some(cursor) => match Self::ancestor_step_from_snapshot(&cursor)? {
                    Some(parent) => Self::ancestor_step_from_snapshot(&parent)?,
                    None => None,
                },
                None => None,
            };
            if fast
                .as_ref()
                .is_some_and(|cursor| slow.same_path_ref(cursor))
            {
                return Err(SystemError::ELOOP);
            }
        }
    }

    fn ancestor_step_from_snapshot(
        current: &Arc<MountFSInode>,
    ) -> Result<Option<Arc<MountFSInode>>, SystemError> {
        if current.dentry.id == current.mount_fs.root_dentry.id {
            return Ok(current.mount_fs.self_mountpoint());
        }
        let state = current.dentry.state.lock();
        if state.disconnected {
            return Ok(None);
        }
        let parent = state.parent.clone().ok_or(SystemError::ENOENT)?;
        drop(state);
        Ok(Some(current.mount_fs.wrapper_for_existing_edge(parent)))
    }

    fn from_dentry(dentry: Arc<VfsDentry>, mount_fs: Arc<MountFS>) -> Arc<Self> {
        Self::from_dentry_with_policy(dentry, mount_fs, LookupLockPolicy::Wait)
            .expect("ordinary wrapper publication waits for its cache")
    }

    fn from_dentry_with_policy(
        dentry: Arc<VfsDentry>,
        mount_fs: Arc<MountFS>,
        policy: LookupLockPolicy,
    ) -> Result<Arc<Self>, SystemError> {
        let mut cache = policy.lock(&mount_fs.wrapper_cache)?;
        if let Some(cached) = cache.entries.get(&dentry.id).and_then(Weak::upgrade) {
            return Ok(cached);
        }
        let inode = Arc::new_cyclic(|self_ref| Self {
            dentry: dentry.clone(),
            mount_fs: mount_fs.clone(),
            self_ref: self_ref.clone(),
        });
        cache.insert(dentry.id, Arc::downgrade(&inode));
        Ok(inode)
    }

    fn new_child(
        inner_inode: Arc<dyn IndexNode>,
        mount_fs: Arc<MountFS>,
        parent: &Arc<MountFSInode>,
        name: DName,
    ) -> Result<Arc<Self>, SystemError> {
        let dentry = mount_fs.super_block_state.get_or_create_dentry(
            Some(&parent.dentry),
            inner_inode,
            Some(name),
        )?;
        Ok(Self::from_dentry(dentry, mount_fs))
    }

    fn lookup_child(
        inner_inode: Arc<dyn IndexNode>,
        parent: &Arc<MountFSInode>,
        name: &str,
        policy: LookupLockPolicy,
    ) -> Result<Arc<Self>, SystemError> {
        let metadata = match policy {
            LookupLockPolicy::Cached => inner_inode.cached_metadata()?,
            LookupLockPolicy::Wait => inner_inode.metadata()?,
        };
        let mount_fs = &parent.mount_fs;
        let dentry = mount_fs
            .super_block_state
            .get_or_create_dentry_with_policy(
                Some(&parent.dentry),
                inner_inode,
                LookupName::Component(name),
                &metadata,
                policy,
            )?;
        // The caller pins the base throughout publication, including failure.
        Self::from_dentry_with_policy(dentry, mount_fs.clone(), policy)
    }

    fn new_anonymous(
        inner_inode: Arc<dyn IndexNode>,
        dname: DName,
        mount_fs: Arc<MountFS>,
    ) -> Result<Arc<Self>, SystemError> {
        let metadata = inner_inode.metadata()?;
        let object_state = mount_fs
            .super_block_state
            .fsnotify_object_state(metadata.inode_id, inner_inode.inode_generation());
        let dentry = VfsDentry::new_anonymous(
            inner_inode,
            dname,
            mount_fs.super_block_state.fsnotify_id,
            object_state,
        )?;
        // Anonymous magic-link targets have no directory edge and therefore
        // cannot be rediscovered by dentry ID. Caching their wrappers would
        // retain one stale Weak key for every namespace-link traversal.
        Ok(Arc::new_cyclic(|self_ref| Self {
            dentry,
            mount_fs,
            self_ref: self_ref.clone(),
        }))
    }

    fn new_tmpfile(
        inner_inode: Arc<dyn IndexNode>,
        parent: &Arc<MountFSInode>,
    ) -> Result<Arc<Self>, SystemError> {
        let mount_fs = parent.mount_fs.clone();
        let metadata = inner_inode.metadata()?;
        let object_state = mount_fs
            .super_block_state
            .fsnotify_object_state(metadata.inode_id, inner_inode.inode_generation());
        let dentry = VfsDentry::new_tmpfile(
            inner_inode,
            parent.dentry.clone(),
            mount_fs.super_block_state.fsnotify_id,
            object_state,
        )?;
        Ok(Arc::new_cyclic(|self_ref| Self {
            dentry,
            mount_fs,
            self_ref: self_ref.clone(),
        }))
    }

    fn update_move_dentries(
        source: &Arc<MountFSInode>,
        old_name: DName,
        target: &Arc<MountFSInode>,
        new_name: DName,
        exchange: bool,
        old: Option<Arc<VfsDentry>>,
        replaced: Option<Arc<VfsDentry>>,
    ) {
        let sb = &source.mount_fs.super_block_state;
        sb.commit_rename_dentries(
            &source.dentry,
            old_name,
            &target.dentry,
            new_name,
            old,
            replaced,
            exchange,
        );
    }

    #[inline]
    fn ensure_mount_writable(&self) -> Result<writer::MountWriteGuard, SystemError> {
        self.mount_fs.want_write()
    }

    fn ensure_io_writable(&self) -> Result<Option<writer::MountWriteGuard>, SystemError> {
        if writer::is_special_file_type(self.dentry.file_type) {
            return Ok(None);
        }
        self.ensure_mount_writable().map(Some)
    }

    pub(crate) fn mount_subtree(
        &self,
        inner_fs: Arc<dyn FileSystem>,
        root_inner_inode: Arc<dyn IndexNode>,
        mount_flags: MountFlags,
    ) -> Result<Arc<MountFS>, SystemError> {
        self.mount_subtree_with_state(inner_fs, root_inner_inode, mount_flags, None, None)
    }

    pub(crate) fn mount_subtree_with_state(
        &self,
        inner_fs: Arc<dyn FileSystem>,
        root_inner_inode: Arc<dyn IndexNode>,
        mount_flags: MountFlags,
        super_block_state: Option<Arc<SuperBlockState>>,
        bind_source: Option<&Arc<MountFS>>,
    ) -> Result<Arc<MountFS>, SystemError> {
        self.mount_subtree_with_root_dentry(
            inner_fs,
            root_inner_inode,
            None,
            mount_flags,
            super_block_state,
            bind_source,
        )
    }

    /// Attach an automatically discovered, shrinkable submount only if the
    /// mountpoint is still uncovered at the publication linearization point.
    pub(crate) fn mount_automount_if_vacant(
        &self,
        inner_fs: Arc<dyn FileSystem>,
        root_inner_inode: Arc<dyn IndexNode>,
        mount_flags: MountFlags,
    ) -> Result<Arc<MountFS>, SystemError> {
        let prepared = self.prepare_subtree_with_root_dentry(
            inner_fs,
            root_inner_inode,
            None,
            mount_flags,
            None,
            None,
        )?;
        prepared.shrinkable.store(true, Ordering::Release);
        if let Err(error) = self.publish_prepared_subtree_inner(&prepared, true) {
            MountFS::deactivate_disconnected_subtree(&prepared);
            return Err(error);
        }
        Ok(prepared)
    }

    pub(crate) fn mount_subtree_with_root_dentry(
        &self,
        inner_fs: Arc<dyn FileSystem>,
        root_inner_inode: Arc<dyn IndexNode>,
        root_dentry: Option<Arc<VfsDentry>>,
        mount_flags: MountFlags,
        super_block_state: Option<Arc<SuperBlockState>>,
        bind_source: Option<&Arc<MountFS>>,
    ) -> Result<Arc<MountFS>, SystemError> {
        let prepared = self.prepare_subtree_with_root_dentry(
            inner_fs,
            root_inner_inode,
            root_dentry,
            mount_flags,
            super_block_state,
            bind_source,
        )?;
        if let Err(error) = self.publish_prepared_subtree(&prepared) {
            MountFS::deactivate_disconnected_subtree(&prepared);
            return Err(error);
        }
        Ok(prepared)
    }

    pub(crate) fn prepare_subtree_with_root_dentry(
        &self,
        inner_fs: Arc<dyn FileSystem>,
        root_inner_inode: Arc<dyn IndexNode>,
        root_dentry: Option<Arc<VfsDentry>>,
        mount_flags: MountFlags,
        super_block_state: Option<Arc<SuperBlockState>>,
        bind_source: Option<&Arc<MountFS>>,
    ) -> Result<Arc<MountFS>, SystemError> {
        // Preserve do_add_mount validation order before invoking a filesystem.
        let current_mntns = ProcessManager::current_mntns();
        if !self.mount_fs.is_belongs_to_mntns(&current_mntns) {
            return Err(SystemError::EINVAL);
        }

        let state = match super_block_state {
            Some(state) => state,
            None => MountFS::new_mount_superblock_state(&inner_fs, mount_flags)?,
        };
        // Root metadata is a backend operation. Keep final teardown from
        // closing its admission before the construction pin has been acquired.
        let _umount = state.umount_read();
        if state.shutdown_started() {
            return Err(SystemError::ESTALE);
        }

        let metadata = self.dentry.inode.metadata()?;
        let root_metadata = root_inner_inode.metadata()?;
        let is_dir = metadata.file_type == FileType::Dir;
        let root_is_dir = root_metadata.file_type == FileType::Dir;
        if is_dir != root_is_dir {
            return Err(SystemError::ENOTDIR);
        }

        self.prepare_subtree_with_root_dentry_prevalidated(
            inner_fs,
            root_inner_inode,
            root_dentry,
            mount_flags,
            Some(state.clone()),
            bind_source,
        )
    }

    /// Prepare a detached mount after the caller has validated that the source
    /// root and destination mountpoint have compatible, immutable inode types.
    ///
    /// Unlike [`Self::prepare_subtree_with_root_dentry`], this entry point does
    /// not call into the underlying filesystem. It is suitable for bind-mount
    /// topology snapshot sections, where a FUSE `metadata()` request could
    /// otherwise wait on a daemon that needs the dentry topology write lock.
    pub(crate) fn prepare_subtree_with_root_dentry_prevalidated(
        &self,
        inner_fs: Arc<dyn FileSystem>,
        root_inner_inode: Arc<dyn IndexNode>,
        root_dentry: Option<Arc<VfsDentry>>,
        mount_flags: MountFlags,
        super_block_state: Option<Arc<SuperBlockState>>,
        bind_source: Option<&Arc<MountFS>>,
    ) -> Result<Arc<MountFS>, SystemError> {
        // Linux do_add_mount: the parent mount point must belong to the current mount namespace.
        let current_mntns = ProcessManager::current_mntns();
        if !self.mount_fs.is_belongs_to_mntns(&current_mntns) {
            return Err(SystemError::EINVAL);
        }

        // Keep detached construction private. The destination parent's shared
        // state is revalidated and any new group is allocated atomically at
        // publication; a bind source may install an existing group below.
        let new_propagation = MountPropagation::new_private();

        let super_block_state = match super_block_state {
            Some(super_block_state) => super_block_state,
            None => MountFS::new_mount_superblock_state(&inner_fs, mount_flags)?,
        };
        if let Some(domain) = inner_fs.page_cache_writeback_domain() {
            domain.bind(&inner_fs, &super_block_state)?;
        }
        if !super_block_state.try_add_external_pin() {
            return Err(SystemError::ESTALE);
        }
        let construction_reserved = true;
        let new_mount_fs = MountFS::new_with_super_block_state(
            inner_fs,
            Some(root_inner_inode),
            root_dentry,
            Some(self.self_ref.upgrade().unwrap()),
            new_propagation,
            None,
            mount_flags,
            MountStateInit {
                super_block_state,
                mount_source: None,
                construction_reserved,
            },
        );

        if let Some(source) = bind_source {
            new_mount_fs
                .shrinkable
                .store(source.shrinkable.load(Ordering::Acquire), Ordering::Release);
            inherit_bind_mount_propagation(source, &new_mount_fs);
        }

        Ok(new_mount_fs)
    }

    pub(crate) fn publish_prepared_subtree(
        &self,
        new_mount_fs: &Arc<MountFS>,
    ) -> Result<(), SystemError> {
        self.publish_prepared_subtree_inner(new_mount_fs, false)
    }

    fn publish_prepared_subtree_inner(
        &self,
        new_mount_fs: &Arc<MountFS>,
        require_vacant: bool,
    ) -> Result<(), SystemError> {
        let current_mntns = ProcessManager::current_mntns();
        let mountpoint = self.self_ref.upgrade().ok_or(SystemError::ENOENT)?;
        let _topology = MOUNT_LIFECYCLE_LOCK.lock();
        if !self.mount_fs.is_live() {
            return Err(SystemError::EBUSY);
        }
        if require_vacant && self.mount_fs.lookup_top(&mountpoint).is_some() {
            return Err(SystemError::EEXIST);
        }
        if self.mount_fs.propagation().is_shared() {
            ensure_subtree_shared(new_mount_fs)?;
        }
        let propagation =
            prepare_mount_propagation_locked(&self.mount_fs, &mountpoint, new_mount_fs)?;
        if let Err(error) =
            current_mntns.add_mount_tree(&self.mount_fs, &mountpoint, new_mount_fs.clone())
        {
            abort_mount_propagation(propagation);
            return Err(error);
        }
        if let Err(error) = commit_mount_propagation_locked(propagation) {
            self.mount_fs.detach_exact(new_mount_fs)?;
            MountFS::deactivate_disconnected_subtree(new_mount_fs);
            return Err(error);
        }

        Ok(())
    }

    /// Return the underlying inode wrapped by the mount wrapper.
    #[inline]
    pub(crate) fn underlying_inode(&self) -> Arc<dyn IndexNode> {
        self.dentry.inode.clone()
    }

    pub(super) fn underlying_inode_ref(&self) -> &Arc<dyn IndexNode> {
        &self.dentry.inode
    }

    /// Stable, metadata-I/O-free identity for fsnotify.
    pub(crate) fn fsnotify_target(&self) -> (usize, InodeId, u64, FileType, bool, bool) {
        let disconnected = self.dentry.state.lock().disconnected;
        let watched = self
            .fsnotify_object_state()
            .is_some_and(|object| object.has_watches());
        (
            self.mount_fs.super_block_state.fsnotify_id,
            self.dentry.registry_child,
            self.dentry.registry_generation,
            self.dentry.file_type,
            disconnected,
            watched,
        )
    }

    pub(crate) fn fsnotify_object_state(&self) -> Option<Arc<FsNotifyObjectState>> {
        self.mount_fs
            .super_block_state
            .resolve_dentry_fsnotify_state(&self.dentry)
    }

    pub(crate) fn with_fsnotify_watch_lifecycle<T>(
        &self,
        operation: impl FnOnce(Arc<FsNotifyObjectState>) -> Result<T, SystemError>,
    ) -> Result<T, SystemError> {
        let object_state = self
            .mount_fs
            .super_block_state
            .ensure_dentry_fsnotify_state(&self.dentry)?;
        let object_id = FsNotifyObjectId {
            superblock: self.dentry.fsnotify_superblock,
            inode: self.dentry.registry_child,
            generation: self.dentry.registry_generation,
        };
        let mut state = object_state.delete.lock();
        // A link mutation may have committed its canonical fact while waiting
        // for this delete lock. Reconcile that fact before publishing a new
        // mark so an old committed epoch cannot immediately retire a watch on
        // an inode which has already been relinked.
        if let Some(coordinator) = self.dentry.inode.shared_inode_state() {
            let (revision, zero_links) = coordinator.snapshot();
            match zero_links {
                Some(true) => {
                    fsnotify::note_link_removed(&mut state, LinkRemovalOutcome::LastLink, revision)
                }
                Some(false) => fsnotify::note_link_added(&mut state, revision),
                None => {}
            }
        }
        // Invalidate aliases' negative caches before the mark's Active-last
        // publication. A false-positive retry is harmless if add fails.
        if !object_state.has_watches() {
            self.mount_fs
                .super_block_state
                .fsnotify_object_epoch
                .fetch_add(1, Ordering::AcqRel);
        }
        let result = operation(object_state.clone());
        if state.committed() && result.is_ok() {
            // Keep the committed check and deletion notification in the same
            // object lifecycle epoch. A concurrent linkat(AT_EMPTY_PATH)
            // cannot relink the inode and publish a new watch between them.
            fsnotify::notify_object_delete(object_id, &object_state);
        }
        result
    }

    pub(crate) fn with_fsnotify_admission<T>(
        &self,
        operation: impl FnOnce() -> Result<T, SystemError>,
    ) -> Result<T, SystemError> {
        let state = &self.mount_fs.super_block_state;
        let _admission = state.umount_read();
        if state.lifecycle.lock().state != SuperBlockLifecycleState::Active {
            return Err(SystemError::ESTALE);
        }
        operation()
    }

    /// @brief Wrap a MountFSInode object in an Arc pointer.
    /// The main purpose of this function is to initialize the self-referencing Weak pointer within the MountFSInode object.
    /// This function should only be called in constructors.
    #[allow(dead_code)]
    #[deprecated]
    fn wrap(self) -> Arc<Self> {
        // Create Arc pointer
        let inode: Arc<MountFSInode> = Arc::new(self);
        // Create Weak pointer
        let weak: Weak<MountFSInode> = Arc::downgrade(&inode);
        // Convert the Arc pointer to a raw pointer and assign to its internal self_ref field
        compiler_fence(Ordering::SeqCst);
        let ptr: *mut MountFSInode = inode.as_ref() as *const Self as *mut Self;
        compiler_fence(Ordering::SeqCst);
        unsafe {
            (*ptr).self_ref = weak;
            compiler_fence(Ordering::SeqCst);

            // Return the initialized MountFSInode object
            return inode;
        }
    }

    /// @brief Determine whether the current inode is the root inode of its filesystem
    fn is_mountpoint_root(&self) -> Result<bool, SystemError> {
        Ok(self.dentry.id == self.mount_fs.root_dentry.id)
    }

    /// @brief Perform inode replacement on the mount tree.
    /// If the current inode is a mount point within the parent MountFS, this function returns
    /// the root inode of the filesystem mounted at that mount point.
    /// If the current inode is within the parent MountFS but is not a mount point, no inode
    /// replacement is needed, so the current inode is returned directly.
    ///
    /// @return Arc<MountFSInode>
    pub(crate) fn overlaid_inode(&self) -> Arc<MountFSInode> {
        let mut current = self.self_ref.upgrade().unwrap();
        // Nearly every lookup crosses at most a handful of mount layers. Keep
        // that hot path single-pass and reserve Floyd's extra topology reads
        // for an already pathological depth. This is not a semantic limit:
        // the cycle-safe walk below still follows every valid layer.
        for _ in 0..1024 {
            let Some(sub_mountfs) = current.mount_fs.lookup_top(&current) else {
                return current;
            };
            let next = sub_mountfs.mountpoint_root_inode();
            if Arc::ptr_eq(&next, &current) {
                return current;
            }
            current = next;
        }
        Self::overlaid_inode_cycle_safe(current)
    }

    fn overlaid_inode_cycle_safe(mut current: Arc<MountFSInode>) -> Arc<MountFSInode> {
        let mut fast = Some(current.clone());
        loop {
            let Some(sub_mountfs) = current.mount_fs.lookup_top(&current) else {
                return current;
            };

            let next = sub_mountfs.mountpoint_root_inode();
            if Arc::ptr_eq(&next, &current) {
                return current;
            }
            current = next;

            // mount-max is an admission limit and may be lowered below the
            // depth of an existing namespace.  Use structural cycle detection
            // instead of truncating valid topology traversal at that value.
            if let Some(mut cursor) = fast.take() {
                for _ in 0..2 {
                    let Some(sub_mountfs) = cursor.mount_fs.lookup_top(&cursor) else {
                        return Self::finish_overlay_walk(current);
                    };
                    let next = sub_mountfs.mountpoint_root_inode();
                    if Arc::ptr_eq(&next, &cursor) {
                        return Self::finish_overlay_walk(current);
                    }
                    cursor = next;
                }
                if Arc::ptr_eq(&cursor, &current) {
                    log::warn!("MountFSInode::overlaid_inode: mount topology cycle detected");
                    return current;
                }
                fast = Some(cursor);
            }
        }
    }

    fn finish_overlay_walk(mut current: Arc<MountFSInode>) -> Arc<MountFSInode> {
        loop {
            let Some(sub_mountfs) = current.mount_fs.lookup_top(&current) else {
                return current;
            };
            let next = sub_mountfs.mountpoint_root_inode();
            if Arc::ptr_eq(&next, &current) {
                return current;
            }
            current = next;
        }
    }

    fn overlaid_inode_no_xdev(&self) -> Result<Arc<MountFSInode>, SystemError> {
        let current = self.self_ref.upgrade().ok_or(SystemError::ENOENT)?;
        if current.mount_fs.lookup_top(&current).is_some() {
            return Err(SystemError::EXDEV);
        }
        Ok(current)
    }

    fn do_find(&self, name: &str) -> Result<Arc<MountFSInode>, SystemError> {
        self.do_find_with_policy(name, MountLookupPolicy::Follow, false)
    }

    fn do_find_cached(&self, name: &str) -> Result<Arc<MountFSInode>, SystemError> {
        self.do_find_with_policy(name, MountLookupPolicy::Follow, true)
    }

    /// Filesystem backing lookup, like Linux lookup_one_unlocked: obtain a
    /// dentry on this mount without traversing overmounts or triggering autofs.
    pub(crate) fn lookup_backing_name(
        &self,
        name: &str,
    ) -> Result<Option<Arc<dyn IndexNode>>, SystemError> {
        if name.is_empty()
            || name == "."
            || name == ".."
            || name.bytes().any(|c| c == b'/' || c == 0)
        {
            return Err(SystemError::EACCES);
        }
        Self::lookup_child_from_base(
            self.self_ref.upgrade().ok_or(SystemError::ENOENT)?,
            name,
            MountLookupPolicy::Backing,
            false,
        )
        .map(|child| child.map(|inode| inode as Arc<dyn IndexNode>))
    }

    /// Resolve a component from an already selected mount/dentry (dirfd, cwd,
    /// root, or magic-link target). Only the base is fixed: mounts on the result still
    /// follow the ordinary pathname policy.
    pub(crate) fn lookup_from_resolved(
        &self,
        name: &str,
        no_xdev: bool,
        no_automount: bool,
        cache_only: bool,
        root: Option<MountWalkRoot<'_>>,
    ) -> Result<Arc<dyn IndexNode>, SystemError> {
        match name {
            "" | "." => self
                .self_ref
                .upgrade()
                .map(|inode| inode as Arc<dyn IndexNode>)
                .ok_or(SystemError::ENOENT),
            ".." => {
                if cache_only {
                    // Exact-root clamping needs no parent topology lookup.
                    // BENEATH still needs ref-walk to reject an escape, and a
                    // clamped result must retain ordinary overmount checks.
                    if root
                        .is_some_and(|root| !root.reject_parent && self.same_path_ref(root.inode))
                    {
                        return self
                            .follow_component_mounts(no_xdev, true)
                            .map(|inode| inode as Arc<dyn IndexNode>);
                    }
                    return Err(SystemError::EAGAIN_OR_EWOULDBLOCK);
                }
                self.do_parent_with_root(root, no_xdev)?
                    .follow_component_mounts(no_xdev, cache_only)
                    .map(|inode| inode as Arc<dyn IndexNode>)
            }
            _ => {
                let policy = if no_xdev {
                    MountLookupPolicy::Reject
                } else if no_automount {
                    MountLookupPolicy::FollowNoAutomount
                } else {
                    MountLookupPolicy::Follow
                };
                Self::find_child_from_base(
                    self.self_ref.upgrade().ok_or(SystemError::ENOENT)?,
                    name,
                    policy,
                    cache_only,
                )
                .map(|inode| inode as Arc<dyn IndexNode>)
            }
        }
    }

    fn do_find_with_policy(
        &self,
        name: &str,
        policy: MountLookupPolicy,
        cache_only: bool,
    ) -> Result<Arc<MountFSInode>, SystemError> {
        let base = if matches!(
            policy,
            MountLookupPolicy::Follow | MountLookupPolicy::FollowNoAutomount
        ) {
            if cache_only {
                self.follow_component_mounts(false, true)?
            } else {
                self.overlaid_inode()
            }
        } else {
            self.self_ref.upgrade().ok_or(SystemError::ENOENT)?
        };
        Self::find_child_from_base(base, name, policy, cache_only)
    }

    fn find_child_from_base(
        base: Arc<MountFSInode>,
        name: &str,
        policy: MountLookupPolicy,
        cache_only: bool,
    ) -> Result<Arc<MountFSInode>, SystemError> {
        Self::lookup_child_from_base(base, name, policy, cache_only)?.ok_or(SystemError::ENOENT)
    }

    fn lookup_child_from_base(
        base: Arc<MountFSInode>,
        name: &str,
        policy: MountLookupPolicy,
        cache_only: bool,
    ) -> Result<Option<Arc<MountFSInode>>, SystemError> {
        let no_xdev = policy == MountLookupPolicy::Reject;
        let (inner_inode, mount_inode) = {
            let _children_guard = if cache_only {
                base.dentry
                    .children_gate
                    .try_lock()
                    .ok_or(SystemError::EAGAIN_OR_EWOULDBLOCK)?
            } else {
                base.dentry.children_gate.lock_for_lookup()
            };
            let _namespace_guard = if cache_only {
                base.mount_fs
                    .super_block_state
                    .dentry_namespace_lock
                    .try_read()
                    .ok_or(SystemError::EAGAIN_OR_EWOULDBLOCK)?
            } else {
                base.mount_fs.super_block_state.dentry_namespace_lock.read()
            };
            // Since downward lookups may cross filesystem boundaries, wrap the
            // exact alias before releasing rename serialization.
            let inner_inode = if cache_only {
                base.mount_fs
                    .inner_filesystem
                    .cached_find_in_view(&base.dentry.inode, name)?
            } else if policy == MountLookupPolicy::Backing {
                let Some(child) = base
                    .mount_fs
                    .inner_filesystem
                    .lookup_backing_name(&base.dentry.inode, name)?
                else {
                    return Ok(None);
                };
                child
            } else {
                base.mount_fs
                    .inner_filesystem
                    .find_in_view(&base.dentry.inode, name)?
            };
            let lock_policy = if cache_only {
                LookupLockPolicy::Cached
            } else {
                LookupLockPolicy::Wait
            };
            let mount_inode = Self::lookup_child(inner_inode.clone(), &base, name, lock_policy)?;
            (inner_inode, mount_inode)
        };
        if policy == MountLookupPolicy::Backing {
            return Ok(Some(mount_inode));
        }
        // FUSE automount may acquire the global mount topology lock; never hold
        // the dentry namespace read lock across that operation.
        if let Some(fuse_node) = inner_inode
            .downcast_arc::<crate::filesystem::fuse::inode::FuseNode>()
            .filter(|_| policy != MountLookupPolicy::FollowNoAutomount)
        {
            if cache_only {
                return Err(SystemError::EAGAIN_OR_EWOULDBLOCK);
            }
            if no_xdev && crate::filesystem::fuse::fs::fuse_submount_enabled(&fuse_node) {
                return Err(SystemError::EXDEV);
            }
            if !no_xdev {
                crate::filesystem::fuse::fs::fuse_try_automount_submount(&fuse_node, &mount_inode)?;
            }
        }
        // A nonzero count can refer to another namespace. Only zero
        // rules out an overmount without consulting this mount's table.
        if mount_inode.dentry.mount_edges.load(Ordering::Acquire) == 0 {
            return Ok(Some(mount_inode));
        }
        mount_inode
            .follow_component_mounts(no_xdev, cache_only)
            .map(Some)
    }

    /// Apply mount traversal only after selecting a pathname component. A
    /// clamped root parent is also a component result; a starting cursor is not.
    pub(crate) fn follow_component_mounts(
        &self,
        no_xdev: bool,
        cache_only: bool,
    ) -> Result<Arc<MountFSInode>, SystemError> {
        if cache_only {
            // Following a mount may block on topology locks or allocate its
            // root wrapper. Ref-walk that work, but retain warm no-mount hits.
            if self.dentry.mount_edges.load(Ordering::Acquire) != 0 {
                return Err(SystemError::EAGAIN_OR_EWOULDBLOCK);
            }
            return self.self_ref.upgrade().ok_or(SystemError::ENOENT);
        }
        if no_xdev {
            self.overlaid_inode_no_xdev()
        } else {
            Ok(self.overlaid_inode())
        }
    }

    /// Find the dentry whose name is visible after crossing stacked mount roots.
    ///
    /// Path rendering and `..` must cross the same mount-root chain before
    /// choosing a dentry name or parent. Keep this iterative because mount
    /// propagation can build deep stacks.
    fn visible_mountpoint(&self) -> Result<Arc<MountFSInode>, SystemError> {
        self.visible_mountpoint_with_root(None)
    }

    fn visible_mountpoint_with_root(
        &self,
        root: Option<MountWalkRoot<'_>>,
    ) -> Result<Arc<MountFSInode>, SystemError> {
        // A propagation transaction can construct a very deep stack of mounts.
        let mut current = self.self_ref.upgrade().unwrap();
        let mut fast = Some(current.clone());
        loop {
            if let Some(root) = root.filter(|root| current.same_path_ref(root.inode)) {
                return if root.reject_parent {
                    Err(SystemError::EXDEV)
                } else {
                    Ok(current)
                };
            }
            if current.is_mountpoint_root()? {
                let Some(mountpoint) = current.mount_fs.self_mountpoint() else {
                    return Ok(current);
                };
                current = mountpoint;

                if let Some(mut cursor) = fast.take() {
                    let mut exhausted = false;
                    for _ in 0..2 {
                        if root.is_some_and(|root| cursor.same_path_ref(root.inode))
                            || !cursor.is_mountpoint_root()?
                        {
                            exhausted = true;
                            break;
                        }
                        let Some(mountpoint) = cursor.mount_fs.self_mountpoint() else {
                            exhausted = true;
                            break;
                        };
                        cursor = mountpoint;
                    }
                    if !exhausted {
                        if Arc::ptr_eq(&cursor, &current) {
                            return Err(SystemError::ELOOP);
                        }
                        fast = Some(cursor);
                    }
                }
                continue;
            }
            return Ok(current);
        }
    }

    pub(super) fn do_parent(&self) -> Result<Arc<MountFSInode>, SystemError> {
        self.do_parent_with_root(None, false)
    }

    fn do_parent_with_root(
        &self,
        root: Option<MountWalkRoot<'_>>,
        no_xdev: bool,
    ) -> Result<Arc<MountFSInode>, SystemError> {
        let current = self.visible_mountpoint_with_root(root)?;
        if root.is_some_and(|root| current.same_path_ref(root.inode)) {
            // Linux choose_mountpoint leaves nd.path unchanged when root is
            // reached during mount ascent. No mount crossing was committed.
            return self.self_ref.upgrade().ok_or(SystemError::ENOENT);
        }
        if no_xdev && !self.same_mount_ref(&current) {
            return Err(SystemError::EXDEV);
        }
        if current.is_mountpoint_root()? {
            return Ok(current);
        }
        let parent = current.dentry.state.lock().parent.clone();
        match parent {
            Some(parent) => current.mount_fs.wrapper_for_dentry(parent),
            None => Ok(current),
        }
    }

    /// Capture child identity and its current parent/name from dentry state.
    /// This avoids path walking and String allocation on read/write/close.
    pub(crate) fn fsnotify_snapshot(
        &self,
    ) -> Option<(FsNotifyTarget, Option<(FsNotifyTarget, DName)>)> {
        let presence = &self.mount_fs.super_block_state.fsnotify_presence;
        if !presence.has_watches() {
            return None;
        }
        let interest_epoch = presence.interest_epoch();
        if interest_epoch != usize::MAX
            && self
                .dentry
                .negative_fsnotify_interest_epoch
                .load(Ordering::Acquire)
                == interest_epoch
        {
            return None;
        }
        let want_parent = presence.has_directory_watches();
        let (parent_entry, disconnected) = {
            let state = self.dentry.state.lock();
            let parent = want_parent
                .then(|| state.parent.clone().zip(state.name.clone()))
                .flatten();
            (parent, state.disconnected)
        };
        let child_object = self
            .mount_fs
            .super_block_state
            .resolve_dentry_fsnotify_state(&self.dentry);
        let watched = child_object
            .as_ref()
            .is_some_and(|object| object.has_watches());
        let child = FsNotifyTarget {
            id: FsNotifyObjectId {
                superblock: self.dentry.fsnotify_superblock,
                inode: self.dentry.registry_child,
                generation: self.dentry.registry_generation,
            },
            is_dir: self.dentry.file_type == FileType::Dir,
            disconnected,
            watched,
            object_state: child_object,
        };
        let parent = parent_entry.as_ref().and_then(|(parent, name)| {
            if Arc::ptr_eq(parent, &self.dentry) {
                return None;
            }
            let parent_object = self
                .mount_fs
                .super_block_state
                .resolve_dentry_fsnotify_state(parent);
            let parent_watched = parent_object
                .as_ref()
                .is_some_and(|object| object.has_watches());
            Some((
                FsNotifyTarget {
                    id: FsNotifyObjectId {
                        superblock: parent.fsnotify_superblock,
                        inode: parent.registry_child,
                        generation: parent.registry_generation,
                    },
                    is_dir: parent.file_type == FileType::Dir,
                    disconnected: false,
                    watched: parent_watched,
                    object_state: parent_object,
                },
                name.clone(),
            ))
        });
        if !child.watched && !parent.as_ref().is_some_and(|(parent, _)| parent.watched) {
            // Resolve object state without holding dentry.state, then publish
            // the topology validation and negative cache under that same
            // state lock. A concurrent rename/unlink either happens before
            // this validation or invalidates the cache after it.
            let state = self.dentry.state.lock();
            let current_parent = state.parent.as_ref().zip(state.name.as_ref());
            let same_parent = !want_parent
                || match (parent_entry.as_ref(), current_parent) {
                    (Some((expected_parent, expected_name)), Some((parent, name))) => {
                        Arc::ptr_eq(expected_parent, parent) && expected_name == name
                    }
                    (None, None) => true,
                    _ => false,
                };
            if same_parent
                && state.disconnected == disconnected
                && interest_epoch != usize::MAX
                && presence.interest_epoch() == interest_epoch
            {
                self.dentry
                    .negative_fsnotify_interest_epoch
                    .store(interest_epoch, Ordering::Release);
            }
            return None;
        }
        Some((child, parent))
    }

    fn do_absolute_path(&self) -> Result<String, SystemError> {
        self.do_absolute_path_impl(false, None)
            .map(|(path, _)| path)
    }

    /// Render a procfs path in the reader's root view, as Linux d_path does.
    /// Root identity includes its mount; textual prefixes cannot identify it.
    pub(crate) fn procfs_path(&self, reader_root: &MountFSInode) -> Result<String, SystemError> {
        // Anonymous magic-link targets have no namespace path. Render the
        // stable identity captured when the target was resolved, mirroring
        // Linux d_dname() handling for namespace file descriptors.
        if self.dentry.anonymous && !self.is_mountpoint_root()? {
            return self
                .dentry
                .state
                .lock()
                .name
                .clone()
                .map(|name| name.to_string())
                .ok_or(SystemError::EINVAL);
        }
        let (mut path, disconnected) = self.do_absolute_path_impl(true, Some(reader_root))?;
        if disconnected {
            path.push_str(" (deleted)");
        }
        Ok(path)
    }

    #[inline(never)]
    fn do_absolute_path_impl(
        &self,
        allow_disconnected: bool,
        reader_root: Option<&MountFSInode>,
    ) -> Result<(String, bool), SystemError> {
        let (parts, disconnected) = loop {
            // As in cwd_path_from, the namespace pin must outlive the topology
            // guard: dropping its final reference can acquire the mount lock.
            let namespace = self.mount_fs.namespace();
            let _topology = lock_mount_topology();
            let membership = self.mount_fs.namespace.read();
            let owner = membership
                .owner
                .as_ref()
                .and_then(|owner| (owner.strong_count() != 0).then_some(owner.as_ptr()));
            let stable = owner == namespace.as_ref().map(Arc::as_ptr);
            drop(membership);
            if !stable {
                continue;
            }
            let namespace_root = namespace.as_ref().map(|ns| ns.root_mntfs());
            break self.absolute_path_snapshot(
                allow_disconnected,
                namespace_root.as_ref(),
                reader_root,
            )?;
        };
        // Names are immutable Arc snapshots. Formatting does not need to
        // serialize other pathname readers or mount/rename transactions.
        let bytes = parts
            .iter()
            .try_fold(0usize, |total, part| {
                total.checked_add(part.len()).and_then(|n| n.checked_add(1))
            })
            .ok_or(SystemError::ENAMETOOLONG)?
            .max(1);
        let mut path = String::new();
        path.try_reserve_exact(bytes)
            .map_err(|_| SystemError::ENOMEM)?;
        for part in parts.iter().rev() {
            path.push('/');
            path.push_str(part);
        }
        if path.is_empty() {
            path.push('/');
        }
        Ok((path, disconnected))
    }

    /// Caller holds the complete mount/dentry snapshot. Validate each mount
    /// segment by reaching its root once, rather than rewalking every parent's
    /// ancestry and constructing inode wrappers along the way.
    fn absolute_path_snapshot(
        &self,
        allow_disconnected: bool,
        namespace_root: Option<&Arc<MountFS>>,
        reader_root: Option<&MountFSInode>,
    ) -> Result<(Vec<Arc<String>>, bool), SystemError> {
        let disconnected = self.dentry.is_disconnected();
        if disconnected && !allow_disconnected {
            return Err(SystemError::ENOENT);
        }
        let mut current = PathCursor::from_inode(self);
        let root = reader_root.map(PathCursor::from_inode);
        let mut visited = hashbrown::HashSet::new();
        let mut parts = Vec::new();
        loop {
            // Match before crossing a mount root. A root in another mount
            // view does not truncate this path, even if its names are equal.
            if root.as_ref().is_some_and(|root| current.same_path(root)) {
                break;
            }
            // Include the mount identity: bind mounts can project one dentry
            // more than once along a valid path.
            visited.try_reserve(1).map_err(|_| SystemError::ENOMEM)?;
            if !visited.insert((current.mount.mount_id, current.dentry.id)) {
                return Err(SystemError::ELOOP);
            }
            if current.dentry.id == current.mount.root_dentry.id {
                if namespace_root.is_some_and(|root| Arc::ptr_eq(root, &current.mount)) {
                    break;
                }
                let Some(mountpoint) = current.mount.self_mountpoint() else {
                    break;
                };
                current = PathCursor::from_inode(&mountpoint);
                continue;
            }
            let (parent, name) = {
                let state = current.dentry.state.lock();
                // A retained dentry may have been moved outside a bind root.
                // Do not render it as though it still belonged to that mount.
                let Some(parent) = state.parent.clone() else {
                    // Linux d_path discards collected names when the dentry
                    // escaped its bind root. This is not a reachable path in
                    // that mount; procfs reports "/" (plus any deleted suffix).
                    if reader_root.is_some() {
                        parts.clear();
                        break;
                    }
                    return Err(SystemError::EXDEV);
                };
                let name = state.name.as_ref().ok_or(SystemError::ENOENT)?.0.clone();
                (parent, name)
            };
            if parts.len() == 1024 {
                return Err(SystemError::ELOOP);
            }
            parts.try_reserve(1).map_err(|_| SystemError::ENOMEM)?;
            parts.push(name);
            current.dentry = parent;
        }
        Ok((parts, disconnected))
    }

    pub fn clone_with_new_mount_fs(&self, mount_fs: Arc<MountFS>) -> Arc<MountFSInode> {
        MountFSInode::from_dentry(self.dentry.clone(), mount_fs)
    }

    pub fn mount_fs(&self) -> Arc<MountFS> {
        self.mount_fs.clone()
    }

    pub fn dentry_id(&self) -> DentryId {
        self.dentry.id
    }

    pub fn shared_dentry(&self) -> Arc<VfsDentry> {
        self.dentry.clone()
    }

    pub(crate) fn serialize_automount<T>(
        &self,
        operation: impl FnOnce() -> Result<T, SystemError>,
    ) -> Result<T, SystemError> {
        let _guard = self.dentry.automount_gate.lock();
        operation()
    }

    pub fn inode_id(&self) -> Result<InodeId, SystemError> {
        Ok(self.dentry.inode.metadata()?.inode_id)
    }

    /// Identity of the canonical inode within this superblock, independent of
    /// the pathname or mount view used to reach it. Holding this mounted inode
    /// keeps the superblock allocation (and thus its address) alive.
    pub(crate) fn inode_object_identity(&self) -> (usize, InodeId, u64) {
        (
            Arc::as_ptr(&self.mount_fs.super_block_state) as usize,
            self.dentry.registry_child,
            self.dentry.registry_generation,
        )
    }
}

impl IndexNode for MountFSInode {
    fn seek(
        &self,
        position: &mut usize,
        origin: &crate::driver::base::block::SeekFrom,
        data: MutexGuard<FilePrivateData>,
    ) -> Option<Result<(), SystemError>> {
        self.dentry.inode.seek(position, origin, data)
    }

    fn sysctl_access_bits(&self) -> Result<Option<u32>, SystemError> {
        self.dentry.inode.sysctl_access_bits()
    }

    fn before_read_dir(&self) -> Result<(), SystemError> {
        self.dentry.inode.before_read_dir()
    }
    fn retain(&self, kind: InodeRetentionKind) -> Result<(), SystemError> {
        self.dentry.inode.retain(kind)
    }

    fn release(&self, kind: InodeRetentionKind) {
        self.dentry.inode.release(kind);
    }

    fn open(
        &self,
        data: MutexGuard<FilePrivateData>,
        flags: &FileFlags,
    ) -> Result<(), crate::mm::allocation::MemoryAllocationError> {
        let access = flags.access_flags();
        let special = writer::is_special_file_type(self.dentry.file_type);
        if !special
            && (access == FileFlags::O_WRONLY
                || access == FileFlags::O_RDWR
                || flags.contains(FileFlags::O_TRUNC))
            && self.mount_fs.is_readonly()
        {
            return Err(SystemError::EROFS.into());
        }
        return self.dentry.inode.open(data, flags);
    }

    fn configure_open_file(&self, data: &FilePrivateData, behavior: &mut super::OpenFileBehavior) {
        self.dentry.inode.configure_open_file(data, behavior)
    }

    fn mmap(&self, start: usize, len: usize, offset: usize) -> Result<(), SystemError> {
        return self.dentry.inode.mmap(start, len, offset);
    }

    fn check_mmap_file(
        &self,
        file: &Arc<super::file::File>,
        len: usize,
        offset: usize,
        vm_flags: VmFlags,
    ) -> Result<(), crate::mm::allocation::MemoryAllocationError> {
        self.dentry
            .inode
            .check_mmap_file(file, len, offset, vm_flags)
    }

    fn is_dax(&self) -> bool {
        self.dentry.inode.is_dax()
    }

    fn pin_readonly_external_page(
        &self,
        file_offset: usize,
        expected_pfn: crate::mm::PhysAddr,
    ) -> Result<Option<crate::driver::base::block::direct_access::DirectAccessRange>, SystemError>
    {
        self.dentry
            .inode
            .pin_readonly_external_page(file_offset, expected_pfn)
    }

    fn mmap_vm_flags(&self, file: &Arc<File>, vm_flags: VmFlags) -> Result<VmFlags, SystemError> {
        self.dentry.inode.mmap_vm_flags(file, vm_flags)
    }

    fn prepare_mmap_file(
        &self,
        file: &Arc<File>,
        vm_flags: VmFlags,
    ) -> Result<(VmFlags, bool), SystemError> {
        self.dentry.inode.prepare_mmap_file(file, vm_flags)
    }

    fn finish_mmap_prepare(&self) {
        self.dentry.inode.finish_mmap_prepare()
    }

    fn get_seals(&self) -> Result<u32, SystemError> {
        self.dentry.inode.get_seals()
    }

    fn add_seals(&self, seals: u32) -> Result<(), SystemError> {
        self.dentry.inode.add_seals(seals)
    }

    fn proc_fd_link_target(&self, out: &mut super::utils::ProcFdLink<'_>) -> bool {
        self.dentry.inode.proc_fd_link_target(out)
    }

    fn begin_remote_write(&self) -> bool {
        self.dentry.inode.begin_remote_write()
    }

    fn end_remote_write(&self) {
        self.dentry.inode.end_remote_write()
    }

    fn mmap_uses_anonymous_pages(&self) -> bool {
        self.dentry.inode.mmap_uses_anonymous_pages()
    }

    fn mmap_effective_file(
        &self,
        file: &Arc<super::file::File>,
    ) -> Result<Arc<super::file::File>, crate::mm::allocation::MemoryAllocationError> {
        self.dentry.inode.mmap_effective_file(file)
    }

    fn mmap_file(
        &self,
        file: &Arc<super::file::File>,
        start: usize,
        len: usize,
        offset: usize,
        vm_flags: VmFlags,
    ) -> Result<Arc<super::file::File>, crate::mm::allocation::MemoryAllocationError> {
        self.dentry
            .inode
            .mmap_file(file, start, len, offset, vm_flags)
    }

    fn resize_open_truncate(
        &self,
        len: usize,
        lock_owner: u64,
        data: MutexGuard<FilePrivateData>,
        context: &super::OpenTruncateContext,
    ) -> Result<(), crate::mm::allocation::MemoryAllocationError> {
        self.resize_open_truncate_result(len, lock_owner, data, context)
            .map(|_| ())
    }

    fn resize_open_truncate_result(
        &self,
        len: usize,
        lock_owner: u64,
        data: MutexGuard<FilePrivateData>,
        context: &super::OpenTruncateContext,
    ) -> Result<SetMetadataMask, crate::mm::allocation::MemoryAllocationError> {
        let _writer = self.ensure_mount_writable()?;
        let operation = self.op_context();
        self.dentry
            .inode
            .resize_open_truncate_with_inode_context(len, lock_owner, data, context, &operation)
    }

    fn sync(&self) -> Result<(), SystemError> {
        return self.dentry.inode.sync();
    }

    fn sync_file(
        &self,
        datasync: bool,
        data: MutexGuard<FilePrivateData>,
    ) -> Result<(), crate::mm::allocation::MemoryAllocationError> {
        self.dentry.inode.sync_file(datasync, data)
    }

    fn sync_file_range(
        &self,
        start: usize,
        end: usize,
        datasync: bool,
        data: MutexGuard<FilePrivateData>,
    ) -> Result<(), crate::mm::allocation::MemoryAllocationError> {
        self.dentry
            .inode
            .sync_file_range(start, end, datasync, data)
    }

    fn write_inode(&self, wbc: &super::WritebackControl) -> Result<(), super::WritebackError> {
        self.dentry.inode.write_inode(wbc)
    }

    fn fadvise(
        &self,
        file: &Arc<super::file::File>,
        offset: i64,
        len: i64,
        advise: i32,
    ) -> Option<Result<usize, SystemError>> {
        self.dentry.inode.fadvise(file, offset, len, advise)
    }

    fn flush_file(
        &self,
        data: MutexGuard<FilePrivateData>,
        lock_owner: u64,
    ) -> Result<(), crate::mm::allocation::MemoryAllocationError> {
        self.dentry.inode.flush_file(data, lock_owner)
    }

    fn close(&self, data: MutexGuard<FilePrivateData>) -> Result<(), SystemError> {
        self.dentry.inode.close(data)
    }

    fn create_with_data(
        &self,
        name: &str,
        file_type: FileType,
        mode: InodeMode,
        data: usize,
    ) -> Result<Arc<dyn IndexNode>, crate::mm::allocation::MemoryAllocationError> {
        let _writer = self.ensure_mount_writable()?;
        let _children_guard = self.dentry.children_gate.lock();
        let inner_inode = self.dentry.inode.create_with_data_context(
            name,
            file_type,
            mode,
            data,
            &self.op_context(),
        )?;
        let _namespace_guard = self
            .mount_fs
            .super_block_state
            .dentry_namespace_lock
            .write();
        let parent = self.self_ref.upgrade().ok_or(SystemError::ENOENT)?;
        return Ok(MountFSInode::new_child(
            inner_inode,
            self.mount_fs.clone(),
            &parent,
            DName::from(name),
        )?);
    }

    fn truncate(&self, len: usize) -> Result<(), crate::mm::allocation::MemoryAllocationError> {
        let _writer = self.ensure_mount_writable()?;
        let operation = self.op_context();
        if operation.is_idmapped() {
            return self
                .dentry
                .inode
                .resize_with_metadata_context(
                    len,
                    0,
                    &super::Metadata::default(),
                    SetMetadataMask::empty(),
                    &operation,
                )
                .map(|_| ());
        }
        return self.dentry.inode.truncate(len);
    }

    fn read_at_with_io_intent(
        &self,
        offset: usize,
        len: usize,
        buf: &mut [u8],
        data: MutexGuard<FilePrivateData>,
        intent: super::ReadIoIntent,
    ) -> Result<usize, crate::mm::allocation::MemoryAllocationError> {
        self.dentry
            .inode
            .read_at_with_io_intent(offset, len, buf, data, intent)
    }

    fn user_read_mode(&self) -> super::UserReadMode {
        self.dentry.inode.user_read_mode()
    }

    fn user_read_mode_with_io_intent(&self, intent: super::ReadIoIntent) -> super::UserReadMode {
        self.dentry.inode.user_read_mode_with_io_intent(intent)
    }

    fn read_user_with_io_intent(
        &self,
        offset: usize,
        len: usize,
        writer: &mut crate::syscall::user_buffer::UserBuffer<'_>,
        data: MutexGuard<FilePrivateData>,
        intent: super::ReadIoIntent,
    ) -> Result<Option<usize>, SystemError> {
        self.dentry
            .inode
            .read_user_with_io_intent(offset, len, writer, data, intent)
    }

    fn supports_read_iter_flags(&self) -> bool {
        self.dentry.inode.supports_read_iter_flags()
    }

    fn supports_write_iter_flags(&self) -> bool {
        self.dentry.inode.supports_write_iter_flags()
    }

    fn read_user_at(
        &self,
        offset: usize,
        len: usize,
        writer: &mut crate::syscall::user_buffer::UserBuffer<'_>,
        data: MutexGuard<FilePrivateData>,
    ) -> Result<Option<usize>, SystemError> {
        self.dentry.inode.read_user_at(offset, len, writer, data)
    }

    fn write_user_buffer_at(
        &self,
        offset: usize,
        len: usize,
        source: &crate::syscall::user_buffer::UserBuffer<'_>,
        data: MutexGuard<FilePrivateData>,
    ) -> Result<Option<usize>, crate::mm::allocation::MemoryAllocationError> {
        self.dentry
            .inode
            .write_user_buffer_at(offset, len, source, data)
    }

    fn read_at(
        &self,
        offset: usize,
        len: usize,
        buf: &mut [u8],
        data: MutexGuard<FilePrivateData>,
    ) -> Result<usize, crate::mm::allocation::MemoryAllocationError> {
        return self.dentry.inode.read_at(offset, len, buf, data);
    }

    fn write_at(
        &self,
        offset: usize,
        len: usize,
        buf: &[u8],
        data: MutexGuard<FilePrivateData>,
    ) -> Result<usize, crate::mm::allocation::MemoryAllocationError> {
        let mut publish = || {};
        let mut stage = super::WritePrivilegeStage::new(&mut publish);
        self.write_at_with_privilege_stage(offset, len, buf, data, &mut stage)
    }

    fn write_at_with_privilege_stage(
        &self,
        offset: usize,
        len: usize,
        buf: &[u8],
        data: MutexGuard<FilePrivateData>,
        stage: &mut super::WritePrivilegeStage<'_>,
    ) -> Result<usize, crate::mm::allocation::MemoryAllocationError> {
        self.write_primary_with_privilege_stage(
            offset,
            len,
            super::PrimaryWriteSource::Kernel(buf),
            crate::filesystem::vfs::WriteOperation::USER_BUFFERED,
            data,
            stage,
        )
        .map(|result| result.written_len)
    }

    fn write_primary_with_privilege_stage(
        &self,
        offset: usize,
        len: usize,
        source: super::PrimaryWriteSource<'_, '_>,
        operation: crate::filesystem::vfs::WriteOperation,
        data: MutexGuard<FilePrivateData>,
        stage: &mut super::WritePrivilegeStage<'_>,
    ) -> Result<super::PrimaryWriteResult, crate::mm::allocation::MemoryAllocationError> {
        let _writer = self.ensure_io_writable()?;
        self.dentry.inode.write_primary_with_inode_context(
            offset,
            len,
            source,
            operation,
            data,
            &self.op_context(),
            stage,
        )
    }

    fn write_at_with_sync(
        &self,
        offset: usize,
        len: usize,
        buf: &[u8],
        sync_intent: WriteSyncIntent,
        data: MutexGuard<FilePrivateData>,
    ) -> Result<DelegatedWriteResult, crate::mm::allocation::MemoryAllocationError> {
        let mut publish = || {};
        let mut stage = super::WritePrivilegeStage::new(&mut publish);
        self.write_at_with_sync_with_privilege_stage(
            offset,
            len,
            buf,
            sync_intent,
            data,
            &mut stage,
        )
    }

    fn write_at_with_sync_with_privilege_stage(
        &self,
        offset: usize,
        len: usize,
        buf: &[u8],
        sync_intent: WriteSyncIntent,
        data: MutexGuard<FilePrivateData>,
        stage: &mut super::WritePrivilegeStage<'_>,
    ) -> Result<DelegatedWriteResult, crate::mm::allocation::MemoryAllocationError> {
        self.write_primary_with_sync_with_privilege_stage(
            offset,
            len,
            super::PrimaryWriteSource::Kernel(buf),
            crate::filesystem::vfs::WriteOperation::USER_BUFFERED,
            sync_intent,
            data,
            stage,
        )
    }

    fn write_primary_with_sync_with_privilege_stage(
        &self,
        offset: usize,
        len: usize,
        source: super::PrimaryWriteSource<'_, '_>,
        operation: crate::filesystem::vfs::WriteOperation,
        sync_intent: WriteSyncIntent,
        data: MutexGuard<FilePrivateData>,
        stage: &mut super::WritePrivilegeStage<'_>,
    ) -> Result<DelegatedWriteResult, crate::mm::allocation::MemoryAllocationError> {
        let _writer = self.ensure_io_writable()?;
        self.dentry
            .inode
            .write_primary_with_sync_with_inode_context(
                offset,
                len,
                source,
                operation,
                sync_intent,
                data,
                &self.op_context(),
                stage,
            )
    }

    fn read_direct(
        &self,
        offset: usize,
        len: usize,
        buf: &mut [u8],
        data: MutexGuard<FilePrivateData>,
    ) -> Result<usize, SystemError> {
        self.dentry.inode.read_direct(offset, len, buf, data)
    }

    fn write_direct(
        &self,
        offset: usize,
        len: usize,
        buf: &[u8],
        data: MutexGuard<FilePrivateData>,
    ) -> Result<usize, SystemError> {
        let mut publish = || {};
        let mut stage = super::WritePrivilegeStage::new(&mut publish);
        self.write_direct_with_privilege_stage(offset, len, buf, data, &mut stage)
    }

    fn write_direct_with_privilege_stage(
        &self,
        offset: usize,
        len: usize,
        buf: &[u8],
        data: MutexGuard<FilePrivateData>,
        stage: &mut super::WritePrivilegeStage<'_>,
    ) -> Result<usize, SystemError> {
        let _writer = self.ensure_io_writable()?;
        self.dentry.inode.write_direct_with_inode_context(
            offset,
            len,
            buf,
            data,
            &self.op_context(),
            stage,
        )
    }

    #[inline]
    fn fs(&self) -> Arc<dyn FileSystem> {
        // This inode records the mount selected by path lookup.  Operations on
        // the resolved inode (including bind-mount source validation) must not
        // re-resolve a later overmount; pathname lookup itself performs the
        // overmount traversal before returning an inode.
        self.mount_fs.clone()
    }

    #[inline]
    fn mount_flags(&self) -> MountFlags {
        self.mount_fs.mount_flags()
    }

    #[inline]
    fn as_any_ref(&self) -> &dyn core::any::Any {
        return self.dentry.inode.as_any_ref();
    }

    #[inline]
    fn metadata(&self) -> Result<super::Metadata, SystemError> {
        self.map_inode_metadata(self.dentry.inode.metadata()?)
    }

    fn regular_file_size(&self) -> Result<Option<i64>, SystemError> {
        self.dentry.inode.regular_file_size()
    }

    fn stat_metadata(&self) -> Result<super::Metadata, SystemError> {
        self.map_inode_metadata(self.dentry.inode.stat_metadata()?)
    }

    fn cached_metadata(&self) -> Result<super::Metadata, SystemError> {
        let mut md = self.dentry.inode.cached_metadata()?;
        if md.dev_id == 0 {
            md.dev_id = self
                .mount_fs
                .super_block_state
                .cached_unnamed_dev()
                .ok_or(SystemError::EAGAIN_OR_EWOULDBLOCK)?
                .data() as usize;
        }
        Ok(self.project_ownership(md))
    }

    fn cached_identity(&self) -> Option<super::InodeIdentity> {
        let mut identity = self.dentry.inode.cached_identity()?;
        if identity.dev_id == 0 {
            identity.dev_id = self.mount_fs.super_block_state.cached_unnamed_dev()?.data() as usize;
        }
        Some(identity)
    }

    fn cached_symlink_target(&self) -> Result<String, SystemError> {
        self.dentry.inode.cached_symlink_target()
    }

    fn birth_time(&self, metadata: &super::Metadata) -> Option<crate::time::PosixTimeSpec> {
        self.dentry.inode.birth_time(metadata)
    }

    fn reported_ino(&self, metadata: &super::Metadata) -> InodeId {
        self.dentry.inode.reported_ino(metadata)
    }

    fn inode_generation(&self) -> u64 {
        self.dentry.registry_generation
    }

    #[inline]
    fn set_metadata(
        &self,
        metadata: &super::Metadata,
    ) -> Result<(), crate::mm::allocation::MemoryAllocationError> {
        let _writer = self.ensure_mount_writable()?;
        let raw = self.dentry.inode.metadata()?;
        let mask = SetMetadataMask::MODE
            | SetMetadataMask::UID
            | SetMetadataMask::GID
            | SetMetadataMask::ATIME
            | SetMetadataMask::MTIME
            | SetMetadataMask::CTIME;
        let mut requested =
            operations::raw_metadata_request(&self.op_context(), &raw, metadata, mask)?;
        requested.size = metadata.size;
        requested.btime = metadata.btime;
        self.dentry.inode.set_metadata(&requested)
    }

    #[inline]
    fn set_metadata_masked(
        &self,
        metadata: &super::Metadata,
        mask: SetMetadataMask,
    ) -> Result<(), crate::mm::allocation::MemoryAllocationError> {
        self.update_metadata_masked(&mut |_| Ok((metadata.clone(), mask)))?;
        Ok(())
    }

    fn update_metadata_masked(
        &self,
        update: &mut super::MetadataUpdate<'_>,
    ) -> Result<SetMetadataMask, crate::mm::allocation::MemoryAllocationError> {
        let _writer = self.ensure_mount_writable()?;
        let operation = self.op_context();
        self.dentry.inode.update_metadata_masked(&mut |raw| {
            let (requested, mask) = update(&operation.view_metadata(raw))?;
            Ok((
                operations::raw_metadata_request(&operation, raw, &requested, mask)?,
                mask,
            ))
        })
    }

    #[inline]
    fn update_atime(
        &self,
        now: crate::time::PosixTimeSpec,
        relatime: bool,
    ) -> Result<(), SystemError> {
        if operations::require_mapped_owner(
            &self.op_context(),
            &self.dentry.inode.metadata()?,
            SystemError::EOVERFLOW,
        )
        .is_err()
        {
            // Linux atime_needs_update skips ownership that has no mapping.
            return Ok(());
        }
        let _writer = self.ensure_mount_writable()?;
        self.dentry.inode.update_atime(now, relatime)
    }

    #[inline]
    fn resize(&self, len: usize) -> Result<(), crate::mm::allocation::MemoryAllocationError> {
        let _writer = self.ensure_mount_writable()?;
        let operation = self.op_context();
        if operation.is_idmapped() {
            return self
                .dentry
                .inode
                .resize_with_metadata_context(
                    len,
                    0,
                    &super::Metadata::default(),
                    SetMetadataMask::empty(),
                    &operation,
                )
                .map(|_| ());
        }
        return self.dentry.inode.resize(len);
    }

    #[inline]
    fn resize_with_lock_owner(
        &self,
        len: usize,
        lock_owner: u64,
    ) -> Result<(), crate::mm::allocation::MemoryAllocationError> {
        let _writer = self.ensure_mount_writable()?;
        let operation = self.op_context();
        if operation.is_idmapped() {
            return self
                .dentry
                .inode
                .resize_with_metadata_context(
                    len,
                    lock_owner,
                    &super::Metadata::default(),
                    SetMetadataMask::empty(),
                    &operation,
                )
                .map(|_| ());
        }
        return self.dentry.inode.resize_with_lock_owner(len, lock_owner);
    }

    #[inline]
    fn resize_file(
        &self,
        len: usize,
        lock_owner: u64,
        data: MutexGuard<FilePrivateData>,
    ) -> Result<(), crate::mm::allocation::MemoryAllocationError> {
        let _writer = self.ensure_mount_writable()?;
        let operation = self.op_context();
        if operation.is_idmapped() {
            return self
                .dentry
                .inode
                .resize_file_with_metadata_context(
                    len,
                    lock_owner,
                    data,
                    &super::Metadata::default(),
                    SetMetadataMask::empty(),
                    &operation,
                )
                .map(|_| ());
        }
        return self.dentry.inode.resize_file(len, lock_owner, data);
    }

    #[inline]
    fn resize_with_metadata(
        &self,
        len: usize,
        lock_owner: u64,
        metadata: &super::Metadata,
        mask: SetMetadataMask,
    ) -> Result<(), crate::mm::allocation::MemoryAllocationError> {
        self.resize_with_metadata_result(len, lock_owner, metadata, mask)
            .map(|_| ())
    }

    fn resize_with_metadata_result(
        &self,
        len: usize,
        lock_owner: u64,
        metadata: &super::Metadata,
        mask: SetMetadataMask,
    ) -> Result<SetMetadataMask, crate::mm::allocation::MemoryAllocationError> {
        let _writer = self.ensure_mount_writable()?;
        self.dentry.inode.resize_with_metadata_context(
            len,
            lock_owner,
            metadata,
            mask,
            &self.op_context(),
        )
    }

    #[inline]
    fn resize_file_with_metadata(
        &self,
        len: usize,
        lock_owner: u64,
        data: MutexGuard<FilePrivateData>,
        metadata: &super::Metadata,
        mask: SetMetadataMask,
    ) -> Result<(), crate::mm::allocation::MemoryAllocationError> {
        self.resize_file_with_metadata_result(len, lock_owner, data, metadata, mask)
            .map(|_| ())
    }

    fn resize_file_with_metadata_result(
        &self,
        len: usize,
        lock_owner: u64,
        data: MutexGuard<FilePrivateData>,
        metadata: &super::Metadata,
        mask: SetMetadataMask,
    ) -> Result<SetMetadataMask, crate::mm::allocation::MemoryAllocationError> {
        let _writer = self.ensure_mount_writable()?;
        self.dentry.inode.resize_file_with_metadata_context(
            len,
            lock_owner,
            data,
            metadata,
            mask,
            &self.op_context(),
        )
    }

    #[inline]
    fn fallocate_file(
        &self,
        mode: i32,
        offset: usize,
        len: usize,
        lock_owner: u64,
        attrib: &mut super::AttribStageObserver<'_>,
        data: MutexGuard<FilePrivateData>,
    ) -> Result<(), crate::mm::allocation::MemoryAllocationError> {
        let _writer = self.ensure_mount_writable()?;
        return self.dentry.inode.fallocate_file_with_inode_context(
            mode,
            offset,
            len,
            lock_owner,
            attrib,
            data,
            &self.op_context(),
        );
    }

    #[inline]
    fn create(
        &self,
        name: &str,
        file_type: FileType,
        mode: InodeMode,
    ) -> Result<Arc<dyn IndexNode>, crate::mm::allocation::MemoryAllocationError> {
        self.create_with_context(
            name,
            file_type,
            mode,
            &super::permission::InodeOpContext::legacy(),
        )
    }

    fn create_with_context(
        &self,
        name: &str,
        file_type: FileType,
        mode: InodeMode,
        caller: &super::permission::InodeOpContext,
    ) -> Result<Arc<dyn IndexNode>, crate::mm::allocation::MemoryAllocationError> {
        let mut context = self.op_context();
        context.requested_rwx = caller.requested_rwx;
        let _writer = self.ensure_mount_writable()?;
        let _children_guard = self.dentry.children_gate.lock();
        let inner_inode = self
            .dentry
            .inode
            .create_with_context(name, file_type, mode, &context)?;
        let _namespace_guard = self
            .mount_fs
            .super_block_state
            .dentry_namespace_lock
            .write();
        let parent = self.self_ref.upgrade().ok_or(SystemError::ENOENT)?;
        return Ok(MountFSInode::new_child(
            inner_inode,
            self.mount_fs.clone(),
            &parent,
            DName::from(name),
        )?);
    }

    fn mkdir_with_context(
        &self,
        name: &str,
        mode: InodeMode,
        caller: &super::permission::InodeOpContext,
    ) -> Result<Arc<dyn IndexNode>, crate::mm::allocation::MemoryAllocationError> {
        match self.find(name) {
            Ok(inode) if inode.metadata()?.file_type == FileType::Dir => Ok(inode),
            Ok(_) => Err(SystemError::EEXIST.into()),
            Err(SystemError::ENOENT) => self.create_with_context(name, FileType::Dir, mode, caller),
            Err(error) => Err(error.into()),
        }
    }

    fn create_and_open(
        &self,
        name: &str,
        mode: InodeMode,
        flags: &FileFlags,
    ) -> Result<PreopenedFile, crate::mm::allocation::MemoryAllocationError> {
        let _writer = self.ensure_mount_writable()?;
        let children_guard = self.dentry.children_gate.lock();
        let mut preopened = self.dentry.inode.create_and_open_with_context(
            name,
            mode,
            flags,
            &self.op_context(),
        )?;
        let wrapped = {
            let _namespace_guard = self
                .mount_fs
                .super_block_state
                .dentry_namespace_lock
                .write();
            self.self_ref
                .upgrade()
                .ok_or(SystemError::ENOENT)
                .and_then(|parent| {
                    MountFSInode::new_child(
                        preopened.inode(),
                        self.mount_fs.clone(),
                        &parent,
                        DName::from(name),
                    )
                })
        };
        drop(children_guard);
        preopened.replace_inode(wrapped?);
        preopened.set_writer(_writer);
        Ok(preopened)
    }

    fn tmpfile(
        &self,
        mode: InodeMode,
        flags: &FileFlags,
    ) -> Result<super::UnlinkedFile, SystemError> {
        self.tmpfile_with_context(mode, flags, &super::permission::InodeOpContext::legacy())
    }

    fn tmpfile_with_context(
        &self,
        mode: InodeMode,
        flags: &FileFlags,
        caller: &super::permission::InodeOpContext,
    ) -> Result<super::UnlinkedFile, SystemError> {
        let mut context = self.op_context();
        context.requested_rwx = caller.requested_rwx;
        let _writer = self.ensure_mount_writable()?;
        let parent = self.self_ref.upgrade().ok_or(SystemError::ENOENT)?;
        let mut unlinked = self
            .dentry
            .inode
            .tmpfile_with_context(mode, flags, &context)?;
        let wrapped = Self::new_tmpfile(unlinked.inode(), &parent)?;
        unlinked.replace_inode(wrapped);
        unlinked.set_mount_writer(_writer);
        Ok(unlinked)
    }

    fn link(
        &self,
        name: &str,
        other: &Arc<dyn IndexNode>,
    ) -> Result<(), crate::mm::allocation::MemoryAllocationError> {
        self.link_with_post_commit(name, other, || {})
    }

    fn symlink(
        &self,
        name: &str,
        target: &str,
    ) -> Result<Arc<dyn IndexNode>, crate::mm::allocation::MemoryAllocationError> {
        self.symlink_with_post_commit(name, target, || {})
    }

    /// @brief Delete a file/directory in the mounted filesystem
    #[inline]
    fn unlink(
        &self,
        name: &str,
    ) -> Result<LinkRemovalOutcome, crate::mm::allocation::MemoryAllocationError> {
        let context = DentryMutationContext::new();
        self.unlink_with_context_impl(name, &context, None)
    }

    fn unlink_with_context(
        &self,
        name: &str,
        context: &DentryMutationContext<'_>,
    ) -> Result<LinkRemovalOutcome, crate::mm::allocation::MemoryAllocationError> {
        self.unlink_with_context_impl(name, context, None)
    }

    #[inline]
    fn rmdir(&self, name: &str) -> Result<(), crate::mm::allocation::MemoryAllocationError> {
        let context = DentryMutationContext::new();
        self.rmdir_with_context_impl(name, &context, None)
    }

    fn rmdir_with_context(
        &self,
        name: &str,
        context: &DentryMutationContext<'_>,
    ) -> Result<(), crate::mm::allocation::MemoryAllocationError> {
        self.rmdir_with_context_impl(name, context, None)
    }

    #[inline]
    fn move_to(
        &self,
        old_name: &str,
        target: &Arc<dyn IndexNode>,
        new_name: &str,
        flags: RenameFlags,
    ) -> Result<RenameOutcome, crate::mm::allocation::MemoryAllocationError> {
        let context = DentryMutationContext::new();
        self.move_to_with_context_impl(
            old_name,
            target,
            new_name,
            flags,
            &context,
            RenameCommitHooks::default(),
        )
    }

    fn move_to_with_context(
        &self,
        old_name: &str,
        target: &Arc<dyn IndexNode>,
        new_name: &str,
        flags: RenameFlags,
        context: &DentryMutationContext<'_>,
    ) -> Result<RenameOutcome, crate::mm::allocation::MemoryAllocationError> {
        self.move_to_with_context_impl(
            old_name,
            target,
            new_name,
            flags,
            context,
            RenameCommitHooks::default(),
        )
    }

    fn check_access(
        &self,
        mask: crate::filesystem::vfs::permission::PermissionMask,
    ) -> Result<(), SystemError> {
        self.dentry.inode.check_access(mask)
    }

    fn find(&self, name: &str) -> Result<Arc<dyn IndexNode>, SystemError> {
        match name {
            // Looking up the current directory
            "" | "." => self
                .self_ref
                .upgrade()
                .map(|inode| inode.overlaid_inode() as Arc<dyn IndexNode>)
                .ok_or(SystemError::ENOENT),
            // Looking up the parent directory
            ".." => self.parent(),
            // Looking up within the current directory
            // Directly call the find method of the filesystem the current inode belongs to.
            // Since downward lookups may cross filesystem boundaries, we need to attempt inode replacement.
            _ => self.do_find(name).map(|inode| inode as Arc<dyn IndexNode>),
        }
    }

    fn cached_find(&self, name: &str) -> Result<Arc<dyn IndexNode>, SystemError> {
        match name {
            "" | "." => self
                .self_ref
                .upgrade()
                .map(|inode| inode.overlaid_inode() as Arc<dyn IndexNode>)
                .ok_or(SystemError::ENOENT),
            ".." => Err(SystemError::EAGAIN_OR_EWOULDBLOCK),
            _ => self
                .do_find_cached(name)
                .map(|inode| inode as Arc<dyn IndexNode>),
        }
    }

    fn find_no_automount(&self, name: &str) -> Result<Arc<dyn IndexNode>, SystemError> {
        match name {
            "" | "." | ".." => self.find(name),
            _ => self
                .do_find_with_policy(name, MountLookupPolicy::FollowNoAutomount, false)
                .map(|inode| inode as Arc<dyn IndexNode>),
        }
    }

    fn find_bytes(&self, name: &[u8]) -> Result<Arc<dyn IndexNode>, SystemError> {
        if let Ok(name) = core::str::from_utf8(name) {
            return self.find(name);
        }
        // Mount dentries are currently keyed by UTF-8 DName. Raw-name lookup is
        // still required for metadata/whiteout checks during getdents, so pass
        // byte-only names to the backing filesystem without inventing a lossy key.
        self.mount_fs
            .inner_filesystem
            .find_bytes_in_view(&self.dentry.inode, name)
    }

    fn directory_hints(&self) -> Result<Option<super::DirectoryHints>, SystemError> {
        self.dentry.inode.directory_hints()
    }

    fn resolve_directory_hint(
        &self,
        version: u64,
        hint: &super::DirectoryHint,
    ) -> Result<Option<(InodeId, u8)>, SystemError> {
        let _children = self.dentry.children_gate.lock();
        let _namespace = self.mount_fs.super_block_state.dentry_namespace_lock.read();
        self.dentry.inode.resolve_directory_hint(version, hint)
    }

    fn directory_entry_metadata(
        &self,
        name: &[u8],
    ) -> Result<(InodeId, super::FileType), SystemError> {
        let child = if let Ok(name) = core::str::from_utf8(name) {
            // Keep the normal directory/view lookup serialization, but do not
            // create an alias or wrapper merely to emit its inode and type.
            let _children = self.dentry.children_gate.lock();
            let _namespace = self.mount_fs.super_block_state.dentry_namespace_lock.read();
            self.mount_fs
                .inner_filesystem
                .find_in_view(&self.dentry.inode, name)?
        } else {
            self.mount_fs
                .inner_filesystem
                .find_bytes_in_view(&self.dentry.inode, name)?
        };
        // Use the opened directory's backing view, including when it or its
        // child is overmounted. Metadata remains live for each emitted entry.
        let metadata = child.metadata()?;
        Ok((child.reported_ino(&metadata), metadata.file_type))
    }

    #[inline]
    fn get_entry_name(&self, ino: InodeId) -> Result<alloc::string::String, SystemError> {
        return self.dentry.inode.get_entry_name(ino);
    }

    #[inline]
    fn get_entry_name_and_metadata(
        &self,
        ino: InodeId,
    ) -> Result<(alloc::string::String, super::Metadata), SystemError> {
        let (name, raw) = self.dentry.inode.get_entry_name_and_metadata(ino)?;
        Ok((name, self.project_ownership(raw)))
    }

    #[inline]
    fn ioctl(
        &self,
        cmd: u32,
        data: usize,
        private_data: MutexGuard<FilePrivateData>,
    ) -> Result<usize, crate::mm::allocation::MemoryAllocationError> {
        return self.dentry.inode.ioctl(cmd, data, private_data);
    }

    #[inline]
    fn list(&self) -> Result<alloc::vec::Vec<alloc::string::String>, SystemError> {
        return self
            .mount_fs
            .inner_filesystem
            .list_in_view(&self.dentry.inode);
    }

    #[inline]
    fn list_entries(
        &self,
        file: Option<&File>,
    ) -> Result<Option<Vec<DirectoryEntry>>, SystemError> {
        self.mount_fs
            .inner_filesystem
            .list_entries_in_view(&self.dentry.inode, file)
    }

    fn mount(
        &self,
        fs: Arc<dyn FileSystem>,
        mount_flags: MountFlags,
    ) -> Result<Arc<MountFS>, SystemError> {
        if let Some(existing) = fs.clone().downcast_arc::<MountFS>() {
            return self.mount_subtree_with_state(
                existing.inner_filesystem(),
                existing.root_inner_inode(),
                mount_flags,
                Some(existing.super_block_state()),
                Some(&existing),
            );
        }
        let root_inner_inode = fs.root_inode();
        self.mount_subtree(fs, root_inner_inode, mount_flags)
    }

    fn mount_from(&self, from: Arc<dyn IndexNode>) -> Result<Arc<MountFS>, SystemError> {
        let metadata = self.metadata()?;
        if from.metadata()?.file_type != FileType::Dir || metadata.file_type != FileType::Dir {
            return Err(SystemError::ENOTDIR);
        }
        if self.is_mountpoint_root()? {
            return Err(SystemError::EBUSY);
        }

        // Corresponds to Linux do_move_mount → attach_recursive_mnt(MNT_TREE_MOVE):
        // unhash_mnt (detach) then attach directly to the new location, without clearing mnt_ns or notifying the filesystem.
        //
        // Reuse the core topology move logic of MS_MOVE (detach + attach + mount_list subtree path rewrite)
        // to avoid maintaining two separate move implementations. This path is only used for system initialization
        // migration of proc/dev/sys, where the target parent mount is private and the moved mount has no child mounts,
        // so propagation is not needed.
        let from_mfs = from
            .fs()
            .downcast_arc::<MountFS>()
            .ok_or(SystemError::EINVAL)?;

        let target_mountpoint = self.self_ref.upgrade().unwrap();
        let mntns = ProcessManager::current_mntns();
        mntns.move_mount(&from_mfs, &target_mountpoint)?;

        return Ok(from_mfs);
    }

    fn umount(&self) -> Result<Arc<MountFS>, SystemError> {
        if !self.is_mountpoint_root()? {
            return Err(SystemError::EINVAL);
        }
        return self.mount_fs.umount();
    }

    fn absolute_path(&self) -> Result<String, SystemError> {
        self.do_absolute_path()
    }

    #[inline]
    fn mknod(
        &self,
        filename: &str,
        mode: InodeMode,
        dev_t: DeviceNumber,
    ) -> Result<Arc<dyn IndexNode>, crate::mm::allocation::MemoryAllocationError> {
        self.mknod_with_context(
            filename,
            mode,
            dev_t,
            &super::permission::InodeOpContext::legacy(),
        )
    }

    fn mknod_with_context(
        &self,
        filename: &str,
        mode: InodeMode,
        dev_t: DeviceNumber,
        caller: &super::permission::InodeOpContext,
    ) -> Result<Arc<dyn IndexNode>, crate::mm::allocation::MemoryAllocationError> {
        let mut context = self.op_context();
        context.requested_rwx = caller.requested_rwx;
        let _writer = self.ensure_mount_writable()?;
        let _children_guard = self.dentry.children_gate.lock();
        let inner_inode = self
            .dentry
            .inode
            .mknod_with_context(filename, mode, dev_t, &context)?;
        let _namespace_guard = self
            .mount_fs
            .super_block_state
            .dentry_namespace_lock
            .write();
        let parent = self.self_ref.upgrade().ok_or(SystemError::ENOENT)?;
        return Ok(MountFSInode::new_child(
            inner_inode,
            self.mount_fs.clone(),
            &parent,
            DName::from(filename),
        )?);
    }

    #[inline]
    fn is_magic_link(&self) -> bool {
        self.dentry.inode.is_magic_link()
    }

    fn supports_posix_acl(&self) -> bool {
        !self.op_context().is_idmapped() && self.dentry.inode.supports_posix_acl()
    }

    fn access_acl(&self) -> Result<Option<Arc<super::PosixAcl>>, SystemError> {
        let Some(acl) = self.dentry.inode.access_acl()? else {
            return Ok(None);
        };
        let Some(idmap) = self.mount_fs.idmap() else {
            return Ok(Some(acl));
        };
        let projected =
            acl.in_mount_view(&idmap, self.mount_fs.super_block_state.owner_user_ns())?;
        Ok(Some(Arc::new(projected)))
    }

    fn check_dac_permission(
        &self,
        metadata: &super::Metadata,
        mask: super::permission::PermissionMask,
        _context: Option<&crate::filesystem::vfs::permission::InodeOpContext>,
    ) -> Result<(), SystemError> {
        let context = self.mount_fs.idmap().map(|_| self.op_context());
        self.dentry
            .inode
            .check_dac_permission(metadata, mask, context.as_ref())
    }

    fn check_symlink_access(&self) -> Result<(), SystemError> {
        self.dentry.inode.check_symlink_access()
    }

    #[inline]
    fn special_node(&self) -> Option<super::SpecialNodeData> {
        match self.dentry.inode.special_node() {
            // proc namespace magic links use a self-reference. Preserve the
            // resolved struct-path projection by returning this mount wrapper,
            // not the raw procfs inode. References to any other inode (notably
            // /proc/<pid>/fd/<n>) must remain the original target.
            Some(super::SpecialNodeData::Reference(target))
                if Arc::ptr_eq(&target, &self.dentry.inode) =>
            {
                self.self_ref
                    .upgrade()
                    .map(|inode| super::SpecialNodeData::Reference(inode as Arc<dyn IndexNode>))
            }
            Some(super::SpecialNodeData::MountProjectedReference { target, dname }) => {
                if target.clone().downcast_arc::<MountFSInode>().is_some() {
                    return Some(super::SpecialNodeData::Reference(target));
                }

                let target_fs = target.fs();
                let inner_fs = self.mount_fs.inner_filesystem();
                if !Arc::ptr_eq(&target_fs, &inner_fs) {
                    debug_assert!(
                        false,
                        "mount-projected magic-link target changed filesystem"
                    );
                    return None;
                }

                Self::new_anonymous(target, dname, self.mount_fs.clone())
                    .ok()
                    .map(|inode| super::SpecialNodeData::Reference(inode as Arc<dyn IndexNode>))
            }
            other => other,
        }
    }

    /// If not supported, fall back to getting the filename from the parent directory.
    /// # Performance
    /// DName should be introduced wherever possible;
    /// by default, performance is very poor!
    fn dname(&self) -> Result<DName, SystemError> {
        let visible = self.visible_mountpoint()?;
        if let Some(name) = visible.dentry.state.lock().name.clone() {
            return Ok(name);
        }
        visible.dentry.inode.dname()
    }

    fn parent(&self) -> Result<Arc<dyn IndexNode>, SystemError> {
        return self.do_parent().map(|inode| inode as Arc<dyn IndexNode>);
    }

    fn mmap_backing_inode(&self) -> Result<Option<Arc<dyn IndexNode>>, SystemError> {
        self.dentry.inode.mmap_backing_inode()
    }

    fn page_cache(&self) -> Option<Arc<PageCache>> {
        self.dentry.inode.page_cache()
    }

    fn as_pollable_inode(&self) -> Result<&dyn PollableInode, SystemError> {
        self.dentry.inode.as_pollable_inode()
    }

    fn read_sync(&self, offset: usize, buf: &mut [u8]) -> Result<usize, SystemError> {
        self.dentry.inode.read_sync(offset, buf)
    }

    fn write_sync(&self, offset: usize, buf: &[u8]) -> Result<usize, SystemError> {
        let _writer = self.ensure_io_writable()?;
        self.dentry.inode.write_sync(offset, buf)
    }

    fn getxattr(&self, name: &[u8], buf: &mut [u8]) -> Result<usize, SystemError> {
        let context = self.op_context();
        if context.is_idmapped() && super::posix_acl::is_acl(name) {
            return Err(SystemError::EOPNOTSUPP_OR_ENOTSUP);
        }
        if name == filecaps::NAME {
            return filecaps::get(self.dentry.inode.as_ref(), &context, buf);
        }
        self.dentry.inode.getxattr(name, buf)
    }

    fn listxattr(&self, buf: &mut [u8]) -> Result<usize, SystemError> {
        self.dentry.inode.listxattr(buf)
    }

    fn mutate_xattr(
        &self,
        name: &[u8],
        mutation: super::XattrMutation<'_>,
        check: Option<&super::XattrWriteCheck<'_>>,
    ) -> Result<usize, crate::mm::allocation::MemoryAllocationError> {
        use super::XattrMutation;

        let _writer = self.ensure_mount_writable()?;
        let context = self.op_context();
        if context.is_idmapped() && super::posix_acl::is_acl(name) {
            return Err(SystemError::EOPNOTSUPP_OR_ENOTSUP.into());
        }

        let inode = &self.dentry.inode;
        let check_mounted = |raw: &super::Metadata| {
            if let Some(check) = check {
                check(&context.view_metadata(raw))?;
            }
            if name == filecaps::NAME {
                filecaps::check_setfcap(&context, raw)?;
            }
            Ok(())
        };
        let check = if check.is_some() || name == filecaps::NAME {
            Some(&check_mounted as &super::XattrWriteCheck<'_>)
        } else {
            None
        };
        if let XattrMutation::Set(value, flags) = mutation {
            if name == filecaps::NAME {
                let value = filecaps::for_storage(&context, &inode.metadata()?, value)?;
                return inode.mutate_xattr(name, XattrMutation::Set(value.bytes(), flags), check);
            }
        }
        inode.mutate_xattr(name, mutation, check)
    }

    fn remove_security_privileges(
        &self,
    ) -> Result<(), crate::mm::allocation::MemoryAllocationError> {
        let _writer = self.ensure_mount_writable()?;
        self.dentry.inode.remove_security_privileges()
    }
}

impl FileSystem for MountFS {
    fn mount_owner_user_ns(&self) -> Option<Arc<UserNamespace>> {
        Some(self.super_block_state.owner_user_ns().clone())
    }
    fn with_sync_writeback(
        &self,
        run: &mut dyn FnMut() -> Result<(), SystemError>,
    ) -> Result<(), SystemError> {
        self.inner_filesystem.with_sync_writeback(run)
    }

    fn page_cache_writeback_domain(
        &self,
    ) -> Option<&Arc<crate::filesystem::page_cache::PageCacheWritebackDomain>> {
        self.inner_filesystem.page_cache_writeback_domain()
    }

    fn supports_reliable_flush(&self) -> bool {
        self.inner_filesystem.supports_reliable_flush()
    }

    fn support_readahead(&self) -> bool {
        self.inner_filesystem.support_readahead()
    }

    fn fault_before_map_pages(&self) -> bool {
        self.inner_filesystem.fault_before_map_pages()
    }
    fn root_inode(&self) -> Arc<dyn IndexNode> {
        // A mounted filesystem's root inode is always its own mount root wrapper.
        // Returning the parent mount's root breaks mount-root checks such as pivot_root(2).
        self.mountpoint_root_inode()
    }

    fn info(&self) -> super::FsInfo {
        return self.inner_filesystem.info();
    }

    /// @brief This function is used for dynamic casting.
    /// The simplest implementation for concrete filesystems is to return self directly.
    fn as_any_ref(&self) -> &dyn Any {
        self
    }

    fn name(&self) -> &str {
        self.inner_filesystem.name()
    }
    fn super_block(&self) -> SuperBlock {
        let mut sb = self.inner_filesystem.super_block();
        sb.flags = self.combined_flags().bits() as u64;
        sb
    }

    fn statfs(&self, inode: &Arc<dyn IndexNode>) -> Result<SuperBlock, SystemError> {
        let inner_inode = inode
            .as_any_ref()
            .downcast_ref::<MountFSInode>()
            .map(|mnt| mnt.dentry.inode.clone())
            .unwrap_or_else(|| inode.clone());
        let mut sb = self.inner_filesystem.statfs(&inner_inode)?;
        sb.flags = self.combined_flags().bits() as u64;
        Ok(sb)
    }

    fn permission_policy(&self) -> crate::filesystem::vfs::FsPermissionPolicy {
        self.inner_filesystem.permission_policy()
    }

    unsafe fn fault(&self, pfm: &mut PageFaultMessage) -> VmFaultReason {
        self.inner_filesystem.fault(pfm)
    }

    unsafe fn page_mkwrite(&self, pfm: &mut PageFaultMessage) -> VmFaultReason {
        if self.is_readonly() {
            return VmFaultReason::VM_FAULT_SIGBUS;
        }
        self.inner_filesystem.page_mkwrite(pfm)
    }

    fn mprotect(&self, old_vm_flags: VmFlags, new_vm_flags: VmFlags) -> Result<(), SystemError> {
        self.inner_filesystem.mprotect(old_vm_flags, new_vm_flags)
    }

    fn vma_open(
        &self,
        file: &Arc<super::file::File>,
        region: VirtRegion,
        vm_flags: VmFlags,
    ) -> VmaOpenRollback {
        self.inner_filesystem.vma_open(file, region, vm_flags)
    }

    fn vma_close(&self, file: &Arc<super::file::File>, region: VirtRegion, vm_flags: VmFlags) {
        self.inner_filesystem.vma_close(file, region, vm_flags)
    }

    unsafe fn map_pages(
        &self,
        pfm: &mut PageFaultMessage,
        start_pgoff: usize,
        end_pgoff: usize,
    ) -> VmFaultReason {
        self.inner_filesystem.map_pages(pfm, start_pgoff, end_pgoff)
    }

    fn periodic_writeback(&self) -> Result<(), super::WritebackError> {
        self.inner_filesystem.periodic_writeback()
    }

    fn sync_fs(&self, wait: bool) -> Result<(), super::WritebackError> {
        self.inner_filesystem.sync_fs(wait)
    }
}

/// Determine whether the given inode is the root inode of its mounted filesystem.
/// Determine whether the given inode is the root inode of its mounted filesystem.
///
/// ## Arguments
///
/// - `inode`: inode to test. Non-`MountFSInode` values are treated as not being
///   a mount root.
///
/// ## Returns
///
/// - `true`: `inode` is a `MountFSInode` whose inner inode is the root inode of
///   its `MountFS`.
/// - `false`: `inode` is not a mount root, is not a `MountFSInode`, or metadata
///   lookup failed.
pub fn is_mountpoint_root(inode: &Arc<dyn IndexNode>) -> bool {
    let mnt_inode = inode.clone().downcast_arc::<MountFSInode>();
    if let Some(mnt) = mnt_inode {
        return mnt.is_mountpoint_root().unwrap_or(false);
    }

    return false;
}

/// # do_mount_mkdir — Create a directory at the specified mount point and mount a filesystem
///
/// Creates `mount_point` with mode `0755`, rejects it if it is already an
/// existing mount point, and mounts `fs` there with the supplied mount flags.
///
/// ## Arguments
///
/// - `fs`: filesystem instance to mount.
/// - `mount_point`: path of the directory to create and use as mount point.
/// - `mount_flags`: per-mount flags for the new mount.
///
/// ## Returns
///
/// - `Ok(Arc<MountFS>)`: returns the newly mounted `MountFS`.
/// - `Err(SystemError)`: On mount failure, returns a system error.
pub fn do_mount_mkdir(
    fs: Arc<dyn FileSystem>,
    mount_point: &str,
    mount_flags: MountFlags,
) -> Result<Arc<MountFS>, SystemError> {
    let inode = do_mkdir_at(
        AtFlags::AT_FDCWD.bits(),
        mount_point,
        InodeMode::from_bits_truncate(0o755),
    )?;
    if let Some(mount_inode) = inode.clone().downcast_arc::<MountFSInode>() {
        if mount_inode.is_mountpoint_root()? && mount_inode.mount_fs().self_mountpoint().is_some() {
            return Err(SystemError::EBUSY);
        }
    }
    return inode.mount(fs, mount_flags);
}
