mod dax;
mod direct_read;

use crate::cgroup::memory::io::MemoryIoSource;
use crate::cgroup::memory::{object::ObjectAccount, MemoryAccount};
use crate::filesystem::vfs::lookup_names::LookupNames;
use crate::mm::allocation::MemoryAllocationError;
use crate::{
    arch::{CurrentTimeArch, MMArch},
    driver::base::device::device_number::{DeviceNumber, Major},
    exception::workqueue::Work,
    filesystem::{
        page_cache::{
            schedule_pagecache_writeback, AsyncPageCacheBackend, PageCache, PageCacheBackend,
            PageCacheDirtyCertificate, PageCacheExpectedDirtyTransition, PageCacheRangeResult,
            PageCacheReadBatchCompletion, PageCacheReadBatchRequest,
            PageCacheWritebackAdmissionOrder, PageCacheWritebackBindResult,
            PageCacheWritebackCancellationContext, PageCacheWritebackCompletion,
            PageCacheWritebackDescriptor, PageCacheWritebackDispatchOutcome,
            PageCacheWritebackFailure, PageCacheWritebackProgress,
            PageCacheWritebackProgressOutcome, PageCacheWritebackProtocol,
            PageCacheWritebackSnapshotPhase, PageCacheWritebackSubmission,
            PageCacheWritebackSubmitResult,
        },
        vfs::{
            self, syscall::RenameFlags, utils::DName, vcore::generate_inode_id, FilePrivateData,
            IndexNode, InodeFlags, InodeId, InodeMode, InodeRetentionState,
            LinkMutationCoordinator, SetMetadataMask, SpecialNodeData, XattrFlags,
        },
    },
    ipc::pipe::LockedPipeInode,
    libs::{
        casting::DowncastArc,
        mutex::{Mutex, MutexGuard},
        rbtree::{PreparedNode, PreparedNodeStorage, RBTree},
        rwsem::{RwSem, RwSemReadGuard, RwSemWriteGuard},
        spinlock::SpinLock,
        wait_queue::WaitQueue,
    },
    mm::{fault::FaultRetryWait, page::Page, ucontext::LockedVMA, MemoryManagementArch},
    process::{ProcessManager, RawPid},
    time::{PosixTimeSpec, TimeArch},
};
use alloc::{
    boxed::Box,
    collections::BTreeMap,
    format,
    string::String,
    sync::{Arc, Weak},
    vec::Vec,
};
use core::{
    fmt::Debug,
    sync::atomic::{AtomicBool, AtomicU64, Ordering},
};
use kdepends::another_ext4::{self, FileType};
use num::ToPrimitive;
use system_error::SystemError;

use super::filesystem::Ext4FileSystem;
use super::gendisk::SubmittedExt4Read;
use super::journal::Ext4JournalCompletion;

const WHITEOUT_DEV: DeviceNumber = DeviceNumber::new(Major::UNNAMED_MAJOR, 0);

bitflags! {
    /// Inode 脏状态标志位，对应 Linux `inode->i_state` 中的 `I_DIRTY_*` 位。
    pub(super) struct InodeDirtyState: u32 {
        /// 文件大小变更未刷盘，对应 I_DIRTY_SYNC (1 << 0)
        const SIZE_DIRTY    = 1 << 0;
        /// mtime 变更未刷盘，对应 I_DIRTY_DATASYNC (1 << 1)
        const MTIME_DIRTY   = 1 << 1;
        /// atime 变更未刷盘。读路径仅更新缓存，由 inode writeback 持久化。
        const ATIME_DIRTY   = 1 << 2;
        /// 该 inode 已在文件系统 dirty_inodes 队列中。
        const QUEUED        = 1 << 3;
        /// 该 inode 正在执行元数据写回。
        const WRITEBACK     = 1 << 4;
        /// ctime 变更未刷盘。它与 mtime 使用独立版本，避免同秒 ABA。
        const CTIME_DIRTY   = 1 << 5;
        /// 需要持久化的缓存元数据集合。
        const PERSISTENT_DIRTY = Self::SIZE_DIRTY.bits()
            | Self::MTIME_DIRTY.bits()
            | Self::ATIME_DIRTY.bits()
            | Self::CTIME_DIRTY.bits();
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum Ext4InodeLifecycleState {
    Live,
    Freeing,
    Retired,
    Poisoned(SystemError),
}

#[derive(Debug)]
struct Ext4InodeLifecycleInner {
    state: Ext4InodeLifecycleState,
    owners: OperationOwners,
}

impl Ext4InodeLifecycleInner {
    fn check_access(&self, owner: impl FnOnce() -> RawPid) -> Result<(), SystemError> {
        match self.state.clone() {
            Ext4InodeLifecycleState::Live => Ok(()),
            Ext4InodeLifecycleState::Freeing if self.owners.contains(owner()) => Ok(()),
            Ext4InodeLifecycleState::Freeing => Err(SystemError::EBUSY),
            Ext4InodeLifecycleState::Retired => Err(SystemError::ESTALE),
            Ext4InodeLifecycleState::Poisoned(error) => Err(error),
        }
    }

    /// Only the task that entered Freeing waits for operations to drain.
    /// Waiters for a state change are notified separately by set_state.
    fn finish_operation(&mut self, owner: RawPid) -> bool {
        self.owners.leave(owner);
        self.owners.is_empty() && matches!(self.state, Ext4InodeLifecycleState::Freeing)
    }
}

// Each operation guard pins the lifecycle and contributes one level to
// its owner's depth. Quiescence only depends on the last owner leaving.
#[derive(Debug)]
enum OperationOwners {
    Empty,
    One(RawPid, usize),
    Many(RBTree<RawPid, usize>),
}

impl OperationOwners {
    fn is_empty(&self) -> bool {
        matches!(self, Self::Empty)
    }

    fn contains(&self, owner: RawPid) -> bool {
        match self {
            Self::Empty => false,
            Self::One(pid, _) => *pid == owner,
            Self::Many(tree) => tree.contains_key(&owner),
        }
    }

    fn enter(&mut self, owner: RawPid) -> Result<(), SystemError> {
        let prepare =
            |pid, depth| PreparedNode::try_new(pid, depth).map_err(|_| SystemError::ENOMEM);
        let depth = match self {
            Self::Empty => {
                *self = Self::One(owner, 1);
                return Ok(());
            }
            Self::One(pid, depth) if *pid == owner => depth,
            Self::One(pid, depth) => {
                // Prepare both nodes before publishing the transition.
                let first = prepare(*pid, *depth)?;
                let second = prepare(owner, 1)?;
                let mut tree = RBTree::new();
                tree.insert_prepared(first);
                tree.insert_prepared(second);
                *self = Self::Many(tree);
                return Ok(());
            }
            Self::Many(tree) => match tree.get_mut(&owner) {
                Some(depth) => depth,
                None => {
                    tree.insert_prepared(prepare(owner, 1)?);
                    return Ok(());
                }
            },
        };
        *depth = depth.checked_add(1).ok_or(SystemError::EOVERFLOW)?;
        Ok(())
    }

    fn leave(&mut self, owner: RawPid) {
        match self {
            Self::Empty => unreachable!("missing ext4 operation owner"),
            Self::One(pid, depth) => {
                debug_assert_eq!(*pid, owner);
                *depth -= 1;
                if *depth == 0 {
                    *self = Self::Empty;
                }
            }
            Self::Many(tree) => {
                let depth = tree.get_mut(&owner).expect("missing ext4 operation owner");
                *depth -= 1;
                if *depth == 0 {
                    tree.remove(&owner);
                    // Avoid repeated promotion when operations overlap.
                    if tree.is_empty() {
                        *self = Self::Empty;
                    }
                }
            }
        }
    }
}

#[derive(Debug)]
pub(super) struct Ext4InodeLifecycle {
    inner: SpinLock<Ext4InodeLifecycleInner>,
    link_mutation: Mutex<()>,
    wait_queue: WaitQueue,
}

impl Ext4InodeLifecycle {
    pub(super) fn new() -> Arc<Self> {
        Arc::new(Self {
            inner: SpinLock::new(Ext4InodeLifecycleInner {
                state: Ext4InodeLifecycleState::Live,
                owners: OperationOwners::Empty,
            }),
            link_mutation: Mutex::new(()),
            wait_queue: WaitQueue::default(),
        })
    }

    pub(super) fn state(&self) -> Ext4InodeLifecycleState {
        self.inner.lock().state.clone()
    }

    /// Serializes link-count mutations for all aliases of this canonical inode.
    pub(super) fn lock_link_mutation(&self) -> MutexGuard<'_, ()> {
        self.link_mutation.lock()
    }

    /// Check a cache entry at this instant. Callers accessing inode data
    /// must still hold an operation guard for the duration of that access.
    pub(super) fn validate(&self, cache_only: bool) -> Result<(), SystemError> {
        let inner = if cache_only {
            self.inner
                .try_lock()
                .map_err(|_| SystemError::EAGAIN_OR_EWOULDBLOCK)?
        } else {
            self.inner.lock()
        };
        inner.check_access(|| ProcessManager::current_pcb().raw_pid())
    }

    pub(super) fn begin_operation(self: &Arc<Self>) -> Result<Ext4InodeOperation, SystemError> {
        let mut inner = self.inner.lock();
        self.begin_operation_locked(&mut inner)
    }

    pub(super) fn try_begin_operation(self: &Arc<Self>) -> Result<Ext4InodeOperation, SystemError> {
        let mut inner = self
            .inner
            .try_lock()
            .map_err(|_| SystemError::EAGAIN_OR_EWOULDBLOCK)?;
        self.begin_operation_locked(&mut inner)
    }

    fn begin_operation_locked(
        self: &Arc<Self>,
        inner: &mut Ext4InodeLifecycleInner,
    ) -> Result<Ext4InodeOperation, SystemError> {
        let owner = ProcessManager::current_pcb().raw_pid();
        inner.check_access(|| owner)?;
        inner.owners.enter(owner)?;
        Ok(Ext4InodeOperation {
            lifecycle: self.clone(),
            owner,
        })
    }

    pub(super) fn begin_freeing(&self) -> Result<(), SystemError> {
        let mut inner = self.inner.lock();
        match inner.state.clone() {
            Ext4InodeLifecycleState::Live => {
                inner.state = Ext4InodeLifecycleState::Freeing;
                Ok(())
            }
            Ext4InodeLifecycleState::Freeing => Err(SystemError::EBUSY),
            Ext4InodeLifecycleState::Retired => Err(SystemError::ESTALE),
            Ext4InodeLifecycleState::Poisoned(error) => Err(error),
        }
    }

    /// Called after begin_freeing succeeds and before publishing the tombstone.
    pub(super) fn wait_for_quiescent(&self) {
        self.wait_queue.wait_until(|| {
            let inner = self.inner.lock();
            debug_assert!(matches!(inner.state, Ext4InodeLifecycleState::Freeing));
            inner.owners.is_empty().then_some(())
        });
    }

    pub(super) fn wait_while_freeing(&self) -> Ext4InodeLifecycleState {
        self.wait_queue.wait_until(|| {
            let state = self.inner.lock().state.clone();
            (state != Ext4InodeLifecycleState::Freeing).then_some(state)
        })
    }

    pub(super) fn set_state(&self, state: Ext4InodeLifecycleState) {
        self.inner.lock().state = state;
        self.wait_queue.wake_all();
    }
}

#[must_use]
#[derive(Debug)]
pub(super) struct Ext4InodeOperation {
    lifecycle: Arc<Ext4InodeLifecycle>,
    owner: RawPid,
}

#[derive(Debug, Default)]
struct Ext4MappingIoState {
    active_reads: usize,
    mutation_closed: bool,
}

/// Pins extent mappings from planning until every submitted read BIO retires.
///
/// Mapping mutators close the domain while holding `io_lock`, then wait here
/// before changing or freeing extents. Read completion never needs `io_lock`,
/// so this ordering cannot form a lock cycle.
#[derive(Debug)]
pub(super) struct Ext4MappingIoDomain {
    state: Mutex<Ext4MappingIoState>,
    wait_queue: WaitQueue,
}

impl Ext4MappingIoDomain {
    pub(super) fn new() -> Arc<Self> {
        Arc::new(Self {
            state: Mutex::new(Ext4MappingIoState::default()),
            wait_queue: WaitQueue::default(),
        })
    }

    fn begin_read(self: &Arc<Self>) -> Result<Ext4MappingReadPermit, SystemError> {
        let mut state = self.state.lock();
        if state.mutation_closed {
            return Err(SystemError::EBUSY);
        }
        state.active_reads = state
            .active_reads
            .checked_add(1)
            .ok_or(SystemError::EOVERFLOW)?;
        Ok(Ext4MappingReadPermit {
            domain: self.clone(),
        })
    }

    fn close_for_mutation(&self) -> Ext4MappingMutationGuard<'_> {
        {
            let mut state = self.state.lock();
            debug_assert!(!state.mutation_closed);
            state.mutation_closed = true;
        }
        self.wait_queue
            .wait_until(|| (self.state.lock().active_reads == 0).then_some(()));
        Ext4MappingMutationGuard { domain: self }
    }
}

struct Ext4MappingReadPermit {
    domain: Arc<Ext4MappingIoDomain>,
}

impl Drop for Ext4MappingReadPermit {
    fn drop(&mut self) {
        let wake = {
            let mut state = self.domain.state.lock();
            debug_assert!(state.active_reads > 0);
            state.active_reads = state.active_reads.saturating_sub(1);
            state.active_reads == 0
        };
        if wake {
            self.domain.wait_queue.wake_all();
        }
    }
}

struct Ext4MappingMutationGuard<'a> {
    domain: &'a Ext4MappingIoDomain,
}

impl Drop for Ext4MappingMutationGuard<'_> {
    fn drop(&mut self) {
        self.domain.state.lock().mutation_closed = false;
        self.domain.wait_queue.wake_all();
    }
}

/// Keeps the ext4 mmap write-preparation critical section alive until the
/// generic page-cache layer has made the page writable and dirty.
pub(super) struct Ext4MmapWriteGuard<'a> {
    _operation: Ext4InodeOperation,
    _size_guard: RwSemReadGuard<'a, ()>,
    pub(super) file_size: usize,
}

#[derive(Debug)]
struct Ext4MmapWriteRetryWait {
    inode: Arc<LockedExt4Inode>,
    vma: Weak<LockedVMA>,
}

impl FaultRetryWait for Ext4MmapWriteRetryWait {
    fn wait(&self) -> Result<(), MemoryAllocationError> {
        let Some(_file) = self.vma.upgrade().and_then(|vma| vma.lock().vm_file()) else {
            return Ok(());
        };
        self.inode
            .wait_for_mmap_write()
            .map_err(MemoryAllocationError::System)
    }
}

// The retry may sleep without the MM lock. References to the old VMA and
// page identify the work but do not pin the page-cache slot against truncation.
#[derive(Debug)]
pub(super) struct Ext4MmapWritePreparation {
    inode: Arc<LockedExt4Inode>,
    vma: Weak<LockedVMA>,
    page: Weak<Page>,
    index: usize,
    result: SpinLock<Option<Result<(), SystemError>>>,
}

impl Ext4MmapWritePreparation {
    fn check_result(&self) -> Result<(), SystemError> {
        let mut result = self.result.lock();
        if matches!(result.as_ref(), Some(Ok(()))) {
            return Ok(());
        }
        // The outer fault loop can recover from ENOMEM and try again. Do not
        // replay a failed preparation after recovery.
        result.take().ok_or(SystemError::EAGAIN_OR_EWOULDBLOCK)?
    }

    pub(super) fn matches(
        &self,
        inode: &LockedExt4Inode,
        vma: &Arc<LockedVMA>,
        index: usize,
        page: &Arc<Page>,
    ) -> bool {
        core::ptr::eq(self.inode.as_ref(), inode)
            && self.index == index
            && self.vma.ptr_eq(&Arc::downgrade(vma))
            && self.page.ptr_eq(&Arc::downgrade(page))
            && self.result.lock().is_some()
    }
}

impl FaultRetryWait for Ext4MmapWritePreparation {
    fn wait(&self) -> Result<(), MemoryAllocationError> {
        // Keep the backing File alive while preparation waits, without
        // retaining a VMA lock or a page-cache pin from the old mapping.
        let Some(_file) = self.vma.upgrade().and_then(|vma| vma.lock().vm_file()) else {
            return Ok(());
        };
        if let Some(page) = self.page.upgrade() {
            let result = self.inode.prepare_mmap_write_backing(self.index, &page);
            // Even a terminal error belongs to the old mapping. Pass it to
            // the next fault so changed permissions or VMAs are checked first.
            *self.result.lock() = match result {
                Ok(false) => None,
                Ok(true) => Some(Ok(())),
                Err(error) => Some(Err(error)),
            };
        }
        Ok(())
    }

    fn has_completion(&self) -> bool {
        self.result.lock().is_some()
    }
}

pub(super) enum Ext4InlineMmapWrite {
    Ready,
    Eager,
    Retry(Arc<dyn FaultRetryWait>),
}

#[derive(Debug)]
enum Ext4InlineMmapWait {
    Metadata {
        fs: Arc<Ext4FileSystem>,
        inode_num: u32,
    },
    Page {
        fs: Arc<Ext4FileSystem>,
        inode: Arc<LockedExt4Inode>,
        cache: Arc<PageCache>,
        index: usize,
        page: Arc<Page>,
    },
}

impl Ext4InlineMmapWait {
    fn into_retry(self) -> Result<Ext4InlineMmapWrite, SystemError> {
        let wait = Arc::try_new(self).map_err(|_| SystemError::ENOMEM)?;
        Ok(Ext4InlineMmapWrite::Retry(wait))
    }
}

impl FaultRetryWait for Ext4InlineMmapWait {
    fn wait(&self) -> Result<(), MemoryAllocationError> {
        match self {
            Self::Metadata { fs, inode_num } => {
                fs.retry_metadata_contention(|| fs.fs.wait_nojournal_inline_admission(*inode_num))
            }
            Self::Page {
                fs,
                inode,
                cache,
                index,
                page,
            } => {
                fs.wait_mmap_admission_locks();
                drop(inode.inner.lock());
                cache.manager().wait_mkwrite_admission(*index, page)
            }
        }
        .map_err(MemoryAllocationError::System)
    }
}

pub(super) struct ProductionDelallocAdmissionGuard<'a> {
    inode: &'a LockedExt4Inode,
}

/// Owns every inode-local object that must outlive the queue-empty
/// linearization point.  The admission guard prevents a new first entry from
/// being published until the detached reservation/pool generation has been
/// fully consumed.
#[must_use]
struct EmptyDelallocCleanup<'a> {
    _admission: ProductionDelallocAdmissionGuard<'a>,
    inode_num: u32,
    pool: Option<another_ext4::DelallocExtentNodePool>,
    owner: Option<Ext4InodeOperation>,
    registered: bool,
}

impl Drop for ProductionDelallocAdmissionGuard<'_> {
    fn drop(&mut self) {
        let _io = self.inode.io_lock.lock();
        let mut guard = self.inode.inner.lock();
        debug_assert!(guard.delalloc.production.admission_closed != 0);
        guard.delalloc.production.admission_closed =
            guard.delalloc.production.admission_closed.saturating_sub(1);
    }
}

impl Drop for Ext4InodeOperation {
    fn drop(&mut self) {
        let should_wake = self.lifecycle.inner.lock().finish_operation(self.owner);
        if should_wake {
            self.lifecycle.wait_queue.wake_all();
        }
    }
}

type PrivateData<'a> = crate::libs::mutex::MutexGuard<'a, vfs::FilePrivateData>;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct Ext4InodeTimes {
    pub(super) atime: u32,
    pub(super) mtime: u32,
    pub(super) ctime: u32,
}

impl From<&another_ext4::FileAttr> for Ext4InodeTimes {
    fn from(attr: &another_ext4::FileAttr) -> Self {
        Self {
            atime: attr.atime,
            mtime: attr.mtime,
            ctime: attr.ctime,
        }
    }
}

struct Ext4FrozenMetadata {
    fs: Arc<Ext4FileSystem>,
    inode_num: u32,
    dirty: InodeDirtyState,
    cached_size: Option<u64>,
    cached_times: Ext4InodeTimes,
    atime_version: u64,
    mtime_version: u64,
    ctime_version: u64,
}

impl Ext4FrozenMetadata {
    fn capture(inode: &Ext4Inode, dirty: InodeDirtyState) -> Self {
        Self {
            fs: inode.concret_fs(),
            inode_num: inode.inner_inode_num,
            dirty,
            cached_size: inode.cached_file_size,
            cached_times: inode.cached_times,
            atime_version: inode.cached_atime_version,
            mtime_version: inode.cached_mtime_version,
            ctime_version: inode.cached_ctime_version,
        }
    }

    fn pending_times(&self, inode: &Ext4Inode) -> another_ext4::InodeTimeUpdate {
        another_ext4::InodeTimeUpdate {
            atime: (self.dirty.contains(InodeDirtyState::ATIME_DIRTY)
                && inode.durable_atime_version < self.atime_version)
                .then_some(self.cached_times.atime),
            mtime: (self.dirty.contains(InodeDirtyState::MTIME_DIRTY)
                && inode.durable_mtime_version < self.mtime_version)
                .then_some(self.cached_times.mtime),
            ctime: (self.dirty.contains(InodeDirtyState::CTIME_DIRTY)
                && inode.durable_ctime_version < self.ctime_version)
                .then_some(self.cached_times.ctime),
        }
    }

    // The caller retains metadata_commit_lock across submission and this
    // acknowledgement. Cached timestamps can advance during that submission.
    fn confirm_times(&self, inode: &mut Ext4Inode, times: another_ext4::InodeTimeUpdate) {
        if times.atime.is_some() {
            inode.durable_atime_version = inode.durable_atime_version.max(self.atime_version);
            if inode.cached_atime_version == self.atime_version {
                inode.dirty_state.remove(InodeDirtyState::ATIME_DIRTY);
            }
        }
        if times.mtime.is_some() {
            inode.durable_mtime_version = inode.durable_mtime_version.max(self.mtime_version);
            if inode.cached_mtime_version == self.mtime_version {
                inode.dirty_state.remove(InodeDirtyState::MTIME_DIRTY);
            }
        }
        if times.ctime.is_some() {
            inode.durable_ctime_version = inode.durable_ctime_version.max(self.ctime_version);
            if inode.cached_ctime_version == self.ctime_version {
                inode.dirty_state.remove(InodeDirtyState::CTIME_DIRTY);
            }
        }
    }
}

/// Inode-local state for production delayed-allocation writeback.
#[derive(Debug, Default)]
struct DelallocInodeState {
    production: ProductionDelallocState,
}

#[derive(Debug)]
struct ProductionDelallocState {
    entries: RBTree<usize, ProductionDelallocEntry>,
    next_sequence: u64,
    next_claim_incarnation: u64,
    admission_closed: usize,
    queue_operation: Option<Ext4InodeOperation>,
}

impl Default for ProductionDelallocState {
    fn default() -> Self {
        Self {
            entries: RBTree::new(),
            next_sequence: 1,
            next_claim_incarnation: 0,
            admission_closed: 0,
            queue_operation: None,
        }
    }
}

#[derive(Debug)]
struct ProductionDelallocEntry {
    sequence: u64,
    state: ProductionDelallocEntryState,
}

#[derive(Debug)]
enum ProductionDelallocEntryState {
    Prepared(ProductionDelallocPending),
    Ready(ProductionDelallocPending),
    Claimed {
        claim_incarnation: u64,
        certificate: PageCacheDirtyCertificate,
        durable_eof: u64,
    },
}

#[derive(Debug)]
enum ProductionDelallocReservation {
    Append(another_ext4::DelallocAppendBlockReservation),
    Inline(another_ext4::NojournalInlineReservation),
    /// The partial EOF block is already initialized and owns no allocation lease.
    MappedTail,
}

impl ProductionDelallocReservation {
    fn cancel(
        &mut self,
        fs: &Ext4FileSystem,
        pool: Option<&mut another_ext4::DelallocExtentNodePool>,
    ) -> Result<(), another_ext4::Ext4Error> {
        match self {
            Self::Append(reservation) => {
                let error = || another_ext4::Ext4Error::new(another_ext4::ErrCode::EIO);
                let authority = fs.delalloc_mapper_authority.as_ref().ok_or_else(error)?;
                fs.fs.cancel_projected_delalloc_append_block_authorized(
                    authority,
                    reservation,
                    pool.ok_or_else(error)?,
                )
            }
            Self::Inline(reservation) => fs.fs.cancel_nojournal_inline_block(reservation),
            Self::MappedTail => Ok(()),
        }
    }

    fn terminalize(&mut self, fs: &Ext4FileSystem) -> Result<(), SystemError> {
        match self {
            Self::Append(reservation) => {
                let authority = fs
                    .delalloc_mapper_authority
                    .as_ref()
                    .ok_or(SystemError::EIO)?;
                fs.fs
                    .terminalize_delalloc_append_block_authorized_after_fail_stop(
                        authority,
                        reservation,
                    )?;
            }
            Self::Inline(reservation) => fs.fs.cancel_nojournal_inline_block(reservation)?,
            Self::MappedTail => {}
        }
        Ok(())
    }
}

#[derive(Debug)]
struct ProductionDelallocPending {
    reservation: ProductionDelallocReservation,
    certificate: Option<PageCacheDirtyCertificate>,
    offset: usize,
    durable_eof: u64,
    /// An inline growth edge from the prior visible EOF to durable_eof.
    inline_growth_from: Option<u64>,
    mtime: u32,
    ctime: u32,
    mtime_version: u64,
    ctime_version: u64,
}

impl ProductionDelallocPending {
    fn accepts_ready_certificate(&self, certificate: PageCacheDirtyCertificate) -> bool {
        self.certificate.is_some_and(|previous| {
            certificate == previous
                || (matches!(
                    self.reservation,
                    ProductionDelallocReservation::Inline(_)
                        | ProductionDelallocReservation::MappedTail
                ) && certificate.succeeds(previous))
        })
    }
}

impl ProductionDelallocState {
    fn has_inline_growth(&self) -> bool {
        self.entries.values().any(|entry| match &entry.state {
            ProductionDelallocEntryState::Prepared(pending)
            | ProductionDelallocEntryState::Ready(pending) => pending.inline_growth_from.is_some(),
            // A claimed prefix owns its original pending entries out of line.
            // All new publishers already wait if the head is claimed.
            ProductionDelallocEntryState::Claimed { .. } => false,
        })
    }

    fn head(&self) -> Option<(&usize, &ProductionDelallocEntry)> {
        self.entries.get_first()
    }

    fn head_is_claimed(&self) -> bool {
        self.head().is_some_and(|(_, entry)| {
            matches!(entry.state, ProductionDelallocEntryState::Claimed { .. })
        })
    }

    fn ready_prefix_end(&self, first_offset: usize, max_entries: usize) -> Option<usize> {
        if max_entries == 0
            || self
                .head()
                .is_none_or(|(&head_offset, _)| head_offset != first_offset)
        {
            return None;
        }
        let mut expected = first_offset;
        let mut last = None;
        let mut count = 0usize;
        for (&offset, entry) in self.entries.range_from(&first_offset) {
            if offset != expected || !matches!(entry.state, ProductionDelallocEntryState::Ready(_))
            {
                break;
            }
            last = Some(offset);
            count += 1;
            if count == max_entries {
                break;
            }
            expected = expected.checked_add(MMArch::PAGE_SIZE)?;
        }
        last
    }
}

type DelallocProgressCallback = Arc<dyn Fn(PageCacheWritebackProgressOutcome) + Send + Sync>;

enum Ext4DelallocProgressError {
    Terminal(PageCacheWritebackProgressOutcome),
    Retryable {
        sequence: u64,
        outcome: PageCacheWritebackProgressOutcome,
    },
}

pub(super) struct Ext4DelallocProgress {
    sequence: AtomicU64,
    demand: AtomicBool,
    work_scheduled: AtomicBool,
    last_error: Mutex<Option<Ext4DelallocProgressError>>,
    wait_queue: WaitQueue,
    callbacks: Mutex<Vec<DelallocProgressCallback>>,
}

impl Debug for Ext4DelallocProgress {
    fn fmt(&self, formatter: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        formatter.write_str("Ext4DelallocProgress(..)")
    }
}

impl Ext4DelallocProgress {
    pub(super) fn new() -> Arc<Self> {
        Arc::new(Self {
            sequence: AtomicU64::new(1),
            demand: AtomicBool::new(false),
            work_scheduled: AtomicBool::new(false),
            last_error: Mutex::new(None),
            wait_queue: WaitQueue::default(),
            callbacks: Mutex::new(Vec::new()),
        })
    }

    fn ticket(
        self: &Arc<Self>,
        inode: Weak<LockedExt4Inode>,
        page_cache: Weak<PageCache>,
    ) -> Arc<Ext4DelallocProgressTicket> {
        Arc::new(Ext4DelallocProgressTicket {
            progress: self.clone(),
            inode,
            page_cache,
            observed: self.sequence.load(Ordering::Acquire),
        })
    }

    fn publish(&self, outcome: PageCacheWritebackProgressOutcome) {
        self.publish_outcome(outcome, false);
    }

    fn publish_outcome(&self, outcome: PageCacheWritebackProgressOutcome, retryable: bool) {
        let callbacks = self.advance_outcome(&outcome, retryable, None);
        self.notify_outcome(outcome, callbacks);
    }

    fn advance_outcome(
        &self,
        outcome: &PageCacheWritebackProgressOutcome,
        retryable: bool,
        expected_sequence: Option<u64>,
    ) -> Option<Vec<DelallocProgressCallback>> {
        let mut callbacks = self.callbacks.lock();
        let mut last_error = self.last_error.lock();
        let current = self.sequence.load(Ordering::Acquire);
        if expected_sequence.is_some_and(|expected| current != expected) {
            return None;
        }
        let sequence = current.wrapping_add(1);
        if matches!(
            outcome,
            PageCacheWritebackProgressOutcome::Retryable(_)
                | PageCacheWritebackProgressOutcome::Failed(_)
                | PageCacheWritebackProgressOutcome::FailedRecorded(_)
        ) {
            if !retryable {
                *last_error = Some(Ext4DelallocProgressError::Terminal(outcome.clone()));
            } else if !matches!(*last_error, Some(Ext4DelallocProgressError::Terminal(_))) {
                *last_error = Some(Ext4DelallocProgressError::Retryable {
                    sequence,
                    outcome: outcome.clone(),
                });
            }
        }
        self.sequence.store(sequence, Ordering::Release);
        Some(core::mem::take(&mut *callbacks))
    }

    fn notify_outcome(
        &self,
        outcome: PageCacheWritebackProgressOutcome,
        callbacks: Option<Vec<DelallocProgressCallback>>,
    ) {
        if let Some(callbacks) = callbacks {
            self.wait_queue.wake_all();
            for callback in callbacks {
                callback(outcome.clone());
            }
        }
    }

    fn schedule_if_demanded_admitted(
        progress: &Arc<Self>,
        inode: &Weak<LockedExt4Inode>,
        domain_io: crate::filesystem::page_cache::PageCacheDomainIoPermit,
    ) {
        if !progress.demand.load(Ordering::Acquire)
            || progress
                .work_scheduled
                .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
                .is_err()
        {
            return;
        }

        let Some(inode) = inode.upgrade() else {
            progress.work_scheduled.store(false, Ordering::Release);
            progress.publish(PageCacheWritebackProgressOutcome::Cancelled);
            return;
        };
        let executor = match domain_io.writeback_executor() {
            Ok(executor) => executor,
            Err(error) => {
                progress.work_scheduled.store(false, Ordering::Release);
                progress.publish(PageCacheWritebackProgressOutcome::Failed(error));
                return;
            }
        };
        let progress = progress.clone();
        let inode_weak = Arc::downgrade(&inode);
        let work_state = Mutex::new(Some((inode, domain_io)));
        let work = Work::new(move || {
            let Some((inode, domain_io)) = work_state.lock().take() else {
                return;
            };
            // This producer is an admitted filesystem-I/O lineage. Keep the
            // permit through state publication, callback execution, and the
            // lost-wakeup handoff below; a dormant callback never owns it.
            // Consume only the demand observed by this invocation. A
            // concurrent arm() sets it again and is handed off below.
            progress.demand.store(false, Ordering::Release);
            let head = {
                let guard = inode.inner.lock();
                guard.delalloc.production.head().map(|(_, head)| {
                    let page_cache = guard.page_cache.clone();
                    match &head.state {
                        ProductionDelallocEntryState::Ready(pending) => {
                            let first_page = pending.offset / MMArch::PAGE_SIZE;
                            let last_page = guard
                                .delalloc
                                .production
                                .ready_prefix_end(pending.offset, usize::MAX)
                                .unwrap_or(pending.offset)
                                / MMArch::PAGE_SIZE;
                            Ext4DelallocProducerAction::Dispatch(page_cache, first_page, last_page)
                        }
                        ProductionDelallocEntryState::Prepared(_)
                        | ProductionDelallocEntryState::Claimed { .. } => {
                            Ext4DelallocProducerAction::Passive
                        }
                    }
                })
            };
            let observed = progress.sequence.load(Ordering::Acquire);
            let outcome = match head {
                Some(Ext4DelallocProducerAction::Dispatch(
                    Some(page_cache),
                    first_page,
                    last_page,
                )) => Ext4DelallocProducerRunOutcome::Dispatch(
                    page_cache
                        .manager()
                        .dispatch_writeback_dependency_once(first_page, last_page, &domain_io),
                ),
                Some(Ext4DelallocProducerAction::Dispatch(None, _, _)) | None => {
                    Ext4DelallocProducerRunOutcome::Cancelled
                }
                Some(Ext4DelallocProducerAction::Passive) => {
                    Ext4DelallocProducerRunOutcome::Passive
                }
            };

            // A completed batch carries its error provenance through dispatch.
            // An inline completion may already have notified these waiters.
            let failure = match &outcome {
                Ext4DelallocProducerRunOutcome::Dispatch(Err(error)) => Some((error, false)),
                Ext4DelallocProducerRunOutcome::Dispatch(Ok(
                    PageCacheWritebackDispatchOutcome::FailedRecorded(error),
                )) => Some((error, true)),
                _ => None,
            }
            .map(|(error, recorded)| {
                let fs = inode.inner.lock().concret_fs();
                let nojournal = !fs.fs.uses_journal();
                let no_memory = *error == SystemError::ENOMEM;
                let retryable = (nojournal || no_memory) && !fs.fs.metadata_mutations_terminal();
                let failure = if recorded {
                    PageCacheWritebackProgressOutcome::FailedRecorded(error.clone())
                } else if retryable && no_memory {
                    PageCacheWritebackProgressOutcome::Retryable(error.clone())
                } else {
                    PageCacheWritebackProgressOutcome::Failed(error.clone())
                };
                let expected = (retryable || (nojournal && recorded)).then_some(observed);
                let callbacks = progress.advance_outcome(&failure, retryable, expected);
                (failure, callbacks, retryable)
            });

            if matches!(
                &outcome,
                Ext4DelallocProducerRunOutcome::Dispatch(Ok(
                    PageCacheWritebackDispatchOutcome::Deferred
                ))
            ) {
                progress.demand.store(true, Ordering::Release);
            }
            progress.work_scheduled.store(false, Ordering::Release);
            // Lost-wakeup handoff: arm-before-clear leaves demand set and this
            // side schedules it; arm-after-clear wins the CAS on its own.
            if matches!(
                &outcome,
                Ext4DelallocProducerRunOutcome::Dispatch(Ok(
                    PageCacheWritebackDispatchOutcome::Progress
                        | PageCacheWritebackDispatchOutcome::Deferred
                )) | Ext4DelallocProducerRunOutcome::Passive
            ) || failure.as_ref().is_some_and(|(_, _, retryable)| *retryable)
            {
                Self::schedule_if_demanded_admitted(&progress, &inode_weak, domain_io.derive());
            }

            match outcome {
                Ext4DelallocProducerRunOutcome::Dispatch(Ok(
                    PageCacheWritebackDispatchOutcome::Progress,
                )) => {
                    // The successful delayed submission publishes the exact
                    // queue transition itself.
                }
                Ext4DelallocProducerRunOutcome::Dispatch(Ok(
                    PageCacheWritebackDispatchOutcome::Deferred,
                )) => {}
                Ext4DelallocProducerRunOutcome::Dispatch(Ok(
                    PageCacheWritebackDispatchOutcome::Idle,
                ))
                | Ext4DelallocProducerRunOutcome::Cancelled => {
                    // Truncate/unlink or a racing consumer removed the head.
                    // This is cancellation/revalidation, not a sticky I/O
                    // failure.
                    progress.publish(PageCacheWritebackProgressOutcome::Cancelled);
                }
                Ext4DelallocProducerRunOutcome::Dispatch(
                    Err(_) | Ok(PageCacheWritebackDispatchOutcome::FailedRecorded(_)),
                ) => {
                    if let Some((failure, callbacks, _)) = failure {
                        progress.notify_outcome(failure, callbacks);
                    }
                }
                Ext4DelallocProducerRunOutcome::Passive => {}
            }
        });
        schedule_pagecache_writeback(&executor, work);
    }
}

enum Ext4DelallocProducerAction {
    Dispatch(Option<Arc<PageCache>>, usize, usize),
    Passive,
}

enum Ext4DelallocProducerRunOutcome {
    Dispatch(Result<PageCacheWritebackDispatchOutcome, SystemError>),
    Passive,
    Cancelled,
}

struct Ext4DelallocProgressTicket {
    progress: Arc<Ext4DelallocProgress>,
    inode: Weak<LockedExt4Inode>,
    page_cache: Weak<PageCache>,
    observed: u64,
}

impl Debug for Ext4DelallocProgressTicket {
    fn fmt(&self, formatter: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        formatter.write_str("Ext4DelallocProgressTicket(..)")
    }
}

impl Ext4DelallocProgressTicket {
    fn outcome_if_changed(&self) -> Option<PageCacheWritebackProgressOutcome> {
        let last_error = self.progress.last_error.lock();
        match last_error.as_ref() {
            Some(Ext4DelallocProgressError::Terminal(outcome)) => {
                return Some(outcome.clone());
            }
            Some(Ext4DelallocProgressError::Retryable { sequence, outcome })
                if (*sequence).wrapping_sub(self.observed) as i64 > 0 =>
            {
                return Some(outcome.clone());
            }
            _ => {}
        }
        (self.progress.sequence.load(Ordering::Acquire) != self.observed)
            .then_some(PageCacheWritebackProgressOutcome::Progress)
    }

    fn wait_for_progress_interruptible(
        &self,
    ) -> Result<PageCacheWritebackProgressOutcome, SystemError> {
        let current = ProcessManager::current_pcb();
        if current.has_pending_signal_fast() && current.has_pending_not_masked_signal() {
            return Err(SystemError::ERESTARTSYS);
        }
        self.progress
            .wait_queue
            .wait_until_interruptible(|| self.outcome_if_changed())
    }
}

impl PageCacheWritebackProgress for Ext4DelallocProgressTicket {
    fn arm(&self) {
        self.progress.demand.store(true, Ordering::Release);
        let Some(page_cache) = self.page_cache.upgrade() else {
            self.progress
                .publish(PageCacheWritebackProgressOutcome::Cancelled);
            return;
        };
        match page_cache.try_acquire_domain_io_classified() {
            Ok(Some(permit)) => Ext4DelallocProgress::schedule_if_demanded_admitted(
                &self.progress,
                &self.inode,
                permit,
            ),
            Ok(None) => self
                .progress
                .publish(PageCacheWritebackProgressOutcome::Cancelled),
            Err(crate::filesystem::page_cache::PageCacheDomainIoAdmissionError::Closed) => self
                .progress
                .publish(PageCacheWritebackProgressOutcome::Cancelled),
            Err(crate::filesystem::page_cache::PageCacheDomainIoAdmissionError::Unavailable(
                error,
            )) => self
                .progress
                .publish(PageCacheWritebackProgressOutcome::Failed(error)),
        }
    }

    fn wait_for_progress(&self) -> PageCacheWritebackProgressOutcome {
        self.progress
            .wait_queue
            .wait_until(|| self.outcome_if_changed())
    }

    fn register_retry(&self, retry: DelallocProgressCallback) {
        let mut callbacks = self.progress.callbacks.lock();
        if let Some(outcome) = self.outcome_if_changed() {
            drop(callbacks);
            retry(outcome);
        } else {
            callbacks.push(retry);
        }
    }
}

// Keep a single short name inline. A stream of distinct misses must not
// allocate an unbounded set of negative entries in a long-lived directory.
#[derive(Default)]
struct DirectoryMiss {
    version: u64,
    len: u8,
    name: [u8; 23],
}

impl DirectoryMiss {
    fn matches(&self, version: u64, name: &str) -> bool {
        self.len != 0
            && self.version == version
            && &self.name[..self.len as usize] == name.as_bytes()
    }

    fn remember(&mut self, version: u64, name: &str) {
        // write_namespace saturates. Never publish a reusable version at the limit.
        if version == u64::MAX
            || name.len() > self.name.len()
            || matches!(name, "" | "." | "..")
            || name.as_bytes().iter().any(|b| matches!(*b, 0 | b'/'))
        {
            return;
        }
        self.name[..name.len()].copy_from_slice(name.as_bytes());
        self.len = name.len() as u8;
        self.version = version;
    }
}

pub struct Ext4Inode {
    // 对应another_ext4里面的inode号，用于在ext4文件系统中查找相应的inode
    pub(super) inner_inode_num: u32,
    pub(super) fs_ptr: Weak<super::filesystem::Ext4FileSystem>,
    pub(super) page_cache: Option<Arc<PageCache>>,
    pub(super) children: BTreeMap<DName, Arc<LockedExt4Inode>>,
    lookup_names: Option<Arc<LookupNames>>,
    last_miss: DirectoryMiss,
    pub(super) dname: DName,

    // 对应vfs的inode id，用于标识系统中唯一的inode
    pub(super) vfs_inode_id: InodeId,

    // 指向父级IndexNode的Weak指针
    pub(super) parent: Weak<LockedExt4Inode>,

    // 指向自身的Weak指针，用于获取Arc<Self>
    pub(super) self_ref: Weak<LockedExt4Inode>,

    // 特殊节点数据（用于 FIFO 的 pipe inode）
    pub(super) special_node: Option<SpecialNodeData>,

    /// 缓存的文件大小，避免频繁调用 getattr/setattr。
    /// None 表示未初始化（第一次写时从磁盘读取并缓存）。
    pub(super) cached_file_size: Option<u64>,
    /// Outer None means the canonical inode has not loaded its access ACL.
    cached_access_acl: Option<Option<Arc<vfs::posix_acl::PosixAcl>>>,
    cached_default_acl: Option<Option<Arc<vfs::posix_acl::PosixAcl>>>,
    /// Linux inode-style authoritative in-memory timestamps. They are loaded
    /// before the canonical inode is published; atime/mtime writeback is lazy.
    pub(super) cached_times: Ext4InodeTimes,
    /// Monotonic sequence for atime cache mutations. Disk commits compare the
    /// sequence, not only the value, so A->B->A updates cannot be lost.
    pub(super) cached_atime_version: u64,
    /// Monotonic sequence for mtime cache mutations; mmap write preparation
    /// updates mtime after releasing io_lock, so setters/writeback use this
    /// sequence to avoid same-second ABA and lost dirty state.
    pub(super) cached_mtime_version: u64,
    /// Monotonic sequence for ctime cache mutations.
    pub(super) cached_ctime_version: u64,
    /// Highest timestamp versions known to have crossed the lower metadata
    /// commit boundary. Frozen fsync snapshots compare against these
    /// frontiers, never against a newer merely-cached value.
    pub(super) durable_atime_version: u64,
    pub(super) durable_mtime_version: u64,
    pub(super) durable_ctime_version: u64,
    /// Production delayed-allocation reservation and writeback queue.
    delalloc: DelallocInodeState,
    /// 脏状态标志位，对应 Linux `inode->i_state & I_DIRTY_*`。
    pub(super) dirty_state: InodeDirtyState,
}

#[derive(Debug)]
pub struct LockedExt4Inode {
    /// Fixed before publication; read-only mounts cannot change this policy.
    pub(super) dax_enabled: bool,
    pub(super) inner: Mutex<Ext4Inode>,
    /// Written under inner on clean-to-dirty transitions; scanned without taking inner.
    pub(super) dirtied_at_ns: AtomicU64,
    pub(super) io_lock: Mutex<()>,
    pub(super) mapping_io: Arc<Ext4MappingIoDomain>,
    /// Orders timestamp publication by VFS version across delayed mapper
    /// transactions and frozen fsync metadata commits.
    pub(super) metadata_commit_lock: Mutex<()>,
    pub(super) size_lock: RwSem<()>,
    /// Serializes a truncate's complete lower-size/PageCache cleanup window
    /// against writers which may extend cached EOF.
    pub(super) size_change_lock: RwSem<()>,
    /// Only a definitive ENODATA under size_change_lock can set this.
    /// Concurrent writers share the read side, xattr setters take it exclusively.
    pub(super) write_capability_absent: AtomicBool,
    pub(super) namespace_lock: RwSem<u64>,
    pub(super) link_mutation_coordinator: LinkMutationCoordinator,
    pub(super) lifecycle: Arc<Ext4InodeLifecycle>,
    pub(super) retention: InodeRetentionState,
    pub(super) pending_reclaim: SpinLock<Option<another_ext4::InodeReclaimHandle>>,
    pub(super) pending_removal_token: SpinLock<Option<vfs::mount::writer::PendingRemovalGuard>>,
    /// Equivalent to Linux I_LINKABLE for a never-published O_TMPFILE inode.
    pub(super) tmpfile_linkable: AtomicBool,
    pub(super) eviction_scheduled: SpinLock<bool>,
    pub(super) retention_callback_self: Weak<LockedExt4Inode>,
    pub(super) eviction_filesystem: SpinLock<Weak<Ext4FileSystem>>,
    pub(super) delalloc_progress: Arc<Ext4DelallocProgress>,
    pub(super) delalloc_pool: Mutex<Option<another_ext4::DelallocExtentNodePool>>,
}

#[derive(Debug)]
struct Ext4PageCacheBackend {
    inode: Weak<LockedExt4Inode>,
}

/// Native ext4 reads do not require delayed-allocation write authority.
/// Keep a read-only mount's write contract separate from the token backend.
#[derive(Debug)]
struct Ext4ReadOnlyPageCacheBackend(Ext4PageCacheBackend);

impl PageCacheBackend for Ext4ReadOnlyPageCacheBackend {
    fn read_batch_pages(&self) -> usize {
        self.0.read_batch_pages()
    }

    fn read_window_limit(&self, start: usize, pages: usize) -> Result<usize, SystemError> {
        self.0.read_window_limit(start, pages)
    }

    fn submit_read_batch(
        self: Arc<Self>,
        request: PageCacheReadBatchRequest,
        completion: PageCacheReadBatchCompletion,
    ) {
        self.0.submit_read_batch_inner(request, completion);
    }

    fn read_page(&self, index: usize, buf: &mut [u8]) -> Result<usize, SystemError> {
        self.0.read_page(index, buf)
    }

    fn npages(&self) -> usize {
        self.0.npages()
    }

    fn write_page(&self, _index: usize, _buf: &[u8]) -> Result<usize, SystemError> {
        Err(SystemError::EROFS)
    }
}

struct Ext4SubmittedReadSegment {
    first_slot: usize,
    page_count: usize,
    last_page_valid_bytes: usize,
    request: SubmittedExt4Read,
    payload: Vec<u8>,
}

enum Ext4PreparedReadSegment {
    Zero {
        first_slot: usize,
        page_count: usize,
        last_page_valid_bytes: usize,
    },
    Mapped {
        first_slot: usize,
        page_count: usize,
        last_page_valid_bytes: usize,
        physical_start: u64,
        payload: Vec<u8>,
    },
}

/// Reconciles the PageCache-visible EOF with ext4's durable inode EOF for one
/// stable read window. Delayed allocation may place the visible EOF ahead of
/// the durable EOF; the lower plan cannot expose that suffix, so absent cache
/// pages and the durable EOF page tail are read as zero.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct Ext4ReadWindowCoverage {
    durable_pages: usize,
    durable_last_page_valid_bytes: usize,
    visible_last_page_valid_bytes: usize,
}

impl Ext4ReadWindowCoverage {
    fn new(
        page_count: usize,
        visible_valid_bytes: usize,
        durable_valid_bytes: usize,
    ) -> Result<Self, SystemError> {
        let capacity = page_count
            .checked_mul(MMArch::PAGE_SIZE)
            .ok_or(SystemError::EOVERFLOW)?;
        if page_count == 0
            || visible_valid_bytes == 0
            || visible_valid_bytes > capacity
            || durable_valid_bytes > visible_valid_bytes
        {
            return Err(SystemError::EIO);
        }
        Ok(Self {
            durable_pages: durable_valid_bytes.div_ceil(MMArch::PAGE_SIZE),
            durable_last_page_valid_bytes: Self::last_page_valid_bytes(durable_valid_bytes),
            visible_last_page_valid_bytes: Self::last_page_valid_bytes(visible_valid_bytes),
        })
    }

    fn last_page_valid_bytes(valid_bytes: usize) -> usize {
        match valid_bytes % MMArch::PAGE_SIZE {
            0 => MMArch::PAGE_SIZE,
            tail => tail,
        }
    }

    fn lower_segment_last_valid_bytes(&self, segment_end: usize) -> usize {
        if segment_end == self.durable_pages {
            self.durable_last_page_valid_bytes
        } else {
            MMArch::PAGE_SIZE
        }
    }

    fn zero_extension(&self, page_count: usize) -> Option<(usize, usize, usize)> {
        let count = page_count.checked_sub(self.durable_pages)?;
        (count > 0).then_some((
            self.durable_pages,
            count,
            self.visible_last_page_valid_bytes,
        ))
    }
}

struct Ext4ReadWorkerState {
    submitted: Vec<Ext4SubmittedReadSegment>,
    inode: Arc<LockedExt4Inode>,
    operation: Ext4InodeOperation,
    fs: Arc<Ext4FileSystem>,
    completion: PageCacheReadBatchCompletion,
    mapping_read: Ext4MappingReadPermit,
}

impl Ext4ReadWorkerState {
    fn complete(self) {
        let Self {
            submitted,
            inode: _inode,
            operation: _operation,
            fs: _fs,
            completion,
            mapping_read,
        } = self;
        for mut segment in submitted {
            let result = segment.request.wait_read_into(&mut segment.payload);
            match result {
                Ok(()) => {
                    let _ = completion.complete_data(
                        segment.first_slot,
                        segment.page_count,
                        &segment.payload,
                        segment.last_page_valid_bytes,
                    );
                }
                Err(error) => {
                    let _ =
                        completion.complete_error(segment.first_slot, segment.page_count, error);
                }
            }
        }
        drop(mapping_read);
    }
}

impl Ext4PageCacheBackend {
    fn new(inode: Weak<LockedExt4Inode>) -> Self {
        Self { inode }
    }

    fn submit_read_batch_inner(
        &self,
        request: PageCacheReadBatchRequest,
        completion: PageCacheReadBatchCompletion,
    ) {
        // Build the queued owner before submitting any BIO. After the device
        // accepts a request, completion and mapping-exclusion lifetime must no
        // longer depend on another allocation succeeding.
        let work_state = Arc::new(Mutex::new(None::<Ext4ReadWorkerState>));
        let worker_state = work_state.clone();
        let work = Work::new(move || {
            let Some(state) = worker_state.lock().take() else {
                return;
            };
            state.complete();
        });
        let mut completion = Some(completion);
        let result = (|| -> Result<Ext4ReadWorkerState, SystemError> {
            let inode = self.inode()?;
            let operation = inode.begin_operation()?;
            let _size = inode.size_lock.read();
            let _io = inode.io_lock.lock();
            let mapping_read = inode.mapping_io.begin_read()?;
            let (fs, inode_num, file_size) = {
                let guard = inode.inner.lock();
                (
                    guard.concret_fs(),
                    guard.inner_inode_num,
                    guard.cached_file_size.ok_or(SystemError::EIO)? as usize,
                )
            };
            let offset = request
                .start_index
                .checked_mul(MMArch::PAGE_SIZE)
                .ok_or(SystemError::EOVERFLOW)?;
            let capacity = request
                .page_count
                .checked_mul(MMArch::PAGE_SIZE)
                .ok_or(SystemError::EOVERFLOW)?;
            let stable_valid = file_size.saturating_sub(offset).min(capacity);
            if stable_valid != request.valid_bytes {
                return Err(SystemError::EIO);
            }
            let plan = fs.retry_metadata_read_contention(|| {
                fs.fs.plan_read(
                    inode_num,
                    offset,
                    capacity,
                    request.page_count.min(16) as u32,
                )
            })?;
            let coverage = Ext4ReadWindowCoverage::new(
                request.page_count,
                request.valid_bytes,
                plan.valid_bytes,
            )?;
            let zero_extension = coverage.zero_extension(request.page_count);

            // Finish every fallible allocation before the first BIO is
            // submitted. Once a device owns a request, no later ENOMEM may
            // drop its lifetime permit before retirement.
            let mut prepared = Vec::new();
            let prepared_capacity = plan
                .segments
                .len()
                .checked_add(usize::from(zero_extension.is_some()))
                .ok_or(SystemError::EOVERFLOW)?;
            prepared
                .try_reserve_exact(prepared_capacity)
                .map_err(|_| SystemError::ENOMEM)?;
            let mut next_lower_slot = 0usize;
            for segment in plan.segments {
                let logical_start = segment.logical_start() as usize;
                let first_byte = logical_start
                    .checked_mul(another_ext4::BLOCK_SIZE)
                    .ok_or(SystemError::EOVERFLOW)?;
                let first_slot =
                    first_byte.checked_sub(offset).ok_or(SystemError::EIO)? / MMArch::PAGE_SIZE;
                let page_count = segment.block_count() as usize;
                if first_slot != next_lower_slot || page_count == 0 {
                    return Err(SystemError::EIO);
                }
                let segment_end = first_slot
                    .checked_add(page_count)
                    .ok_or(SystemError::EOVERFLOW)?;
                if segment_end > coverage.durable_pages {
                    return Err(SystemError::EIO);
                }
                next_lower_slot = segment_end;
                let last_valid = coverage.lower_segment_last_valid_bytes(segment_end);
                match segment {
                    another_ext4::ReadSegment::Zero { .. } => {
                        prepared.push(Ext4PreparedReadSegment::Zero {
                            first_slot,
                            page_count,
                            last_page_valid_bytes: last_valid,
                        });
                    }
                    another_ext4::ReadSegment::Mapped { physical_start, .. } => {
                        let payload_len = page_count
                            .checked_mul(MMArch::PAGE_SIZE)
                            .ok_or(SystemError::EOVERFLOW)?;
                        let mut payload = Vec::new();
                        payload
                            .try_reserve_exact(payload_len)
                            .map_err(|_| SystemError::ENOMEM)?;
                        payload.resize(payload_len, 0);
                        prepared.push(Ext4PreparedReadSegment::Mapped {
                            first_slot,
                            page_count,
                            last_page_valid_bytes: last_valid,
                            physical_start,
                            payload,
                        });
                    }
                }
            }
            if next_lower_slot != coverage.durable_pages {
                return Err(SystemError::EIO);
            }
            if let Some((first_slot, page_count, last_page_valid_bytes)) = zero_extension {
                prepared.push(Ext4PreparedReadSegment::Zero {
                    first_slot,
                    page_count,
                    last_page_valid_bytes,
                });
            }

            let mut submitted = Vec::new();
            submitted
                .try_reserve_exact(prepared.len())
                .map_err(|_| SystemError::ENOMEM)?;
            for segment in prepared {
                match segment {
                    Ext4PreparedReadSegment::Zero {
                        first_slot,
                        page_count,
                        last_page_valid_bytes,
                    } => {
                        let _ = completion
                            .as_ref()
                            .expect("completion owner")
                            .complete_zero(first_slot, page_count, last_page_valid_bytes);
                    }
                    Ext4PreparedReadSegment::Mapped {
                        first_slot,
                        page_count,
                        last_page_valid_bytes,
                        physical_start,
                        payload,
                    } => match fs.gendisk.submit_ext4_read(physical_start, page_count) {
                        Ok(submission) => submitted.push(Ext4SubmittedReadSegment {
                            first_slot,
                            page_count,
                            last_page_valid_bytes,
                            request: submission,
                            payload,
                        }),
                        Err(error) => {
                            let _ = completion
                                .as_ref()
                                .expect("completion owner")
                                .complete_error(first_slot, page_count, error);
                        }
                    },
                }
            }
            drop(_io);
            drop(_size);
            Ok(Ext4ReadWorkerState {
                submitted,
                inode,
                operation,
                fs,
                completion: completion.take().expect("completion transfers to worker"),
                mapping_read,
            })
        })();

        let state = match result {
            Ok(state) => state,
            Err(error) => {
                let completion = completion.take().expect("failed preparation retains owner");
                let unfinished = completion.unfinished();
                if unfinished > 0 {
                    let _ = completion.complete_error(0, request.page_count, error);
                }
                return;
            }
        };
        // Synchronous devices may have retired every BIO before returning.
        // Avoid making a fault wait for a worker just to publish those results.
        // A terminal result cannot become pending again; failed requests still
        // pass through the same error/length validation as queued completion.
        if state
            .submitted
            .iter()
            .all(|segment| segment.request.is_terminal())
        {
            state.complete();
        } else {
            *work_state.lock() = Some(state);
            crate::filesystem::page_cache::schedule_read_completion(work);
        }
    }

    fn inode(&self) -> Result<Arc<LockedExt4Inode>, SystemError> {
        self.inode.upgrade().ok_or(SystemError::ESTALE)
    }
}

struct Ext4EagerSubmission {
    inode: Arc<LockedExt4Inode>,
    _operation: Ext4InodeOperation,
}

struct Ext4DelayedSubmission {
    inode: Arc<LockedExt4Inode>,
    fs: Arc<Ext4FileSystem>,
    entries: Vec<ClaimedDelallocEntry>,
    claim_incarnation: u64,
    progress: Arc<Ext4DelallocProgress>,
    completion: Option<Arc<PageCacheWritebackCompletion>>,
}

struct ClaimedDelallocEntry {
    pending: ProductionDelallocPending,
    sequence: u64,
}

impl Ext4DelayedSubmission {
    fn finish_durable(&mut self) -> Result<(), vfs::WritebackError> {
        {
            let mut guard = self.inode.inner.lock();
            for entry in self.entries.iter() {
                guard.durable_mtime_version =
                    guard.durable_mtime_version.max(entry.pending.mtime_version);
                guard.durable_ctime_version =
                    guard.durable_ctime_version.max(entry.pending.ctime_version);
            }
        }
        self.finish_completed()?;
        self.progress
            .publish(PageCacheWritebackProgressOutcome::Progress);
        Ok(())
    }

    fn claimed_entries_match(
        state: &ProductionDelallocState,
        entries: &[ClaimedDelallocEntry],
        claim_incarnation: u64,
    ) -> bool {
        entries.iter().all(|claimed| {
            state
                .entries
                .get(&claimed.pending.offset)
                .is_some_and(|entry| {
                    entry.sequence == claimed.sequence
                        && matches!(
                            entry.state,
                            ProductionDelallocEntryState::Claimed {
                                claim_incarnation: current,
                                certificate,
                                ..
                            } if current == claim_incarnation
                                && Some(certificate) == claimed.pending.certificate
                        )
                })
        })
    }

    fn restore_pending(
        inode: &LockedExt4Inode,
        entries: Vec<ClaimedDelallocEntry>,
        claim_incarnation: u64,
    ) -> core::ops::ControlFlow<Vec<ClaimedDelallocEntry>> {
        let mut guard = inode.inner.lock();
        if !Self::claimed_entries_match(&guard.delalloc.production, &entries, claim_incarnation) {
            return core::ops::ControlFlow::Break(entries);
        }
        for claimed in entries {
            // The all-or-nothing preflight above established that this exact
            // claim still occupies its node. Restore it in place: removing
            // and reinserting can allocate while unwinding ENOMEM.
            let entry = guard
                .delalloc
                .production
                .entries
                .get_mut(&claimed.pending.offset)
                .expect("validated delayed-allocation claim");
            entry.state = ProductionDelallocEntryState::Ready(claimed.pending);
        }
        core::ops::ControlFlow::Continue(())
    }

    fn restore_ready(&mut self, admission_held: bool) -> Result<(), SystemError> {
        if self.entries.is_empty() {
            return Err(SystemError::EIO);
        }
        let entries = core::mem::take(&mut self.entries);
        let result = if admission_held {
            Self::restore_pending(&self.inode, entries, self.claim_incarnation)
        } else {
            let _io = self.inode.io_lock.lock();
            Self::restore_pending(&self.inode, entries, self.claim_incarnation)
        };
        if let core::ops::ControlFlow::Break(entries) = result {
            // Keep exact capability ownership in this submission so the
            // terminal path can consume it after fail-stop.
            self.entries = entries;
            return Err(SystemError::EIO);
        }
        Ok(())
    }

    fn restore_unpublished(
        &mut self,
        error: SystemError,
    ) -> Result<PageCacheWritebackSubmitResult, SystemError> {
        self.restore_ready(false)?;
        self.progress
            .publish(PageCacheWritebackProgressOutcome::Progress);
        // Only a restored, unpublished allocation failure can be retried
        // without reporting a lost write to future file descriptions.
        if error == SystemError::ENOMEM {
            Ok(PageCacheWritebackSubmitResult::Retryable(error))
        } else {
            Err(error)
        }
    }

    fn restore_inline_ready(&mut self, outcome: PageCacheWritebackProgressOutcome) -> bool {
        let inode = self.inode.clone();
        let callbacks = {
            let _io = inode.io_lock.lock();
            // Idle fail-stop retirement uses this same lock. If it
            // already skipped our claim, we must retire it ourselves.
            if self.fs.fs.metadata_mutations_terminal() {
                return false;
            }
            if self.restore_ready(true).is_err() {
                return false;
            }
            self.progress.advance_outcome(&outcome, true, None)
        };
        self.progress.notify_outcome(outcome, callbacks);
        true
    }

    fn finish_inline_terminal(&mut self, outcome: PageCacheWritebackProgressOutcome) {
        self.finish_terminal();
        self.fs.terminalize_idle_delalloc_after_fail_stop();
        self.progress.publish(outcome);
    }

    fn submit_inline(
        &mut self,
        descriptor: &PageCacheWritebackDescriptor,
        data: &[u8],
    ) -> Result<PageCacheWritebackSubmitResult, SystemError> {
        const BLOCK_SIZE: usize = another_ext4::BLOCK_SIZE;
        let result = (|| {
            let mut pages = Vec::new();
            pages
                .try_reserve_exact(self.entries.len())
                .map_err(|_| SystemError::ENOMEM)?;
            let tail_bytes = data.len() % BLOCK_SIZE;
            let tail = if tail_bytes == 0 {
                None
            } else {
                let mut tail = Box::try_new([0; BLOCK_SIZE]).map_err(|_| SystemError::ENOMEM)?;
                tail[..tail_bytes].copy_from_slice(&data[data.len() - tail_bytes..]);
                Some(tail)
            };
            let inode_num = self.inode.inner.lock().inner_inode_num;
            let _submit = self.fs.delalloc_submit_lock.lock();
            let _metadata = self.inode.metadata_commit_lock.lock();
            let old_eof = self
                .fs
                .retry_metadata_read_contention(|| self.fs.fs.getattr(inode_num))?
                .size;
            let mut eof = old_eof;
            for entry in &self.entries {
                let pending = &entry.pending;
                if let Some(from) = pending.inline_growth_from {
                    if from != eof
                        || from < pending.offset as u64
                        || from >= pending.durable_eof
                        || pending.durable_eof - pending.offset as u64 > BLOCK_SIZE as u64
                    {
                        return Err(SystemError::EIO);
                    }
                    eof = pending.durable_eof;
                } else if pending.durable_eof > eof {
                    return Err(SystemError::EIO);
                }
            }
            let mut old_tail = None;
            let certificates = descriptor.dirty_certificates();
            for (index, entry) in self.entries.iter_mut().enumerate() {
                let payload = data
                    .get(index * BLOCK_SIZE..)
                    .and_then(|rest| rest.get(..core::cmp::min(rest.len(), BLOCK_SIZE)))
                    .filter(|payload| !payload.is_empty())
                    .ok_or(SystemError::EIO)?;
                let pending = &mut entry.pending;
                if pending.offset / BLOCK_SIZE != descriptor.first_index() + index
                    || pending.certificate != Some(certificates[index])
                    || eof
                        .saturating_sub(pending.offset as u64)
                        .min(BLOCK_SIZE as u64)
                        != payload.len() as u64
                {
                    return Err(SystemError::EIO);
                }
                let block = match payload.try_into() {
                    Ok(block) => block,
                    Err(_) => tail.as_deref().ok_or(SystemError::EIO)?,
                };
                match &mut pending.reservation {
                    ProductionDelallocReservation::Inline(reservation) => {
                        pages.push((block, reservation))
                    }
                    ProductionDelallocReservation::MappedTail
                        if index == 0 && pending.inline_growth_from == Some(old_eof) =>
                    {
                        old_tail = Some(block)
                    }
                    _ => return Err(SystemError::EIO),
                }
            }

            let (snapshot, times) = {
                let guard = self.inode.inner.lock();
                let snapshot = Ext4FrozenMetadata::capture(&guard, guard.dirty_state);
                let times = snapshot.pending_times(&guard);
                (snapshot, times)
            };
            self.fs.retry_metadata_contention(|| {
                self.fs.fs.write_nojournal_inline_blocks(
                    inode_num, &mut pages, old_eof, old_tail, eof, times,
                )
            })?;
            snapshot.confirm_times(&mut self.inode.inner.lock(), times);
            Ok::<_, SystemError>(times)
        })();
        let times = result?;
        if times.atime.is_some() || times.mtime.is_some() || times.ctime.is_some() {
            self.inode.release_clean_metadata_queue_owner(&self.fs);
        }
        self.finish_completed()?;
        // Fail-stop cleanup can have skipped this inode while the
        // submission still owned its Claimed entries.
        if self.fs.fs.metadata_mutations_terminal() {
            self.fs.terminalize_idle_delalloc_after_fail_stop();
        }
        self.progress
            .publish(PageCacheWritebackProgressOutcome::Progress);
        Ok(PageCacheWritebackSubmitResult::Completed)
    }

    fn finish_completed(&mut self) -> Result<(), vfs::WritebackError> {
        if self.entries.is_empty() {
            return Err(SystemError::EIO.into());
        }
        let entries = core::mem::take(&mut self.entries);
        let empty_cleanup = {
            let _io = self.inode.io_lock.lock();
            let mut guard = self.inode.inner.lock();
            if !Self::claimed_entries_match(
                &guard.delalloc.production,
                &entries,
                self.claim_incarnation,
            ) {
                drop(guard);
                drop(_io);
                self.entries = entries;
                self.finish_terminal();
                return Err(SystemError::EIO.into());
            }
            let becomes_empty = guard.delalloc.production.entries.len() == entries.len();
            if becomes_empty && guard.delalloc.production.queue_operation.is_none() {
                drop(guard);
                drop(_io);
                self.entries = entries;
                self.finish_terminal();
                return Err(SystemError::EIO.into());
            }
            let admission = if becomes_empty {
                if guard.delalloc.production.admission_closed == usize::MAX {
                    drop(guard);
                    drop(_io);
                    self.entries = entries;
                    self.finish_terminal();
                    return Err(SystemError::EIO.into());
                }
                guard.delalloc.production.admission_closed += 1;
                Some(ProductionDelallocAdmissionGuard { inode: &self.inode })
            } else {
                None
            };
            for claimed in entries.iter() {
                let removed = guard
                    .delalloc
                    .production
                    .entries
                    .remove(&claimed.pending.offset);
                debug_assert!(removed.is_some());
            }
            if becomes_empty {
                let inode_num = guard.inner_inode_num;
                let owner = guard.delalloc.production.queue_operation.take();
                let admission = admission.expect("empty queue preflight produced admission guard");
                drop(guard);
                let pool = self.inode.delalloc_pool.lock().take();
                Some(EmptyDelallocCleanup {
                    _admission: admission,
                    inode_num,
                    pool,
                    owner,
                    registered: true,
                })
            } else {
                None
            }
        };
        if let Some(cleanup) = empty_cleanup {
            self.inode
                .finish_empty_delalloc_cleanup(&self.fs, None, cleanup, false)?;
        }
        drop(entries);
        Ok(())
    }

    fn record_terminal_mapping_error(&self, error: SystemError) {
        self.canonical_page_cache()
            .record_terminal_writeback_error(error);
    }

    fn finish_journal_rejected(&mut self) -> PageCacheWritebackSubmitResult {
        self.fs.record_journal_writeback_failure();
        self.record_terminal_mapping_error(SystemError::EIO);
        self.finish_terminal();
        self.progress
            .publish(PageCacheWritebackProgressOutcome::FailedRecorded(
                SystemError::EIO,
            ));
        PageCacheWritebackSubmitResult::FailedRecorded(SystemError::EIO)
    }

    fn canonical_page_cache(&self) -> Arc<PageCache> {
        self.inode
            .inner
            .lock()
            .page_cache
            .clone()
            .expect("a claimed writeback owns the canonical page cache")
    }

    fn finish_terminal(&mut self) {
        let mut claimed = core::mem::take(&mut self.entries);
        let (inode_num, idle, owner) = {
            let _io = self.inode.io_lock.lock();
            let mut guard = self.inode.inner.lock();
            (
                guard.inner_inode_num,
                core::mem::take(&mut guard.delalloc.production.entries),
                guard.delalloc.production.queue_operation.take(),
            )
        };
        self.fs.fail_stop_lifecycle();
        for entry in &mut claimed {
            let _ = entry.pending.reservation.terminalize(&self.fs);
        }
        // Consume detached nodes without allocating during fail-stop.
        for (_, entry) in idle {
            let mut pending = match entry.state {
                ProductionDelallocEntryState::Prepared(pending)
                | ProductionDelallocEntryState::Ready(pending) => pending,
                ProductionDelallocEntryState::Claimed { .. } => continue,
            };
            let _ = pending.reservation.terminalize(&self.fs);
        }
        if let Some(authority) = self.fs.delalloc_mapper_authority.as_ref() {
            if let Some(mut pool) = self.inode.delalloc_pool.lock().take() {
                let _ = self
                    .fs
                    .fs
                    .terminalize_delalloc_extent_node_pool_authorized_after_fail_stop(
                        authority, &mut pool,
                    );
            }
        }
        self.fs.unregister_delalloc_inode(inode_num);
        drop(owner);
        drop(claimed);
    }
}

impl Ext4JournalCompletion for Ext4DelayedSubmission {
    fn complete(mut self: Box<Self>, result: Result<(), SystemError>) {
        let result = result
            .map_err(vfs::WritebackError::SuperblockReported)
            .and_then(|()| self.finish_durable());
        let completion = self
            .completion
            .take()
            .expect("accepted writeback owns completion");
        if let Err(error) = result {
            // A claimed writeback keeps the inode and its canonical cache
            // alive. Record the failure before a dependent ticket is notified,
            // including when PageCache has not registered the batch yet.
            match &error {
                vfs::WritebackError::SuperblockReported(_) => {
                    self.record_terminal_mapping_error(SystemError::EIO);
                }
                vfs::WritebackError::Unreported(error) => {
                    self.canonical_page_cache()
                        .record_writeback_error_with_superblock(error.clone());
                }
            }
            let error = SystemError::from(error);
            self.finish_terminal();
            let progress = self.progress.clone();
            drop(self);
            completion.complete_recorded_failure(error.clone());
            progress.publish(PageCacheWritebackProgressOutcome::FailedRecorded(error));
        } else {
            // Completion can release retention and enter PageCache. Drop
            // filesystem claim state before entering that independent domain.
            drop(self);
            completion.complete(Ok(()));
        }
    }
}

impl PageCacheWritebackSubmission for Ext4EagerSubmission {
    fn submit(
        self: Box<Self>,
        descriptor: &PageCacheWritebackDescriptor,
        data: &[u8],
    ) -> Result<PageCacheWritebackSubmitResult, SystemError> {
        let offset = descriptor
            .first_index()
            .checked_mul(MMArch::PAGE_SIZE)
            .ok_or(SystemError::EOVERFLOW)?;
        if data.len() != descriptor.valid_bytes() {
            return Err(SystemError::EIO);
        }
        // Delayed admission and size publication both take io_lock. Keep
        // it through replay so neither can invalidate the checked range.
        let io = self.inode.io_lock.lock();
        let eof = {
            let guard = self.inode.inner.lock();
            if !guard.delalloc.production.entries.is_empty() {
                let progress = self.inode.delalloc_progress.ticket(
                    guard.self_ref.clone(),
                    guard
                        .page_cache
                        .as_ref()
                        .map(Arc::downgrade)
                        .unwrap_or_default(),
                );
                return Ok(PageCacheWritebackSubmitResult::Deferred(progress));
            }
            guard.cached_file_size.ok_or(SystemError::EIO)? as usize
        };
        // Truncate can publish a shorter EOF after the batch was claimed.
        // Complete discarded bytes without extending the file again.
        let data = &data[..data.len().min(eof.saturating_sub(offset))];
        if data.is_empty() {
            return Ok(PageCacheWritebackSubmitResult::Completed);
        }
        let result =
            self.inode
                .write_eager_data_locked(&io, offset, data, offset + data.len(), false);
        drop(io);
        let written = match result {
            Ok(written) => written,
            Err(vfs::WritebackError::SuperblockReported(error)) => {
                self.inode
                    .page_cache()
                    .expect("a claimed writeback owns the canonical page cache")
                    .record_terminal_writeback_error(SystemError::EIO);
                return Ok(PageCacheWritebackSubmitResult::FailedRecorded(error));
            }
            Err(vfs::WritebackError::Unreported(error)) => return Err(error),
        };
        if written != data.len() {
            return Err(SystemError::EIO);
        }
        Ok(PageCacheWritebackSubmitResult::Completed)
    }

    fn cancel(self: Box<Self>, _context: PageCacheWritebackCancellationContext) {}
}

impl PageCacheWritebackFailure for Ext4DelayedSubmission {
    fn error_recorded(mut self: Box<Self>, error: &SystemError) {
        let outcome = PageCacheWritebackProgressOutcome::FailedRecorded(error.clone());
        if !self.restore_inline_ready(outcome.clone()) {
            self.finish_inline_terminal(outcome);
        }
    }
}

impl PageCacheWritebackSubmission for Ext4DelayedSubmission {
    fn submit(
        mut self: Box<Self>,
        descriptor: &PageCacheWritebackDescriptor,
        data: &[u8],
    ) -> Result<PageCacheWritebackSubmitResult, SystemError> {
        let certificates = descriptor.dirty_certificates();
        let descriptor_pages = descriptor
            .last_index()
            .checked_sub(descriptor.first_index())
            .and_then(|distance| distance.checked_add(1));
        if self.entries.is_empty()
            || descriptor_pages != Some(self.entries.len())
            || certificates.len() != self.entries.len()
            || descriptor.valid_bytes() != data.len()
        {
            self.finish_terminal();
            return Err(SystemError::EIO);
        }
        if matches!(
            self.entries[0].pending.reservation,
            ProductionDelallocReservation::Inline(_) | ProductionDelallocReservation::MappedTail
        ) {
            return match self.submit_inline(descriptor, data) {
                Ok(result) => Ok(result),
                Err(error) if !self.entries.is_empty() => {
                    Ok(PageCacheWritebackSubmitResult::Failed {
                        error,
                        notification: self,
                    })
                }
                Err(error) => Err(error),
            };
        }
        // Reserve bounded completion ownership before taking any mount,
        // inode or pool lock. Publication must never be followed by ENOMEM.
        let journal = self.fs.journal.clone();
        let mut completion_reservation = if let Some(journal) = journal {
            match journal.reserve_completion() {
                Ok(reservation) => {
                    self.completion = Some(PageCacheWritebackCompletion::new());
                    Some(reservation)
                }
                Err(vfs::WritebackError::SuperblockReported(_)) => {
                    return Ok(self.finish_journal_rejected());
                }
                Err(vfs::WritebackError::Unreported(SystemError::ENOMEM)) => {
                    return self.restore_unpublished(SystemError::ENOMEM);
                }
                Err(vfs::WritebackError::Unreported(error)) => {
                    self.finish_terminal();
                    self.progress
                        .publish(PageCacheWritebackProgressOutcome::Failed(error.clone()));
                    return Err(error);
                }
            }
        } else {
            None
        };
        let Some(authority) = self.fs.delalloc_mapper_authority.as_ref() else {
            self.finish_terminal();
            self.progress
                .publish(PageCacheWritebackProgressOutcome::Failed(
                    SystemError::EROFS,
                ));
            return Err(SystemError::EROFS);
        };
        let outcome =
            (|| -> Result<another_ext4::DelallocAppendBlockSubmitOutcome, vfs::WritebackError> {
                let mut publications = Vec::new();
                let mut reservations = Vec::new();
                publications
                    .try_reserve_exact(self.entries.len())
                    .map_err(|_| SystemError::ENOMEM)?;
                reservations
                    .try_reserve_exact(self.entries.len())
                    .map_err(|_| SystemError::ENOMEM)?;
                for (index, entry) in self.entries.iter_mut().enumerate() {
                    let expected_page = descriptor
                        .first_index()
                        .checked_add(index)
                        .ok_or(SystemError::EOVERFLOW)?;
                    let visible = entry
                        .pending
                        .durable_eof
                        .checked_sub(entry.pending.offset as u64)
                        .and_then(|visible| usize::try_from(visible).ok())
                        .filter(|visible| *visible != 0 && *visible <= MMArch::PAGE_SIZE)
                        .ok_or(SystemError::EIO)?;
                    let data_start = index
                        .checked_mul(MMArch::PAGE_SIZE)
                        .ok_or(SystemError::EOVERFLOW)?;
                    let data_end = data_start
                        .checked_add(visible)
                        .ok_or(SystemError::EOVERFLOW)?;
                    if entry.pending.offset / MMArch::PAGE_SIZE != expected_page
                        || entry.pending.certificate != Some(certificates[index])
                        || data_end > data.len()
                    {
                        return Err(SystemError::EIO.into());
                    }
                    publications.push(another_ext4::DelallocAppendBlockPublication {
                        payload: &data[data_start..data_end],
                        durable_eof: entry.pending.durable_eof,
                        mtime: Some(entry.pending.mtime),
                        ctime: Some(entry.pending.ctime),
                    });
                    let ProductionDelallocReservation::Append(reservation) =
                        &mut entry.pending.reservation
                    else {
                        return Err(SystemError::EIO.into());
                    };
                    reservations.push(reservation);
                }

                // All fallible descriptor preparation is complete before this
                // mount-scoped serialization point. The lower transaction
                // gate has filesystem scope; waiting here aligns the upper
                // ownership domain without exposing ext4 policy to PageCache.
                let _delalloc_submit = self.fs.delalloc_submit_lock.lock();
                let _metadata_commit = self.inode.metadata_commit_lock.lock();
                let mut pool_slot = self.inode.delalloc_pool.lock();
                let pool = pool_slot.as_mut().ok_or(SystemError::EIO)?;

                let mut writer_wait = None;
                let outcome = loop {
                    let outcome = self
                        .fs
                        .fs
                        .submit_delalloc_append_batch_authorized_with_pool(
                            authority,
                            &mut reservations,
                            &publications,
                            pool,
                        );
                    drop(writer_wait.take());
                    if matches!(
                        outcome,
                        another_ext4::DelallocAppendBlockSubmitOutcome::RetryableNotPublished(
                            another_ext4::ErrCode::EAGAIN
                        )
                    ) {
                        // Preserve the exact claimed pages, reservations and
                        // pool while sleeping on the filesystem-wide owner
                        // which can actually make this transaction runnable.
                        match self
                            .fs
                            .prepare_metadata_writer_wait()
                            .map_err(|error| self.fs.metadata_writeback_error(error))?
                        {
                            another_ext4::MetadataWriterRetry::Retry => continue,
                            another_ext4::MetadataWriterRetry::Wait { observed, intent } => {
                                writer_wait = intent;
                                self.fs
                                    .wait_metadata_mutation_progress_raw(observed)
                                    .map_err(|error| self.fs.metadata_writeback_error(error))?;
                            }
                        }
                        continue;
                    }
                    break outcome;
                };
                Ok(outcome)
            })();
        let outcome = match outcome {
            Ok(outcome) => outcome,
            Err(vfs::WritebackError::SuperblockReported(_)) => {
                return Ok(self.finish_journal_rejected());
            }
            Err(vfs::WritebackError::Unreported(SystemError::ENOMEM)) => {
                return self.restore_unpublished(SystemError::ENOMEM);
            }
            Err(vfs::WritebackError::Unreported(error)) => {
                self.finish_terminal();
                self.progress
                    .publish(PageCacheWritebackProgressOutcome::Failed(error.clone()));
                return Err(error);
            }
        };
        match outcome {
            another_ext4::DelallocAppendBlockSubmitOutcome::Completed => {
                self.finish_durable()?;
                Ok(PageCacheWritebackSubmitResult::Completed)
            }
            another_ext4::DelallocAppendBlockSubmitOutcome::Published(sequence) => {
                let Some(reservation) = completion_reservation.take() else {
                    self.finish_terminal();
                    return Err(SystemError::EIO);
                };
                let completion = self
                    .completion
                    .as_ref()
                    .expect("reserved completion")
                    .clone();
                // All submission locks were scoped inside the closure above.
                // The reservation consumes this existing Box without allocation.
                reservation.publish(sequence, self);
                Ok(PageCacheWritebackSubmitResult::Submitted(completion))
            }
            another_ext4::DelallocAppendBlockSubmitOutcome::RetryableNotPublished(
                another_ext4::ErrCode::EAGAIN,
            ) => {
                self.restore_ready(false)?;
                let page_cache = self
                    .inode
                    .inner
                    .lock()
                    .page_cache
                    .as_ref()
                    .map(Arc::downgrade)
                    .unwrap_or_default();
                Ok(PageCacheWritebackSubmitResult::Deferred(
                    self.progress
                        .ticket(Arc::downgrade(&self.inode), page_cache),
                ))
            }
            another_ext4::DelallocAppendBlockSubmitOutcome::RetryableNotPublished(error) => {
                self.restore_unpublished(another_ext4::Ext4Error::new(error).into())
            }
            another_ext4::DelallocAppendBlockSubmitOutcome::JournalAborted => {
                Ok(self.finish_journal_rejected())
            }
            another_ext4::DelallocAppendBlockSubmitOutcome::Terminal(_) => {
                self.finish_terminal();
                self.progress
                    .publish(PageCacheWritebackProgressOutcome::Failed(SystemError::EIO));
                Err(SystemError::EIO)
            }
        }
    }

    fn cancel(mut self: Box<Self>, context: PageCacheWritebackCancellationContext) {
        let admission_held = matches!(
            context,
            PageCacheWritebackCancellationContext::BeforeSubmitWithAdmission
        );
        if !admission_held && !self.fs.fs.uses_journal() {
            if !self.restore_inline_ready(PageCacheWritebackProgressOutcome::Progress) {
                self.finish_inline_terminal(PageCacheWritebackProgressOutcome::Failed(
                    SystemError::EIO,
                ));
            }
            return;
        }
        if self.restore_ready(admission_held).is_err() {
            self.finish_terminal();
            self.progress
                .publish(PageCacheWritebackProgressOutcome::Failed(SystemError::EIO));
        } else {
            self.progress
                .publish(PageCacheWritebackProgressOutcome::Progress);
        }
    }
}

impl PageCacheBackend for Ext4PageCacheBackend {
    fn read_batch_pages(&self) -> usize {
        super::gendisk::EXT4_BLOCKS_PER_BULK_IO
    }

    fn read_window_limit(
        &self,
        start_index: usize,
        requested_pages: usize,
    ) -> Result<usize, SystemError> {
        let inode = self.inode()?;
        let _size = inode.size_lock.read();
        let file_size = inode
            .inner
            .lock()
            .cached_file_size
            .ok_or(SystemError::EIO)? as usize;
        let start = start_index
            .checked_mul(MMArch::PAGE_SIZE)
            .ok_or(SystemError::EOVERFLOW)?;
        let requested = requested_pages
            .checked_mul(MMArch::PAGE_SIZE)
            .ok_or(SystemError::EOVERFLOW)?;
        Ok(file_size.saturating_sub(start).min(requested))
    }

    fn submit_read_batch(
        self: Arc<Self>,
        request: PageCacheReadBatchRequest,
        completion: PageCacheReadBatchCompletion,
    ) {
        self.submit_read_batch_inner(request, completion);
    }

    fn read_page(&self, index: usize, buf: &mut [u8]) -> Result<usize, SystemError> {
        let offset = index
            .checked_mul(MMArch::PAGE_SIZE)
            .ok_or(SystemError::EOVERFLOW)?;
        self.inode()?.read_sync(offset, buf)
    }

    fn write_page(&self, index: usize, buf: &[u8]) -> Result<usize, SystemError> {
        let offset = index
            .checked_mul(MMArch::PAGE_SIZE)
            .ok_or(SystemError::EOVERFLOW)?;
        self.inode()?.write_sync(offset, buf)
    }

    fn npages(&self) -> usize {
        self.inode
            .upgrade()
            .and_then(|inode| inode.inner.lock().cached_file_size)
            .unwrap_or(0)
            .div_ceil(MMArch::PAGE_SIZE as u64) as usize
    }

    fn write_batch_pages_from(&self, first_index: usize) -> Result<usize, SystemError> {
        let inode = self.inode()?;
        let first_offset = first_index
            .checked_mul(MMArch::PAGE_SIZE)
            .ok_or(SystemError::EOVERFLOW)?;
        let guard = inode.inner.lock();
        let fs = guard.concret_fs();
        let max = fs.writeback_batch_pages.clone()?.min(64);
        let Some((&head_offset, _)) = guard.delalloc.production.head() else {
            return Ok(if fs.delalloc_mapper_authority.is_some() {
                1
            } else {
                max
            });
        };
        if head_offset != first_offset {
            return Ok(1);
        }
        let Some(last_offset) = guard
            .delalloc
            .production
            .ready_prefix_end(first_offset, max)
        else {
            return Ok(1);
        };
        Ok((last_offset - first_offset) / MMArch::PAGE_SIZE + 1)
    }

    fn writeback_admission_order(&self) -> PageCacheWritebackAdmissionOrder {
        PageCacheWritebackAdmissionOrder::InvalidateBeforeAdmission
    }

    fn writeback_snapshot_phase(&self) -> PageCacheWritebackSnapshotPhase {
        PageCacheWritebackSnapshotPhase::AfterAdmission
    }

    fn with_write_admission(
        &self,
        claim: &mut dyn FnMut() -> Result<(), SystemError>,
    ) -> Result<(), SystemError> {
        let inode = self.inode()?;
        let _operation = inode.begin_operation()?;
        let _size = inode.size_lock.read();
        let _io = inode.io_lock.lock();
        claim()
    }

    fn try_with_write_admission(
        &self,
        claim: &mut dyn FnMut() -> Result<(), SystemError>,
    ) -> Result<bool, SystemError> {
        let inode = self.inode()?;
        let _operation = inode.begin_operation()?;
        let Some(_size) = inode.size_lock.try_read() else {
            return Ok(false);
        };
        let Ok(_io) = inode.io_lock.try_lock() else {
            return Ok(false);
        };
        claim()?;
        Ok(true)
    }

    fn stable_writeback_size(&self, _inode: &Arc<dyn IndexNode>) -> Result<usize, SystemError> {
        self.inode()?
            .inner
            .lock()
            .cached_file_size
            .map(|size| size as usize)
            .ok_or(SystemError::EIO)
    }

    fn try_stable_writeback_size(
        &self,
        _inode: &Arc<dyn IndexNode>,
    ) -> Result<Option<usize>, SystemError> {
        let inode = self.inode()?;
        let Ok(guard) = inode.inner.try_lock() else {
            return Ok(None);
        };
        Ok(guard.cached_file_size.map(|size| size as usize))
    }

    fn writeback_submission_protocol(&self) -> PageCacheWritebackProtocol {
        PageCacheWritebackProtocol::Token
    }

    fn bind_writeback_submission(
        &self,
        descriptor: &PageCacheWritebackDescriptor,
    ) -> Result<PageCacheWritebackBindResult, SystemError> {
        let inode = self.inode()?;
        let certificates = descriptor.dirty_certificates();
        if certificates.is_empty() {
            return Err(SystemError::EIO);
        }
        let descriptor_offset = descriptor
            .first_index()
            .checked_mul(MMArch::PAGE_SIZE)
            .ok_or(SystemError::EOVERFLOW)?;
        let descriptor_pages = descriptor
            .last_index()
            .checked_sub(descriptor.first_index())
            .and_then(|distance| distance.checked_add(1))
            .ok_or(SystemError::EOVERFLOW)?;
        if descriptor_pages != certificates.len() {
            return Err(SystemError::EIO);
        }
        let mut claimed = Vec::new();
        claimed
            .try_reserve_exact(descriptor_pages)
            .map_err(|_| SystemError::ENOMEM)?;
        let mut guard = inode.inner.lock();
        // Fail-stop may have retired the reservation before this claim
        // acquired the inode lock. Report its cause before matching tokens.
        if let Some(error) = guard
            .concret_fs()
            .writeback_domain
            .terminal_writeback_error()
        {
            return Ok(PageCacheWritebackBindResult::DomainFailed(error));
        }
        let head_matches = guard
            .delalloc
            .production
            .head()
            .is_some_and(|(&offset, _)| offset == descriptor_offset);
        let batch_matches = head_matches
            && certificates.iter().enumerate().all(|(index, certificate)| {
                let Some(relative_offset) = index.checked_mul(MMArch::PAGE_SIZE) else {
                    return false;
                };
                descriptor_offset
                    .checked_add(relative_offset)
                    .and_then(|offset| guard.delalloc.production.entries.get(&offset))
                    .is_some_and(|entry| {
                        matches!(
                            &entry.state,
                            ProductionDelallocEntryState::Ready(pending)
                                if descriptor.first_index().checked_add(index)
                                    == Some(pending.offset / MMArch::PAGE_SIZE)
                                    && pending.accepts_ready_certificate(*certificate)
                        )
                    })
            });
        if batch_matches {
            let submission =
                Box::<Ext4DelayedSubmission>::try_new_uninit().map_err(|_| SystemError::ENOMEM)?;
            let incarnation = guard
                .delalloc
                .production
                .next_claim_incarnation
                .checked_add(1)
                .ok_or(SystemError::EOVERFLOW)?;
            guard.delalloc.production.next_claim_incarnation = incarnation;
            for (index, certificate) in certificates.iter().copied().enumerate() {
                let relative_offset = index
                    .checked_mul(MMArch::PAGE_SIZE)
                    .ok_or(SystemError::EOVERFLOW)?;
                let offset = descriptor_offset
                    .checked_add(relative_offset)
                    .ok_or(SystemError::EOVERFLOW)?;
                let entry = guard
                    .delalloc
                    .production
                    .entries
                    .get_mut(&offset)
                    .expect("preflight validated the delayed block");
                let ProductionDelallocEntryState::Ready(pending) = &entry.state else {
                    unreachable!("validated delayed writeback entry changed under inode lock")
                };
                let durable_eof = pending.durable_eof;
                let old = core::mem::replace(
                    &mut entry.state,
                    ProductionDelallocEntryState::Claimed {
                        claim_incarnation: incarnation,
                        certificate,
                        durable_eof,
                    },
                );
                let ProductionDelallocEntryState::Ready(mut pending) = old else {
                    unreachable!()
                };
                // If the prior claim failed before publishing the mapping,
                // a newer dirty incarnation of the same cache entry may
                // reuse its original hole reservation.
                pending.certificate = Some(certificate);
                claimed.push(ClaimedDelallocEntry {
                    pending,
                    sequence: entry.sequence,
                });
            }
            let fs = guard.concret_fs();
            drop(guard);
            let progress = inode.delalloc_progress.clone();
            let submission = Box::write(
                submission,
                Ext4DelayedSubmission {
                    inode,
                    fs,
                    entries: claimed,
                    claim_incarnation: incarnation,
                    progress,
                    completion: None,
                },
            );
            return Ok(PageCacheWritebackBindResult::Submission(submission));
        }

        if let Some(entry) = guard.delalloc.production.entries.get(&descriptor_offset) {
            let matches_certificate = match &entry.state {
                ProductionDelallocEntryState::Ready(pending) => {
                    pending.accepts_ready_certificate(certificates[0])
                }
                ProductionDelallocEntryState::Prepared(pending) => {
                    pending.certificate == Some(certificates[0])
                }
                ProductionDelallocEntryState::Claimed {
                    certificate: claimed,
                    ..
                } => *claimed == certificates[0],
            };
            if !matches_certificate {
                return Err(SystemError::EIO);
            }
            let page_cache = guard
                .page_cache
                .as_ref()
                .map(Arc::downgrade)
                .unwrap_or_default();
            drop(guard);
            return Ok(PageCacheWritebackBindResult::Deferred(
                inode
                    .delalloc_progress
                    .ticket(Arc::downgrade(&inode), page_cache),
            ));
        }
        if !guard.delalloc.production.entries.is_empty() {
            let progress = inode.delalloc_progress.ticket(
                guard.self_ref.clone(),
                guard
                    .page_cache
                    .as_ref()
                    .map(Arc::downgrade)
                    .unwrap_or_default(),
            );
            drop(guard);
            return Ok(PageCacheWritebackBindResult::Deferred(progress));
        }
        {
            drop(guard);
            let operation = inode.begin_operation()?;
            let submission = Box::try_new(Ext4EagerSubmission {
                inode,
                _operation: operation,
            })
            .map_err(|_| SystemError::ENOMEM)?;
            Ok(PageCacheWritebackBindResult::Submission(submission))
        }
    }
}

impl LockedExt4Inode {
    // Invalidate hints before any possible publication. Failed operations
    // can conservatively force live lookups for an existing stream.
    fn write_namespace(&self) -> RwSemWriteGuard<'_, u64> {
        let mut version = self.namespace_lock.write();
        *version = version.saturating_add(1);
        version
    }

    fn directory_type(kind: FileType) -> u8 {
        match kind {
            FileType::Unknown => vfs::DT_UNKNOWN as u8,
            kind => Self::file_type(kind).get_file_type_num() as u8,
        }
    }

    fn directory_records(&self) -> Result<(u64, Vec<another_ext4::DirEntry>), SystemError> {
        let _operation = self.begin_operation()?;
        let version = self.namespace_lock.read();
        let (fs, inode_num) = {
            let guard = self.inner.lock();
            (guard.concret_fs(), guard.inner_inode_num)
        };
        let entries = fs.retry_metadata_read_contention(|| fs.fs.listdir(inode_num))?;
        Ok((*version, entries))
    }

    fn unlink_with_operation_context(
        &self,
        name: &str,
        context: &vfs::permission::InodeOpContext,
    ) -> Result<vfs::LinkRemovalOutcome, SystemError> {
        let _operation = self.begin_operation()?;
        let _io = self.io_lock.lock();
        let _namespace = self.write_namespace();
        let mut guard = self.inner.lock();
        let fs = guard.concret_fs();
        let ext4 = &fs.fs;
        let inode_num = guard.inner_inode_num;
        let attr = fs.retry_metadata_read_contention(|| ext4.getattr(inode_num))?;
        if attr.ftype != another_ext4::FileType::Directory {
            return Err(SystemError::ENOTDIR);
        }
        let target_num = fs.retry_metadata_read_contention(|| ext4.lookup(inode_num, name))?;
        let target_attr = fs.retry_metadata_read_contention(|| ext4.getattr(target_num))?;
        let parent = Self::metadata_from_attr(
            &fs,
            guard.vfs_inode_id,
            guard.cached_file_size,
            guard.cached_times,
            attr,
        );
        let victim = Self::metadata_from_attr(
            &fs,
            guard.vfs_inode_id,
            None,
            guard.cached_times,
            target_attr,
        );
        vfs::permission::check_inode_delete_with_acl(&parent, &victim, false, context, || {
            guard.access_acl()
        })?;
        let self_arc = guard.self_ref.upgrade().ok_or(SystemError::ENOENT)?;
        let target = fs.get_or_create_inode(
            target_num,
            DName::from(name),
            Some(Arc::downgrade(&self_arc)),
        )?;
        let target_lifecycle = target.lifecycle().clone();
        let _link_mutation = target_lifecycle.lock_link_mutation();
        let _target_operation = target.begin_operation()?;
        match fs.retry_metadata_read_contention(|| ext4.lookup(inode_num, name)) {
            Ok(current) if current == target_num => {}
            Ok(_) => return Err(SystemError::EAGAIN_OR_EWOULDBLOCK),
            Err(error) => return Err(error),
        }
        let reclaim = fs.retry_metadata_contention(|| ext4.unlink(inode_num, name))?;
        let outcome = if reclaim.is_some() {
            vfs::LinkRemovalOutcome::LastLink
        } else {
            vfs::LinkRemovalOutcome::StillLinked
        };
        target.handoff_namespace_reclaim(reclaim)?;
        // 清理 children 缓存
        let _ = guard.children.remove(&DName::from(name));
        Ok(outcome)
    }
}

impl LockedExt4Inode {
    fn rmdir_with_operation_context(
        &self,
        name: &str,
        context: &vfs::permission::InodeOpContext,
    ) -> Result<(), SystemError> {
        let _operation = self.begin_operation()?;
        let _io = self.io_lock.lock();
        let _namespace = self.write_namespace();
        let mut guard = self.inner.lock();
        let fs = guard.concret_fs();
        let concret_fs = &fs.fs;
        let inode_num = guard.inner_inode_num;
        let attr = fs.retry_metadata_read_contention(|| concret_fs.getattr(inode_num))?;
        if attr.ftype != FileType::Directory {
            return Err(SystemError::ENOTDIR);
        }
        let target_num =
            fs.retry_metadata_read_contention(|| concret_fs.lookup(inode_num, name))?;
        if target_num == inode_num {
            return Err(if name == "." {
                SystemError::EINVAL
            } else {
                SystemError::ENOTEMPTY
            });
        }
        let target_attr = fs.retry_metadata_read_contention(|| concret_fs.getattr(target_num))?;
        let parent = Self::metadata_from_attr(
            &fs,
            guard.vfs_inode_id,
            guard.cached_file_size,
            guard.cached_times,
            attr,
        );
        let victim = Self::metadata_from_attr(
            &fs,
            guard.vfs_inode_id,
            None,
            guard.cached_times,
            target_attr,
        );
        vfs::permission::check_inode_delete_with_acl(&parent, &victim, true, context, || {
            guard.access_acl()
        })?;
        if fs
            .retry_metadata_read_contention(|| concret_fs.listdir(target_num))?
            .len()
            > 2
        {
            return Err(SystemError::ENOTEMPTY);
        }
        let self_arc = guard.self_ref.upgrade().ok_or(SystemError::ENOENT)?;
        let target = fs.get_or_create_inode(
            target_num,
            DName::from(name),
            Some(Arc::downgrade(&self_arc)),
        )?;
        let target_lifecycle = target.lifecycle().clone();
        let _link_mutation = target_lifecycle.lock_link_mutation();
        match fs.retry_metadata_read_contention(|| concret_fs.lookup(inode_num, name)) {
            Ok(current) if current == target_num => {}
            Ok(_) => return Err(SystemError::EAGAIN_OR_EWOULDBLOCK),
            Err(error) => return Err(error),
        }
        let target_attr = fs.retry_metadata_read_contention(|| concret_fs.getattr(target_num))?;
        if target_attr.ftype != FileType::Directory {
            return Err(SystemError::ENOTDIR);
        }
        match fs.retry_metadata_read_contention(|| concret_fs.listdir(target_num)) {
            Ok(entries) if entries.len() <= 2 => {}
            Ok(_) => return Err(SystemError::ENOTEMPTY),
            Err(error) => return Err(error),
        }
        let reclaim = fs.retry_metadata_contention(|| concret_fs.rmdir(inode_num, name))?;
        target.handoff_namespace_reclaim(reclaim)?;
        // 清理 children 缓存
        let _ = guard.children.remove(&DName::from(name));

        Ok(())
    }
}

impl LockedExt4Inode {
    fn resize_with_operation(
        &self,
        len: usize,
        request: Option<(
            &vfs::Metadata,
            SetMetadataMask,
            &vfs::permission::InodeOpContext,
        )>,
    ) -> Result<SetMetadataMask, SystemError> {
        let _operation = self.begin_operation()?;
        let lifecycle = self.lifecycle().clone();
        let _link_mutation = lifecycle.lock_link_mutation();
        let size_change = self.size_change_lock.write();
        if let Some((_, mask, _)) = request {
            vfs::vcore::check_truncate_size_limit(len, mask, || {
                self.metadata().map(|metadata| metadata.size.max(0) as u64)
            })?;
        }
        let _delalloc_admission = self.close_production_delalloc_admission()?;
        self.drain_delalloc_before_eager()?;
        let (fs, inode_num) = {
            let guard = self.inner.lock();
            (guard.concret_fs(), guard.inner_inode_num)
        };
        let mut applied = SetMetadataMask::empty();
        self.commit_size_mutation(&size_change, &fs, inode_num, len, |previous_size| {
            let _metadata_commit = self.metadata_commit_lock.lock();
            let current = self.metadata()?;
            let (requested, mask) = match request {
                Some((requested, mask, context)) => vfs::vcore::prepare_backing_resize_metadata(
                    context, &current, requested, mask, len,
                )?,
                None => (current, SetMetadataMask::empty()),
            };
            let receipt =
                self.set_masked_metadata_using(&requested, mask, Some(len), |_, id, attr| {
                    fs.retry_metadata_contention(|| {
                        fs.fs.begin_size_change(id, previous_size, attr)
                    })
                })?;
            applied = mask;
            Ok(receipt)
        })?;
        Ok(applied)
    }
}

impl IndexNode for LockedExt4Inode {
    fn configure_open_file(
        &self,
        _data: &FilePrivateData,
        behavior: &mut crate::filesystem::vfs::file::OpenFileBehavior,
    ) {
        if behavior.data_file_write_checks {
            behavior.direct_io = crate::filesystem::vfs::file::DirectIoPolicy::Native;
        }
    }

    fn link_mutation_coordinator(&self) -> Option<&LinkMutationCoordinator> {
        Some(&self.link_mutation_coordinator)
    }

    fn append_lock_fs(&self) -> Option<Arc<dyn vfs::FileSystem>> {
        Some(self.fs())
    }

    fn retention_state(&self) -> Option<&InodeRetentionState> {
        Some(&self.retention)
    }

    fn on_zero_retention(&self) {
        let inode = self.retention_callback_self.upgrade();
        if let Some(inode) = inode {
            let _ = inode.try_schedule_deferred_eviction();
        }
    }

    fn is_dax(&self) -> bool {
        self.dax_enabled
    }

    fn pin_readonly_external_page(
        &self,
        file_offset: usize,
        expected_pfn: crate::mm::PhysAddr,
    ) -> Result<Option<crate::driver::base::block::direct_access::DirectAccessRange>, SystemError>
    {
        self.dax_pin_readonly(file_offset, expected_pfn)
    }

    fn mmap_vm_flags(
        &self,
        _file: &Arc<vfs::file::File>,
        vm_flags: crate::mm::VmFlags,
    ) -> Result<crate::mm::VmFlags, SystemError> {
        Ok(if self.dax_enabled {
            vm_flags | crate::mm::VmFlags::VM_MIXEDMAP
        } else {
            vm_flags
        })
    }

    fn mmap(&self, _start: usize, _len: usize, _offset: usize) -> Result<(), SystemError> {
        Ok(())
    }

    fn open(
        &self,
        _data: crate::libs::mutex::MutexGuard<vfs::FilePrivateData>,
        _mode: &vfs::file::FileFlags,
    ) -> Result<(), crate::mm::allocation::MemoryAllocationError> {
        Ok(())
    }

    fn create(
        &self,
        name: &str,
        file_type: vfs::FileType,
        mode: vfs::InodeMode,
    ) -> Result<Arc<dyn IndexNode>, crate::mm::allocation::MemoryAllocationError> {
        self.create_with_context(
            name,
            file_type,
            mode,
            &vfs::permission::InodeOpContext::legacy(),
        )
    }

    fn mkdir_with_context(
        &self,
        name: &str,
        mode: InodeMode,
        context: &vfs::permission::InodeOpContext,
    ) -> Result<Arc<dyn IndexNode>, crate::mm::allocation::MemoryAllocationError> {
        self.create_with_context(name, vfs::FileType::Dir, mode, context)
    }

    fn create_with_context(
        &self,
        name: &str,
        file_type: vfs::FileType,
        mode: InodeMode,
        context: &vfs::permission::InodeOpContext,
    ) -> Result<Arc<dyn IndexNode>, crate::mm::allocation::MemoryAllocationError> {
        let _operation = self.begin_operation()?;
        let _io = self.io_lock.lock();
        let _namespace = self.write_namespace();
        let parent_metadata = self.metadata()?;
        self.check_new_name_locked(name)?;
        vfs::permission::check_parent_create_with_acl(&parent_metadata, context, false, || {
            self.access_acl()
        })?;
        let init = vfs::permission::child_inode_init_with_context(
            &parent_metadata,
            file_type,
            mode,
            context,
        )?;
        let mut guard = self.inner.lock();
        let inherited = super::acl::Inherited::new(
            guard.load_acl(true)?.as_deref(),
            file_type,
            init.mode,
            context.requested_rwx,
        )?;
        let creation = inherited.creation(file_type, init.uid as u32, init.gid as u32);
        let fs = guard.concret_fs();
        let _reuse = fs.begin_allocation()?;
        let ext4 = &fs.fs;
        // Resolve the parent lifetime before publishing the on-disk name so
        // no fallible parent lookup remains after the namespace transaction.
        let self_arc = guard.self_ref.upgrade().ok_or(SystemError::ENOENT)?;

        let attr = fs.retry_metadata_contention(|| {
            if file_type == vfs::FileType::Dir {
                ext4.mkdir_initialized(guard.inner_inode_num, name, creation)
            } else {
                ext4.create_initialized(guard.inner_inode_num, name, creation)
            }
        })?;

        let dname = DName::from(name);
        let inode = fs.publish_allocated_inode(
            attr,
            dname.clone(),
            Some(Arc::downgrade(&self_arc)),
            &_reuse,
        )?;
        // 更新 children 缓存
        guard.children.insert(dname, inode.clone());
        drop(guard);
        Ok(inode as Arc<dyn IndexNode>)
    }

    fn tmpfile(
        &self,
        mode: InodeMode,
        flags: &vfs::file::FileFlags,
    ) -> Result<vfs::UnlinkedFile, SystemError> {
        self.tmpfile_with_context(mode, flags, &vfs::permission::InodeOpContext::legacy())
    }

    fn tmpfile_with_context(
        &self,
        mode: InodeMode,
        flags: &vfs::file::FileFlags,
        context: &vfs::permission::InodeOpContext,
    ) -> Result<vfs::UnlinkedFile, SystemError> {
        let _operation = self.begin_operation()?;
        let _io = self.io_lock.lock();
        let _namespace = self.write_namespace();
        let parent_metadata = self.metadata()?;
        vfs::permission::check_parent_create_with_acl(&parent_metadata, context, true, || {
            self.access_acl()
        })?;
        let init = vfs::permission::child_inode_init_with_context(
            &parent_metadata,
            vfs::FileType::File,
            mode,
            context,
        )?;
        let mut guard = self.inner.lock();
        let fs = guard.concret_fs();
        let _reuse = fs.begin_allocation()?;
        let self_arc = guard.self_ref.upgrade().ok_or(SystemError::ENOENT)?;
        let inherited = super::acl::Inherited::new(
            guard.load_acl(true)?.as_deref(),
            vfs::FileType::File,
            init.mode,
            context.requested_rwx,
        )?;
        let creation = inherited.creation(vfs::FileType::File, init.uid as u32, init.gid as u32);
        let (attr, reclaim) = fs.retry_metadata_contention(|| {
            fs.fs.tmpfile_initialized(guard.inner_inode_num, creation)
        })?;
        let dname = DName::from(format!("#{}", attr.ino));
        let inode =
            match fs.publish_allocated_inode(attr, dname, Some(Arc::downgrade(&self_arc)), &_reuse)
            {
                Ok(inode) => inode,
                Err(error) => {
                    fs.fail_stop_lifecycle();
                    fs.quarantined_reclaims.lock().push(reclaim);
                    return Err(error);
                }
            };
        let unlinked = match vfs::UnlinkedFile::new(inode.clone() as Arc<dyn IndexNode>) {
            Ok(unlinked) => unlinked,
            Err(error) => {
                fs.fail_stop_lifecycle();
                fs.quarantined_reclaims.lock().push(reclaim);
                return Err(error);
            }
        };
        inode.tmpfile_linkable.store(
            !flags.contains(vfs::file::FileFlags::O_EXCL),
            Ordering::Release,
        );
        inode.defer_reclaim(reclaim)?;
        Ok(unlinked)
    }

    fn create_with_data(
        &self,
        name: &str,
        file_type: vfs::FileType,
        mode: InodeMode,
        data: usize,
    ) -> Result<Arc<dyn IndexNode>, crate::mm::allocation::MemoryAllocationError> {
        self.create_with_data_context(
            name,
            file_type,
            mode,
            data,
            &vfs::permission::InodeOpContext::legacy(),
        )
    }

    fn create_with_data_context(
        &self,
        name: &str,
        file_type: vfs::FileType,
        mode: InodeMode,
        data: usize,
        context: &vfs::permission::InodeOpContext,
    ) -> Result<Arc<dyn IndexNode>, crate::mm::allocation::MemoryAllocationError> {
        if data == 0 {
            return self.create_with_context(name, file_type, mode, context);
        }

        Err(SystemError::ENOSYS.into())
    }

    fn symlink(
        &self,
        name: &str,
        target: &str,
    ) -> Result<Arc<dyn IndexNode>, crate::mm::allocation::MemoryAllocationError> {
        self.symlink_with_context(name, target, &vfs::permission::InodeOpContext::legacy())
    }

    fn symlink_with_context(
        &self,
        name: &str,
        target: &str,
        context: &vfs::permission::InodeOpContext,
    ) -> Result<Arc<dyn IndexNode>, crate::mm::allocation::MemoryAllocationError> {
        let _operation = self.begin_operation()?;
        let _io = self.io_lock.lock();
        let _namespace = self.write_namespace();
        let parent_metadata = self.metadata()?;
        self.check_new_name_locked(name)?;
        vfs::permission::check_parent_create_with_acl(&parent_metadata, context, false, || {
            self.access_acl()
        })?;
        let init = vfs::permission::child_inode_init_with_context(
            &parent_metadata,
            vfs::FileType::SymLink,
            InodeMode::S_IRWXUGO,
            context,
        )?;
        let mut guard = self.inner.lock();
        let fs = guard.concret_fs();
        let _reuse = fs.begin_allocation()?;
        let ext4 = &fs.fs;
        let self_arc = guard.self_ref.upgrade().ok_or(SystemError::ENOENT)?;

        let attr = fs.retry_metadata_contention(|| {
            ext4.symlink_with_owner_and_attr(
                guard.inner_inode_num,
                name,
                target,
                another_ext4::InodeOwner {
                    uid: init.uid as u32,
                    gid: init.gid as u32,
                },
            )
        })?;

        let dname = DName::from(name);
        let inode = fs.publish_allocated_inode(
            attr,
            dname.clone(),
            Some(Arc::downgrade(&self_arc)),
            &_reuse,
        )?;
        guard.children.insert(dname, inode.clone());
        drop(guard);
        Ok(inode as Arc<dyn IndexNode>)
    }

    fn read_at(
        &self,
        offset: usize,
        len: usize,
        buf: &mut [u8],
        data: PrivateData,
    ) -> Result<usize, MemoryAllocationError> {
        if self.dax_enabled {
            drop(data);
            let count = len.min(buf.len());
            return self.dax_read_kernel(offset, &mut buf[..count]);
        }
        let _operation = self.begin_operation()?;
        let len = core::cmp::min(len, buf.len());
        let buf = &mut buf[0..len];

        // 关键修复：不要在持有 Ext4 inode 自旋锁期间调用 PageCache::{read,write}。
        // PageCache 读写路径内部会调用 inode.metadata() 获取文件大小：
        // - prepare_read(): inode.metadata()
        // 若此处持有 inode 锁，则会在 metadata() 再次尝试获取同一把锁而自旋死锁。
        let page_cache = {
            let guard = self.inner.lock();
            guard.page_cache.clone()
        };

        if let Some(page_cache) = page_cache {
            // 性能优化：不再每次 read 都同步更新 atime 到磁盘。
            // 这等同于 Linux 的 noatime 挂载选项，避免每次读取引发
            // read_inode + write_inode 的额外磁盘 I/O。
            drop(data);
            let (owner, creator) = MemoryIoSource::current_allocation_owners();
            page_cache.try_read(offset, buf, &owner, &creator)
        } else {
            self.read_direct(offset, len, buf, data).map_err(Into::into)
        }
    }

    fn read_at_with_io_intent(
        &self,
        offset: usize,
        len: usize,
        buf: &mut [u8],
        data: PrivateData,
        intent: vfs::ReadIoIntent,
    ) -> Result<usize, MemoryAllocationError> {
        if self.dax_enabled {
            drop(data);
            let count = len.min(buf.len());
            return self.dax_read_kernel(offset, &mut buf[..count]);
        }
        if intent == vfs::ReadIoIntent::Direct {
            drop(data);
            self.read_direct_kernel(offset, len, buf)
        } else {
            self.read_at(offset, len, buf, data)
        }
    }

    fn user_read_mode(&self) -> vfs::UserReadMode {
        if self.inner.lock().page_cache.is_some() {
            vfs::UserReadMode::Iterator
        } else {
            vfs::UserReadMode::Buffered
        }
    }

    fn read_user_with_io_intent(
        &self,
        offset: usize,
        len: usize,
        writer: &mut crate::syscall::user_buffer::UserBuffer<'_>,
        data: PrivateData,
        intent: vfs::ReadIoIntent,
    ) -> Result<Option<usize>, SystemError> {
        if self.dax_enabled {
            drop(data);
            return self.dax_read_user(offset, len, writer).map(Some);
        }
        if intent == vfs::ReadIoIntent::Direct {
            drop(data);
            self.read_direct_user(offset, len, writer).map(Some)
        } else {
            self.read_user_at(offset, len, writer, data)
        }
    }

    /// Copy resident cache pages directly, using one lazy page of scratch only
    /// when the destination needs a fault. Recovery never replays a user copy.
    fn read_user_at(
        &self,
        offset: usize,
        len: usize,
        writer: &mut crate::syscall::user_buffer::UserBuffer<'_>,
        data: PrivateData,
    ) -> Result<Option<usize>, SystemError> {
        if self.dax_enabled {
            drop(data);
            return self.dax_read_user(offset, len, writer).map(Some);
        }
        let page_cache = self.inner.lock().page_cache.clone();
        let Some(page_cache) = page_cache else {
            return Ok(None);
        };
        drop(data);
        let len = len.min(writer.len());
        let (owner, creator) = MemoryIoSource::current_allocation_owners();
        let mut scratch = vfs::read_buffer::ReadScratch::default();
        let mut total = 0;
        while total < len {
            let position = match offset.checked_add(total) {
                Some(position) => position,
                None if total != 0 => break,
                None => return Err(SystemError::EOVERFLOW),
            };
            // The operation and every PageCache resource guard have returned
            // before recover_io handles a typed charge failure.
            let batch = match vfs::file::File::recover_io(|| {
                let _operation = self.begin_operation()?;
                page_cache.prepare_read_user_batch(position, len - total, &owner, &creator)
            }) {
                Ok(batch) => batch,
                Err(_) if total != 0 => break,
                Err(error) => return Err(error),
            };
            let available = batch.len();
            if available == 0 {
                break;
            }
            let copied = batch.copy_nofault(writer, total);
            total += copied;
            if copied == available {
                continue;
            }

            // All batch pins are gone before allocating or faulting. Re-read
            // just the not-yet-copied source-page suffix into existing scratch;
            // concurrent file changes have ordinary read semantics.
            let position = match offset.checked_add(total) {
                Some(position) => position,
                None if total != 0 => break,
                None => return Err(SystemError::EOVERFLOW),
            };
            let want = (MMArch::PAGE_SIZE - (position & MMArch::PAGE_OFFSET_MASK)).min(len - total);
            let buffer = match scratch.prepare(want) {
                Ok(buffer) => buffer,
                Err(_) if total != 0 => break,
                Err(error) => return Err(error),
            };
            let snapshot = match vfs::file::File::recover_io(|| {
                let _operation = self.begin_operation()?;
                page_cache.try_read(position, buffer, &owner, &creator)
            }) {
                Ok(snapshot) => snapshot,
                Err(_) if total != 0 => break,
                Err(error) => return Err(error),
            };
            if snapshot == 0 {
                break;
            }
            let copied = match writer.write_prefix_to_user(total, &buffer[..snapshot]) {
                Ok(copied) => copied,
                Err(_) if total != 0 => break,
                Err(error) => return Err(error),
            };
            total += copied;
            if copied != snapshot {
                break;
            }
        }
        Ok(Some(total))
    }

    fn read_sync(&self, offset: usize, buf: &mut [u8]) -> Result<usize, SystemError> {
        let _operation = self.begin_operation()?;
        let (fs, inode_num) = {
            let guard = self.inner.lock();
            (guard.concret_fs(), guard.inner_inode_num)
        };
        let file_type = fs
            .retry_metadata_read_contention(|| fs.fs.getattr(inode_num))?
            .ftype;
        match file_type {
            FileType::Directory => Err(SystemError::EISDIR),
            FileType::Unknown => Err(SystemError::EROFS),
            FileType::RegularFile => {
                fs.retry_metadata_read_contention(|| fs.fs.read(inode_num, offset, buf))
            }
            FileType::SymLink => {
                fs.retry_metadata_read_contention(|| fs.fs.readlink(inode_num, offset, buf))
            }
            _ => Err(SystemError::EINVAL),
        }
    }

    fn read_direct(
        &self,
        offset: usize,
        len: usize,
        buf: &mut [u8],
        _data: crate::libs::mutex::MutexGuard<vfs::FilePrivateData>,
    ) -> Result<usize, SystemError> {
        let len = core::cmp::min(len, buf.len());
        let _delalloc_admission = self.close_production_delalloc_admission()?;
        self.drain_delalloc_range_before_eager(offset, len)?;
        self.read_sync(offset, &mut buf[0..len])
    }

    fn write_at(
        &self,
        offset: usize,
        len: usize,
        buf: &[u8],
        data: PrivateData,
    ) -> Result<usize, MemoryAllocationError> {
        let mut publish = || {};
        let mut stage = vfs::WritePrivilegeStage::new(&mut publish);
        self.write_at_with_privilege_stage(offset, len, buf, data, &mut stage)
    }

    fn write_at_with_privilege_stage(
        &self,
        offset: usize,
        len: usize,
        buf: &[u8],
        data: PrivateData,
        stage: &mut vfs::WritePrivilegeStage<'_>,
    ) -> Result<usize, MemoryAllocationError> {
        self.write_at_with_inode_context(
            offset,
            len,
            buf,
            data,
            &vfs::permission::InodeOpContext::legacy(),
            stage,
        )
    }

    fn write_at_with_inode_context(
        &self,
        offset: usize,
        len: usize,
        buf: &[u8],
        data: PrivateData,
        context: &vfs::permission::InodeOpContext,
        stage: &mut vfs::WritePrivilegeStage<'_>,
    ) -> Result<usize, MemoryAllocationError> {
        self.write_primary_with_inode_context(
            offset,
            len,
            vfs::PrimaryWriteSource::Kernel(buf),
            crate::filesystem::vfs::WriteOperation::USER_BUFFERED,
            data,
            context,
            stage,
        )
        .map(|result| result.written_len)
    }

    fn write_primary_with_privilege_stage(
        &self,
        offset: usize,
        len: usize,
        source: vfs::PrimaryWriteSource<'_, '_>,
        operation: crate::filesystem::vfs::WriteOperation,
        data: PrivateData,
        stage: &mut vfs::WritePrivilegeStage<'_>,
    ) -> Result<vfs::PrimaryWriteResult, MemoryAllocationError> {
        self.write_primary_with_inode_context(
            offset,
            len,
            source,
            operation,
            data,
            &vfs::permission::InodeOpContext::legacy(),
            stage,
        )
    }

    fn write_primary_with_inode_context(
        &self,
        offset: usize,
        len: usize,
        source: vfs::PrimaryWriteSource<'_, '_>,
        operation: crate::filesystem::vfs::WriteOperation,
        data: PrivateData,
        context: &vfs::permission::InodeOpContext,
        stage: &mut vfs::WritePrivilegeStage<'_>,
    ) -> Result<vfs::PrimaryWriteResult, MemoryAllocationError> {
        let len = match &source {
            vfs::PrimaryWriteSource::Kernel(buffer) => len.min(buffer.len()),
            vfs::PrimaryWriteSource::User(..) => len,
        };
        if len == 0 {
            return Ok(vfs::PrimaryWriteResult::new(0));
        }
        drop(data);
        let (owner, creator) = MemoryIoSource::current_allocation_owners();
        let _operation = self.begin_operation()?;
        let size_change = self.size_change_lock.read();
        self.remove_write_privileges_locked(context, stage)?;
        if matches!(operation.io, vfs::WriteIoIntent::Direct { .. }) {
            self.prepare_direct_write_times()?;
            let alignment = 1usize << self.inner.lock().concret_fs().gendisk.block_size_log2();
            operation.io.check_alignment(offset | len, alignment)?;
            return source
                .write_chunks(len, |relative, buffer| {
                    let count = buffer.len() & !(alignment - 1);
                    if count == 0 {
                        return Err(SystemError::EFAULT.into());
                    }
                    self.write_direct_data_locked(
                        offset.checked_add(relative).ok_or(SystemError::EFBIG)?,
                        &buffer[..count],
                    )
                    .map_err(Into::into)
                })
                .map(vfs::PrimaryWriteResult::new);
        }
        source
            .write_chunks(len, |relative, buffer| {
                self.write_data_locked(
                    offset.checked_add(relative).ok_or(SystemError::EFBIG)?,
                    buffer.len(),
                    buffer,
                    &size_change,
                    &owner,
                    &creator,
                )
            })
            .map(vfs::PrimaryWriteResult::new)
    }

    fn write_sync(&self, offset: usize, buf: &[u8]) -> Result<usize, SystemError> {
        // Writeback is replaying already-authorized data. It must neither
        // reacquire size_change_lock nor clear newly installed capabilities.
        self.write_eager_data(offset, buf)
    }

    fn write_direct(
        &self,
        offset: usize,
        len: usize,
        buf: &[u8],
        data: MutexGuard<FilePrivateData>,
    ) -> Result<usize, SystemError> {
        let mut publish = || {};
        let mut stage = vfs::WritePrivilegeStage::new(&mut publish);
        self.write_direct_with_privilege_stage(offset, len, buf, data, &mut stage)
    }

    fn write_direct_with_privilege_stage(
        &self,
        offset: usize,
        len: usize,
        buf: &[u8],
        data: PrivateData,
        stage: &mut vfs::WritePrivilegeStage<'_>,
    ) -> Result<usize, SystemError> {
        self.write_direct_with_inode_context(
            offset,
            len,
            buf,
            data,
            &vfs::permission::InodeOpContext::legacy(),
            stage,
        )
    }

    fn write_direct_with_inode_context(
        &self,
        offset: usize,
        len: usize,
        buf: &[u8],
        _data: MutexGuard<FilePrivateData>,
        context: &vfs::permission::InodeOpContext,
        stage: &mut vfs::WritePrivilegeStage<'_>,
    ) -> Result<usize, SystemError> {
        let _operation = self.begin_operation()?;
        let _size_change = self.size_change_lock.read();
        let len = core::cmp::min(len, buf.len());
        if len == 0 {
            return Ok(0);
        }
        self.remove_write_privileges_locked(context, stage)?;
        self.prepare_direct_write_times()?;
        self.write_direct_data_locked(offset, &buf[0..len])
    }

    fn fs(&self) -> Arc<dyn vfs::FileSystem> {
        self.inner.lock().concret_fs()
    }

    fn as_any_ref(&self) -> &dyn core::any::Any {
        self
    }

    fn supports_parallel_lookup(&self) -> bool {
        true
    }

    fn find(&self, name: &str) -> Result<Arc<dyn IndexNode>, SystemError> {
        let _operation = self.begin_operation()?;
        let version = self.namespace_lock.read();
        let cached_child = |guard: &Ext4Inode| {
            let child = guard.children.get(name).cloned();
            if child.is_none() && guard.last_miss.matches(*version, name) {
                return Err(SystemError::ENOENT);
            }
            Ok(child)
        };
        let (fs, child) = {
            let guard = self.inner.lock();
            (guard.concret_fs(), cached_child(&guard)?)
        };
        if let Some(child) = child.filter(|child| fs.validate_inode(child).is_ok()) {
            return Ok(child);
        }

        let names = self
            .inner
            .lock()
            .lookup_names
            .get_or_insert_with(Default::default)
            .clone();
        names.with(name.as_bytes(), || {
            let (inode_num, parent, child) = {
                let guard = self.inner.lock();
                (
                    guard.inner_inode_num,
                    guard.self_ref.clone(),
                    cached_child(&guard)?,
                )
            };
            if let Some(child) = child {
                if fs.validate_inode(&child).is_ok() {
                    return Ok(child as Arc<dyn IndexNode>);
                }
                // The directory read lock excludes mutations and the name
                // guard excludes competing publication of this entry.
                self.inner.lock().children.remove(name);
            }

            let Some(next_inode) =
                fs.retry_metadata_read_contention(|| fs.fs.lookup_optional(inode_num, name))?
            else {
                self.inner.lock().last_miss.remember(*version, name);
                return Err(SystemError::ENOENT);
            };
            let dname = DName::from(name);
            let inode = fs.get_or_create_inode(next_inode, dname.clone(), Some(parent))?;
            self.inner.lock().children.insert(dname, inode.clone());
            Ok(inode)
        })
    }

    fn cached_find(&self, name: &str) -> Result<Arc<dyn IndexNode>, SystemError> {
        let _operation = self.lifecycle.try_begin_operation()?;
        let _namespace = self
            .namespace_lock
            .try_read()
            .ok_or(SystemError::EAGAIN_OR_EWOULDBLOCK)?;
        let (fs, child) = {
            let guard = self
                .inner
                .try_lock()
                .map_err(|_| SystemError::EAGAIN_OR_EWOULDBLOCK)?;
            let child = guard
                .children
                .get(name)
                .cloned()
                .ok_or(SystemError::EAGAIN_OR_EWOULDBLOCK)?;
            (guard.concret_fs(), child)
        };
        fs.validate_inode_cached(&child)
            .map_err(|_| SystemError::EAGAIN_OR_EWOULDBLOCK)?;
        Ok(child)
    }

    fn parent(&self) -> Result<Arc<dyn IndexNode>, SystemError> {
        // 只有目录才有父目录的概念
        // 先检查当前inode是否为目录
        let guard = self.inner.lock();

        // 如果存储了父级指针，直接返回
        if let Some(parent) = guard.parent.upgrade() {
            return Ok(parent);
        }

        Err(SystemError::ENOENT)
    }

    fn list(&self) -> Result<Vec<String>, SystemError> {
        let (_, entries) = self.directory_records()?;
        Ok(entries.into_iter().map(|entry| entry.name()).collect())
    }

    fn directory_hints(&self) -> Result<Option<vfs::DirectoryHints>, SystemError> {
        let (version, records) = self.directory_records()?;
        let mut entries = Vec::new();
        entries
            .try_reserve_exact(records.len())
            .map_err(|_| SystemError::ENOMEM)?;
        for record in records {
            let mut name = Vec::new();
            name.try_reserve_exact(record.name_bytes().len())
                .map_err(|_| SystemError::ENOMEM)?;
            name.extend_from_slice(record.name_bytes());
            entries.push(vfs::DirectoryHint {
                name,
                key: record.inode(),
                d_type: Self::directory_type(record.file_type()),
            });
        }
        Ok(Some(vfs::DirectoryHints { version, entries }))
    }

    fn resolve_directory_hint(
        &self,
        version: u64,
        hint: &vfs::DirectoryHint,
    ) -> Result<Option<(InodeId, u8)>, SystemError> {
        let _operation = self.begin_operation()?;
        let current = self.namespace_lock.read();
        let (fs, parent) = {
            let guard = self.inner.lock();
            (guard.concret_fs(), guard.inner_inode_num)
        };
        let (key, d_type) = if version != u64::MAX && *current == version {
            (hint.key, hint.d_type)
        } else if core::str::from_utf8(&hint.name).is_ok() {
            return Ok(None);
        } else {
            // Ordinary lookup only accepts UTF-8. Revalidate a byte name
            // against the current on-disk entries under the same read lock.
            let records = fs.retry_metadata_read_contention(|| fs.fs.listdir(parent))?;
            let record = records
                .iter()
                .find(|r| r.name_bytes() == hint.name.as_slice())
                .ok_or(SystemError::ENOENT)?;
            (record.inode(), Self::directory_type(record.file_type()))
        };
        Ok(fs.directory_inode_id(key)?.map(|id| (id, d_type)))
    }

    fn link(
        &self,
        name: &str,
        other: &Arc<dyn IndexNode>,
    ) -> Result<(), crate::mm::allocation::MemoryAllocationError> {
        self.link_with_inode_context(name, other, &vfs::permission::InodeOpContext::legacy())
    }

    fn link_with_inode_context(
        &self,
        name: &str,
        other: &Arc<dyn IndexNode>,
        context: &vfs::permission::InodeOpContext,
    ) -> Result<(), crate::mm::allocation::MemoryAllocationError> {
        let _operation = self.begin_operation()?;
        let _io = self.io_lock.lock();
        let _namespace = self.write_namespace();
        let mut guard = self.inner.lock();
        let fs = guard.concret_fs();
        let ext4 = &fs.fs;
        let inode_num = guard.inner_inode_num;

        let other_arc = other
            .clone()
            .downcast_arc::<LockedExt4Inode>()
            .ok_or(SystemError::EINVAL)?;
        let other_fs = other_arc.inner.lock().concret_fs();
        if !Arc::ptr_eq(&fs, &other_fs) {
            return Err(SystemError::EXDEV.into());
        }
        let other_lifecycle = other_arc.lifecycle().clone();
        let _link_mutation = other_lifecycle.lock_link_mutation();
        let _other_operation = other_arc.begin_operation()?;
        let other_inode_num = other_arc.inner.lock().inner_inode_num;

        let my_attr = fs.retry_metadata_read_contention(|| ext4.getattr(inode_num))?;
        let other_attr = fs.retry_metadata_read_contention(|| ext4.getattr(other_inode_num))?;

        if my_attr.ftype != another_ext4::FileType::Directory {
            return Err(SystemError::ENOTDIR.into());
        }

        if other_attr.ftype == another_ext4::FileType::Directory {
            return Err(SystemError::EISDIR.into());
        }

        if other_attr.links == 0 && !other_arc.tmpfile_linkable.load(Ordering::Acquire) {
            return Err(SystemError::ENOENT.into());
        }

        if fs
            .retry_metadata_read_contention(|| ext4.lookup(inode_num, name))
            .is_ok()
        {
            return Err(SystemError::EEXIST.into());
        }

        let parent = Self::metadata_from_attr(
            &fs,
            guard.vfs_inode_id,
            guard.cached_file_size,
            guard.cached_times,
            my_attr,
        );
        let source = Self::metadata_from_attr(
            &fs,
            guard.vfs_inode_id,
            None,
            guard.cached_times,
            other_attr,
        );
        vfs::permission::check_parent_create_with_acl(&parent, context, false, || {
            guard.access_acl()
        })?;
        vfs::permission::check_inode_link_source(&source, context)?;

        fs.retry_metadata_contention(|| ext4.link(other_inode_num, inode_num, name))?;
        other_arc.tmpfile_linkable.store(false, Ordering::Release);
        if source.nlinks == 0 {
            // The orphan-del transaction made this inode live again. Discard
            // the one-shot capability published by its previous final unlink
            // before the fd retention that enabled AT_EMPTY_PATH can vanish.
            other_arc.cancel_deferred_reclaim_after_relink();
        }

        let dname = DName::from(name);
        guard.children.insert(dname, other_arc);

        Ok(())
    }

    fn unlink(
        &self,
        name: &str,
    ) -> Result<vfs::LinkRemovalOutcome, crate::mm::allocation::MemoryAllocationError> {
        self.unlink_with_operation_context(
            name,
            &crate::filesystem::vfs::permission::InodeOpContext::legacy(),
        )
        .map_err(Into::into)
    }

    fn unlink_with_inode_context(
        &self,
        name: &str,
        mutation: &crate::filesystem::vfs::mount::DentryMutationContext<'_>,
        context: &crate::filesystem::vfs::permission::InodeOpContext,
    ) -> Result<vfs::LinkRemovalOutcome, crate::mm::allocation::MemoryAllocationError> {
        mutation.ensure_locked();
        self.unlink_with_operation_context(name, context)
            .map_err(Into::into)
    }

    fn metadata(&self) -> Result<vfs::Metadata, SystemError> {
        self.read_metadata(false)
    }

    fn stat_metadata(&self) -> Result<vfs::Metadata, SystemError> {
        self.read_metadata(true)
    }

    fn cached_metadata(&self) -> Result<vfs::Metadata, SystemError> {
        let _operation = self.lifecycle.try_begin_operation()?;
        let (fs, inode_num, vfs_inode_id, cached_size) = {
            let guard = self
                .inner
                .try_lock()
                .map_err(|_| SystemError::EAGAIN_OR_EWOULDBLOCK)?;
            (
                guard.concret_fs(),
                guard.inner_inode_num,
                guard.vfs_inode_id,
                guard.cached_file_size,
            )
        };
        let attr = fs
            .fs
            .getattr_for_operation_cached(inode_num)
            .map_err(|error| {
                if error.code() == another_ext4::ErrCode::ERANGE {
                    SystemError::EOVERFLOW
                } else {
                    error.into()
                }
            })?
            .ok_or(SystemError::EAGAIN_OR_EWOULDBLOCK)?;
        let cached_times = self
            .inner
            .try_lock()
            .map_err(|_| SystemError::EAGAIN_OR_EWOULDBLOCK)?
            .cached_times;
        Ok(Self::metadata_from_attr(
            &fs,
            vfs_inode_id,
            cached_size,
            cached_times,
            attr,
        ))
    }

    fn cached_identity(&self) -> Option<vfs::InodeIdentity> {
        let _operation = self.lifecycle.try_begin_operation().ok()?;
        let inode = self.inner.try_lock().ok()?;
        Some(vfs::InodeIdentity {
            dev_id: inode.concret_fs().raw_dev.data() as usize,
            inode_id: inode.vfs_inode_id,
        })
    }

    fn close(&self, _: PrivateData) -> Result<(), SystemError> {
        Ok(())
    }

    fn sync(&self) -> Result<(), SystemError> {
        let _operation = self.begin_operation()?;
        let fs = self.inner.lock().concret_fs();
        let _journal_sync = fs.begin_journal_sync();
        let snapshot = if let Some(page_cache) = self.page_cache() {
            let (snapshot, range) =
                page_cache
                    .manager()
                    .start_writeback_range_with_freeze(0, usize::MAX, || {
                        self.freeze_metadata(false)
                    })?;
            range.wait_for_completion()?;
            snapshot
        } else {
            self.freeze_metadata(false)?
        };
        self.flush_frozen_metadata(snapshot)?;
        let fs = self.inner.lock().concret_fs();
        fs.finish_sync_durability_boundary()
            .map_err(SystemError::from)
    }

    fn datasync(&self) -> Result<(), SystemError> {
        let _operation = self.begin_operation()?;
        let fs = self.inner.lock().concret_fs();
        let _journal_sync = fs.begin_journal_sync();
        let snapshot = if let Some(page_cache) = self.page_cache() {
            let (snapshot, range) =
                page_cache
                    .manager()
                    .start_writeback_range_with_freeze(0, usize::MAX, || {
                        self.freeze_metadata(true)
                    })?;
            range.wait_for_completion()?;
            snapshot
        } else {
            self.freeze_metadata(true)?
        };
        self.flush_frozen_metadata(snapshot)?;
        let fs = self.inner.lock().concret_fs();
        fs.finish_sync_durability_boundary()
            .map_err(SystemError::from)
    }

    fn sync_file(
        &self,
        datasync: bool,
        _data: PrivateData,
    ) -> Result<(), crate::mm::allocation::MemoryAllocationError> {
        if datasync {
            self.datasync().map_err(Into::into)
        } else {
            self.sync().map_err(Into::into)
        }
    }

    fn sync_file_range(
        &self,
        start: usize,
        end: usize,
        datasync: bool,
        _data: PrivateData,
    ) -> Result<(), crate::mm::allocation::MemoryAllocationError> {
        // This regular-file operation does not use OFD private state. A loop
        // flush may wait for backing writeback queued behind a worker that
        // needs to read through this same OFD: retaining its lock would make
        // that worker and the flush wait for each other.
        drop(_data);
        let _operation = self.begin_operation()?;
        let fs = self.inner.lock().concret_fs();
        let _journal_sync = fs.begin_journal_sync();
        let snapshot = if let Some(page_cache) = self.page_cache() {
            let start_index = start >> MMArch::PAGE_SHIFT;
            let end_index = end >> MMArch::PAGE_SHIFT;
            let (snapshot, range) = page_cache.manager().start_writeback_range_with_freeze(
                start_index,
                end_index,
                || self.freeze_metadata(datasync),
            )?;
            range.wait_for_completion()?;
            snapshot
        } else {
            self.freeze_metadata(datasync)?
        };
        self.flush_frozen_metadata(snapshot)?;
        let fs = self.inner.lock().concret_fs();
        fs.finish_sync_durability_boundary()
            .map_err(SystemError::from)
            .map_err(Into::into)
    }

    fn write_inode(&self, _wbc: &vfs::WritebackControl) -> Result<(), vfs::WritebackError> {
        self.flush_metadata(false)
    }

    fn page_cache(&self) -> Option<Arc<PageCache>> {
        self.inner.lock().page_cache.clone()
    }

    fn set_metadata(
        &self,
        metadata: &vfs::Metadata,
    ) -> Result<(), crate::mm::allocation::MemoryAllocationError> {
        let requested_size = metadata.size.max(0) as usize;
        let _operation = self.begin_operation()?;
        let (type_fs, type_inode_num) = {
            let guard = self.inner.lock();
            (guard.concret_fs(), guard.inner_inode_num)
        };
        let actual_type = type_fs
            .retry_metadata_read_contention(|| type_fs.fs.getattr(type_inode_num))?
            .ftype;
        let lifecycle = self.lifecycle().clone();
        // Only real size changes need to preserve the orphan/link role across
        // begin/finish. Directory attribute restoration must not take its
        // lifecycle lock before io_lock: rename takes parent io locks first.
        let _link_mutation =
            (actual_type == FileType::RegularFile).then(|| lifecycle.lock_link_mutation());
        let size_change = self.size_change_lock.write();
        let _delalloc_admission = self.close_production_delalloc_admission()?;
        self.drain_delalloc_before_eager()?;
        let mode = metadata.mode.union(InodeMode::from(metadata.file_type));

        let to_ext4_time =
            |time: &PosixTimeSpec| -> u32 { time.tv_sec.max(0).min(u32::MAX as i64) as u32 };

        let (fs, inode_num, before_atime_version, before_mtime_version, before_ctime_version) = {
            let guard = self.inner.lock();
            (
                guard.concret_fs(),
                guard.inner_inode_num,
                guard.cached_atime_version,
                guard.cached_mtime_version,
                guard.cached_ctime_version,
            )
        };
        {
            let _io = self.io_lock.lock();
            let _metadata_commit = self.metadata_commit_lock.lock();
            let actual_type = fs
                .retry_metadata_read_contention(|| fs.fs.getattr(inode_num))?
                .ftype;
            if actual_type != FileType::RegularFile {
                // Full snapshots used by overlay copy-up carry an inode size,
                // but restoring attributes of a directory/symlink/device is
                // not a truncate request (Linux ovl_set_attr has no ATTR_SIZE).
                let mut attributes = metadata.clone();
                attributes.file_type = Self::file_type(actual_type);
                attributes.mode.remove(InodeMode::S_IFMT);
                return self
                    .set_masked_metadata_using(
                        &attributes,
                        SetMetadataMask::MODE
                            | SetMetadataMask::UID
                            | SetMetadataMask::GID
                            | SetMetadataMask::ATIME
                            | SetMetadataMask::MTIME
                            | SetMetadataMask::CTIME,
                        None,
                        |fs, id, prepared| {
                            self.commit_setattr(
                                fs,
                                id,
                                another_ext4::SetAttr {
                                    crtime: Some(to_ext4_time(&metadata.btime)),
                                    ..*prepared
                                },
                            )
                        },
                    )
                    .map_err(Into::into);
            }
        }
        let next_atime_version = before_atime_version
            .checked_add(1)
            .ok_or(SystemError::EOVERFLOW)?;
        let next_mtime_version = before_mtime_version
            .checked_add(1)
            .ok_or(SystemError::EOVERFLOW)?;
        let next_ctime_version = before_ctime_version
            .checked_add(1)
            .ok_or(SystemError::EOVERFLOW)?;
        self.commit_size_mutation(
            &size_change,
            &fs,
            inode_num,
            requested_size,
            |previous_size| {
                let _metadata_commit = self.metadata_commit_lock.lock();
                let ext4 = &fs.fs;
                let receipt = fs.retry_metadata_contention(|| {
                    ext4.begin_size_change(
                        inode_num,
                        previous_size,
                        &another_ext4::SetAttr {
                            mode: Some(another_ext4::InodeMode::from_bits_truncate(
                                mode.bits() as u16
                            )),
                            uid: Some(metadata.uid as u32),
                            gid: Some(metadata.gid as u32),
                            size: Some(requested_size as u64),
                            atime: Some(to_ext4_time(&metadata.atime)),
                            mtime: Some(to_ext4_time(&metadata.mtime)),
                            ctime: Some(to_ext4_time(&metadata.ctime)),
                            crtime: Some(to_ext4_time(&metadata.btime)),
                        },
                    )
                })?;
                {
                    let mut guard = self.inner.lock();
                    guard.cached_file_size = Some(requested_size as u64);
                    guard.dirty_state.remove(InodeDirtyState::SIZE_DIRTY);
                    if guard.cached_atime_version == before_atime_version {
                        guard.cached_times.atime = to_ext4_time(&metadata.atime);
                        guard.cached_atime_version = next_atime_version;
                        guard.durable_atime_version = guard.cached_atime_version;
                        guard.dirty_state.remove(InodeDirtyState::ATIME_DIRTY);
                    }
                    if guard.cached_mtime_version == before_mtime_version {
                        guard.cached_times.mtime = to_ext4_time(&metadata.mtime);
                        guard.cached_mtime_version = next_mtime_version;
                        guard.durable_mtime_version = guard.cached_mtime_version;
                        guard.dirty_state.remove(InodeDirtyState::MTIME_DIRTY);
                    }
                    if guard.cached_ctime_version == before_ctime_version {
                        guard.cached_times.ctime = to_ext4_time(&metadata.ctime);
                        guard.cached_ctime_version = next_ctime_version;
                        guard.durable_ctime_version = guard.cached_ctime_version;
                        guard.dirty_state.remove(InodeDirtyState::CTIME_DIRTY);
                    }
                }
                Ok(receipt)
            },
        )?;
        self.release_clean_metadata_queue_owner(&fs);

        Ok(())
    }

    fn set_metadata_masked(
        &self,
        metadata: &vfs::Metadata,
        mask: SetMetadataMask,
    ) -> Result<(), crate::mm::allocation::MemoryAllocationError> {
        if mask.is_empty() {
            return Ok(());
        }
        let _operation = self.begin_operation()?;
        let _size_change = self.size_change_lock.write();
        let _delalloc_admission = self.close_production_delalloc_admission()?;
        self.drain_delalloc_before_eager()?;
        let _io_guard = self.io_lock.lock();
        let _metadata_commit = self.metadata_commit_lock.lock();
        self.set_masked_metadata_locked(metadata, mask, None)
            .map_err(Into::into)
    }

    fn update_metadata_masked(
        &self,
        update: &mut vfs::MetadataUpdate<'_>,
    ) -> Result<SetMetadataMask, crate::mm::allocation::MemoryAllocationError> {
        let _operation = self.begin_operation()?;
        let _size_change = self.size_change_lock.write();
        let _delalloc_admission = self.close_production_delalloc_admission()?;
        self.drain_delalloc_before_eager()?;
        let _io_guard = self.io_lock.lock();
        let _metadata_commit = self.metadata_commit_lock.lock();
        // metadata() does not acquire either mutation lock. Mode/owner setters
        // cannot intervene between this raw snapshot and the masked commit.
        let current = self.metadata()?;
        let (requested, mask) = update(&current)?;
        if !mask.is_empty() {
            self.set_masked_metadata_locked(&requested, mask, None)?;
        }
        Ok(mask)
    }

    fn update_atime(&self, now: PosixTimeSpec, relatime: bool) -> Result<(), SystemError> {
        let atime = now.tv_sec.max(0).min(u32::MAX as i64) as u32;
        let now = PosixTimeSpec::new(atime.into(), 0);
        let self_arc = {
            let guard = self.inner.lock();
            let times = guard.cached_times;
            if !vfs::should_update_atime(
                PosixTimeSpec::new(times.atime.into(), 0),
                PosixTimeSpec::new(times.mtime.into(), 0),
                PosixTimeSpec::new(times.ctime.into(), 0),
                now,
                relatime,
            ) {
                return Ok(());
            }
            guard.self_ref.upgrade().ok_or(SystemError::ENOENT)?
        };
        Ext4FileSystem::mark_inode_atime_dirty(&self_arc, atime, relatime)
    }

    fn resize(&self, len: usize) -> Result<(), crate::mm::allocation::MemoryAllocationError> {
        self.resize_with_operation(len, None)
            .map(|_| ())
            .map_err(Into::into)
    }

    fn resize_with_metadata(
        &self,
        len: usize,
        lock_owner: u64,
        metadata: &vfs::Metadata,
        mask: SetMetadataMask,
    ) -> Result<(), crate::mm::allocation::MemoryAllocationError> {
        self.resize_with_metadata_context(
            len,
            lock_owner,
            metadata,
            mask,
            &vfs::permission::InodeOpContext::legacy(),
        )
        .map(|_| ())
    }

    fn resize_with_metadata_context(
        &self,
        len: usize,
        _lock_owner: u64,
        metadata: &vfs::Metadata,
        mask: SetMetadataMask,
        context: &vfs::permission::InodeOpContext,
    ) -> Result<SetMetadataMask, crate::mm::allocation::MemoryAllocationError> {
        self.resize_with_operation(len, Some((metadata, mask, context)))
            .map_err(Into::into)
    }

    fn resize_file_with_metadata(
        &self,
        len: usize,
        lock_owner: u64,
        data: MutexGuard<FilePrivateData>,
        metadata: &vfs::Metadata,
        mask: SetMetadataMask,
    ) -> Result<(), crate::mm::allocation::MemoryAllocationError> {
        self.resize_file_with_metadata_context(
            len,
            lock_owner,
            data,
            metadata,
            mask,
            &vfs::permission::InodeOpContext::legacy(),
        )
        .map(|_| ())
    }

    fn resize_file_with_metadata_context(
        &self,
        len: usize,
        lock_owner: u64,
        data: MutexGuard<FilePrivateData>,
        metadata: &vfs::Metadata,
        mask: SetMetadataMask,
        context: &vfs::permission::InodeOpContext,
    ) -> Result<SetMetadataMask, crate::mm::allocation::MemoryAllocationError> {
        drop(data);
        self.resize_with_metadata_context(len, lock_owner, metadata, mask, context)
    }

    fn resize_open_truncate_with_inode_context(
        &self,
        len: usize,
        lock_owner: u64,
        data: MutexGuard<FilePrivateData>,
        truncate: &vfs::OpenTruncateContext,
        context: &vfs::permission::InodeOpContext,
    ) -> Result<SetMetadataMask, crate::mm::allocation::MemoryAllocationError> {
        self.resize_file_with_metadata_context(
            len,
            lock_owner,
            data,
            &truncate.requested,
            truncate.mask,
            context,
        )
    }

    fn fallocate_resize_atomic(
        &self,
        offset: usize,
        requested_end: usize,
        lock_owner: u64,
    ) -> Result<SetMetadataMask, crate::mm::allocation::MemoryAllocationError> {
        self.fallocate_resize_atomic_with_inode_context(
            offset,
            requested_end,
            lock_owner,
            &vfs::permission::InodeOpContext::legacy(),
        )
    }

    fn fallocate_resize_atomic_with_inode_context(
        &self,
        offset: usize,
        requested_end: usize,
        _lock_owner: u64,
        context: &vfs::permission::InodeOpContext,
    ) -> Result<SetMetadataMask, crate::mm::allocation::MemoryAllocationError> {
        let len = requested_end
            .checked_sub(offset)
            .ok_or(SystemError::EINVAL)?;
        let mut publish = || {};
        let mut attrib = vfs::AttribStageObserver::new(&mut publish);
        self.fallocate_with_context(0, offset, len, &mut attrib, context)
            .map_err(Into::into)
    }

    fn resize_with_metadata_result(
        &self,
        len: usize,
        lock_owner: u64,
        metadata: &vfs::Metadata,
        mask: SetMetadataMask,
    ) -> Result<SetMetadataMask, crate::mm::allocation::MemoryAllocationError> {
        self.resize_with_metadata_context(
            len,
            lock_owner,
            metadata,
            mask,
            &vfs::permission::InodeOpContext::legacy(),
        )
    }

    fn resize_file_with_metadata_result(
        &self,
        len: usize,
        lock_owner: u64,
        data: MutexGuard<FilePrivateData>,
        metadata: &vfs::Metadata,
        mask: SetMetadataMask,
    ) -> Result<SetMetadataMask, crate::mm::allocation::MemoryAllocationError> {
        self.resize_file_with_metadata_context(
            len,
            lock_owner,
            data,
            metadata,
            mask,
            &vfs::permission::InodeOpContext::legacy(),
        )
    }

    fn resize_open_truncate_result(
        &self,
        len: usize,
        lock_owner: u64,
        data: MutexGuard<FilePrivateData>,
        truncate: &vfs::OpenTruncateContext,
    ) -> Result<SetMetadataMask, crate::mm::allocation::MemoryAllocationError> {
        self.resize_open_truncate_with_inode_context(
            len,
            lock_owner,
            data,
            truncate,
            &vfs::permission::InodeOpContext::legacy(),
        )
    }

    fn fallocate_file(
        &self,
        mode: i32,
        offset: usize,
        len: usize,
        lock_owner: u64,
        attrib: &mut crate::filesystem::vfs::AttribStageObserver<'_>,
        data: MutexGuard<FilePrivateData>,
    ) -> Result<(), crate::mm::allocation::MemoryAllocationError> {
        self.fallocate_file_with_inode_context(
            mode,
            offset,
            len,
            lock_owner,
            attrib,
            data,
            &vfs::permission::InodeOpContext::legacy(),
        )
    }

    fn fallocate_file_with_inode_context(
        &self,
        mode: i32,
        offset: usize,
        len: usize,
        _lock_owner: u64,
        attrib: &mut crate::filesystem::vfs::AttribStageObserver<'_>,
        data: MutexGuard<FilePrivateData>,
        context: &vfs::permission::InodeOpContext,
    ) -> Result<(), crate::mm::allocation::MemoryAllocationError> {
        drop(data);
        self.fallocate_with_context(mode, offset, len, attrib, context)
            .map(|_| ())
            .map_err(Into::into)
    }

    fn truncate(&self, len: usize) -> Result<(), crate::mm::allocation::MemoryAllocationError> {
        // 复用 resize 的实现
        self.resize(len)
    }

    fn rmdir(&self, name: &str) -> Result<(), crate::mm::allocation::MemoryAllocationError> {
        self.rmdir_with_operation_context(
            name,
            &crate::filesystem::vfs::permission::InodeOpContext::legacy(),
        )
        .map_err(Into::into)
    }

    fn rmdir_with_inode_context(
        &self,
        name: &str,
        mutation: &crate::filesystem::vfs::mount::DentryMutationContext<'_>,
        context: &crate::filesystem::vfs::permission::InodeOpContext,
    ) -> Result<(), crate::mm::allocation::MemoryAllocationError> {
        mutation.ensure_locked();
        self.rmdir_with_operation_context(name, context)
            .map_err(Into::into)
    }

    fn dname(&self) -> Result<DName, SystemError> {
        Ok(self.inner.lock().dname.clone())
    }

    fn supports_posix_acl(&self) -> bool {
        true
    }

    fn access_acl(&self) -> Result<Option<Arc<vfs::PosixAcl>>, SystemError> {
        let _operation = self.begin_operation()?;
        self.inner.lock().access_acl()
    }

    fn getxattr(&self, name: &[u8], buf: &mut [u8]) -> Result<usize, SystemError> {
        let _operation = self.begin_operation()?;
        let mut guard = self.inner.lock();
        if name == vfs::posix_acl::ACCESS {
            return guard
                .access_acl()?
                .ok_or(SystemError::ENODATA)?
                .write_xattr(buf);
        }
        let fs = guard.concret_fs();
        let ext4 = &fs.fs;
        let inode_num = guard.inner_inode_num;

        if name == vfs::posix_acl::DEFAULT {
            return fs
                .retry_metadata_read_contention(|| {
                    ext4.with_xattr_value(inode_num, name, super::acl::from_disk)
                })??
                .ok_or(SystemError::ENODATA)?
                .write_xattr(buf);
        }
        fs.retry_metadata_read_contention(|| ext4.getxattr(inode_num, name, buf))
    }

    fn listxattr(&self, buf: &mut [u8]) -> Result<usize, SystemError> {
        let _operation = self.begin_operation()?;
        let guard = self.inner.lock();
        let fs = guard.concret_fs();
        let ext4 = &fs.fs;
        let inode_num = guard.inner_inode_num;

        fs.retry_metadata_read_contention(|| ext4.listxattr(inode_num, buf))
    }

    fn mutate_xattr(
        &self,
        name: &[u8],
        mutation: vfs::XattrMutation<'_>,
        check: Option<&vfs::XattrWriteCheck<'_>>,
    ) -> Result<usize, crate::mm::allocation::MemoryAllocationError> {
        let _operation = self.begin_operation()?;
        let _size_change = self.size_change_lock.write();
        // Invalidate before any lower mutation, including failed attempts.
        self.write_capability_absent.store(false, Ordering::Relaxed);
        let is_acl = vfs::posix_acl::is_acl(name);
        // Namespace commits recheck the parent mode and access ACL under
        // io_lock. Publish ACL changes in the same order as chmod/chown.
        let _io = is_acl.then(|| self.io_lock.lock());
        let _metadata_commit = is_acl.then(|| self.metadata_commit_lock.lock());
        let guard = self.inner.lock();
        let fs = guard.concret_fs();
        let inode_num = guard.inner_inode_num;
        let attr = fs.retry_metadata_read_contention(|| fs.fs.getattr(inode_num))?;

        let metadata = Self::metadata_from_attr(
            &fs,
            guard.vfs_inode_id,
            guard.cached_file_size,
            guard.cached_times,
            attr,
        );
        // size_change_lock serializes mode, ownership and ACL changes. A
        // permission callback may consult this inode's cached access ACL.
        drop(guard);
        if let Some(check) = check {
            check(&metadata)?;
        }
        if metadata.file_type == vfs::FileType::SymLink {
            return Err(SystemError::EPERM.into());
        }
        if is_acl {
            let acl = match mutation {
                vfs::XattrMutation::Set(value, _) => vfs::posix_acl::PosixAcl::from_xattr(value)?,
                vfs::XattrMutation::Remove => None,
            };
            let default = name == vfs::posix_acl::DEFAULT;
            if default && metadata.file_type != vfs::FileType::Dir {
                return if acl.is_some() {
                    Err(SystemError::EACCES.into())
                } else {
                    Ok(0)
                };
            }
            let cred = ProcessManager::current_cred();
            if !cred.is_owner_or_capable(&metadata) {
                return Err(SystemError::EPERM.into());
            }
            let mut perm = None;
            let mut keep = true;
            if let Some(acl) = acl.as_ref().filter(|_| !default) {
                let (bits, extended) = acl.mode();
                let mut mode = (metadata.mode.bits() as u16 & 0o7000) | bits;
                if mode & 0o2000 != 0 && !cred.may_preserve_sgid(&metadata) {
                    mode &= !0o2000;
                }
                perm = Some(another_ext4::InodeMode::from_bits_retain(mode));
                keep = extended;
            }
            let disk = acl
                .as_ref()
                .filter(|_| keep)
                .map(super::acl::to_disk)
                .transpose()?;
            let ctime = PosixTimeSpec::now().tv_sec.clamp(0, u32::MAX as i64) as u32;
            let mut guard = self.inner.lock();
            let version = guard
                .cached_ctime_version
                .checked_add(1)
                .ok_or(SystemError::EOVERFLOW)?;
            let changed = fs.retry_metadata_contention(|| {
                fs.fs
                    .set_acl(inode_num, default, disk.as_deref(), perm, ctime)
            })?;
            if default {
                guard.cached_default_acl = Some(acl.map(Arc::new));
            } else {
                guard.cached_access_acl = Some(acl.filter(|_| keep).map(Arc::new));
            }
            if !changed {
                return Ok(0);
            }
            guard.cached_times.ctime = ctime;
            guard.cached_ctime_version = version;
            guard.durable_ctime_version = version;
            guard.dirty_state.remove(InodeDirtyState::CTIME_DIRTY);
            return Ok(0);
        }
        fs.retry_metadata_contention(|| match mutation {
            vfs::XattrMutation::Set(value, flags) => fs.fs.setxattr_with_flags(
                inode_num,
                name,
                value,
                flags.contains(XattrFlags::CREATE),
                flags.contains(XattrFlags::REPLACE),
            ),
            vfs::XattrMutation::Remove => fs.fs.removexattr(inode_num, name),
        })?;
        Ok(0)
    }

    fn remove_security_privileges(
        &self,
    ) -> Result<(), crate::mm::allocation::MemoryAllocationError> {
        let _operation = self.begin_operation()?;
        let _size_change = self.size_change_lock.write();
        self.kill_security_privileges_locked().map_err(Into::into)
    }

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
            &vfs::permission::InodeOpContext::legacy(),
        )
    }

    fn mknod_with_context(
        &self,
        filename: &str,
        mode: InodeMode,
        dev_t: DeviceNumber,
        context: &vfs::permission::InodeOpContext,
    ) -> Result<Arc<dyn IndexNode>, crate::mm::allocation::MemoryAllocationError> {
        let file_type = vfs::FileType::from(mode);
        if file_type == vfs::FileType::File {
            return self.create_with_context(filename, vfs::FileType::File, mode, context);
        }
        let _operation = self.begin_operation()?;
        let _io = self.io_lock.lock();
        let _namespace = self.write_namespace();
        let parent_metadata = self.metadata()?;
        self.check_new_name_locked(filename)?;
        vfs::permission::check_parent_create_with_acl(&parent_metadata, context, false, || {
            self.access_acl()
        })?;
        let init = vfs::permission::child_inode_init_with_context(
            &parent_metadata,
            file_type,
            mode,
            context,
        )?;

        let mut guard = self.inner.lock();
        let fs = guard.concret_fs();
        let _reuse = fs.begin_allocation()?;
        let ext4 = &fs.fs;
        let inode_num = guard.inner_inode_num;
        // Resolve the parent lifetime before publishing the on-disk name so
        // no fallible parent lookup remains after the namespace transaction.
        let self_arc = guard.self_ref.upgrade().ok_or(SystemError::ENOENT)?;

        if fs
            .retry_metadata_read_contention(|| ext4.getattr(inode_num))?
            .ftype
            != FileType::Directory
        {
            return Err(SystemError::ENOTDIR.into());
        }

        let inherited = super::acl::Inherited::new(
            guard.load_acl(true)?.as_deref(),
            file_type,
            init.mode,
            context.requested_rwx,
        )?;
        let creation = inherited.creation(file_type, init.uid as u32, init.gid as u32);
        let attr = fs.retry_metadata_contention(|| {
            if matches!(
                file_type,
                vfs::FileType::CharDevice | vfs::FileType::BlockDevice
            ) {
                ext4.mknod_initialized(
                    inode_num,
                    filename,
                    dev_t.major().data(),
                    dev_t.minor(),
                    creation,
                )
            } else {
                ext4.create_initialized(inode_num, filename, creation)
            }
        })?;

        // Wrap as VFS inode and cache
        let dname = DName::from(filename);
        let inode = fs.publish_allocated_inode(
            attr,
            dname.clone(),
            Some(Arc::downgrade(&self_arc)),
            &_reuse,
        )?;
        guard.children.insert(dname, inode.clone());
        drop(guard);
        Ok(inode as Arc<dyn IndexNode>)
    }

    fn special_node(&self) -> Option<SpecialNodeData> {
        self.inner.lock().special_node.clone()
    }

    fn move_to(
        &self,
        old_name: &str,
        target: &Arc<dyn IndexNode>,
        new_name: &str,
        flags: RenameFlags,
    ) -> Result<vfs::RenameOutcome, crate::mm::allocation::MemoryAllocationError> {
        self.move_with_inode_context(
            old_name,
            target,
            new_name,
            flags,
            &crate::filesystem::vfs::permission::InodeOpContext::legacy(),
        )
        .map_err(Into::into)
    }

    fn move_to_with_inode_context(
        &self,
        old_name: &str,
        target: &Arc<dyn IndexNode>,
        new_name: &str,
        flags: RenameFlags,
        mutation: &crate::filesystem::vfs::mount::DentryMutationContext<'_>,
        context: &crate::filesystem::vfs::permission::InodeOpContext,
    ) -> Result<vfs::RenameOutcome, crate::mm::allocation::MemoryAllocationError> {
        mutation.ensure_locked();
        self.move_with_inode_context(old_name, target, new_name, flags, context)
            .map_err(Into::into)
    }
}

impl LockedExt4Inode {
    /// Native allocation and hole punching share one canonical privilege
    /// stage. This stage can commit even when a later allocation fails.
    fn fallocate_with_context(
        &self,
        mode: i32,
        offset: usize,
        len: usize,
        attrib: &mut vfs::AttribStageObserver<'_>,
        context: &vfs::permission::InodeOpContext,
    ) -> Result<SetMetadataMask, SystemError> {
        const KEEP_SIZE: i32 = 0x01;
        const PUNCH_HOLE: i32 = 0x02;
        if mode != 0 && mode != KEEP_SIZE && mode != (KEEP_SIZE | PUNCH_HOLE) {
            return Err(SystemError::EOPNOTSUPP_OR_ENOTSUP);
        }
        if len == 0 {
            return Err(SystemError::EINVAL);
        }
        let end = offset
            .checked_add(len)
            .filter(|end| *end <= isize::MAX as usize)
            .ok_or(SystemError::EFBIG)?;
        if mode & PUNCH_HOLE == 0 && (end - 1) / another_ext4::BLOCK_SIZE >= u32::MAX as usize {
            return Err(SystemError::EFBIG);
        }
        // This backend maps one filesystem block per cache page.
        if MMArch::PAGE_SIZE != another_ext4::BLOCK_SIZE {
            return Err(SystemError::EOPNOTSUPP_OR_ENOTSUP);
        }
        let _operation = self.begin_operation()?;
        let _size_change = self.size_change_lock.write();
        let _admission = self.close_production_delalloc_admission()?;
        self.drain_delalloc_before_eager()?;
        let (fs, inode_num) = {
            let inner = self.inner.lock();
            (inner.concret_fs(), inner.inner_inode_num)
        };
        let cache = self.page_cache().ok_or(SystemError::EIO)?;
        let (size, mask) = {
            let _size = self.size_lock.write();
            let _io = self.io_lock.lock();
            let _metadata = self.metadata_commit_lock.lock();
            let current = self.metadata()?;
            if current.file_type != vfs::FileType::File {
                return Err(SystemError::EOPNOTSUPP_OR_ENOTSUP);
            }
            let size = current.size.max(0) as usize;
            if mode & PUNCH_HOLE != 0 && offset >= size {
                return Ok(SetMetadataMask::empty());
            }
            if mode == 0 && end > size {
                vfs::vcore::check_file_size_limit(end)?;
            }
            let (requested, mask) = vfs::vcore::prepare_backing_fallocate_metadata(
                context,
                &current,
                size,
                self.needs_security_privilege_removal_locked(),
            )?;
            self.set_masked_metadata_locked(&requested, mask, None)?;
            (size, mask)
        };
        if mask.contains(SetMetadataMask::MODE) {
            attrib.commit();
        }
        if mode & PUNCH_HOLE != 0 {
            // Linux includes the remainder of the EOF page, but never changes
            // i_size. No old disk-size clamp is permitted after cache removal.
            let eof_page_end = size
                .checked_add(MMArch::PAGE_SIZE - size % MMArch::PAGE_SIZE)
                .ok_or(SystemError::EFBIG)?;
            self.punch_fallocate_range(&fs, inode_num, &cache, offset, end.min(eof_page_end))?;
        } else {
            self.preallocate_fallocate_range(&fs, inode_num, &cache, offset..end, size, mode == 0)?;
        }
        Ok(mask)
    }

    fn preallocate_fallocate_range(
        &self,
        fs: &Arc<Ext4FileSystem>,
        inode_num: u32,
        cache: &Arc<PageCache>,
        range: core::ops::Range<usize>,
        mut size: usize,
        grow: bool,
    ) -> Result<(), SystemError> {
        let mut offset = range.start;
        let end = range.end;
        let mut tail_image = None;
        while offset < end {
            // MM locks and entry waits never nest inside size/io/mapping gates.
            let tail = (grow && size < end && !size.is_multiple_of(MMArch::PAGE_SIZE))
                .then_some(size >> MMArch::PAGE_SHIFT);
            if let Some(index) = tail {
                if tail_image.is_none() {
                    tail_image = Some(another_ext4::Block::try_zeroed_data()?);
                }
                cache.unmap_mapping_pages(index, Some(index + 1))?;
            }
            let invalidate = cache.invalidate_write();
            let pin = if let Some(index) = tail {
                match cache.try_prepare_range_page_locked(index)? {
                    PageCacheRangeResult::Ready(pin) => Some(pin),
                    PageCacheRangeResult::Retry(retry) => {
                        drop(invalidate);
                        retry.wait()?;
                        continue;
                    }
                }
            } else {
                None
            };
            let page = pin.as_ref().map(|pin| pin.page());
            // Existing MAP_SHARED writes have been unmapped. Remote writes
            // that already hold a pin are serialized by this exact Page lock.
            let mut page_guard = page.as_ref().map(|page| page.write());
            let _size = self.size_lock.write();
            let _io = self.io_lock.lock();
            let _mapping = self.mapping_io.close_for_mutation();
            let _metadata = self.metadata_commit_lock.lock();
            if let Some(page) = page_guard.as_mut() {
                let image = tail_image
                    .as_mut()
                    .expect("pinned EOF tail has a scratch block");
                unsafe {
                    image.copy_from_slice(page.as_slice());
                }
                image[size % MMArch::PAGE_SIZE..].fill(0);
                fs.retry_metadata_contention(|| {
                    fs.fs
                        .write_existing_block_image(inode_num, tail.unwrap() as u32, image)
                })?;
                // Only after the existing initialized block is durably zeroed
                // may the cache tail and the subsequently enlarged EOF appear.
                unsafe {
                    page.as_slice_mut()[size % MMArch::PAGE_SIZE..].fill(0);
                }
            }
            let progress = fs.retry_metadata_contention(|| {
                fs.fs
                    .preallocate_range_batch(inode_num, offset, end - offset)
            })?;
            if progress.next_offset <= offset || progress.next_offset > end {
                return Err(SystemError::EIO);
            }
            if grow && progress.next_offset > size {
                let current = self.metadata()?;
                self.set_masked_metadata_locked(
                    &current,
                    SetMetadataMask::empty(),
                    Some(progress.next_offset),
                )?;
                size = progress.next_offset;
            }
            offset = progress.next_offset;
            // invalidate_write remains live until payload, mapping and SIZE
            // publication are complete; a reader cannot refill an old view.
        }
        Ok(())
    }

    fn punch_fallocate_range(
        &self,
        fs: &Arc<Ext4FileSystem>,
        inode_num: u32,
        cache: &Arc<PageCache>,
        start: usize,
        end: usize,
    ) -> Result<(), SystemError> {
        let first = start >> MMArch::PAGE_SHIFT;
        let limit = end.div_ceil(MMArch::PAGE_SIZE);
        let full_first = start.div_ceil(MMArch::PAGE_SIZE);
        let full_end = end >> MMArch::PAGE_SHIFT;
        let first_block = u32::try_from(full_first).map_err(|_| SystemError::EFBIG)?;
        let end_block = u32::try_from(full_end).map_err(|_| SystemError::EFBIG)?;
        let mut image = another_ext4::Block::try_zeroed_data()?;
        loop {
            cache.unmap_mapping_pages(first, Some(limit))?;
            let invalidate = cache.invalidate_write();
            let mut edges = Vec::new();
            edges
                .try_reserve_exact(2)
                .map_err(|_| SystemError::ENOMEM)?;
            let mut retry = None;
            for (position, index) in [first, limit - 1].into_iter().enumerate() {
                if position != 0 && index == first {
                    continue;
                }
                if index >= full_first && index < full_end {
                    continue;
                }
                match cache.try_prepare_range_page_locked(index)? {
                    PageCacheRangeResult::Ready(pin) => {
                        // Reserve backing ownership before changing any byte.
                        let reservation = cache.prepare_page_dirty()?;
                        edges.push((index, pin, reservation));
                    }
                    PageCacheRangeResult::Retry(wait) => {
                        retry = Some(wait);
                        break;
                    }
                }
            }
            if retry.is_none() && full_first < full_end {
                if let PageCacheRangeResult::Retry(wait) =
                    cache.try_discard_range_locked(full_first, full_end)?
                {
                    retry = Some(wait);
                }
            }
            if let Some(retry) = retry {
                drop(edges);
                drop(invalidate);
                retry.wait()?;
                continue;
            }
            // Every fallible cache preparation is complete before fine inode
            // locks. Each boundary is unique and processed in ascending order.
            for (index, pin, mut reservation) in edges {
                let page = pin.page();
                let mut page_guard = page.write();
                let begin = start.saturating_sub(index * MMArch::PAGE_SIZE);
                let finish = (end - index * MMArch::PAGE_SIZE).min(MMArch::PAGE_SIZE);
                unsafe {
                    image.copy_from_slice(page_guard.as_slice());
                }
                image[begin..finish].fill(0);
                let _size = self.size_lock.write();
                let _io = self.io_lock.lock();
                let _mapping = self.mapping_io.close_for_mutation();
                let outcome = fs.retry_metadata_contention(|| {
                    fs.fs
                        .write_existing_block_image(inode_num, index as u32, &image)
                })?;
                // A clean hole/unwritten boundary needs no cache dirtiness or
                // allocation. Keep dirty outside bytes owned by their existing
                // writeback lifetime, even though this payload was flushed.
                let dirty = page_guard
                    .flags()
                    .contains(crate::mm::page::PageFlags::PG_DIRTY);
                if dirty {
                    cache.mark_page_dirty_prepared_page_locked(
                        index,
                        &mut reservation,
                        &page_guard,
                    )?;
                }
                if dirty || matches!(outcome, another_ext4::ExistingBlockImageOutcome::Written) {
                    unsafe {
                        page_guard.as_slice_mut()[begin..finish].fill(0);
                    }
                }
            }
            let _size = self.size_lock.write();
            let _io = self.io_lock.lock();
            let _mapping = self.mapping_io.close_for_mutation();
            if full_first < full_end {
                fs.retry_metadata_contention(|| {
                    fs.fs.punch_block_range(inode_num, first_block, end_block)
                })?;
            }
            return Ok(());
        }
    }

    fn move_with_inode_context(
        &self,
        old_name: &str,
        target: &Arc<dyn IndexNode>,
        new_name: &str,
        flags: RenameFlags,
        context: &crate::filesystem::vfs::permission::InodeOpContext,
    ) -> Result<vfs::RenameOutcome, SystemError> {
        let _operation = self.begin_operation()?;
        let target_locked = target
            .clone()
            .downcast_arc::<LockedExt4Inode>()
            .ok_or(SystemError::EXDEV)?;
        let _target_operation = target_locked.begin_operation()?;

        let (ext4_fs, src_inode_num) = {
            let guard = self.inner.lock();
            (guard.concret_fs(), guard.inner_inode_num)
        };
        let ext4 = &ext4_fs.fs;
        let target_inode_num = target_locked.inner.lock().inner_inode_num;
        if !Arc::ptr_eq(&ext4_fs, &target_locked.inner.lock().concret_fs()) {
            return Err(SystemError::EXDEV);
        }

        // Take both metadata/mutation locks in canonical inode order before
        // namespace locks; opposite-direction renames must not form ABBA.
        let (_first_io, _second_io) = if src_inode_num == target_inode_num {
            (self.io_lock.lock(), None)
        } else if src_inode_num < target_inode_num {
            (self.io_lock.lock(), Some(target_locked.io_lock.lock()))
        } else {
            (target_locked.io_lock.lock(), Some(self.io_lock.lock()))
        };

        let (_first_namespace, _second_namespace) = if src_inode_num == target_inode_num {
            (self.write_namespace(), None)
        } else if src_inode_num < target_inode_num {
            (
                self.write_namespace(),
                Some(target_locked.write_namespace()),
            )
        } else {
            (
                target_locked.write_namespace(),
                Some(self.write_namespace()),
            )
        };

        let old_dname = DName::from(old_name);
        let new_dname = DName::from(new_name);

        // NOREPLACE check (VFS layer responsibility - ext4 lib doesn't know about flags)
        if flags.contains(RenameFlags::NOREPLACE)
            && ext4_fs
                .retry_metadata_read_contention(|| ext4.lookup(target_inode_num, new_name))
                .is_ok()
        {
            return Err(SystemError::EEXIST);
        }

        // Same directory, same name -> no-op
        if src_inode_num == target_inode_num && old_dname == new_dname {
            return Ok(vfs::RenameOutcome::NoOp);
        }

        let src_child_num =
            ext4_fs.retry_metadata_read_contention(|| ext4.lookup(src_inode_num, old_name))?;
        let dst_inode_num = match ext4_fs
            .retry_metadata_read_contention(|| ext4.lookup(target_inode_num, new_name))
        {
            Ok(inode) => Some(inode),
            Err(SystemError::ENOENT) => None,
            Err(error) => return Err(error),
        };
        if dst_inode_num == Some(src_child_num) {
            return Ok(vfs::RenameOutcome::NoOp);
        }
        let source = ext4_fs
            .get_or_create_inode(src_child_num, old_dname.clone(), None)?
            .metadata()?;
        vfs::permission::check_inode_delete_with_acl(
            &self.metadata()?,
            &source,
            source.file_type == vfs::FileType::Dir,
            context,
            || self.access_acl(),
        )?;
        if let Some(number) = dst_inode_num {
            let victim = ext4_fs
                .get_or_create_inode(number, new_dname.clone(), None)?
                .metadata()?;
            let directory = if flags.contains(RenameFlags::EXCHANGE) {
                victim.file_type == vfs::FileType::Dir
            } else {
                source.file_type == vfs::FileType::Dir
            };
            vfs::permission::check_inode_delete_with_acl(
                &target_locked.metadata()?,
                &victim,
                directory,
                context,
                || target_locked.access_acl(),
            )?;
        } else {
            vfs::permission::check_parent_create_with_acl(
                &target_locked.metadata()?,
                context,
                false,
                || target_locked.access_acl(),
            )?;
        }

        // RENAME_EXCHANGE: 原子交换两个文件/目录
        if flags.contains(RenameFlags::EXCHANGE) {
            // VFS 层已验证目标存在，直接调用 exchange
            ext4_fs.retry_metadata_contention(|| {
                ext4.rename_exchange(src_inode_num, old_name, target_inode_num, new_name)
            })?;

            // 更新缓存：交换两个条目
            self.update_exchange_cache(
                &target_locked,
                src_inode_num,
                target_inode_num,
                &old_dname,
                &new_dname,
            );
            return Ok(vfs::RenameOutcome::Exchange);
        }

        // Capture the replacement target while both parent namespace locks are held.
        let dst_inode_num = match ext4_fs
            .retry_metadata_read_contention(|| ext4.lookup(target_inode_num, new_name))
        {
            Ok(inode) => Some(inode),
            Err(SystemError::ENOENT) => None,
            Err(error) => return Err(error),
        };
        let src_child_num =
            ext4_fs.retry_metadata_read_contention(|| ext4.lookup(src_inode_num, old_name))?;
        if dst_inode_num == Some(src_child_num) {
            return Ok(vfs::RenameOutcome::NoOp);
        }

        // Parent namespace and ownership locks are held. Prepare identity
        // before allocating a whiteout or modifying source/destination names.
        let whiteout_init = if flags.contains(RenameFlags::WHITEOUT) {
            let parent_metadata = self.metadata()?;
            vfs::permission::check_parent_create_with_acl(
                &parent_metadata,
                context,
                false,
                || self.access_acl(),
            )?;
            let ty = vfs::FileType::CharDevice;
            let init = vfs::permission::child_inode_init_with_context(
                &parent_metadata,
                ty,
                InodeMode::S_IFCHR,
                context,
            )?;
            let inherited = super::acl::Inherited::new(
                self.inner.lock().load_acl(true)?.as_deref(),
                ty,
                init.mode,
                Some(InodeMode::empty()),
            )?;
            Some((init, inherited))
        } else {
            None
        };
        let had_dst = dst_inode_num.is_some();
        let dst_inode = if let Some(dst_inode_num) = dst_inode_num {
            let target_parent = target_locked
                .inner
                .lock()
                .self_ref
                .upgrade()
                .ok_or(SystemError::ENOENT)?;
            Some(ext4_fs.get_or_create_inode(
                dst_inode_num,
                new_dname.clone(),
                Some(Arc::downgrade(&target_parent)),
            )?)
        } else {
            None
        };
        let dst_lifecycle = dst_inode.as_ref().map(|inode| inode.lifecycle().clone());
        let _dst_link_mutation = dst_lifecycle
            .as_ref()
            .map(|lifecycle| lifecycle.lock_link_mutation());
        if let Some(dst_inode_num) = dst_inode_num {
            let src_type = ext4_fs
                .retry_metadata_read_contention(|| ext4.getattr(src_child_num))?
                .ftype;
            let dst_type = ext4_fs
                .retry_metadata_read_contention(|| ext4.getattr(dst_inode_num))?
                .ftype;
            match (
                src_type == FileType::Directory,
                dst_type == FileType::Directory,
            ) {
                (true, false) => return Err(SystemError::ENOTDIR),
                (false, true) => return Err(SystemError::EISDIR),
                (true, true)
                    if ext4_fs
                        .retry_metadata_read_contention(|| ext4.listdir(dst_inode_num))?
                        .len()
                        > 2 =>
                {
                    return Err(SystemError::ENOTEMPTY);
                }
                _ => {}
            }
        }

        let mut resulting_whiteout = None;
        let mut replaced = None;
        if let Some((init, inherited)) = whiteout_init {
            let creation =
                inherited.creation(vfs::FileType::CharDevice, init.uid as u32, init.gid as u32);
            let mut temp_name = String::new();
            let mut whiteout_inode = None;
            let source_parent = self
                .inner
                .lock()
                .self_ref
                .upgrade()
                .ok_or(SystemError::ENOENT)?;
            for _ in 0..32 {
                let candidate = format!(".dragonos-whiteout-{}", generate_inode_id().data());
                if ext4_fs
                    .retry_metadata_read_contention(|| ext4.lookup(src_inode_num, &candidate))
                    .is_ok()
                {
                    continue;
                }
                let allocation = ext4_fs.begin_allocation()?;
                let whiteout_attr = ext4_fs.retry_metadata_contention(|| {
                    ext4.mknod_initialized(
                        src_inode_num,
                        &candidate,
                        WHITEOUT_DEV.major().data(),
                        WHITEOUT_DEV.minor(),
                        creation,
                    )
                })?;
                whiteout_inode = match ext4_fs.publish_allocated_inode(
                    whiteout_attr,
                    DName::from(candidate.as_str()),
                    Some(Arc::downgrade(&source_parent)),
                    &allocation,
                ) {
                    Ok(inode) => Some(inode),
                    Err(error) => {
                        drop(allocation);
                        let _reclaim = ext4_fs.begin_reclaim();
                        let cleanup = ext4_fs
                            .retry_metadata_contention(|| ext4.unlink(src_inode_num, &candidate))
                            .and_then(|handle| match handle {
                                Some(handle) => {
                                    Self::reclaim_with_metadata_contention_retry(&ext4_fs, handle)
                                        .map_err(|failure| SystemError::from(failure.0))
                                }
                                None => Ok(()),
                            });
                        if cleanup.is_err() {
                            ext4_fs.fail_stop_lifecycle();
                            return Err(SystemError::EIO);
                        }
                        return Err(error);
                    }
                };
                temp_name = candidate;
                break;
            }
            if temp_name.is_empty() {
                return Err(SystemError::EEXIST);
            }

            if let Err(err) = ext4_fs.retry_metadata_contention(|| {
                ext4.rename_exchange(src_inode_num, old_name, src_inode_num, &temp_name)
            }) {
                Self::reclaim_temporary_inode(
                    &ext4_fs,
                    src_inode_num,
                    &temp_name,
                    whiteout_inode.take().unwrap(),
                )?;
                return Err(err);
            }
            let rename_handle = match ext4_fs.retry_metadata_contention(|| {
                ext4.rename(src_inode_num, &temp_name, target_inode_num, new_name)
            }) {
                Ok(handle) => handle,
                Err(rename_error) => {
                    let rollback = ext4_fs.retry_metadata_contention(|| {
                        ext4.rename_exchange(src_inode_num, old_name, src_inode_num, &temp_name)
                    });
                    if rollback.is_err() {
                        let whiteout_tombstone = ext4_fs.begin_freeing(
                            whiteout_inode.as_ref().expect("whiteout was published"),
                        )?;
                        let _ = ext4_fs.poison_freeing(whiteout_tombstone, SystemError::EIO);
                        return Err(SystemError::EIO);
                    }
                    Self::reclaim_temporary_inode(
                        &ext4_fs,
                        src_inode_num,
                        &temp_name,
                        whiteout_inode.take().unwrap(),
                    )?;
                    return Err(rename_error);
                }
            };
            if let Some(dst_inode) = &dst_inode {
                replaced = Some(if rename_handle.is_some() {
                    vfs::LinkRemovalOutcome::LastLink
                } else {
                    vfs::LinkRemovalOutcome::StillLinked
                });
                dst_inode.handoff_namespace_reclaim(rename_handle)?;
            } else if let Some(handle) = rename_handle {
                // The destination was absent while both namespace locks were
                // held, so the backend must not report a replaced lifetime.
                // If it does, retain that orphan capability and fail-stop.
                return Self::quarantine_unexpected_rename_reclaim(&ext4_fs, handle);
            }
            if let Some(whiteout) = &whiteout_inode {
                whiteout.inner.lock().dname = old_dname.clone();
            }
            resulting_whiteout = whiteout_inode;
        } else {
            if let Some(dst_inode) = &dst_inode {
                let reclaim = ext4_fs.retry_metadata_contention(|| {
                    ext4.rename(src_inode_num, old_name, target_inode_num, new_name)
                })?;
                replaced = Some(if reclaim.is_some() {
                    vfs::LinkRemovalOutcome::LastLink
                } else {
                    vfs::LinkRemovalOutcome::StillLinked
                });
                dst_inode.handoff_namespace_reclaim(reclaim)?;
            } else {
                // ext4 library now correctly handles atomic replace
                let reclaim = ext4_fs.retry_metadata_contention(|| {
                    ext4.rename(src_inode_num, old_name, target_inode_num, new_name)
                })?;
                if let Some(handle) = reclaim {
                    return Self::quarantine_unexpected_rename_reclaim(&ext4_fs, handle);
                }
            }
        }

        // Update cache
        self.update_rename_cache(
            &target_locked,
            src_inode_num,
            target_inode_num,
            &old_dname,
            &new_dname,
            had_dst,
        );
        if let Some(whiteout) = resulting_whiteout {
            self.inner.lock().children.insert(old_dname, whiteout);
        }
        Ok(vfs::RenameOutcome::Moved { replaced })
    }
    /// Primary writes hold size_change_lock for read; capability setters and
    /// ownership/size mutations hold it for write. Writeback deliberately does
    /// not enter this privilege-removal stage.
    fn remove_write_privileges_locked(
        &self,
        context: &vfs::permission::InodeOpContext,
        stage: &mut vfs::WritePrivilegeStage<'_>,
    ) -> Result<(), SystemError> {
        let raw = self.metadata()?;
        if raw.file_type != vfs::FileType::File {
            stage.complete();
            return Ok(());
        }
        let derive = |raw: &vfs::Metadata| {
            let view = context.view_metadata(raw);
            let mut requested = view.clone();
            let mut mask = SetMetadataMask::empty();
            if let Some(cred) = &context.cred {
                let (derived, derived_mask) =
                    vfs::vcore::prepare_write_side_effect_metadata_with_cred(
                        view,
                        raw.size.max(0) as usize,
                        cred,
                    );
                if derived_mask.contains(SetMetadataMask::MODE) {
                    requested.mode = derived.mode;
                    requested.ctime = derived.ctime;
                    mask |= SetMetadataMask::MODE
                        | SetMetadataMask::CTIME
                        | SetMetadataMask::WRITE_SIDE_EFFECT;
                }
            }
            if !self.write_capability_absent.load(Ordering::Relaxed)
                && self.needs_security_privilege_removal_locked()
            {
                mask.insert(SetMetadataMask::KILL_PRIV);
            }
            (requested, mask)
        };
        if derive(&raw).1.is_empty() {
            stage.complete();
            return Ok(());
        }
        // Match the existing metadata mutation order. Primary writers share
        // the size-change read side, so re-read under io_lock rather than
        // restoring a mode snapshot another primary writer already cleared.
        let _delalloc_admission = self.close_production_delalloc_admission()?;
        self.drain_delalloc_before_eager()?;
        let io = self.io_lock.lock();
        let metadata_commit = self.metadata_commit_lock.lock();
        let current = self.metadata()?;
        let (requested, mask) = derive(&current);
        if !mask.is_empty() {
            let backing = context.backing_metadata_request(&current, &requested, mask)?;
            self.set_masked_metadata_locked(&backing, mask, None)?;
        }
        drop(metadata_commit);
        drop(io);
        stage.complete();
        // Linux __vfs_removexattr used by killpriv does not notify; only an
        // actual ATTR_MODE change contributes ATTRIB in fsnotify_change.
        if mask.contains(SetMetadataMask::MODE) {
            stage.commit_attrib();
        }
        Ok(())
    }

    /// Publish data under the primary caller's existing canonical content guard.
    /// User materialization must finish before entering any page-cache/io locks.
    fn write_data_locked(
        &self,
        offset: usize,
        len: usize,
        buf: &[u8],
        _content: &RwSemReadGuard<'_, ()>,
        owner: &Arc<MemoryAccount>,
        creator: &Arc<ObjectAccount>,
    ) -> Result<usize, MemoryAllocationError> {
        let buf = &buf[..len];
        let page_cache = self.inner.lock().page_cache.clone();

        if let Some(page_cache) = page_cache {
            let mut delayed_written = 0usize;
            while delayed_written < buf.len() {
                let segment_offset = offset
                    .checked_add(delayed_written)
                    .ok_or(SystemError::EFBIG)?;
                let page_remaining = MMArch::PAGE_SIZE - (segment_offset & (MMArch::PAGE_SIZE - 1));
                let segment_len = core::cmp::min(page_remaining, buf.len() - delayed_written);
                let merged = match self.try_merge_delalloc_tail_segment(
                    &page_cache,
                    segment_offset,
                    &buf[delayed_written..delayed_written + segment_len],
                    owner,
                    creator,
                ) {
                    Ok(result) => result,
                    Err(_) if delayed_written != 0 => return Ok(delayed_written),
                    Err(error) => return Err(error),
                };
                if let Some(written) = merged {
                    delayed_written = delayed_written
                        .checked_add(written)
                        .ok_or(SystemError::EOVERFLOW)?;
                    continue;
                }
                let admitted = match self.try_write_delalloc_new_page_segment(
                    &page_cache,
                    segment_offset,
                    &buf[delayed_written..delayed_written + segment_len],
                    delayed_written + segment_len == buf.len(),
                    owner,
                    creator,
                ) {
                    Ok(result) => result,
                    Err(_) if delayed_written != 0 => return Ok(delayed_written),
                    Err(error) => return Err(error),
                };
                if let Some(written) = admitted {
                    delayed_written = delayed_written
                        .checked_add(written)
                        .ok_or(SystemError::EOVERFLOW)?;
                    continue;
                }
                // Admission declining a page is a strategy change, not a
                // short-I/O boundary. Publish the remaining suffix through the
                // ordinary eager mapper without replaying the delayed prefix.
                break;
            }
            if delayed_written == buf.len() {
                return Ok(delayed_written);
            }
            let suffix = offset
                .checked_add(delayed_written)
                .ok_or(MemoryAllocationError::from(SystemError::EFBIG))
                .and_then(|suffix_offset| {
                    self.write_buffered_eager_data_locked(
                        &page_cache,
                        suffix_offset,
                        &buf[delayed_written..],
                        owner,
                        creator,
                    )
                });
            match suffix {
                Ok(written) => Ok(delayed_written + written),
                // A genuine allocation/copy/writeback failure still ends the
                // call at its already published prefix; never retry an error.
                Err(_) if delayed_written != 0 => Ok(delayed_written),
                Err(error) => Err(error),
            }
        } else {
            let _size_guard = self.size_lock.read();
            self.write_eager_data(offset, buf)
                .map_err(MemoryAllocationError::System)
        }
    }

    /// Allow an overwrite of initialized blocks to leave unrelated delayed pages pending.
    fn try_buffered_mapped_overwrite_locked(
        &self,
        page_cache: &Arc<PageCache>,
        offset: usize,
        buf: &[u8],
        owner: &Arc<MemoryAccount>,
        creator: &Arc<ObjectAccount>,
    ) -> Result<Option<usize>, MemoryAllocationError> {
        let end = offset.checked_add(buf.len()).ok_or(SystemError::EFBIG)?;
        let first_page = offset & !(MMArch::PAGE_SIZE - 1);
        let last_page = (end - 1) & !(MMArch::PAGE_SIZE - 1);

        loop {
            let invalidate = page_cache.invalidate_write();
            let size = self.size_lock.read();
            let io = self.io_lock.lock();
            let (fs, inode_num, old_size) = {
                let guard = self.inner.lock();
                let pending = &guard.delalloc.production.entries;
                if pending.is_empty()
                    || pending
                        .at_or_before(&last_page)
                        .is_some_and(|(&start, _)| start >= first_page)
                {
                    return Ok(None);
                }
                let Some(old_size) = guard.cached_file_size else {
                    return Ok(None);
                };
                (guard.concret_fs(), guard.inner_inode_num, old_size)
            };
            let observed = fs.fs.metadata_mutation_generation();
            match fs
                .fs
                .can_buffer_initialized_overwrite(inode_num, offset, buf.len())
            {
                Ok(true) => {
                    return self
                        .write_buffered_data_with_prepare_locked(
                            page_cache,
                            offset,
                            buf,
                            old_size,
                            (owner, creator),
                            || Ok(buf.len()),
                        )
                        .map(Some);
                }
                Ok(false) => return Ok(None),
                Err(error) if error.code() == another_ext4::ErrCode::EAGAIN => {
                    drop(io);
                    drop(size);
                    drop(invalidate);
                    fs.wait_metadata_mutation_progress(observed)?;
                }
                Err(error) => return Err(SystemError::from(error).into()),
            }
        }
    }

    /// Continue a primary buffered write through the eager allocator. The
    /// caller owns size_change_lock for read and has materialized user bytes.
    fn write_buffered_eager_data_locked(
        &self,
        page_cache: &Arc<PageCache>,
        offset: usize,
        buf: &[u8],
        owner: &Arc<MemoryAccount>,
        creator: &Arc<ObjectAccount>,
    ) -> Result<usize, MemoryAllocationError> {
        if !self.inner.lock().delalloc.production.entries.is_empty() {
            if let Some(written) =
                self.try_buffered_mapped_overwrite_locked(page_cache, offset, buf, owner, creator)?
            {
                return Ok(written);
            }
        }
        // Close admission before draining, otherwise another delayed writer
        // can insert a reservation between the empty check and eager mapping.
        // This guard must outlive the I/O guard: its Drop takes io_lock.
        let _admission = self.close_production_delalloc_admission()?;
        self.drain_delalloc_before_eager()?;
        let (fs, inode_num) = {
            let guard = self.inner.lock();
            (guard.concret_fs(), guard.inner_inode_num)
        };
        let _invalidate = page_cache.invalidate_write();
        let _size_guard = self.size_lock.read();
        let _io_guard = self.io_lock.lock();

        // 使用缓存的文件大小，避免 getattr 磁盘 I/O
        let old_file_size = {
            let cached_size = self.inner.lock().cached_file_size;
            match cached_size {
                Some(size) => size,
                None => {
                    let size = fs
                        .retry_metadata_read_contention(|| fs.fs.getattr(inode_num))?
                        .size;
                    self.inner.lock().cached_file_size = Some(size);
                    size
                }
            }
        };

        let new_end = offset.checked_add(buf.len()).ok_or(SystemError::EFBIG)?;
        let alloc_start = (offset >> MMArch::PAGE_SHIFT) << MMArch::PAGE_SHIFT;
        let alloc_end = new_end
            .checked_add(MMArch::PAGE_SIZE - 1)
            .ok_or(SystemError::EFBIG)?
            & !(MMArch::PAGE_SIZE - 1);
        let alloc_len = alloc_end
            .checked_sub(alloc_start)
            .ok_or(SystemError::EFBIG)?;

        self.write_buffered_data_with_prepare_locked(
            page_cache,
            offset,
            buf,
            old_file_size,
            (owner, creator),
            || {
                let stats_start = fs
                    .fs
                    .prepare_stats_enabled()
                    .then(CurrentTimeArch::get_cycles);
                let prepare_result = fs.retry_metadata_contention(|| {
                    fs.fs
                        .prepare_buffered_write_prefix(inode_num, alloc_start, alloc_len)
                });
                if let Some(start) = stats_start {
                    fs.fs.record_prepare_elapsed_cycles(
                        CurrentTimeArch::get_cycles().wrapping_sub(start),
                    );
                }
                let prepared_end = alloc_start + prepare_result?;
                Ok((prepared_end - offset).min(buf.len()))
            },
        )
    }

    fn write_buffered_data_with_prepare_locked(
        &self,
        page_cache: &Arc<PageCache>,
        offset: usize,
        buf: &[u8],
        old_file_size: u64,
        (owner, creator): (&Arc<MemoryAccount>, &Arc<ObjectAccount>),
        prepare: impl FnOnce() -> Result<usize, SystemError>,
    ) -> Result<usize, MemoryAllocationError> {
        let time = PosixTimeSpec::now().tv_sec.to_u32().unwrap_or_else(|| {
            log::warn!("Failed to get current time, using 0");
            0
        });
        // `io_lock` serializes every mtime/ctime publisher in this inode.
        // Exhaustion must be rejected before lower metadata or PageCache
        // data becomes visible; a post-publication EOVERFLOW cannot be
        // rolled back as a normal buffered-write error.
        let (mtime_version, ctime_version) = {
            let guard = self.inner.lock();
            (
                guard
                    .cached_mtime_version
                    .checked_add(1)
                    .ok_or(SystemError::EOVERFLOW)?,
                guard
                    .cached_ctime_version
                    .checked_add(1)
                    .ok_or(SystemError::EOVERFLOW)?,
            )
        };
        let writable = prepare()?;
        let write_len = page_cache.try_write(offset, &buf[..writable], owner, creator)?;
        if write_len > 0 {
            let written_end = offset.checked_add(write_len).ok_or(SystemError::EFBIG)?;
            let current_file_size = core::cmp::max(old_file_size, written_end as u64);
            let self_arc = {
                let mut guard = self.inner.lock();
                guard.cached_file_size = Some(current_file_size);
                guard.cached_times.mtime = time;
                guard.cached_times.ctime = time;
                guard.cached_mtime_version = mtime_version;
                guard.cached_ctime_version = ctime_version;
                guard.self_ref.upgrade().ok_or(SystemError::ENOENT)?
            };
            let mut dirty = InodeDirtyState::MTIME_DIRTY | InodeDirtyState::CTIME_DIRTY;
            if current_file_size > old_file_size {
                dirty |= InodeDirtyState::SIZE_DIRTY;
            }
            Ext4FileSystem::mark_inode_dirty(&self_arc, dirty)?;
        }

        Ok(write_len)
    }

    fn needs_security_privilege_removal_locked(&self) -> bool {
        let (fs, inode_num) = {
            let guard = self.inner.lock();
            (guard.concret_fs(), guard.inner_inode_num)
        };
        // Linux cap_inode_need_killpriv treats only a positive raw xattr size
        // as a removal request, including malformed but nonempty values.
        match fs.retry_metadata_read_contention(|| {
            fs.fs.getxattr(inode_num, b"security.capability", &mut [])
        }) {
            Ok(size) => size > 0,
            Err(SystemError::ENODATA) => {
                self.write_capability_absent.store(true, Ordering::Relaxed);
                false
            }
            Err(_) => false,
        }
    }

    /// Caller holds size_change_lock (read or write) and has completed any
    /// notify_change mapping/authorization checks. Never reenter public xattr
    /// or MountFS APIs here: those acquire the write side and CAP_SETFCAP.
    pub(super) fn kill_security_privileges_locked(&self) -> Result<(), SystemError> {
        if !self.needs_security_privilege_removal_locked() {
            return Ok(());
        }
        let (fs, inode_num) = {
            let guard = self.inner.lock();
            (guard.concret_fs(), guard.inner_inode_num)
        };
        match fs.retry_metadata_contention(|| fs.fs.removexattr(inode_num, b"security.capability"))
        {
            Ok(()) | Err(SystemError::ENODATA) | Err(SystemError::EOPNOTSUPP_OR_ENOTSUP) => Ok(()),
            Err(error) => Err(error),
        }
    }

    fn prepare_direct_write_times(&self) -> Result<(), SystemError> {
        let _io = self.io_lock.lock();
        let inode = self
            .inner
            .lock()
            .self_ref
            .upgrade()
            .ok_or(SystemError::ENOENT)?;
        Ext4FileSystem::mark_inode_modified(
            &inode,
            PosixTimeSpec::now().tv_sec.to_u32().unwrap_or(0),
        )
    }

    /// Publish already copied primary data. Never called by background replay.
    /// No user access or MM operation nests under invalidate/io/metadata locks.
    fn write_direct_data_locked(&self, offset: usize, bytes: &[u8]) -> Result<usize, SystemError> {
        if bytes.is_empty() {
            return Ok(0);
        }
        let end = offset.checked_add(bytes.len()).ok_or(SystemError::EFBIG)?;
        let first = offset >> MMArch::PAGE_SHIFT;
        let last = (end - 1) >> MMArch::PAGE_SHIFT;
        let cache = self
            .inner
            .lock()
            .page_cache
            .clone()
            .ok_or(SystemError::EIO)?;
        let _admission = self.close_production_delalloc_admission()?;
        loop {
            // Eager mapper admission requires the whole delayed queue empty;
            // an unrelated FIFO tail can otherwise block ordinary writeback.
            self.drain_delalloc_before_eager()?;
            self.drain_delalloc_range_before_eager(offset, bytes.len())?;
            cache.unmap_mapping_pages(first, Some(last + 1))?;
            let invalidate = cache.invalidate_write();
            // A concurrent buffered writer may have dirtied a neighbouring
            // byte of these pages since the flush. Do not discard its data.
            if cache.has_dirty_or_writeback_pages_in_range(first, last) {
                drop(invalidate);
                continue;
            }
            match cache.try_discard_range_locked(first, last + 1)? {
                PageCacheRangeResult::Retry(retry) => {
                    drop(invalidate);
                    retry.wait()?;
                    continue;
                }
                PageCacheRangeResult::Ready(()) => {}
            }
            let _size = self.size_lock.read();
            let io = self.io_lock.lock();
            return self
                .write_eager_data_locked(&io, offset, bytes, end, true)
                .map_err(SystemError::from);
        }
    }

    /// Eager data publication shared by primary writes and background
    /// writeback. Privilege admission belongs to the primary caller only.
    fn write_eager_data(&self, offset: usize, buf: &[u8]) -> Result<usize, SystemError> {
        let completed_end = offset
            .checked_add(buf.len())
            .ok_or(SystemError::EOVERFLOW)?;
        self.write_eager_data_with_completed_end(offset, buf, completed_end)
    }

    fn write_eager_data_with_completed_end(
        &self,
        offset: usize,
        buf: &[u8],
        completed_end: usize,
    ) -> Result<usize, SystemError> {
        let _operation = self.begin_operation()?;
        let _delalloc_admission = self.close_production_delalloc_admission()?;
        self.drain_delalloc_before_eager()?;
        let io = self.io_lock.lock();
        self.write_eager_data_locked(&io, offset, buf, completed_end, false)
            .map_err(SystemError::from)
    }

    /// The caller holds io_lock and has established an empty delayed
    /// queue. Background submission must defer instead of
    /// waiting for another submission on its serial filesystem worker.
    fn write_eager_data_locked(
        &self,
        _io: &MutexGuard<'_, ()>,
        offset: usize,
        buf: &[u8],
        completed_end: usize,
        allocate: bool,
    ) -> Result<usize, vfs::WritebackError> {
        let _metadata_commit = self.metadata_commit_lock.lock();
        let (fs, inode_num) = {
            let guard = self.inner.lock();
            (guard.concret_fs(), guard.inner_inode_num)
        };
        let file_type = fs
            .retry_metadata_writeback(|| fs.fs.getattr(inode_num), false)?
            .ftype;
        match file_type {
            FileType::Directory => Err(SystemError::EISDIR.into()),
            FileType::Unknown => Err(SystemError::EROFS.into()),
            // Replay data without rewriting a stale extent-tree inode snapshot.
            FileType::RegularFile => {
                let written = fs.retry_metadata_writeback(
                    || {
                        if allocate {
                            // Foreground DIO may initialize holes and extend EOF.
                            fs.fs.write(inode_num, offset, buf)
                        } else {
                            // Background replay never acquires mapper authority.
                            fs.fs.write_data_only_with_completed_end(
                                inode_num,
                                offset,
                                buf,
                                completed_end as u64,
                            )
                        }
                    },
                    true,
                )?;
                if written > buf.len() {
                    return Err(SystemError::EIO.into());
                }
                if written != 0 {
                    let actual_end = offset.checked_add(written).ok_or(SystemError::EOVERFLOW)?;
                    let mut guard = self.inner.lock();
                    if let Some(size) = guard.cached_file_size.as_mut() {
                        *size = (*size).max(actual_end as u64);
                    }
                }
                Ok(written)
            }
            _ => Err(SystemError::EINVAL.into()),
        }
    }

    fn commit_setattr(
        &self,
        fs: &Ext4FileSystem,
        inode_num: u32,
        attr: another_ext4::SetAttr,
    ) -> Result<(), SystemError> {
        if let Some(mode) = attr.mode {
            let mut guard = self.inner.lock();
            if let Some(acl) = guard.access_acl()? {
                let acl = acl.with_mode(mode.bits())?.map(Arc::new).unwrap_or(acl);
                // Old DragonOS images may have an equivalent ACL or the
                // userspace encoding on disk, even when rwx is unchanged.
                let (_, extended) = acl.mode();
                let disk = extended.then(|| super::acl::to_disk(&acl)).transpose()?;
                fs.retry_metadata_contention(|| {
                    fs.fs
                        .setattr_with_access_acl(inode_num, attr, disk.as_deref())
                })?;
                guard.cached_access_acl = Some(extended.then_some(acl));
                return Ok(());
            }
        }
        fs.retry_metadata_contention(|| fs.fs.setattr(inode_num, attr))
    }

    /// Caller holds size_change_lock, io_lock and metadata_commit_lock after
    /// delalloc drain and has completed mapping/authorization checks.
    fn set_masked_metadata_locked(
        &self,
        metadata: &vfs::Metadata,
        mask: SetMetadataMask,
        size: Option<usize>,
    ) -> Result<(), SystemError> {
        self.set_masked_metadata_using(metadata, mask, size, |fs, inode_num, attr| {
            self.commit_setattr(fs, inode_num, *attr)
        })
    }

    /// Keep authorization/killpriv and cached-time reconciliation identical
    /// for ordinary metadata updates and the truncate begin publication.
    fn set_masked_metadata_using<T>(
        &self,
        metadata: &vfs::Metadata,
        mask: SetMetadataMask,
        size: Option<usize>,
        commit: impl FnOnce(&Arc<Ext4FileSystem>, u32, &another_ext4::SetAttr) -> Result<T, SystemError>,
    ) -> Result<T, SystemError> {
        if mask.contains(SetMetadataMask::KILL_PRIV) {
            self.kill_security_privileges_locked()?;
        }
        let to_ext4_time =
            |time: &PosixTimeSpec| -> u32 { time.tv_sec.max(0).min(u32::MAX as i64) as u32 };
        let (fs, inode_num, before_atime_version, before_mtime_version, before_ctime_version) = {
            let guard = self.inner.lock();
            (
                guard.concret_fs(),
                guard.inner_inode_num,
                guard.cached_atime_version,
                guard.cached_mtime_version,
                guard.cached_ctime_version,
            )
        };
        let mode = metadata.mode.union(InodeMode::from(metadata.file_type));
        let atime = mask
            .contains(SetMetadataMask::ATIME)
            .then(|| to_ext4_time(&metadata.atime));
        let mtime = mask
            .contains(SetMetadataMask::MTIME)
            .then(|| to_ext4_time(&metadata.mtime));
        let ctime = mask
            .contains(SetMetadataMask::CTIME)
            .then(|| to_ext4_time(&metadata.ctime));
        let next_atime_version = atime
            .map(|_| {
                before_atime_version
                    .checked_add(1)
                    .ok_or(SystemError::EOVERFLOW)
            })
            .transpose()?;
        let next_mtime_version = mtime
            .map(|_| {
                before_mtime_version
                    .checked_add(1)
                    .ok_or(SystemError::EOVERFLOW)
            })
            .transpose()?;
        let next_ctime_version = ctime
            .map(|_| {
                before_ctime_version
                    .checked_add(1)
                    .ok_or(SystemError::EOVERFLOW)
            })
            .transpose()?;

        let result = commit(
            &fs,
            inode_num,
            &another_ext4::SetAttr {
                mode: mask
                    .contains(SetMetadataMask::MODE)
                    .then(|| another_ext4::InodeMode::from_bits_truncate(mode.bits() as u16)),
                uid: mask
                    .contains(SetMetadataMask::UID)
                    .then_some(metadata.uid as u32),
                gid: mask
                    .contains(SetMetadataMask::GID)
                    .then_some(metadata.gid as u32),
                size: size.map(|size| size as u64),
                atime,
                mtime,
                ctime,
                ..Default::default()
            },
        )?;

        {
            let mut guard = self.inner.lock();
            if let Some(size) = size {
                guard.cached_file_size = Some(size as u64);
                guard.dirty_state.remove(InodeDirtyState::SIZE_DIRTY);
            }
            // Buffered reads/writes can update cached times without io_lock.
            // Preserve and leave dirty any value that changed while setattr
            // was in flight; writeback will then persist the newer value.
            if let (Some(atime), Some(next_atime_version)) = (atime, next_atime_version) {
                if guard.cached_atime_version == before_atime_version {
                    guard.cached_times.atime = atime;
                    guard.cached_atime_version = next_atime_version;
                    guard.durable_atime_version = guard.cached_atime_version;
                    guard.dirty_state.remove(InodeDirtyState::ATIME_DIRTY);
                }
            }
            if let (Some(mtime), Some(next_mtime_version)) = (mtime, next_mtime_version) {
                if guard.cached_mtime_version == before_mtime_version {
                    guard.cached_times.mtime = mtime;
                    guard.cached_mtime_version = next_mtime_version;
                    guard.durable_mtime_version = guard.cached_mtime_version;
                    guard.dirty_state.remove(InodeDirtyState::MTIME_DIRTY);
                }
            }
            if let (Some(ctime), Some(next_ctime_version)) = (ctime, next_ctime_version) {
                if guard.cached_ctime_version == before_ctime_version {
                    guard.cached_times.ctime = ctime;
                    guard.cached_ctime_version = next_ctime_version;
                    guard.durable_ctime_version = guard.cached_ctime_version;
                    guard.dirty_state.remove(InodeDirtyState::CTIME_DIRTY);
                }
            }
        }
        self.release_clean_metadata_queue_owner(&fs);
        Ok(result)
    }

    /// Caller holds the parent namespace and I/O mutation locks.
    fn check_new_name_locked(&self, name: &str) -> Result<(), SystemError> {
        let (fs, ino) = {
            let inner = self.inner.lock();
            (inner.concret_fs(), inner.inner_inode_num)
        };
        match fs.retry_metadata_read_contention(|| fs.fs.lookup(ino, name)) {
            Ok(_) => Err(SystemError::EEXIST),
            Err(SystemError::ENOENT) => Ok(()),
            Err(error) => Err(error),
        }
    }
    /// Run one lower-filesystem size mutation under the single lock order used
    /// by truncate, full setattr and readahead mapping pins.
    fn commit_size_mutation<'fs, F>(
        &self,
        _size_change: &RwSemWriteGuard<'_, ()>,
        fs: &'fs Arc<Ext4FileSystem>,
        inode_num: u32,
        len: usize,
        mut commit: F,
    ) -> Result<(), SystemError>
    where
        F: FnMut(u64) -> Result<another_ext4::StartedSizeChange<'fs>, SystemError>,
    {
        let Some(cache) = self.page_cache() else {
            let _size = self.size_lock.write();
            let _io = self.io_lock.lock();
            let _mapping = self.mapping_io.close_for_mutation();
            let previous = self.inner.lock().cached_file_size;
            let previous = match previous {
                Some(size) => size,
                None => {
                    fs.retry_metadata_read_contention(|| fs.fs.getattr(inode_num))?
                        .size
                }
            };
            let mut receipt = commit(previous)?;
            return fs.retry_metadata_contention(|| fs.fs.finish_size_change(&mut receipt, None));
        };
        let first_full = len.div_ceil(MMArch::PAGE_SIZE);
        // Allocate the sole scratch image before any SIZE publication.
        let mut image = another_ext4::Block::try_zeroed_data()?;
        let previous_size = || -> Result<u64, SystemError> {
            let cached = self.inner.lock().cached_file_size;
            match cached {
                Some(size) => Ok(size),
                None => Ok(fs
                    .retry_metadata_read_contention(|| fs.fs.getattr(inode_num))?
                    .size),
            }
        };
        let mut receipt = loop {
            let previous = previous_size()?;
            let old_edge = (len as u64 > previous
                && !previous.is_multiple_of(MMArch::PAGE_SIZE as u64))
            .then_some(previous as usize >> MMArch::PAGE_SHIFT);
            cache.unmap_mapping_pages_even_cow(first_full, None)?;
            if let Some(index) = old_edge {
                // A growth edge precedes first_full. Unmap shared PTEs before
                // taking cache/size locks so range preparation can progress;
                // private COW pages are unrelated to the backing zero-tail.
                cache.unmap_mapping_pages(index, Some(index + 1))?;
            }
            let invalidate = cache.invalidate_write();
            let size = self.size_lock.write();
            if previous_size()? != previous {
                drop(size);
                drop(invalidate);
                continue;
            }
            let pin = if let Some(index) = old_edge {
                match cache.try_prepare_range_page_locked(index)? {
                    PageCacheRangeResult::Ready(pin) => Some(pin),
                    PageCacheRangeResult::Retry(retry) => {
                        drop(size);
                        drop(invalidate);
                        retry.wait()?;
                        continue;
                    }
                }
            } else {
                None
            };
            let page = pin.as_ref().map(|pin| pin.page());
            let mut grow_reservation = if pin.is_some() {
                Some(cache.prepare_page_dirty()?)
            } else {
                None
            };
            let mut page_guard = page.as_ref().map(|page| page.write());
            let _io = self.io_lock.lock();
            let _mapping = self.mapping_io.close_for_mutation();
            if let Some(page_guard) = page_guard.as_mut() {
                unsafe {
                    image.copy_from_slice(page_guard.as_slice());
                }
                image[previous as usize % MMArch::PAGE_SIZE..].fill(0);
                fs.retry_metadata_contention(|| {
                    fs.fs
                        .write_existing_block_image(inode_num, old_edge.unwrap() as u32, &image)
                })?;
                if page_guard
                    .flags()
                    .contains(crate::mm::page::PageFlags::PG_DIRTY)
                {
                    cache.mark_page_dirty_prepared_page_locked(
                        old_edge.unwrap(),
                        grow_reservation.as_mut().unwrap(),
                        page_guard,
                    )?;
                }
                // Only invisible old-EOF suffix changes before publication.
                unsafe {
                    page_guard.as_slice_mut()[previous as usize % MMArch::PAGE_SIZE..].fill(0);
                }
            }
            // No cache pages are discarded before this returns Started.
            let receipt = commit(previous)?;
            break receipt;
        };
        if receipt.needs_cleanup() {
            loop {
                cache.unmap_mapping_pages_even_cow(first_full, None)?;
                let invalidate = cache.invalidate_write();
                match cache.try_discard_range_locked(first_full, usize::MAX)? {
                    PageCacheRangeResult::Ready(()) => {
                        drop(invalidate);
                        break;
                    }
                    PageCacheRangeResult::Retry(retry) => {
                        drop(invalidate);
                        retry.wait()?;
                    }
                }
            }
        }
        // Obtain the latest edge only after full-range retries. Never hold our
        // own edge Page.write while waiting on full-page active users.
        loop {
            let edge = (receipt.needs_cleanup() && !len.is_multiple_of(MMArch::PAGE_SIZE))
                .then_some(len >> MMArch::PAGE_SHIFT);
            if let Some(index) = edge {
                cache.unmap_mapping_pages(index, Some(index + 1))?;
            }
            let invalidate = cache.invalidate_write();
            let pin = if let Some(index) = edge {
                match cache.try_prepare_range_page_locked(index)? {
                    PageCacheRangeResult::Ready(pin) => Some(pin),
                    PageCacheRangeResult::Retry(retry) => {
                        drop(invalidate);
                        retry.wait()?;
                        continue;
                    }
                }
            } else {
                None
            };
            let mut reservation = if pin.is_some() {
                Some(cache.prepare_page_dirty()?)
            } else {
                None
            };
            let page = pin.as_ref().map(|pin| pin.page());
            let mut page_guard = page.as_ref().map(|page| page.write());
            if let Some(page_guard) = page_guard.as_mut() {
                unsafe {
                    image.copy_from_slice(page_guard.as_slice());
                }
                image[len % MMArch::PAGE_SIZE..].fill(0);
                if page_guard
                    .flags()
                    .contains(crate::mm::page::PageFlags::PG_DIRTY)
                {
                    cache.mark_page_dirty_prepared_page_locked(
                        edge.unwrap(),
                        reservation.as_mut().unwrap(),
                        page_guard,
                    )?;
                }
                unsafe {
                    page_guard.as_slice_mut()[len % MMArch::PAGE_SIZE..].fill(0);
                }
            }
            let _size = self.size_lock.write();
            let _io = self.io_lock.lock();
            let _mapping = self.mapping_io.close_for_mutation();
            let _metadata = self.metadata_commit_lock.lock();
            fs.retry_metadata_contention(|| {
                fs.fs
                    .finish_size_change(&mut receipt, edge.map(|_| &*image))
            })?;
            drop(_metadata);
            drop(_mapping);
            drop(_io);
            drop(_size);
            drop(page_guard);
            drop(pin);
            drop(invalidate);
            cache.unmap_mapping_pages_even_cow(first_full, None)?;
            return Ok(());
        }
    }

    fn close_production_delalloc_admission_locked<'a>(
        &'a self,
        production: &mut ProductionDelallocState,
    ) -> Result<ProductionDelallocAdmissionGuard<'a>, SystemError> {
        production.admission_closed = production
            .admission_closed
            .checked_add(1)
            .ok_or(SystemError::EOVERFLOW)?;
        Ok(ProductionDelallocAdmissionGuard { inode: self })
    }

    pub(super) fn close_production_delalloc_admission(
        &self,
    ) -> Result<ProductionDelallocAdmissionGuard<'_>, SystemError> {
        let _io = self.io_lock.lock();
        let mut guard = self.inner.lock();
        self.close_production_delalloc_admission_locked(&mut guard.delalloc.production)
    }

    /// Consume a queue generation after its last entry has been detached.
    /// This is deliberately finally-style: no cleanup error may bypass
    /// registry removal or drop a still-active capability.
    fn finish_empty_delalloc_cleanup(
        &self,
        fs: &Arc<Ext4FileSystem>,
        reservation: Option<&mut ProductionDelallocReservation>,
        mut cleanup: EmptyDelallocCleanup<'_>,
        terminal_only: bool,
    ) -> Result<(), vfs::WritebackError> {
        let mut reservation = reservation;
        let authority = fs.delalloc_mapper_authority.as_ref();
        let result = if terminal_only {
            Ok(())
        } else {
            (|| {
                if let Some(reservation) = reservation.as_deref_mut() {
                    fs.retry_metadata_writeback(
                        || reservation.cancel(fs, cleanup.pool.as_mut()),
                        true,
                    )?;
                }
                if let Some(authority) = authority {
                    let pool = cleanup.pool.as_mut().ok_or(SystemError::EIO)?;
                    fs.retry_metadata_writeback(
                        || {
                            fs.fs
                                .release_delalloc_extent_node_pool_authorized(authority, pool)
                        },
                        true,
                    )?;
                }
                Ok(())
            })()
        };

        if terminal_only || result.is_err() {
            fs.fail_stop_lifecycle();
            if let Some(reservation) = reservation {
                let _ = reservation.terminalize(fs);
            }
            if let (Some(authority), Some(pool)) = (authority, cleanup.pool.as_mut()) {
                let _ = fs
                    .fs
                    .terminalize_delalloc_extent_node_pool_authorized_after_fail_stop(
                        authority, pool,
                    );
            }
        }

        if cleanup.registered {
            fs.unregister_delalloc_inode(cleanup.inode_num);
        }
        drop(cleanup.owner.take());
        drop(cleanup);
        // Another thread may have fail-stopped the mount before cleanup.
        // After the local admission guard is gone, drain any idle owners.
        if fs.fs.metadata_mutations_terminal() {
            // The current bundle no longer owns inode locks, admission, or a
            // registry entry.  Only now is it safe to drain other idle
            // Prepared/Ready owners through the filesystem-wide fail-stop
            // terminalizer; claimed owners remain with their live submission.
            fs.terminalize_idle_delalloc_after_fail_stop();
        }
        result
    }

    fn try_merge_delalloc_tail_segment(
        &self,
        page_cache: &Arc<PageCache>,
        offset: usize,
        buf: &[u8],
        owner: &Arc<MemoryAccount>,
        creator: &Arc<ObjectAccount>,
    ) -> Result<Option<usize>, MemoryAllocationError> {
        if buf.is_empty()
            || (offset & (MMArch::PAGE_SIZE - 1))
                .checked_add(buf.len())
                .is_none_or(|end| end > MMArch::PAGE_SIZE)
        {
            return Ok(None);
        }
        let page_start = offset & !(MMArch::PAGE_SIZE - 1);
        let write_end = offset.checked_add(buf.len()).ok_or(SystemError::EFBIG)? as u64;
        let write_time = PosixTimeSpec::now().tv_sec.to_u32().unwrap_or(0);
        let _invalidate = page_cache.invalidate_write();
        let _size = self.size_lock.read();
        let _io = self.io_lock.lock();
        let (fs, sequence, certificate, inline_inode, grows) = {
            let guard = self.inner.lock();
            let Some(eof) = guard.cached_file_size else {
                return Ok(None);
            };
            let grows = write_end > eof;
            if guard.delalloc.production.admission_closed != 0 || (grows && offset as u64 != eof) {
                return Ok(None);
            }
            let Some((&tail_offset, tail)) = guard.delalloc.production.entries.get_last() else {
                return Ok(None);
            };
            if tail_offset != page_start {
                return Ok(None);
            }
            let ProductionDelallocEntryState::Ready(pending) = &tail.state else {
                return Ok(None);
            };
            // Keep the original reservation and commit order for an overwrite.
            if !grows && write_end > pending.durable_eof {
                return Ok(None);
            }
            let inline_inode = if matches!(
                pending.reservation,
                ProductionDelallocReservation::Inline(_)
                    | ProductionDelallocReservation::MappedTail
            ) {
                Some(guard.self_ref.upgrade().ok_or(SystemError::ESTALE)?)
            } else {
                None
            };
            let Some(certificate) = pending.certificate else {
                return Err(SystemError::EIO.into());
            };
            // Refuse exhaustion before PageCache publishes the merged bytes.
            guard
                .cached_mtime_version
                .checked_add(1)
                .ok_or(SystemError::EOVERFLOW)?;
            guard
                .cached_ctime_version
                .checked_add(1)
                .ok_or(SystemError::EOVERFLOW)?;
            (
                guard.concret_fs(),
                tail.sequence,
                certificate,
                inline_inode,
                grows,
            )
        };
        if let Some(inode) = &inline_inode {
            Ext4FileSystem::mark_inode_modified(inode, write_time)?;
        }
        drop(_io);
        drop(_size);

        let mut merged = false;
        let publication = page_cache.try_write_single_page_segment_with_transition(
            offset,
            buf,
            PageCacheExpectedDirtyTransition::Merge(certificate),
            owner,
            creator,
            |transition| {
                merged = transition.kind()
                    == crate::filesystem::page_cache::PageCacheDirtyTransitionKind::MergedIntoDirty
                    && transition.dirty_incarnation() == certificate.dirty_incarnation()
            },
        );
        let _size = self.size_lock.read();
        let _io = self.io_lock.lock();
        match publication {
            Ok(written) if merged => {
                let mut guard = self.inner.lock();
                // Only the append mapper persists these versions. Inline
                // admission already queued the timestamps before modifying
                // the page, so it has no second fallible version update.
                let versions = if inline_inode.is_none() {
                    let Some(versions) = guard
                        .cached_mtime_version
                        .checked_add(1)
                        .zip(guard.cached_ctime_version.checked_add(1))
                    else {
                        drop(guard);
                        fs.fail_stop_lifecycle();
                        self.delalloc_progress
                            .publish(PageCacheWritebackProgressOutcome::Failed(SystemError::EIO));
                        return Err(SystemError::EIO.into());
                    };
                    Some(versions)
                } else {
                    None
                };
                let pending = match guard.delalloc.production.entries.get_mut(&page_start) {
                    Some(ProductionDelallocEntry {
                        sequence: current,
                        state: ProductionDelallocEntryState::Ready(pending),
                    }) if *current == sequence && pending.certificate == Some(certificate) => {
                        pending
                    }
                    _ => {
                        drop(guard);
                        fs.fail_stop_lifecycle();
                        self.delalloc_progress
                            .publish(PageCacheWritebackProgressOutcome::Failed(SystemError::EIO));
                        return Err(SystemError::EIO.into());
                    }
                };
                if grows {
                    pending.durable_eof = write_end;
                    if inline_inode.is_some() {
                        pending.inline_growth_from.get_or_insert(offset as u64);
                    }
                }
                if let Some((mtime_version, ctime_version)) = versions {
                    pending.mtime = write_time;
                    pending.ctime = write_time;
                    pending.mtime_version = mtime_version;
                    pending.ctime_version = ctime_version;
                    guard.cached_times.mtime = write_time;
                    guard.cached_times.ctime = write_time;
                    guard.cached_mtime_version = mtime_version;
                    guard.cached_ctime_version = ctime_version;
                }
                if grows {
                    guard.cached_file_size = Some(write_end);
                }
                Ok(Some(written))
            }
            Ok(_) => {
                fs.fail_stop_lifecycle();
                self.delalloc_progress
                    .publish(PageCacheWritebackProgressOutcome::Failed(SystemError::EIO));
                Err(SystemError::EIO.into())
            }
            Err(MemoryAllocationError::System(SystemError::EAGAIN_OR_EWOULDBLOCK)) => Ok(None),
            Err(error) => Err(error),
        }
    }

    fn try_write_delalloc_new_page_segment(
        &self,
        page_cache: &Arc<PageCache>,
        offset: usize,
        buf: &[u8],
        last_segment: bool,
        owner: &Arc<MemoryAccount>,
        creator: &Arc<ObjectAccount>,
    ) -> Result<Option<usize>, MemoryAllocationError> {
        let page_offset = offset & (MMArch::PAGE_SIZE - 1);
        if buf.is_empty()
            || page_offset
                .checked_add(buf.len())
                .is_none_or(|end| end > MMArch::PAGE_SIZE)
            || MMArch::PAGE_SIZE != another_ext4::BLOCK_SIZE
        {
            return Ok(None);
        }

        let mut operation = Some(self.begin_operation()?);
        let page_start = offset & !(MMArch::PAGE_SIZE - 1);
        let new_eof = offset.checked_add(buf.len()).ok_or(SystemError::EFBIG)? as u64;
        let write_time = PosixTimeSpec::now().tv_sec.to_u32().unwrap_or(0);
        let mut drained_for_capacity = false;
        'admission: loop {
            let _invalidate = page_cache.invalidate_write();
            let _size = self.size_lock.read();
            let _io = self.io_lock.lock();
            let (
                fs,
                nojournal,
                inode_num,
                self_arc,
                old_size,
                old_mtime,
                old_ctime,
                mtime_version,
                ctime_version,
                expected_durable_eof_before,
                was_empty,
                sequence,
            ) = {
                let guard = self.inner.lock();
                let fs = guard.concret_fs();
                let nojournal = fs.delalloc_mapper_authority.is_none();
                let conflicting_dirty = if nojournal {
                    InodeDirtyState::SIZE_DIRTY
                } else {
                    InodeDirtyState::SIZE_DIRTY
                        | InodeDirtyState::MTIME_DIRTY
                        | InodeDirtyState::CTIME_DIRTY
                };
                if guard.delalloc.production.admission_closed != 0
                    || guard.dirty_state.intersects(conflicting_dirty)
                    || !fs.delalloc_admission_open()
                {
                    return Ok(None);
                }
                let old_size = guard.cached_file_size.ok_or(SystemError::EIO)?;
                if (nojournal && new_eof > old_size && offset as u64 != old_size)
                    || (!nojournal && old_size > offset as u64)
                    || guard.delalloc.production.entries.contains_key(&page_start)
                {
                    return Ok(None);
                }
                if guard.delalloc.production.head_is_claimed() {
                    let page_cache = guard
                        .page_cache
                        .as_ref()
                        .map(Arc::downgrade)
                        .unwrap_or_default();
                    let progress = self
                        .delalloc_progress
                        .ticket(guard.self_ref.clone(), page_cache);
                    drop(guard);
                    drop(_io);
                    drop(_size);
                    drop(_invalidate);
                    let wait_outcome = progress.wait_for_progress_interruptible();
                    match wait_outcome? {
                        PageCacheWritebackProgressOutcome::Retryable(error)
                        | PageCacheWritebackProgressOutcome::Failed(error)
                        | PageCacheWritebackProgressOutcome::FailedRecorded(error) => {
                            return Err(error.into())
                        }
                        PageCacheWritebackProgressOutcome::Progress
                        | PageCacheWritebackProgressOutcome::Cancelled => {
                            let current = ProcessManager::current_pcb();
                            if current.has_pending_signal_fast()
                                && current.has_pending_not_masked_signal()
                            {
                                return Err(SystemError::ERESTARTSYS.into());
                            }
                            continue 'admission;
                        }
                    }
                }
                if nojournal && new_eof <= old_size && guard.delalloc.production.has_inline_growth()
                {
                    return Ok(None);
                }
                let expected_durable_eof_before = guard
                    .delalloc
                    .production
                    .entries
                    .get_last()
                    .map(|(_, entry)| match &entry.state {
                        ProductionDelallocEntryState::Prepared(pending)
                        | ProductionDelallocEntryState::Ready(pending) => pending.durable_eof,
                        ProductionDelallocEntryState::Claimed { durable_eof, .. } => *durable_eof,
                    })
                    .unwrap_or(old_size);
                let sequence = guard.delalloc.production.next_sequence;
                sequence.checked_add(1).ok_or(SystemError::EOVERFLOW)?;
                let mtime_version = guard
                    .cached_mtime_version
                    .checked_add(1)
                    .ok_or(SystemError::EOVERFLOW)?;
                let ctime_version = guard
                    .cached_ctime_version
                    .checked_add(1)
                    .ok_or(SystemError::EOVERFLOW)?;
                (
                    fs,
                    nojournal,
                    guard.inner_inode_num,
                    guard.self_ref.upgrade().ok_or(SystemError::ESTALE)?,
                    old_size,
                    guard.cached_times.mtime,
                    guard.cached_times.ctime,
                    mtime_version,
                    ctime_version,
                    expected_durable_eof_before,
                    guard.delalloc.production.entries.is_empty(),
                    sequence,
                )
            };
            let node = PreparedNodeStorage::try_new().map_err(|_| SystemError::ENOMEM)?;
            let authority = fs.delalloc_mapper_authority.as_ref();
            if let Some(authority) =
                authority.filter(|_| was_empty && self.delalloc_pool.lock().is_none())
            {
                // Pool creation snapshots the inode's current right spine
                // under another_ext4's non-blocking direct-metadata gate.
                // A concurrent journal owner (for example syncfs draining the
                // previous head) makes that snapshot temporarily unavailable;
                // this is internal metadata contention, not userspace
                // nonblocking I/O, so keep the write admission pending until
                // the owner releases the gate.
                let observed = fs.fs.metadata_mutation_generation();
                match fs
                    .fs
                    .create_delalloc_extent_node_pool_authorized(authority, inode_num)
                {
                    Ok(pool) => {
                        let mut slot = self.delalloc_pool.lock();
                        debug_assert!(slot.is_none());
                        *slot = Some(pool);
                    }
                    Err(error) if error.code() == another_ext4::ErrCode::EAGAIN => {
                        // Never sleep for the metadata gate while holding the
                        // PageCache/inode admission locks.  Sampling the
                        // generation before the attempt also closes the
                        // owner-release/lost-wakeup window.
                        drop(_io);
                        drop(_size);
                        drop(_invalidate);
                        fs.wait_metadata_mutation_progress(observed)?;
                        continue 'admission;
                    }
                    Err(error) if error.code() == another_ext4::ErrCode::ENOTSUP => {
                        // Pool construction only inspected the current extent
                        // shape; no pool or reservation has been published.
                        // An unwritten tail is valid for buffered writes but
                        // cannot admit delayed append. Let the existing eager
                        // mapping owner initialize/reuse that allocation.
                        return Ok(None);
                    }
                    Err(error) => return Err(SystemError::from(error).into()),
                }
            }
            let observed = fs.fs.metadata_mutation_generation();
            let reservation_result = if let Some(authority) = authority {
                let mut slot = self.delalloc_pool.lock();
                let pool = slot.as_mut().ok_or(SystemError::EIO)?;
                fs.fs
                    .reserve_delalloc_append_block_projected_authorized(
                        authority,
                        inode_num,
                        page_start,
                        expected_durable_eof_before,
                        pool,
                    )
                    .map(ProductionDelallocReservation::Append)
            } else {
                let logical = u32::try_from(page_start / MMArch::PAGE_SIZE)
                    .map_err(|_| SystemError::EFBIG)?;
                // Keep a clean mapped tail at the head of the delayed prefix.
                // Eager growth here would set SIZE_DIRTY and force every later
                // hole through synchronous allocation until metadata writeback.
                let mapped = if was_empty && page_offset != 0 && offset as u64 == old_size {
                    fs.fs
                        .can_buffer_initialized_overwrite(inode_num, offset - 1, 1)
                } else {
                    Ok(false)
                };
                match mapped {
                    Ok(true) => {
                        let index = page_start / MMArch::PAGE_SIZE;
                        if page_cache.has_dirty_or_writeback_pages_in_range(index, index) {
                            return Ok(None);
                        }
                        Ok(ProductionDelallocReservation::MappedTail)
                    }
                    Ok(false) => {
                        let reservation = if new_eof > old_size {
                            fs.fs.reserve_nojournal_append_block(inode_num, logical)
                        } else {
                            fs.fs.reserve_nojournal_inline_block(inode_num, logical)
                        };
                        reservation.map(ProductionDelallocReservation::Inline)
                    }
                    Err(error) => Err(error),
                }
            };
            let reservation = match reservation_result {
                Ok(reservation) => reservation,
                Err(error) if error.code() == another_ext4::ErrCode::EAGAIN => {
                    drop(_io);
                    drop(_size);
                    drop(_invalidate);
                    fs.wait_metadata_mutation_progress(observed)?;
                    continue 'admission;
                }
                Err(error)
                    if nojournal
                        && last_segment
                        && error.code() == another_ext4::ErrCode::ENOTSUP
                        && !was_empty
                        && !drained_for_capacity =>
                {
                    // Pending blocks each reserve an extent slot. Publishing
                    // the queue can merge adjacent extents and free slots.
                    // Keep the eager range allocator for multi-page suffixes.
                    let admission = self.close_production_delalloc_admission_locked(
                        &mut self.inner.lock().delalloc.production,
                    )?;
                    drop(_io);
                    drop(_size);
                    drop(_invalidate);
                    self.drain_delalloc_before_eager()?;
                    drop(admission);
                    drained_for_capacity = true;
                    continue 'admission;
                }
                Err(error)
                    if matches!(
                        error.code(),
                        another_ext4::ErrCode::EINVAL | another_ext4::ErrCode::ENOTSUP
                    ) || (nojournal
                        && matches!(
                            error.code(),
                            another_ext4::ErrCode::EEXIST | another_ext4::ErrCode::ENOSPC
                        )) =>
                {
                    if let Some(authority) = authority.filter(|_| was_empty) {
                        let admission = {
                            let mut guard = self.inner.lock();
                            self.close_production_delalloc_admission_locked(
                                &mut guard.delalloc.production,
                            )?
                        };
                        drop(_io);
                        drop(_size);
                        drop(_invalidate);
                        self.release_empty_delalloc_pool(&fs, authority)?;
                        drop(admission);
                    }
                    return Ok(None);
                }
                Err(error) => {
                    if let Some(authority) = authority.filter(|_| was_empty) {
                        let admission = {
                            let mut guard = self.inner.lock();
                            self.close_production_delalloc_admission_locked(
                                &mut guard.delalloc.production,
                            )?
                        };
                        drop(_io);
                        drop(_size);
                        drop(_invalidate);
                        self.release_empty_delalloc_pool(&fs, authority)?;
                        drop(admission);
                    }
                    return Err(SystemError::from(error).into());
                }
            };
            let sequence = {
                let mut guard = self.inner.lock();
                let tail_eof = guard
                    .delalloc
                    .production
                    .entries
                    .get_last()
                    .map(|(_, entry)| match &entry.state {
                        ProductionDelallocEntryState::Prepared(pending)
                        | ProductionDelallocEntryState::Ready(pending) => pending.durable_eof,
                        ProductionDelallocEntryState::Claimed { durable_eof, .. } => *durable_eof,
                    })
                    .unwrap_or(old_size);
                let operation_missing = was_empty && operation.is_none();
                if guard.delalloc.production.admission_closed != 0
                    || guard.cached_file_size != Some(old_size)
                    || guard.cached_times.mtime != old_mtime
                    || guard.cached_times.ctime != old_ctime
                    || tail_eof != expected_durable_eof_before
                    || guard.delalloc.production.entries.contains_key(&page_start)
                    || guard.delalloc.production.entries.is_empty() != was_empty
                    || guard.delalloc.production.next_sequence != sequence
                    || operation_missing
                {
                    let mut admission = Some(self.close_production_delalloc_admission_locked(
                        &mut guard.delalloc.production,
                    )?);
                    let empty_cleanup = if was_empty {
                        let inode_num = guard.inner_inode_num;
                        drop(guard);
                        let pool = self.delalloc_pool.lock().take();
                        Some(EmptyDelallocCleanup {
                            _admission: admission
                                .take()
                                .expect("empty rollback owns its admission guard"),
                            inode_num,
                            pool,
                            owner: None,
                            registered: false,
                        })
                    } else {
                        drop(guard);
                        None
                    };
                    drop(_io);
                    drop(_size);
                    drop(_invalidate);
                    let mut reservation = reservation;
                    let cleanup_result = if let Some(cleanup) = empty_cleanup {
                        self.finish_empty_delalloc_cleanup(
                            &fs,
                            Some(&mut reservation),
                            cleanup,
                            false,
                        )
                        .map_err(SystemError::from)
                    } else {
                        let result = self.cancel_delalloc_reservation(&fs, &mut reservation);
                        drop(admission.take());
                        if result.is_err() {
                            fs.terminalize_idle_delalloc_after_fail_stop();
                        }
                        result
                    };
                    cleanup_result?;
                    return if operation_missing {
                        Err(SystemError::EIO.into())
                    } else {
                        Ok(None)
                    };
                }
                guard.delalloc.production.next_sequence = sequence + 1;
                if was_empty {
                    guard.delalloc.production.queue_operation = Some(
                        operation
                            .take()
                            .expect("first delayed entry preflighted its queue owner"),
                    );
                }
                guard
                    .delalloc
                    .production
                    .entries
                    .insert_prepared(node.initialize(
                        page_start,
                        ProductionDelallocEntry {
                            sequence,
                            state: ProductionDelallocEntryState::Prepared(
                                ProductionDelallocPending {
                                    reservation,
                                    certificate: None,
                                    offset: page_start,
                                    durable_eof: if nojournal {
                                        old_size.max(new_eof)
                                    } else {
                                        new_eof
                                    },
                                    inline_growth_from:
                                        (nojournal && new_eof > old_size).then_some(old_size),
                                    mtime: write_time,
                                    ctime: write_time,
                                    mtime_version,
                                    ctime_version,
                                },
                            ),
                        },
                    ));
                sequence
            };
            if was_empty {
                if let Err(error) = fs.register_delalloc_inode(inode_num, self_arc.clone()) {
                    let detached = {
                        let mut guard = self.inner.lock();
                        let matches_generation = guard
                            .delalloc
                            .production
                            .entries
                            .get(&page_start)
                            .is_some_and(|entry| {
                                matches!(entry,
                            ProductionDelallocEntry {
                                sequence: current,
                                state: ProductionDelallocEntryState::Prepared(_),
                            } if *current == sequence)
                            });
                        if !matches_generation
                            || guard.delalloc.production.entries.len() != 1
                            || guard.delalloc.production.queue_operation.is_none()
                        {
                            None
                        } else {
                            let admission = self
                                .close_production_delalloc_admission_locked(
                                    &mut guard.delalloc.production,
                                )
                                .ok();
                            admission.map(|admission| {
                                let entry = guard
                                    .delalloc
                                    .production
                                    .entries
                                    .remove(&page_start)
                                    .expect("registration rollback preflighted its entry");
                                let pending = match entry.state {
                                    ProductionDelallocEntryState::Prepared(pending) => pending,
                                    _ => unreachable!(),
                                };
                                let owner = guard.delalloc.production.queue_operation.take();
                                let inode_num = guard.inner_inode_num;
                                drop(guard);
                                let pool = self.delalloc_pool.lock().take();
                                (
                                    pending,
                                    EmptyDelallocCleanup {
                                        _admission: admission,
                                        inode_num,
                                        pool,
                                        owner,
                                        registered: false,
                                    },
                                )
                            })
                        }
                    };
                    drop(_io);
                    drop(_size);
                    drop(_invalidate);
                    let Some((mut pending, cleanup)) = detached else {
                        fs.fail_stop_lifecycle();
                        self.terminalize_idle_delalloc_after_fail_stop_inner(&fs, false);
                        fs.terminalize_idle_delalloc_after_fail_stop();
                        return Err(SystemError::EIO.into());
                    };
                    let duplicate_owner = error == SystemError::EIO;
                    if duplicate_owner {
                        // A duplicate key is a structural ownership conflict,
                        // not this generation's registry entry.  Freeze the
                        // mount before consuming our local capabilities and
                        // never remove the unknown owner by key.
                        fs.fail_stop_lifecycle();
                    }
                    let cleanup_result = self
                        .finish_empty_delalloc_cleanup(
                            &fs,
                            Some(&mut pending.reservation),
                            cleanup,
                            duplicate_owner,
                        )
                        .map_err(SystemError::from);
                    drop(pending);
                    cleanup_result?;
                    return Err(error.into());
                }
            }

            // Direct writeback only persists the mapping. Timestamp writeback
            // remains with the ordinary inode metadata queue.
            let times = if nojournal {
                Ext4FileSystem::mark_inode_modified(&self_arc, write_time)
            } else {
                Ok(())
            };
            drop(_io);
            drop(_size);
            let mut published = None;
            let publication = times.map_err(MemoryAllocationError::from).and_then(|()| {
                page_cache.try_write_single_page_segment_with_transition(
                    offset,
                    buf,
                    PageCacheExpectedDirtyTransition::Start,
                    owner,
                    creator,
                    |transition| published = transition.certificate(),
                )
            });
            let _size = self.size_lock.read();
            let _io = self.io_lock.lock();
            return match publication {
                Ok(written) => {
                    let Some(certificate) = published else {
                        drop(_io);
                        drop(_size);
                        drop(_invalidate);
                        fs.fail_stop_lifecycle();
                        fs.terminalize_idle_delalloc_after_fail_stop();
                        return Err(SystemError::EIO.into());
                    };
                    let mut guard = self.inner.lock();
                    let matches_generation = guard
                        .delalloc
                        .production
                        .entries
                        .get(&page_start)
                        .is_some_and(|entry| {
                            matches!(entry,
                        ProductionDelallocEntry {
                            sequence: current,
                            state: ProductionDelallocEntryState::Prepared(_),
                        } if *current == sequence)
                        });
                    if !matches_generation {
                        drop(guard);
                        drop(_io);
                        drop(_size);
                        drop(_invalidate);
                        fs.fail_stop_lifecycle();
                        fs.terminalize_idle_delalloc_after_fail_stop();
                        return Err(SystemError::EIO.into());
                    }
                    let entry = guard
                        .delalloc
                        .production
                        .entries
                        .get_mut(&page_start)
                        .expect("publication preflighted its prepared entry");
                    let ProductionDelallocEntryState::Prepared(pending) = core::mem::replace(
                        &mut entry.state,
                        ProductionDelallocEntryState::Claimed {
                            claim_incarnation: 0,
                            certificate,
                            durable_eof: new_eof,
                        },
                    ) else {
                        unreachable!()
                    };
                    let mut pending = pending;
                    pending.certificate = Some(certificate);
                    let (mtime_version, ctime_version) =
                        (pending.mtime_version, pending.ctime_version);
                    entry.state = ProductionDelallocEntryState::Ready(pending);
                    guard.cached_file_size = Some(if nojournal {
                        old_size.max(new_eof)
                    } else {
                        new_eof
                    });
                    if !nojournal {
                        guard.cached_times.mtime = write_time;
                        guard.cached_times.ctime = write_time;
                        guard.cached_mtime_version = mtime_version;
                        guard.cached_ctime_version = ctime_version;
                    }
                    Ok(Some(written))
                }
                Err(error) => {
                    let detached = {
                        let mut guard = self.inner.lock();
                        let matches_generation = guard
                            .delalloc
                            .production
                            .entries
                            .get(&page_start)
                            .is_some_and(|entry| {
                                matches!(entry,
                            ProductionDelallocEntry {
                                sequence: current,
                                state: ProductionDelallocEntryState::Prepared(_),
                            } if *current == sequence)
                            });
                        if !matches_generation {
                            None
                        } else {
                            let became_empty = guard.delalloc.production.entries.len() == 1;
                            if became_empty && guard.delalloc.production.queue_operation.is_none() {
                                None
                            } else {
                                let admission = self
                                    .close_production_delalloc_admission_locked(
                                        &mut guard.delalloc.production,
                                    )
                                    .ok();
                                admission.map(|admission| {
                                    let entry = guard
                                        .delalloc
                                        .production
                                        .entries
                                        .remove(&page_start)
                                        .expect("publication rollback preflighted its entry");
                                    let pending = match entry.state {
                                        ProductionDelallocEntryState::Prepared(pending) => pending,
                                        _ => unreachable!(),
                                    };
                                    if became_empty {
                                        let inode_num = guard.inner_inode_num;
                                        let owner =
                                            guard.delalloc.production.queue_operation.take();
                                        drop(guard);
                                        let pool = self.delalloc_pool.lock().take();
                                        (
                                            pending,
                                            Some(EmptyDelallocCleanup {
                                                _admission: admission,
                                                inode_num,
                                                pool,
                                                owner,
                                                registered: true,
                                            }),
                                            None,
                                        )
                                    } else {
                                        (pending, None, Some(admission))
                                    }
                                })
                            }
                        }
                    };
                    drop(_io);
                    drop(_size);
                    drop(_invalidate);
                    let Some((mut pending, empty_cleanup, admission)) = detached else {
                        fs.fail_stop_lifecycle();
                        fs.terminalize_idle_delalloc_after_fail_stop();
                        return Err(SystemError::EIO.into());
                    };
                    let cleanup_result = if let Some(cleanup) = empty_cleanup {
                        self.finish_empty_delalloc_cleanup(
                            &fs,
                            Some(&mut pending.reservation),
                            cleanup,
                            false,
                        )
                        .map_err(SystemError::from)
                    } else {
                        let result =
                            self.cancel_delalloc_reservation(&fs, &mut pending.reservation);
                        drop(admission);
                        if result.is_err() {
                            fs.terminalize_idle_delalloc_after_fail_stop();
                        }
                        result
                    };
                    drop(pending);
                    cleanup_result?;
                    if matches!(
                        error,
                        MemoryAllocationError::System(SystemError::EAGAIN_OR_EWOULDBLOCK)
                    ) {
                        Ok(None)
                    } else {
                        Err(error)
                    }
                }
            };
        }
    }

    fn cancel_delalloc_reservation(
        &self,
        fs: &Ext4FileSystem,
        reservation: &mut ProductionDelallocReservation,
    ) -> Result<(), SystemError> {
        let result = fs.retry_metadata_contention(|| {
            reservation.cancel(fs, self.delalloc_pool.lock().as_mut())
        });
        if result.is_err() {
            fs.fail_stop_lifecycle();
            reservation.terminalize(fs)?;
        }
        result
    }

    fn release_empty_delalloc_pool(
        &self,
        fs: &Arc<Ext4FileSystem>,
        authority: &another_ext4::DelallocAppendMapperAuthority,
    ) -> Result<(), SystemError> {
        let Some(mut pool) = self.delalloc_pool.lock().take() else {
            return Ok(());
        };
        let result = fs.retry_metadata_contention(|| {
            fs.fs
                .release_delalloc_extent_node_pool_authorized(authority, &mut pool)
        });
        if result.is_ok() {
            return Ok(());
        }
        fs.fail_stop_lifecycle();
        let terminal = fs
            .fs
            .terminalize_delalloc_extent_node_pool_authorized_after_fail_stop(authority, &mut pool)
            .map_err(SystemError::from);
        terminal.and(result)
    }

    pub(super) fn drain_delalloc_before_eager(&self) -> Result<(), SystemError> {
        self.drain_delalloc_for_writeback()
            .map_err(SystemError::from)
    }

    pub(super) fn drain_delalloc_for_writeback(&self) -> Result<(), vfs::WritebackError> {
        let fs = self.inner.lock().concret_fs();
        let mut journal_sync = None;
        loop {
            let (page_cache, first_page, last_page) = {
                let guard = self.inner.lock();
                let Some((_, head)) = guard.delalloc.production.head() else {
                    return Ok(());
                };
                let (first_offset, last_offset) = match &head.state {
                    ProductionDelallocEntryState::Prepared(pending) => {
                        (pending.offset, pending.offset)
                    }
                    ProductionDelallocEntryState::Ready(pending) => {
                        let last = guard
                            .delalloc
                            .production
                            .ready_prefix_end(pending.offset, usize::MAX)
                            .unwrap_or(pending.offset);
                        (pending.offset, last)
                    }
                    ProductionDelallocEntryState::Claimed { certificate, .. } => {
                        let offset = certificate.page_index() * MMArch::PAGE_SIZE;
                        (offset, offset)
                    }
                };
                (
                    guard.page_cache.clone().ok_or(SystemError::EIO)?,
                    first_offset / MMArch::PAGE_SIZE,
                    last_offset / MMArch::PAGE_SIZE,
                )
            };
            // Empty drains are ordinary metadata operations, not durability
            // requests. Only force progress when a real delayed head can make
            // the following PageCache wait depend on journal completion.
            if journal_sync.is_none() {
                journal_sync = fs.begin_journal_sync();
            }
            page_cache.manager().sync_data(first_page, last_page)?;
        }
    }

    /// Persist only the delayed-allocation prefix required to make one direct
    /// read range coherent with buffered writes.
    ///
    /// The lower mapper is FIFO, so reaching an overlapping entry may require
    /// submitting earlier entries, but entries after the final overlap are
    /// unrelated to this read and remain delayed.
    fn drain_delalloc_range_before_eager(
        &self,
        offset: usize,
        len: usize,
    ) -> Result<(), SystemError> {
        let fs = self.inner.lock().concret_fs();
        let mut journal_sync = None;
        if len == 0 {
            return Ok(());
        }
        let last_byte = offset.checked_add(len - 1).ok_or(SystemError::EOVERFLOW)?;
        let first_offset = offset & !(MMArch::PAGE_SIZE - 1);
        let last_offset = last_byte & !(MMArch::PAGE_SIZE - 1);
        let page_cache = self
            .inner
            .lock()
            .page_cache
            .clone()
            .ok_or(SystemError::EIO)?;

        loop {
            let batch = {
                let guard = self.inner.lock();
                let Some((&target_offset, _)) = guard
                    .delalloc
                    .production
                    .entries
                    .at_or_before(&last_offset)
                    .filter(|(&offset, _)| offset >= first_offset)
                else {
                    break;
                };
                let Some((&head_offset, head)) = guard.delalloc.production.head() else {
                    return Err(SystemError::EIO);
                };
                let submit_last = match &head.state {
                    ProductionDelallocEntryState::Prepared(_) => head_offset,
                    ProductionDelallocEntryState::Ready(_) => {
                        let max_entries = target_offset
                            .checked_sub(head_offset)
                            .and_then(|distance| distance.checked_div(MMArch::PAGE_SIZE))
                            .and_then(|pages| pages.checked_add(1))
                            .ok_or(SystemError::EIO)?;
                        guard
                            .delalloc
                            .production
                            .ready_prefix_end(head_offset, max_entries)
                            .unwrap_or(head_offset)
                    }
                    ProductionDelallocEntryState::Claimed { certificate, .. } => certificate
                        .page_index()
                        .checked_mul(MMArch::PAGE_SIZE)
                        .ok_or(SystemError::EOVERFLOW)?,
                };
                (
                    head_offset / MMArch::PAGE_SIZE,
                    submit_last / MMArch::PAGE_SIZE,
                )
            };
            if journal_sync.is_none() {
                journal_sync = fs.begin_journal_sync();
            }
            page_cache.manager().writeback_range(batch.0, batch.1)?;
        }

        // The requested range may also contain eager dirty pages, including
        // on nojournal and secondary writable mounts which never own delayed
        // mapper authority.
        page_cache.manager().writeback_range(
            first_offset / MMArch::PAGE_SIZE,
            last_offset / MMArch::PAGE_SIZE,
        )
    }

    /// Detach an idle delayed head after the lower mount has fail-stopped.
    /// Claimed heads remain owned by their live submission (which strongly
    /// holds the filesystem); Prepared/Ready heads have no other terminal
    /// owner and must be consumed here before filesystem teardown.
    pub(super) fn terminalize_idle_delalloc_after_fail_stop(&self, fs: &Ext4FileSystem) -> bool {
        self.terminalize_idle_delalloc_after_fail_stop_inner(fs, true)
    }

    fn terminalize_idle_delalloc_after_fail_stop_inner(
        &self,
        fs: &Ext4FileSystem,
        registered: bool,
    ) -> bool {
        let (inode_num, pending, owner) =
            {
                let _io = self.io_lock.lock();
                let mut guard = self.inner.lock();
                let inode_num = guard.inner_inode_num;
                if guard.delalloc.production.entries.values().any(|entry| {
                    matches!(entry.state, ProductionDelallocEntryState::Claimed { .. })
                }) {
                    return false;
                }
                let pending = core::mem::take(&mut guard.delalloc.production.entries);
                let owner = guard.delalloc.production.queue_operation.take();
                (inode_num, pending, owner)
            };
        for (_, entry) in pending {
            let mut pending = match entry.state {
                ProductionDelallocEntryState::Prepared(pending)
                | ProductionDelallocEntryState::Ready(pending) => pending,
                ProductionDelallocEntryState::Claimed { .. } => unreachable!(),
            };
            let _ = pending.reservation.terminalize(fs);
        }
        if let Some(authority) = fs.delalloc_mapper_authority.as_ref() {
            if let Some(mut pool) = self.delalloc_pool.lock().take() {
                let _terminalized = fs
                    .fs
                    .terminalize_delalloc_extent_node_pool_authorized_after_fail_stop(
                        authority, &mut pool,
                    );
            }
        }
        if registered {
            fs.unregister_delalloc_inode(inode_num);
        }
        drop(owner);
        true
    }

    fn quarantine_unexpected_rename_reclaim<T>(
        fs: &Arc<Ext4FileSystem>,
        handle: another_ext4::InodeReclaimHandle,
    ) -> Result<T, SystemError> {
        fs.fail_stop_lifecycle();
        // Never risk a second pending capability on a guessed canonical inode.
        // The fail-stopped mount owns this handle until durable orphan recovery
        // can complete after teardown.
        fs.quarantined_reclaims.lock().push(handle);
        Err(SystemError::EIO)
    }

    fn release_clean_metadata_queue_owner(&self, fs: &Arc<Ext4FileSystem>) {
        if let Some(inode) = self.retention_callback_self.upgrade() {
            fs.release_clean_queued_inode(&inode);
        }
    }

    fn reclaim_with_metadata_contention_retry(
        fs: &Arc<Ext4FileSystem>,
        mut handle: another_ext4::InodeReclaimHandle,
    ) -> Result<(), (another_ext4::Ext4Error, another_ext4::InodeReclaimHandle)> {
        let mut writer_wait = None;
        loop {
            let result = fs.fs.reclaim_inode(handle);
            drop(writer_wait.take());
            match result {
                Ok(()) => return Ok(()),
                Err(failure) => {
                    let (error, returned_handle) = failure.into_parts();
                    if error.code() != another_ext4::ErrCode::EAGAIN {
                        return Err((error, returned_handle));
                    }
                    handle = returned_handle;
                    let observed = match fs.prepare_metadata_writer_wait() {
                        Ok(another_ext4::MetadataWriterRetry::Retry) => continue,
                        Ok(another_ext4::MetadataWriterRetry::Wait { observed, intent }) => {
                            writer_wait = intent;
                            observed
                        }
                        Err(error) => return Err((error, handle)),
                    };
                    if let Err(error) = fs.wait_metadata_mutation_progress_raw(observed) {
                        return Err((error, handle));
                    }
                }
            }
        }
    }

    fn reclaim_temporary_inode(
        fs: &Arc<Ext4FileSystem>,
        parent_inode_num: u32,
        name: &str,
        inode: Arc<LockedExt4Inode>,
    ) -> Result<(), SystemError> {
        let lifecycle = inode.lifecycle().clone();
        let _link_mutation = lifecycle.lock_link_mutation();
        let tombstone = fs.begin_freeing(&inode)?;
        let _reuse = fs.begin_reclaim();
        let mut writer_wait = None;
        let handle = loop {
            let result = fs.fs.unlink(parent_inode_num, name);
            drop(writer_wait.take());
            match result {
                Ok(Some(handle)) => break handle,
                Ok(None) => {
                    let error = SystemError::EIO;
                    let _ = fs.poison_freeing(tombstone, error.clone());
                    return Err(error);
                }
                Err(error) if error.code() == another_ext4::ErrCode::EAGAIN => {
                    let observed = match fs.prepare_metadata_writer_wait() {
                        Ok(another_ext4::MetadataWriterRetry::Retry) => continue,
                        Ok(another_ext4::MetadataWriterRetry::Wait { observed, intent }) => {
                            writer_wait = intent;
                            observed
                        }
                        Err(error) => {
                            let error = SystemError::from(error);
                            let _ = fs.poison_freeing(tombstone, error.clone());
                            return Err(error);
                        }
                    };
                    if let Err(error) = fs.wait_metadata_mutation_progress(observed) {
                        let _ = fs.poison_freeing(tombstone, error.clone());
                        return Err(error);
                    }
                }
                Err(error) => {
                    let error = SystemError::from(error);
                    let _ = fs.poison_freeing(tombstone, error.clone());
                    return Err(error);
                }
            }
        };
        inode.register_pending_removal();
        if let Err((error, handle)) = Self::reclaim_with_metadata_contention_retry(fs, handle) {
            *inode.pending_reclaim.lock() = Some(handle);
            let error = SystemError::from(error);
            let _ = fs.poison_freeing(tombstone, error.clone());
            return Err(error);
        }
        fs.complete_freeing(tombstone)?;
        inode.pending_removal_token.lock().take();
        Ok(())
    }

    #[inline]
    fn begin_operation(&self) -> Result<Ext4InodeOperation, SystemError> {
        self.lifecycle.begin_operation()
    }

    pub(super) fn lifecycle(&self) -> &Arc<Ext4InodeLifecycle> {
        &self.lifecycle
    }

    /// 更新 rename 后的缓存
    fn update_rename_cache(
        &self,
        target: &Arc<LockedExt4Inode>,
        src_dir: u32,
        dst_dir: u32,
        old_dname: &DName,
        new_dname: &DName,
        had_dst: bool,
    ) {
        if src_dir == dst_dir {
            let mut guard = self.inner.lock();
            if had_dst {
                guard.children.remove(new_dname);
            }
            if let Some(child) = guard.children.remove(old_dname) {
                child.inner.lock().dname = new_dname.clone();
                guard.children.insert(new_dname.clone(), child);
            }
        } else {
            let (mut src_guard, mut dst_guard) = if src_dir < dst_dir {
                (self.inner.lock(), target.inner.lock())
            } else {
                let d = target.inner.lock();
                let s = self.inner.lock();
                (s, d)
            };

            if had_dst {
                dst_guard.children.remove(new_dname);
            }
            if let Some(child) = src_guard.children.remove(old_dname) {
                dst_guard.children.insert(new_dname.clone(), child.clone());
                drop(src_guard);
                drop(dst_guard);
                let mut child_guard = child.inner.lock();
                child_guard.dname = new_dname.clone();
                child_guard.parent = Arc::downgrade(target);
            }
        }
    }

    /// 更新 exchange 后的缓存：交换两个条目
    fn update_exchange_cache(
        &self,
        target: &Arc<LockedExt4Inode>,
        src_dir: u32,
        dst_dir: u32,
        old_dname: &DName,
        new_dname: &DName,
    ) {
        if src_dir == dst_dir {
            // 同目录交换
            let mut guard = self.inner.lock();
            let old_child = guard.children.remove(old_dname);
            let new_child = guard.children.remove(new_dname);

            if let Some(child) = old_child {
                child.inner.lock().dname = new_dname.clone();
                guard.children.insert(new_dname.clone(), child);
            }
            if let Some(child) = new_child {
                child.inner.lock().dname = old_dname.clone();
                guard.children.insert(old_dname.clone(), child);
            }
        } else {
            // 跨目录交换
            let (mut src_guard, mut dst_guard) = if src_dir < dst_dir {
                (self.inner.lock(), target.inner.lock())
            } else {
                let d = target.inner.lock();
                let s = self.inner.lock();
                (s, d)
            };

            let old_child = src_guard.children.remove(old_dname);
            let new_child = dst_guard.children.remove(new_dname);

            // old_child 移到 target 目录
            if let Some(child) = old_child {
                dst_guard.children.insert(new_dname.clone(), child.clone());
                drop(src_guard);
                drop(dst_guard);

                let mut child_guard = child.inner.lock();
                child_guard.dname = new_dname.clone();
                child_guard.parent = Arc::downgrade(target);
                drop(child_guard);

                // 重新获取锁处理 new_child
                if let Some(new_c) = new_child {
                    let mut src_guard = self.inner.lock();
                    src_guard.children.insert(old_dname.clone(), new_c.clone());
                    drop(src_guard);

                    let mut new_c_guard = new_c.inner.lock();
                    new_c_guard.dname = old_dname.clone();
                    new_c_guard.parent = self.inner.lock().self_ref.clone();
                }
            } else if let Some(new_c) = new_child {
                // 只有 new_child 在缓存中
                src_guard.children.insert(old_dname.clone(), new_c.clone());
                drop(src_guard);
                drop(dst_guard);

                let mut new_c_guard = new_c.inner.lock();
                new_c_guard.dname = old_dname.clone();
                new_c_guard.parent = self.inner.lock().self_ref.clone();
            }
        }
    }

    pub fn new(
        inode_num: u32,
        vfs_inode_id: InodeId,
        fs_ptr: Weak<super::filesystem::Ext4FileSystem>,
        dname: DName,
        parent: Option<Weak<LockedExt4Inode>>,
    ) -> Result<Arc<Self>, SystemError> {
        let fs = fs_ptr.upgrade().ok_or(SystemError::EIO)?;
        let attr = fs.retry_metadata_read_contention(|| fs.fs.getattr(inode_num))?;
        Self::new_with_attr(inode_num, vfs_inode_id, fs_ptr, dname, parent, &attr)
    }

    pub(super) fn new_with_attr(
        inode_num: u32,
        vfs_inode_id: InodeId,
        fs_ptr: Weak<super::filesystem::Ext4FileSystem>,
        dname: DName,
        parent: Option<Weak<LockedExt4Inode>>,
        attr: &another_ext4::FileAttr,
    ) -> Result<Arc<Self>, SystemError> {
        debug_assert_eq!(inode_num, attr.ino);
        let fs = fs_ptr.upgrade().ok_or(SystemError::EIO)?;
        let dax_enabled = Self::initial_dax_policy(&fs, inode_num, attr.ftype)?;
        let lifecycle = Ext4InodeLifecycle::new();
        let inode = Arc::new_cyclic(|self_ref| LockedExt4Inode {
            dax_enabled,
            dirtied_at_ns: AtomicU64::new(0),
            inner: Mutex::new(Ext4Inode::new(
                inode_num,
                vfs_inode_id,
                fs_ptr.clone(),
                dname,
                parent,
                Ext4InodeTimes::from(attr),
            )),
            io_lock: Mutex::new(()),
            mapping_io: Ext4MappingIoDomain::new(),
            metadata_commit_lock: Mutex::new(()),
            size_lock: RwSem::new(()),
            size_change_lock: RwSem::new(()),
            write_capability_absent: AtomicBool::new(false),
            namespace_lock: RwSem::new(0),
            link_mutation_coordinator: LinkMutationCoordinator::new(),
            lifecycle,
            retention: InodeRetentionState::new(),
            pending_reclaim: SpinLock::new(None),
            pending_removal_token: SpinLock::new(None),
            tmpfile_linkable: AtomicBool::new(false),
            eviction_scheduled: SpinLock::new(false),
            retention_callback_self: self_ref.clone(),
            eviction_filesystem: SpinLock::new(fs_ptr.clone()),
            delalloc_progress: Ext4DelallocProgress::new(),
            delalloc_pool: Mutex::new(None),
        });
        let mut guard = inode.inner.lock();

        // 设置self_ref
        guard.self_ref = Arc::downgrade(&inode);
        guard.cached_file_size = Some(attr.size);

        // Preserve the established eager backend until the delayed-allocation
        // protocol can split ext4's `io_lock`-protected claim/bind phase from
        // PageCache snapshotting. `snapshot_writeback_batch()` calls
        // `mkclean_page()`, which takes an AddressSpace read lock; a shared
        // mmap fault already holds AddressSpace write while it enters
        // `prepare_mmap_write()` and takes `io_lock`. Holding `io_lock` across
        // the current generic admission callback would therefore form an
        // ABBA. Do not add an ext4 admission wrapper here until that split,
        // token lifecycle, and defer/progress protocol are complete.
        let backend: Arc<dyn PageCacheBackend> =
            if attr.ftype == FileType::RegularFile && fs.is_read_only() {
                Arc::new(Ext4ReadOnlyPageCacheBackend(Ext4PageCacheBackend::new(
                    Arc::downgrade(&inode),
                )))
            } else if attr.ftype == FileType::RegularFile && fs.supports_delalloc() {
                Arc::new(Ext4PageCacheBackend::new(Arc::downgrade(&inode)))
            } else {
                let batch_pages = if attr.ftype == FileType::RegularFile {
                    super::gendisk::EXT4_BLOCKS_PER_BULK_IO
                } else {
                    1
                };
                Arc::new(AsyncPageCacheBackend::with_write_batch_pages(
                    Arc::downgrade(&inode) as Weak<dyn IndexNode>,
                    batch_pages,
                ))
            };
        let page_cache = PageCache::new_file(
            Arc::downgrade(&inode) as Weak<dyn IndexNode>,
            backend,
            &fs.writeback_domain,
        )?;
        guard.page_cache = Some(page_cache);

        // 对于 FIFO，创建 pipe inode
        if attr.ftype == FileType::Fifo {
            let pipe_inode = LockedPipeInode::new_fifo_shell();
            pipe_inode.set_fifo();
            guard.special_node = Some(SpecialNodeData::Pipe(pipe_inode));
        }

        drop(guard);
        Ok(inode)
    }

    fn read_metadata(&self, for_stat: bool) -> Result<vfs::Metadata, SystemError> {
        let _operation = self.begin_operation()?;
        let (fs, inode_num, vfs_inode_id, cached_size) = {
            let guard = self.inner.lock();
            (
                guard.concret_fs(),
                guard.inner_inode_num,
                guard.vfs_inode_id,
                guard.cached_file_size,
            )
        };
        let attr = fs
            .retry_metadata_read_contention(|| {
                if for_stat {
                    fs.fs.getattr_for_stat(inode_num)
                } else {
                    fs.fs.getattr_for_operation(inode_num)
                }
            })
            .map_err(|error| {
                if error == SystemError::ERANGE {
                    SystemError::EOVERFLOW
                } else {
                    error
                }
            })?;
        // Read authoritative in-memory timestamps after the lower snapshot.
        let cached_times = self.inner.lock().cached_times;
        Ok(Self::metadata_from_attr(
            &fs,
            vfs_inode_id,
            cached_size,
            cached_times,
            attr,
        ))
    }

    fn metadata_from_attr(
        fs: &Ext4FileSystem,
        vfs_inode_id: InodeId,
        cached_size: Option<u64>,
        cached_times: Ext4InodeTimes,
        attr: another_ext4::FileAttr,
    ) -> vfs::Metadata {
        let raw_dev = if matches!(attr.ftype, FileType::CharacterDev | FileType::BlockDev) {
            let (major, minor) = attr.rdev;
            DeviceNumber::new(Major::new(major), minor)
        } else {
            DeviceNumber::default()
        };
        vfs::Metadata {
            inode_id: vfs_inode_id,
            size: cached_size.unwrap_or(attr.size) as i64,
            blk_size: another_ext4::BLOCK_SIZE,
            blocks: attr.blocks as usize,
            atime: PosixTimeSpec::new(cached_times.atime.into(), 0),
            btime: PosixTimeSpec::new(attr.atime.into(), 0),
            mtime: PosixTimeSpec::new(cached_times.mtime.into(), 0),
            ctime: PosixTimeSpec::new(cached_times.ctime.into(), 0),
            file_type: Self::file_type(attr.ftype),
            mode: InodeMode::from_bits_truncate(attr.perm.bits() as u32),
            flags: InodeFlags::empty(),
            nlinks: attr.links as usize,
            uid: attr.uid as usize,
            gid: attr.gid as usize,
            dev_id: fs.raw_dev.data() as usize,
            raw_dev,
        }
    }

    fn file_type(ftype: FileType) -> vfs::FileType {
        match ftype {
            FileType::RegularFile => vfs::FileType::File,
            FileType::Directory => vfs::FileType::Dir,
            FileType::CharacterDev => vfs::FileType::CharDevice,
            FileType::BlockDev => vfs::FileType::BlockDevice,
            FileType::Fifo => vfs::FileType::Pipe,
            FileType::Socket => vfs::FileType::Socket,
            FileType::SymLink => vfs::FileType::SymLink,
            _ => {
                log::warn!("Unknown file type, going to treat it as a file");
                vfs::FileType::File
            }
        }
    }
}

impl LockedExt4Inode {
    pub(super) fn mark_metadata_dirty(&self, guard: &mut Ext4Inode, dirty: InodeDirtyState) {
        if !guard
            .dirty_state
            .intersects(InodeDirtyState::PERSISTENT_DIRTY)
        {
            self.dirtied_at_ns
                .store(crate::time::deadline::now_ns(), Ordering::Release);
        }
        guard.dirty_state.insert(dirty);
    }

    pub(super) fn metadata_due(&self, cutoff: u64) -> bool {
        self.dirtied_at_ns.load(Ordering::Acquire) <= cutoff
    }
}

impl Ext4Inode {
    fn access_acl(&mut self) -> Result<Option<Arc<vfs::posix_acl::PosixAcl>>, SystemError> {
        self.load_acl(false)
    }

    fn load_acl(&mut self, default: bool) -> Result<Option<Arc<vfs::PosixAcl>>, SystemError> {
        let fs = self.concret_fs();
        let (name, cache) = if default {
            (vfs::posix_acl::DEFAULT, &mut self.cached_default_acl)
        } else {
            (vfs::posix_acl::ACCESS, &mut self.cached_access_acl)
        };
        if let Some(cached) = cache {
            return Ok(cached.clone());
        }
        let acl = match fs.retry_metadata_read_contention(|| {
            fs.fs
                .with_xattr_value(self.inner_inode_num, name, super::acl::from_disk)
        }) {
            Ok(decoded) => decoded?.map(Arc::new),
            Err(SystemError::ENODATA) => None,
            Err(err) => return Err(err),
        };
        *cache = Some(acl.clone());
        Ok(acl)
    }

    fn concret_fs(&self) -> Arc<Ext4FileSystem> {
        self.fs_ptr
            .upgrade()
            .expect("Ext4FileSystem should be alive")
    }

    pub(super) fn new(
        inode_num: u32,
        vfs_inode_id: InodeId,
        fs_ptr: Weak<Ext4FileSystem>,
        dname: DName,
        parent: Option<Weak<LockedExt4Inode>>,
        times: Ext4InodeTimes,
    ) -> Self {
        Self {
            inner_inode_num: inode_num,
            fs_ptr,
            page_cache: None,
            children: BTreeMap::new(),
            lookup_names: None,
            last_miss: DirectoryMiss::default(),
            dname,
            vfs_inode_id,
            parent: parent.unwrap_or_default(),
            self_ref: Weak::new(), // 将在LockedExt4Inode::new()中设置
            special_node: None,
            cached_file_size: None,
            cached_access_acl: None,
            cached_default_acl: None,
            cached_times: times,
            cached_atime_version: 0,
            cached_mtime_version: 0,
            cached_ctime_version: 0,
            durable_atime_version: 0,
            durable_mtime_version: 0,
            durable_ctime_version: 0,
            delalloc: DelallocInodeState::default(),
            dirty_state: InodeDirtyState::empty(),
        }
    }

    /// Construct the bootstrap root inode used while its filesystem object is
    /// still being formed by `Arc::new_cyclic`.
    ///
    /// Keeping this special construction here prevents sibling modules from
    /// depending on private inode-internal state such as the delayed
    /// allocation planner.  The root has no filesystem back-pointer until
    /// publication, and is its own namespace parent, matching the previous
    /// explicit construction.
    pub(super) fn new_mount_root(self_ref: Weak<LockedExt4Inode>, times: Ext4InodeTimes) -> Self {
        let mut inode = Self::new(
            another_ext4::EXT4_ROOT_INO,
            generate_inode_id(),
            Weak::new(),
            DName::from("/"),
            Some(self_ref.clone()),
            times,
        );
        inode.self_ref = self_ref;
        inode
    }
}

impl LockedExt4Inode {
    /// Transfer the authoritative result of a namespace transaction to this
    /// canonical inode lifetime. `None` means another hard link remains;
    /// `Some` is the unique capability for the zero-link orphan.
    fn handoff_namespace_reclaim(
        self: &Arc<Self>,
        reclaim: Option<another_ext4::InodeReclaimHandle>,
    ) -> Result<(), SystemError> {
        let Some(handle) = reclaim else {
            return Ok(());
        };
        let (fs, inode_num) = {
            let inner = self.inner.lock();
            (inner.concret_fs(), inner.inner_inode_num)
        };
        if handle.inode_id() != inode_num {
            // Never attach a capability to the wrong canonical lifetime. The
            // fail-stopped mount retains it for durable orphan recovery.
            fs.fail_stop_lifecycle();
            fs.quarantined_reclaims.lock().push(handle);
            return Err(SystemError::EIO);
        }
        self.defer_reclaim(handle)
    }

    /// Publish the one-shot capability produced by the final unlink. Physical
    /// reclaim waits until every semantic VFS owner has released this inode.
    pub(super) fn defer_reclaim(
        self: &Arc<Self>,
        handle: another_ext4::InodeReclaimHandle,
    ) -> Result<(), SystemError> {
        let mut pending = self.pending_reclaim.lock();
        if pending.is_some() {
            return Err(SystemError::EIO);
        }
        self.register_pending_removal();
        *pending = Some(handle);
        drop(pending);
        self.try_schedule_deferred_eviction()
    }

    fn cancel_deferred_reclaim_after_relink(&self) {
        // Dropping the capability is the in-memory counterpart of the durable
        // orphan-del transaction. A queued eviction, if any, observes None and
        // cleanly aborts instead of treating cancellation as corruption.
        let cancelled = self.pending_reclaim.lock().take().is_some();
        if cancelled {
            self.pending_removal_token.lock().take();
        }
    }

    fn register_pending_removal(&self) {
        let mut token = self.pending_removal_token.lock();
        if token.is_none() {
            if let Some(fs) = self.eviction_filesystem.lock().upgrade() {
                *token = fs
                    .writeback_domain
                    .bound_superblock()
                    .map(|sb| sb.pending_removal());
            }
        }
    }

    fn try_schedule_deferred_eviction(self: &Arc<Self>) -> Result<(), SystemError> {
        if self.pending_reclaim.lock().is_none() {
            return Ok(());
        }
        let mut scheduled = self.eviction_scheduled.lock();
        if *scheduled {
            return Ok(());
        }
        if self.retention.try_begin_freeing().is_err() {
            return Ok(());
        }
        *scheduled = true;
        let fs = match self.eviction_filesystem.lock().upgrade() {
            Some(fs) => fs,
            None => {
                *scheduled = false;
                self.retention.abort_freeing();
                return Err(SystemError::ESTALE);
            }
        };
        if let Err(error) = fs.schedule_inode_eviction(self.clone()) {
            *scheduled = false;
            self.retention.abort_freeing();
            return Err(error);
        }
        Ok(())
    }

    pub(super) fn run_deferred_eviction(self: &Arc<Self>) -> Result<(), vfs::WritebackError> {
        // Final reclaim is also a size/extent publisher.  Close the narrow
        // delayed-append front and materialise its exact head before taking
        // the lifecycle to Freeing or discarding PageCache state.
        let _delalloc_admission = self.close_production_delalloc_admission()?;
        self.drain_delalloc_for_writeback()?;
        let fs = self.inner.lock().concret_fs();
        let tombstone = match fs.begin_freeing(self) {
            Ok(tombstone) => tombstone,
            Err(error) => {
                *self.eviction_scheduled.lock() = false;
                self.retention.abort_freeing();
                return Err(error.into());
            }
        };
        // Serialize the final capability decision with final unlink/relink.
        // `begin_freeing` first closes operation admission and drains existing
        // operations, so this ordering cannot deadlock a relink that already
        // owns the link-mutation lock.
        let _link_mutation = self.lifecycle().lock_link_mutation();
        let handle = match self.pending_reclaim.lock().take() {
            Some(handle) => handle,
            None => {
                fs.abort_freeing(tombstone)?;
                *self.eviction_scheduled.lock() = false;
                self.retention.abort_freeing();
                return Ok(());
            }
        };
        let _reuse = fs.begin_reclaim();
        if let Some(page_cache) = self.page_cache() {
            if let Err(error) = page_cache.truncate(0) {
                *self.pending_reclaim.lock() = Some(handle);
                let _ = fs.poison_freeing(tombstone, error.clone());
                return Err(error.into());
            }
        }
        match Self::reclaim_with_metadata_contention_retry(&fs, handle) {
            Ok(()) => {
                fs.complete_freeing(tombstone)?;
                self.pending_removal_token.lock().take();
                Ok(())
            }
            Err((error, handle)) => {
                *self.pending_reclaim.lock() = Some(handle);
                let error = fs.metadata_writeback_error(error);
                let errno = match &error {
                    vfs::WritebackError::SuperblockReported(errno)
                    | vfs::WritebackError::Unreported(errno) => errno,
                };
                let _ = fs.poison_freeing(tombstone, errno.clone());
                Err(error)
            }
        }
    }

    fn freeze_metadata(&self, datasync: bool) -> Result<Ext4FrozenMetadata, SystemError> {
        let _size = self.size_lock.read();
        let _io = self.io_lock.lock();
        let guard = self.inner.lock();
        let mut dirty = guard
            .dirty_state
            .intersection(InodeDirtyState::PERSISTENT_DIRTY);
        if datasync {
            dirty.remove(
                InodeDirtyState::ATIME_DIRTY
                    | InodeDirtyState::MTIME_DIRTY
                    | InodeDirtyState::CTIME_DIRTY,
            );
        }
        Ok(Ext4FrozenMetadata::capture(&guard, dirty))
    }

    fn flush_frozen_metadata(&self, snapshot: Ext4FrozenMetadata) -> Result<(), SystemError> {
        let _io = self.io_lock.lock();
        let _metadata_commit = self.metadata_commit_lock.lock();
        let (current_size, times) = {
            let guard = self.inner.lock();
            (guard.cached_file_size, snapshot.pending_times(&guard))
        };

        // Cached SIZE_DIRTY is growth-only. A concurrent truncate commits
        // synchronously and leaves a smaller cached size; never resurrect the
        // frozen pre-truncate EOF. Conversely, a later growth may coexist with
        // this fsync, so the lower layer applies this size as a lower bound.
        let size = snapshot
            .dirty
            .contains(InodeDirtyState::SIZE_DIRTY)
            .then_some(snapshot.cached_size)
            .flatten()
            .filter(|frozen| current_size.is_some_and(|current| current >= *frozen));
        if size.is_some() || times.atime.is_some() || times.mtime.is_some() || times.ctime.is_some()
        {
            snapshot.fs.retry_metadata_contention(|| {
                snapshot.fs.fs.commit_inode_metadata(
                    snapshot.inode_num,
                    size,
                    times.atime,
                    times.mtime,
                    times.ctime,
                )
            })?;
        }

        let mut guard = self.inner.lock();
        snapshot.confirm_times(&mut guard, times);
        if size.is_some() && guard.cached_file_size == snapshot.cached_size {
            guard.dirty_state.remove(InodeDirtyState::SIZE_DIRTY);
        }
        drop(guard);
        self.release_clean_metadata_queue_owner(&snapshot.fs);
        Ok(())
    }

    fn flush_metadata(&self, datasync: bool) -> Result<(), vfs::WritebackError> {
        let _operation = self.begin_operation()?;
        let _delalloc_admission = self.close_production_delalloc_admission()?;
        self.drain_delalloc_for_writeback()?;
        let _io_guard = self.io_lock.lock();
        let _metadata_commit = self.metadata_commit_lock.lock();
        let (
            fs,
            inode_num,
            dirty,
            cached_size,
            cached_times,
            cached_atime_version,
            cached_mtime_version,
            cached_ctime_version,
        ) = {
            let guard = self.inner.lock();
            (
                guard.concret_fs(),
                guard.inner_inode_num,
                guard.dirty_state,
                guard.cached_file_size,
                guard.cached_times,
                guard.cached_atime_version,
                guard.cached_mtime_version,
                guard.cached_ctime_version,
            )
        };

        let size_dirty = dirty.contains(InodeDirtyState::SIZE_DIRTY);
        let atime_dirty = dirty.contains(InodeDirtyState::ATIME_DIRTY);
        let mtime_dirty = dirty.contains(InodeDirtyState::MTIME_DIRTY);
        let ctime_dirty = dirty.contains(InodeDirtyState::CTIME_DIRTY);

        if !size_dirty && (datasync || (!atime_dirty && !mtime_dirty && !ctime_dirty)) {
            self.release_clean_metadata_queue_owner(&fs);
            return Ok(());
        }

        let size = if size_dirty {
            Some(match cached_size {
                Some(size) => size,
                None => {
                    fs.retry_metadata_read_contention(|| fs.fs.getattr(inode_num))?
                        .size
                }
            })
        } else {
            None
        };
        let atime = if !datasync && atime_dirty {
            Some(cached_times.atime)
        } else {
            None
        };
        let mtime = if !datasync && mtime_dirty {
            Some(cached_times.mtime)
        } else {
            None
        };
        let ctime = if !datasync && ctime_dirty {
            Some(cached_times.ctime)
        } else {
            None
        };
        fs.retry_metadata_writeback(
            || {
                fs.fs
                    .commit_inode_metadata(inode_num, size, atime, mtime, ctime)
            },
            true,
        )?;

        let mut guard = self.inner.lock();
        if !datasync && atime_dirty {
            guard.durable_atime_version = guard.durable_atime_version.max(cached_atime_version);
        }
        if !datasync && mtime_dirty {
            guard.durable_mtime_version = guard.durable_mtime_version.max(cached_mtime_version);
        }
        if !datasync && ctime_dirty {
            guard.durable_ctime_version = guard.durable_ctime_version.max(cached_ctime_version);
        }
        if size_dirty && guard.cached_file_size == cached_size {
            guard.dirty_state.remove(InodeDirtyState::SIZE_DIRTY);
        }
        if !datasync && atime_dirty && guard.cached_atime_version == cached_atime_version {
            guard.dirty_state.remove(InodeDirtyState::ATIME_DIRTY);
        }
        if !datasync && mtime_dirty && guard.cached_mtime_version == cached_mtime_version {
            guard.dirty_state.remove(InodeDirtyState::MTIME_DIRTY);
        }
        if !datasync && ctime_dirty && guard.cached_ctime_version == cached_ctime_version {
            guard.dirty_state.remove(InodeDirtyState::CTIME_DIRTY);
        }
        drop(guard);
        self.release_clean_metadata_queue_owner(&fs);
        Ok(())
    }

    /// Admit an inline hole, or merge with the existing lease for this page.
    /// The same I/O lock protects both handoff and writeback claim.
    pub(super) fn try_mmap_delalloc(
        &self,
        index: usize,
        page: &Arc<Page>,
    ) -> Result<Ext4InlineMmapWrite, SystemError> {
        let _size = self
            .size_lock
            .try_read()
            .ok_or(SystemError::EAGAIN_OR_EWOULDBLOCK)?;
        let _io = self
            .io_lock
            .try_lock()
            .map_err(|_| SystemError::EAGAIN_OR_EWOULDBLOCK)?;
        let offset = index
            .checked_mul(MMArch::PAGE_SIZE)
            .ok_or(SystemError::EFBIG)?;
        let logical = u32::try_from(index).map_err(|_| SystemError::EFBIG)?;
        let (fs, inode_num, file_size, cache, expected, sequence, empty) = {
            let guard = self
                .inner
                .try_lock()
                .map_err(|_| SystemError::EAGAIN_OR_EWOULDBLOCK)?;
            let queue = &guard.delalloc.production;
            if queue.admission_closed != 0 || queue.head_is_claimed() {
                return Err(SystemError::EAGAIN_OR_EWOULDBLOCK);
            }
            if guard.dirty_state.contains(InodeDirtyState::SIZE_DIRTY) {
                return Ok(Ext4InlineMmapWrite::Eager);
            }
            let Some(file_size) = guard.cached_file_size else {
                return Ok(Ext4InlineMmapWrite::Eager);
            };
            if offset as u64 >= file_size {
                return Err(SystemError::EFBIG);
            }
            let expected = match queue.entries.get(&offset) {
                None if queue.has_inline_growth() => return Ok(Ext4InlineMmapWrite::Eager),
                None => PageCacheExpectedDirtyTransition::Start,
                Some(entry) => match &entry.state {
                    ProductionDelallocEntryState::Ready(pending) => {
                        PageCacheExpectedDirtyTransition::Merge(
                            pending.certificate.ok_or(SystemError::EIO)?,
                        )
                    }
                    _ => return Err(SystemError::EAGAIN_OR_EWOULDBLOCK),
                },
            };
            (
                guard.concret_fs(),
                guard.inner_inode_num,
                file_size,
                guard.page_cache.clone().ok_or(SystemError::EIO)?,
                expected,
                queue.next_sequence,
                queue.entries.is_empty(),
            )
        };
        let next_sequence = sequence.checked_add(1).ok_or(SystemError::EOVERFLOW)?;
        let inode = self
            .retention_callback_self
            .upgrade()
            .ok_or(SystemError::ESTALE)?;
        let mut operation = if empty {
            Some(self.lifecycle.try_begin_operation()?)
        } else {
            None
        };
        let time = PosixTimeSpec::now().tv_sec.to_u32().unwrap_or(0);
        if let Err(error) = fs.try_mark_mmap_modified(&inode, time) {
            return if error == SystemError::EAGAIN_OR_EWOULDBLOCK {
                Ext4InlineMmapWait::Page {
                    fs,
                    inode,
                    cache,
                    index,
                    page: page.clone(),
                }
                .into_retry()
            } else {
                Err(error)
            };
        }

        let mut metadata_retry = false;
        let mut publish = || {
            let ((mut guard, reservation), transition) = cache
                .manager()
                .try_prepare_mkwrite_with_admission(index, page, expected, || {
                    let guard = self
                        .inner
                        .try_lock()
                        .map_err(|_| SystemError::EAGAIN_OR_EWOULDBLOCK)?;
                    let reservation = if matches!(expected, PageCacheExpectedDirtyTransition::Start)
                    {
                        let node =
                            PreparedNodeStorage::try_new().map_err(|_| SystemError::ENOMEM)?;
                        match fs
                            .fs
                            .try_reserve_nojournal_inline_block_cached(inode_num, logical)
                        {
                            Ok(Some(reservation)) => Some((node, reservation)),
                            Ok(None) => {
                                metadata_retry = true;
                                return Err(SystemError::EAGAIN_OR_EWOULDBLOCK);
                            }
                            Err(error) => {
                                metadata_retry = error.code() == another_ext4::ErrCode::EAGAIN;
                                return Err(error.into());
                            }
                        }
                    } else {
                        None
                    };
                    Ok((guard, reservation))
                })?;
            let queue = &mut guard.delalloc.production;
            if let Some((node, reservation)) = reservation {
                queue.next_sequence = next_sequence;
                if empty {
                    queue.queue_operation = operation.take();
                }
                queue.entries.insert_prepared(node.initialize(
                    offset,
                    ProductionDelallocEntry {
                        sequence,
                        state: ProductionDelallocEntryState::Ready(ProductionDelallocPending {
                            reservation: ProductionDelallocReservation::Inline(reservation),
                            certificate: transition.certificate(),
                            offset,
                            durable_eof: file_size,
                            inline_growth_from: None,
                            // Direct writeback takes the inode timestamp snapshot at submission.
                            mtime: 0,
                            ctime: 0,
                            mtime_version: 0,
                            ctime_version: 0,
                        }),
                    },
                ));
            }
            Ok(())
        };
        let result = if empty {
            fs.try_publish_delalloc_inode(inode_num, inode.clone(), publish)
        } else {
            publish()
        };
        match result {
            Ok(()) => Ok(Ext4InlineMmapWrite::Ready),
            Err(SystemError::EEXIST | SystemError::EOPNOTSUPP_OR_ENOTSUP | SystemError::ENOSPC) => {
                Ok(Ext4InlineMmapWrite::Eager)
            }
            Err(SystemError::EAGAIN_OR_EWOULDBLOCK) if metadata_retry => {
                Ext4InlineMmapWait::Metadata { fs, inode_num }.into_retry()
            }
            Err(SystemError::EAGAIN_OR_EWOULDBLOCK)
                if matches!(expected, PageCacheExpectedDirtyTransition::Merge(_)) =>
            {
                // A successor which races an old failed claim must use the
                // producer to settle the lease before this fault retries.
                Err(SystemError::EAGAIN_OR_EWOULDBLOCK)
            }
            Err(SystemError::EAGAIN_OR_EWOULDBLOCK) => Ext4InlineMmapWait::Page {
                fs,
                inode,
                cache,
                index,
                page: page.clone(),
            }
            .into_retry(),
            Err(error) => Err(error),
        }
    }

    pub(super) fn mmap_write_preparation(
        &self,
        index: usize,
        vma: &Arc<LockedVMA>,
        page: &Arc<Page>,
    ) -> Result<Arc<dyn FaultRetryWait>, SystemError> {
        let inode = self
            .retention_callback_self
            .upgrade()
            .ok_or(SystemError::ENOENT)?;
        let wait = Arc::try_new(Ext4MmapWritePreparation {
            inode,
            vma: Arc::downgrade(vma),
            page: Arc::downgrade(page),
            index,
            result: SpinLock::new(None),
        })
        .map_err(|_| SystemError::ENOMEM)?;
        Ok(wait)
    }

    /// Prepare the physical backing in the lock-external retry handler. Keep
    /// delayed allocation closed before taking the cache and inode I/O locks.
    fn prepare_mmap_write_backing(
        &self,
        index: usize,
        page: &Arc<Page>,
    ) -> Result<bool, SystemError> {
        let _operation = self.begin_operation()?;
        let _admission = self.close_production_delalloc_admission()?;
        self.drain_delalloc_before_eager()?;
        let cache = self.page_cache().ok_or(SystemError::EIO)?;
        let _invalidate = cache.invalidate_read();
        if !cache
            .manager()
            .get_page_any(index)
            .is_some_and(|current| Arc::ptr_eq(&current, page))
        {
            return Ok(false);
        }
        let _size = self.size_lock.read();
        let _io = self.io_lock.lock();
        let _metadata_commit = self.metadata_commit_lock.lock();
        let (fs, inode_num, cached_size) = {
            let guard = self.inner.lock();
            (
                guard.concret_fs(),
                guard.inner_inode_num,
                guard.cached_file_size,
            )
        };
        let file_size = match cached_size {
            Some(size) => size,
            None => {
                let size = fs
                    .retry_metadata_read_contention(|| fs.fs.getattr(inode_num))?
                    .size;
                self.inner.lock().cached_file_size = Some(size);
                size
            }
        };
        let page_start = index
            .checked_mul(MMArch::PAGE_SIZE)
            .ok_or(SystemError::EFBIG)?;
        if page_start >= file_size as usize {
            return Err(SystemError::EFBIG);
        }
        fs.retry_metadata_contention(|| {
            fs.fs
                .prepare_buffered_write(inode_num, page_start, MMArch::PAGE_SIZE, file_size, None)
        })?;
        Ok(true)
    }

    /// The fault holds the cache invalidation read guard through PTE install.
    /// A full block removal detaches this page before changing the extent.
    pub(super) fn try_finish_mmap_write(
        &self,
        index: usize,
        page: &Arc<Page>,
        preparation: &Ext4MmapWritePreparation,
    ) -> Result<Ext4MmapWriteGuard<'_>, SystemError> {
        let operation = self.lifecycle.try_begin_operation()?;
        let size_guard = self
            .size_lock
            .try_read()
            .ok_or(SystemError::EAGAIN_OR_EWOULDBLOCK)?;
        let io_guard = self
            .io_lock
            .try_lock()
            .map_err(|_| SystemError::EAGAIN_OR_EWOULDBLOCK)?;
        let _metadata_commit = self
            .metadata_commit_lock
            .try_lock()
            .map_err(|_| SystemError::EAGAIN_OR_EWOULDBLOCK)?;
        let (fs, cache, file_size) = {
            let guard = self
                .inner
                .try_lock()
                .map_err(|_| SystemError::EAGAIN_OR_EWOULDBLOCK)?;
            if guard.delalloc.production.head().is_some() {
                return Err(SystemError::EAGAIN_OR_EWOULDBLOCK);
            }
            (
                guard.concret_fs(),
                guard.page_cache.clone().ok_or(SystemError::EIO)?,
                guard.cached_file_size,
            )
        };
        if !cache
            .manager()
            .get_page_any(index)
            .is_some_and(|current| Arc::ptr_eq(&current, page))
        {
            return Err(SystemError::EAGAIN_OR_EWOULDBLOCK);
        }
        preparation.check_result()?;
        let file_size = file_size.ok_or(SystemError::EIO)? as usize;
        if index
            .checked_mul(MMArch::PAGE_SIZE)
            .ok_or(SystemError::EFBIG)?
            >= file_size
        {
            return Err(SystemError::EFBIG);
        }
        // Fail-stop can happen after preparation and before this retry.
        if let Some(error) = fs.fs.metadata_mutation_rejection() {
            return Err(error.into());
        }
        let time = PosixTimeSpec::now().tv_sec.to_u32().unwrap_or(0);
        fs.try_mark_mmap_modified(&preparation.inode, time)?;
        // Page-cache handoff can require a retry while an existing writeback
        // needs io_lock. Only the size protection is needed hereafter.
        drop(io_guard);
        Ok(Ext4MmapWriteGuard {
            _operation: operation,
            _size_guard: size_guard,
            file_size,
        })
    }

    pub(super) fn mmap_write_retry_wait(
        &self,
        vma: &Arc<LockedVMA>,
    ) -> Result<Arc<dyn FaultRetryWait>, SystemError> {
        // The file may own a MountFS wrapper; retain the underlying ext4 inode
        // through its own weak self reference rather than downcasting that Arc.
        let inode = self
            .retention_callback_self
            .upgrade()
            .ok_or(SystemError::ENOENT)?;
        let wait = Arc::try_new(Ext4MmapWriteRetryWait {
            inode,
            vma: Arc::downgrade(vma),
        })
        .map_err(|_| SystemError::ENOMEM)?;
        Ok(wait)
    }

    /// Called only after the fault consumer has released its MM guard. A
    /// successful wait permits a retry; it does not certify an old VMA/page.
    fn wait_for_mmap_write(&self) -> Result<(), SystemError> {
        let _operation = self.begin_operation()?;
        let fs = self.inner.lock().concret_fs();
        fs.wait_mmap_admission_locks();
        let _admission = self.close_production_delalloc_admission()?;
        self.drain_delalloc_before_eager()?;
        {
            // Wait for the competing inode operation without retaining any
            // of its locks across MM reacquisition. Release io_lock before
            // _admission's Drop, which acquires it again.
            let _size = self.size_lock.read();
            let _io = self.io_lock.lock();
            let _metadata_commit = self.metadata_commit_lock.lock();
        }
        Ok(())
    }
}

impl Debug for Ext4Inode {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        write!(f, "Ext4Inode")
    }
}

fn run_read_window_coverage_selftest() -> bool {
    let partial_same_page = Ext4ReadWindowCoverage::new(1, 513, 257);
    let aligned_durable_eof =
        Ext4ReadWindowCoverage::new(2, MMArch::PAGE_SIZE + 99, MMArch::PAGE_SIZE);
    let delayed_extension =
        Ext4ReadWindowCoverage::new(3, MMArch::PAGE_SIZE * 2 + 123, MMArch::PAGE_SIZE + 17);
    let wholly_beyond_durable_eof = Ext4ReadWindowCoverage::new(1, 99, 0);

    partial_same_page.is_ok_and(|coverage| {
        coverage.durable_pages == 1
            && coverage.lower_segment_last_valid_bytes(1) == 257
            && coverage.zero_extension(1).is_none()
    }) && aligned_durable_eof.is_ok_and(|coverage| {
        coverage.durable_pages == 1
            && coverage.lower_segment_last_valid_bytes(1) == MMArch::PAGE_SIZE
            && coverage.zero_extension(2) == Some((1, 1, 99))
    }) && delayed_extension.is_ok_and(|coverage| {
        coverage.durable_pages == 2
            && coverage.lower_segment_last_valid_bytes(2) == 17
            && coverage.zero_extension(3) == Some((2, 1, 123))
    }) && wholly_beyond_durable_eof
        .is_ok_and(|coverage| coverage.zero_extension(1) == Some((0, 1, 99)))
        && Ext4ReadWindowCoverage::new(1, 99, 100).is_err()
}

fn run_delalloc_progress_selftest() -> bool {
    let progress = Ext4DelallocProgress::new();
    let before = progress.ticket(Weak::new(), Weak::new());
    let failure = PageCacheWritebackProgressOutcome::FailedRecorded(SystemError::EIO);
    progress.publish_outcome(failure.clone(), true);
    let after = progress.ticket(Weak::new(), Weak::new());
    let stale = progress.advance_outcome(&failure, true, Some(before.observed));
    let saw_failure = matches!(
        before.outcome_if_changed(),
        Some(PageCacheWritebackProgressOutcome::FailedRecorded(
            SystemError::EIO
        ))
    );
    let after_ignored_old_error = after.outcome_if_changed().is_none();
    progress.publish(PageCacheWritebackProgressOutcome::Progress);
    let saw_progress = matches!(
        after.outcome_if_changed(),
        Some(PageCacheWritebackProgressOutcome::Progress)
    );
    progress.publish(failure);
    let terminal = progress.ticket(Weak::new(), Weak::new());
    saw_failure
        && after_ignored_old_error
        && stale.is_none()
        && saw_progress
        && matches!(
            terminal.outcome_if_changed(),
            Some(PageCacheWritebackProgressOutcome::FailedRecorded(
                SystemError::EIO
            ))
        )
}

fn shared_operation_owners_selftest() -> Result<bool, SystemError> {
    let owner = ProcessManager::current_pcb().raw_pid();
    let other = RawPid::new(owner.data() ^ 1);
    let lifecycle = Ext4InodeLifecycle::new();
    let outer = lifecycle.begin_operation()?;
    let nested = lifecycle.begin_operation()?;
    let peer = {
        let mut inner = lifecycle.inner.lock();
        inner.owners.enter(other)?;
        Ext4InodeOperation {
            lifecycle: lifecycle.clone(),
            owner: other,
        }
    };
    lifecycle.begin_freeing()?;
    drop(outer);
    let again = lifecycle.begin_operation();
    let nested_ok = again.is_ok();
    drop(again);
    drop(nested);
    let rejected = lifecycle.begin_operation().err() == Some(SystemError::EBUSY);
    let peer_active = lifecycle.inner.lock().owners.contains(other);
    drop(peer);
    let drained = lifecycle.inner.lock().owners.is_empty();
    Ok(nested_ok && rejected && peer_active && drained)
}

pub(crate) fn run_lifecycle_selftests() -> String {
    let mut failures = 0usize;
    let mut report = String::new();
    let mut append = |name: &str, ok: bool| {
        if ok {
            report.push_str(&format!("{name}=ok\n"));
        } else {
            failures += 1;
            report.push_str(&format!("{name}=fail\n"));
        }
    };

    append(
        "shared_operation_owners",
        matches!(shared_operation_owners_selftest(), Ok(true)),
    );
    let admission = Ext4InodeLifecycle::new();
    let accepts =
        |expected| admission.validate(false) == expected && admission.validate(true) == expected;
    let live = accepts(Ok(())) && admission.inner.lock().owners.is_empty();
    let busy = {
        let _held = admission.inner.lock();
        admission.validate(true) == Err(SystemError::EAGAIN_OR_EWOULDBLOCK)
    };
    let guard = admission.begin_operation().expect("live operation");
    let nested = admission.begin_freeing().is_ok() && accepts(Ok(()));
    drop(guard);
    let freeing = accepts(Err(SystemError::EBUSY));
    admission.set_state(Ext4InodeLifecycleState::Retired);
    let retired = accepts(Err(SystemError::ESTALE));
    admission.set_state(Ext4InodeLifecycleState::Poisoned(SystemError::EIO));
    append(
        "operation_admission",
        live && busy && nested && freeing && retired && accepts(Err(SystemError::EIO)),
    );
    let owner = ProcessManager::current_pcb().raw_pid();
    let mut inner = Ext4InodeLifecycleInner {
        state: Ext4InodeLifecycleState::Live,
        owners: OperationOwners::One(owner, 1),
    };
    let quiet = !inner.finish_operation(owner);
    inner.state = Ext4InodeLifecycleState::Freeing;
    inner.owners = OperationOwners::One(owner, 2);
    append(
        "operation_drain_notification",
        quiet && !inner.finish_operation(owner) && inner.finish_operation(owner),
    );
    let mut full = OperationOwners::One(owner, usize::MAX);
    append(
        "owner_depth_overflow",
        full.enter(owner) == Err(SystemError::EOVERFLOW)
            && matches!(full, OperationOwners::One(_, usize::MAX)),
    );

    let lifecycle = Ext4InodeLifecycle::new();
    let operation = lifecycle.begin_operation();
    append("live_operation", operation.is_ok());
    drop(operation);
    append("begin_freeing", lifecycle.begin_freeing().is_ok());
    lifecycle.wait_for_quiescent();
    lifecycle.set_state(Ext4InodeLifecycleState::Retired);
    append(
        "retired_rejects_operation",
        lifecycle.begin_operation().err() == Some(SystemError::ESTALE),
    );

    let lifecycle = Ext4InodeLifecycle::new();
    let outer = lifecycle.begin_operation().expect("live operation");
    append("reentrant_begin_freeing", lifecycle.begin_freeing().is_ok());
    let nested = lifecycle.begin_operation();
    append("freeing_allows_owner_nested_operation", nested.is_ok());
    drop(nested);
    drop(outer);
    lifecycle.wait_for_quiescent();
    let drained = lifecycle.inner.lock().owners.is_empty();
    append("reentrant_operations_drained", drained);

    let lifecycle = Ext4InodeLifecycle::new();
    append("abort_begin", lifecycle.begin_freeing().is_ok());
    lifecycle.set_state(Ext4InodeLifecycleState::Live);
    append("abort_restores_live", lifecycle.begin_operation().is_ok());

    let lifecycle = Ext4InodeLifecycle::new();
    lifecycle.set_state(Ext4InodeLifecycleState::Poisoned(SystemError::EIO));
    append(
        "poison_is_observable",
        lifecycle.begin_operation().err() == Some(SystemError::EIO),
    );
    append(
        "read_window_eof_coverage",
        run_read_window_coverage_selftest(),
    );

    append(
        "delalloc_retryable_error_generation",
        run_delalloc_progress_selftest(),
    );

    if failures == 0 {
        report.insert_str(0, "status=ok\n");
    } else {
        report.insert_str(0, &format!("status=fail failures={failures}\n"));
    }
    report
}
