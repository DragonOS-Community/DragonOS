use crate::{
    arch::MMArch,
    driver::base::{
        block::gendisk::{GenDisk, GenDiskMountGuard},
        device::device_number::DeviceNumber,
    },
    exception::workqueue::{Work, WorkQueue},
    filesystem::{
        ext4::inode::{
            Ext4InlineMmapWrite, Ext4Inode, Ext4InodeLifecycle, Ext4InodeLifecycleState,
            Ext4InodeTimes, Ext4MmapWritePreparation, InodeDirtyState,
        },
        page_cache::PageCacheWritebackDomain,
        vfs::{
            self,
            fcntl::AtFlags,
            mount::{MountFlags, SuperBlockState},
            utils::{user_path_at, DName},
            vcore::try_find_gendisk,
            EvictionEpoch, FileSystem, FileSystemMakerData, FsReconfigureRequest, IndexNode,
            InodeRetentionKind, Magic, MountableFileSystem, FSMAKER, VFS_MAX_FOLLOW_SYMLINK_TIMES,
        },
    },
    libs::{
        mutex::Mutex,
        rbtree::{PreparedNode, RBTree},
        rwsem::{RwSem, RwSemReadGuard, RwSemWriteGuard},
        spinlock::SpinLock,
        wait_queue::WaitQueue,
    },
    mm::{
        fault::{PageFaultHandler, PageFaultMessage},
        MemoryManagementArch, VmFaultReason,
    },
    process::{namespace::user_namespace::UserNamespace, ProcessManager},
    register_mountable_fs,
};
use alloc::{
    collections::BTreeMap,
    string::String,
    sync::{Arc, Weak},
    vec::Vec,
};
use core::{
    fmt::Write,
    sync::atomic::{AtomicBool, Ordering},
};
use kdepends::another_ext4;
use lazy_static::lazy_static;
use linkme::distributed_slice;
use system_error::SystemError;

use super::{
    inode::LockedExt4Inode,
    journal::{Ext4Journal, Ext4JournalSyncRequest, Ext4MetadataMutationWait},
};

#[derive(Debug)]
struct CanonicalInodeSlot {
    // All names of a linked inode share one identity, even before the
    // first lookup and between weakly held in-memory instances.
    id: vfs::InodeId,
    materialized: Option<CanonicalInodeEntry>,
}

impl CanonicalInodeSlot {
    fn reserve() -> Self {
        Self {
            id: vfs::vcore::generate_inode_id(),
            materialized: None,
        }
    }

    fn published(id: vfs::InodeId, inode: &Arc<LockedExt4Inode>) -> Self {
        Self {
            id,
            materialized: Some(CanonicalInodeEntry {
                inode: Arc::downgrade(inode),
                lifecycle: inode.lifecycle().clone(),
            }),
        }
    }
}

#[derive(Debug)]
struct CanonicalInodeEntry {
    inode: Weak<LockedExt4Inode>,
    lifecycle: Arc<Ext4InodeLifecycle>,
}

#[derive(Debug, Default)]
struct Ext4EvictionQueueState {
    next_epoch: u64,
    completed_epoch: u64,
    sealed: bool,
    error: Option<vfs::WritebackError>,
}

lazy_static! {
    static ref EXT4_EVICTION_WQ: Arc<WorkQueue> = WorkQueue::new("ext4_evict");
    static ref EXT4_STATS_REGISTRY: SpinLock<Vec<Weak<Ext4FileSystem>>> = SpinLock::new(Vec::new());
    /// Locates the mount-serialization domain for each block device.  The
    /// global lock covers only this in-memory lookup; recovery and writeback
    /// are serialized by the selected device domain.
    static ref EXT4_MOUNT_REGISTRY:
        Mutex<BTreeMap<usize, Weak<Ext4MountDomain>>> = Mutex::new(BTreeMap::new());
}

#[derive(Debug)]
struct Ext4MountDomain {
    /// One complete superblock per device, including PageCache/inode identity.
    /// This sleeping lock serializes initial recovery and publication only.
    canonical: Mutex<Weak<Ext4FileSystem>>,
}

impl Default for Ext4MountDomain {
    fn default() -> Self {
        Self {
            canonical: Mutex::new(Weak::new()),
        }
    }
}

fn ext4_mount_domain(device: usize) -> Arc<Ext4MountDomain> {
    let mut registry = EXT4_MOUNT_REGISTRY.lock();
    registry.retain(|_, domain| domain.strong_count() != 0);
    if let Some(domain) = registry.get(&device).and_then(Weak::upgrade) {
        return domain;
    }
    let domain = Arc::new(Ext4MountDomain::default());
    registry.insert(device, Arc::downgrade(&domain));
    domain
}

pub(crate) fn prepare_stats_report() -> String {
    let mut report = String::new();
    let mut registry = EXT4_STATS_REGISTRY.lock();
    registry.retain(|entry| entry.strong_count() != 0);
    for entry in registry.iter().filter_map(Weak::upgrade) {
        let snapshot = entry.fs.prepare_stats_snapshot();
        let batch = entry.fs.batch_progress();
        let batch_snapshot = batch.unwrap_or_default();
        let _ = writeln!(
            report,
            "device={} generation={} enabled={} journal={} reliable_flush={} write_barrier={} calls={} requested_blocks={} mapped_blocks={} missing_blocks={} failures={} elapsed_cycles={} bitmap_io={} gdt_io={} superblock_io={} inode_io={} extent_io={} zero_io={} batch={} accepted={} durable={} running={} frozen={} failed={}",
            entry.raw_dev.data(),
            snapshot.generation,
            snapshot.enabled as usize,
            entry.fs.uses_journal() as usize,
            entry.fs.supports_reliable_flush() as usize,
            entry._mount_options.write_barrier as usize,
            snapshot.calls,
            snapshot.requested_blocks,
            snapshot.mapped_blocks,
            snapshot.missing_blocks,
            snapshot.failures,
            snapshot.elapsed_cycles,
            snapshot.bitmap_io,
            snapshot.gdt_io,
            snapshot.superblock_io,
            snapshot.inode_io,
            snapshot.extent_io,
            snapshot.zero_io,
            batch.is_some() as usize,
            batch_snapshot.accepted,
            batch_snapshot.durable,
            batch_snapshot.running_blocks,
            batch_snapshot.frozen_blocks,
            batch_snapshot.failed as usize,
        );
    }
    report
}

#[must_use]
pub(super) struct Ext4InodeTombstone {
    fs: Weak<Ext4FileSystem>,
    inode_num: u32,
    lifecycle: Arc<Ext4InodeLifecycle>,
    resolved: bool,
}

pub struct Ext4FileSystem {
    pub(super) journal: Option<Arc<Ext4Journal>>,
    pub(super) writeback_domain: Arc<PageCacheWritebackDomain>,
    /// 对应 another_ext4 中的实际文件系统
    pub(super) fs: another_ext4::Ext4,
    /// 当前文件系统对应的设备号
    pub(super) raw_dev: DeviceNumber,
    /// Strong device owner used by ext4 PageCache batch reads. Keeping this
    /// exact partition object avoids a late device-number lookup after submit.
    pub(super) gendisk: Arc<GenDisk>,
    pub(super) dax_access: Option<crate::driver::base::block::direct_access::DirectAccessRange>,
    /// Keeps the device bound through final shutdown, independently of stale
    /// in-memory references to the retired filesystem.
    device_mount_holder: Mutex<Option<GenDiskMountGuard>>,

    /// 根 inode
    root_inode: Arc<LockedExt4Inode>,

    /// Serializes ownership of detached metadata writeback batches.
    metadata_writeback: Mutex<()>,
    /// 元数据（size/mtime）脏但尚未刷盘的 inode 列表。
    dirty_inodes: Mutex<Vec<Arc<LockedExt4Inode>>>,

    /// Per-superblock canonical VFS inode identity, keyed by the on-disk inode number.
    inode_table: Mutex<BTreeMap<u32, CanonicalInodeSlot>>,

    /// Keeps this device's mount-serialization domain alive for the complete
    /// filesystem lifetime.
    _mount_domain: Arc<Ext4MountDomain>,
    mount_owner: Arc<UserNamespace>,
    mount_state: Mutex<Option<Arc<SuperBlockState>>>,

    /// Unique lower authority and strong owners for the Stage-3b single-head
    /// delayed mapper.  An inode is present exactly while it owns a live
    /// capability or mapper token.
    pub(super) delalloc_mapper_authority: Option<another_ext4::DelallocAppendMapperAuthority>,
    pub(super) writeback_batch_pages: Result<usize, SystemError>,
    delalloc_inodes: Mutex<RBTree<u32, Arc<LockedExt4Inode>>>,
    delalloc_wait: WaitQueue,
    delalloc_admission_open: AtomicBool,

    /// Serializes only delayed-allocation transaction submission for this
    /// mount. The lower transactional metadata gate has filesystem scope, so
    /// per-inode producers must wait in the same ownership domain instead of
    /// repeatedly restoring and reclaiming their PageCache batch on EAGAIN.
    ///
    /// Lock order:
    /// delalloc_submit_lock -> inode.metadata_commit_lock
    ///     -> inode.delalloc_pool -> lower transactional gate.
    ///
    /// PageCache, delalloc registry, and admission guards must never be held
    /// while acquiring this sleeping lock.
    pub(super) delalloc_submit_lock: Mutex<()>,

    /// Scheduler-specific side of another_ext4's metadata-gate progress
    /// bridge. It owns only a wait queue and deliberately has no filesystem
    /// back-reference, so the lower install-once Arc cannot form a cycle.
    metadata_mutation_wait: Arc<Ext4MetadataMutationWait>,

    /// Allocations hold a read guard through canonical publication. Physical reclaim
    /// holds a write guard through tombstone completion so an inode number cannot be
    /// reused in the handoff window.
    inode_reuse_barrier: RwSem<()>,

    /// Fail-stop allocation after an indeterminate physical reclaim.
    lifecycle_error: Mutex<Option<SystemError>>,

    /// Own capabilities whose canonical handoff cannot be reconstructed after
    /// an impossible namespace outcome. A fail-stopped mount keeps them alive;
    /// mount recovery consumes the durable orphan chain after teardown.
    pub(super) quarantined_reclaims: SpinLock<Vec<another_ext4::InodeReclaimHandle>>,

    eviction_queue: SpinLock<Ext4EvictionQueueState>,
    eviction_wait: WaitQueue,

    /// Mount-time ext4 options parsed from user/kernel mount data.
    pub(super) _mount_options: Ext4MountOptions,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Ext4DaxMode {
    Never,
    Always,
    Inode,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Ext4ErrorsBehavior {
    Continue,
    RemountRo,
    Panic,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Ext4MountOptions {
    /// Requested DAX mode.
    ///
    /// Effective only for eligible regular files on read-only filesystems
    /// whose device supplies a pinned direct-access capability.
    pub dax: Option<Ext4DaxMode>,
    pub errors: Ext4ErrorsBehavior,
    pub read_only: bool,
    /// Whether explicit durability boundaries issue a device cache flush.
    pub write_barrier: bool,
}

impl Default for Ext4MountOptions {
    fn default() -> Self {
        Self {
            dax: None,
            errors: Ext4ErrorsBehavior::Continue,
            read_only: false,
            write_barrier: true,
        }
    }
}

impl Ext4MountOptions {
    fn validate_error_behavior(&self) -> Result<(), SystemError> {
        match self.errors {
            Ext4ErrorsBehavior::Continue => Ok(()),
            // A read-only mount already satisfies the externally observable
            // result of errors=remount-ro. Dynamic writable-to-read-only
            // transitions are not supported yet and must not be advertised.
            Ext4ErrorsBehavior::RemountRo if self.read_only => Ok(()),
            Ext4ErrorsBehavior::RemountRo | Ext4ErrorsBehavior::Panic => {
                Err(SystemError::EOPNOTSUPP_OR_ENOTSUP)
            }
        }
    }

    fn parse(raw_data: Option<&str>) -> Result<Self, SystemError> {
        let mut options = Self::default();
        let Some(raw_data) = raw_data else {
            return Ok(options);
        };

        for raw_token in raw_data.split(',') {
            let token = raw_token.trim();
            if token.is_empty() {
                continue;
            }

            match token {
                "barrier" | "barrier=1" => options.write_barrier = true,
                "nobarrier" | "barrier=0" => options.write_barrier = false,
                "errors=continue" => options.errors = Ext4ErrorsBehavior::Continue,
                "errors=remount-ro" => options.errors = Ext4ErrorsBehavior::RemountRo,
                "errors=panic" => options.errors = Ext4ErrorsBehavior::Panic,
                // Linux accepts a bare "dax" as the deprecated alias for
                // "dax=always" (fs/ext4/super.c), so mount(2) must accept it
                // too. Device and inode eligibility are checked separately.
                "dax" | "dax=always" => options.dax = Some(Ext4DaxMode::Always),
                "dax=inode" => options.dax = Some(Ext4DaxMode::Inode),
                "dax=never" => options.dax = Some(Ext4DaxMode::Never),
                // Do not silently accept an option whose semantics ext4 does
                // not implement. In particular, values other than 0/1 and
                // journal-only options on a nojournal mount must fail here or
                // in a future capability-aware parser.
                _ => return Err(SystemError::EINVAL),
            }
        }

        Ok(options)
    }
}

impl FileSystem for Ext4FileSystem {
    fn cached_find_in_view(
        &self,
        inode: &Arc<dyn IndexNode>,
        name: &str,
    ) -> Result<Arc<dyn IndexNode>, SystemError> {
        inode.cached_find(name)
    }

    fn begin_sync_writeback(&self) -> Option<alloc::boxed::Box<dyn vfs::FileSystemSyncGuard>> {
        self.begin_journal_sync().map(|guard| {
            alloc::boxed::Box::new(guard) as alloc::boxed::Box<dyn vfs::FileSystemSyncGuard>
        })
    }

    fn shared_mount_superblock_state(&self, flags: MountFlags) -> Option<Arc<SuperBlockState>> {
        let mut state = self.mount_state.lock();
        Some(
            state
                .get_or_insert_with(|| {
                    Arc::new(SuperBlockState::new_with_owner(
                        flags,
                        self.mount_owner.clone(),
                    ))
                })
                .clone(),
        )
    }

    fn mount_owner_user_ns(&self) -> Option<Arc<UserNamespace>> {
        Some(self.mount_owner.clone())
    }

    fn page_cache_writeback_domain(&self) -> Option<&Arc<PageCacheWritebackDomain>> {
        Some(&self.writeback_domain)
    }

    fn quiesce_page_cache_producers(&self) -> Result<(), vfs::WritebackError> {
        if self._mount_options.read_only {
            return Ok(());
        }
        self.close_delalloc_admission();
        if let Err(error) = self.drain_registered_delalloc() {
            self.fail_stop_lifecycle();
            self.terminalize_idle_delalloc_after_fail_stop();
            return Err(error);
        }
        Ok(())
    }
    fn reconfigure(&self, request: FsReconfigureRequest<'_>) -> Result<MountFlags, SystemError> {
        if request.raw_data.is_some_and(|raw| !raw.trim().is_empty()) {
            return Err(SystemError::EINVAL);
        }
        let requested_read_only = request.sb_flags.contains(MountFlags::RDONLY);
        if request.sb_flags_mask.contains(MountFlags::RDONLY)
            && requested_read_only != self._mount_options.read_only
        {
            return Err(SystemError::EOPNOTSUPP_OR_ENOTSUP);
        }
        Ok(request.sb_flags & request.sb_flags_mask)
    }

    fn supports_reliable_flush(&self) -> bool {
        self.fs.supports_reliable_flush()
    }

    fn root_inode(&self) -> Arc<dyn IndexNode> {
        self.root_inode.clone()
    }

    fn info(&self) -> vfs::FsInfo {
        vfs::FsInfo {
            blk_dev_id: self.raw_dev.data() as usize,
            max_name_len: 255,
        }
    }

    fn as_any_ref(&self) -> &dyn core::any::Any {
        self
    }

    fn name(&self) -> &str {
        "ext4"
    }

    fn supports_idmapped_mounts(&self) -> bool {
        true
    }

    fn super_block(&self) -> vfs::SuperBlock {
        vfs::SuperBlock::new(Magic::EXT4_MAGIC, another_ext4::BLOCK_SIZE as u64, 255)
    }

    fn statfs(&self, _inode: &Arc<dyn IndexNode>) -> Result<vfs::SuperBlock, SystemError> {
        self.read_statfs_from_superblock()
    }

    unsafe fn fault(&self, pfm: &mut PageFaultMessage) -> VmFaultReason {
        if let Some(file) = pfm.vm_file().cloned() {
            if let Some(inode) = file.inode().as_any_ref().downcast_ref::<LockedExt4Inode>() {
                if inode.dax_enabled {
                    return inode.dax_fault(pfm);
                }
            }
        }
        PageFaultHandler::filemap_fault(pfm)
    }

    unsafe fn page_mkwrite(&self, pfm: &mut PageFaultMessage) -> VmFaultReason {
        let vma = pfm.vma();
        let file = vma.lock().vm_file();
        let Some(file) = file else {
            return VmFaultReason::VM_FAULT_SIGBUS;
        };
        let Some(page_index) = pfm.backing_pgoff() else {
            return VmFaultReason::VM_FAULT_SIGBUS;
        };
        let inode_ref = file.inode();
        let Some(inode) = inode_ref.as_any_ref().downcast_ref::<LockedExt4Inode>() else {
            return VmFaultReason::VM_FAULT_SIGBUS;
        };
        let Some(page) = pfm.filemap_mkwrite_page() else {
            return VmFaultReason::VM_FAULT_SIGBUS;
        };
        let preparation = pfm
            .completed_retry::<Ext4MmapWritePreparation>()
            .filter(|preparation| preparation.matches(inode, &vma, page_index, page));
        if preparation.is_none()
            && !inode.dax_enabled
            && !self.is_read_only()
            && self.fs.supports_cached_nojournal_inline_admission()
            && MMArch::PAGE_SIZE == another_ext4::BLOCK_SIZE
        {
            match inode.try_mmap_delalloc(page_index, page) {
                Ok(Ext4InlineMmapWrite::Ready) => return pfm.complete_filemap_mkwrite(),
                Ok(Ext4InlineMmapWrite::Eager) => {}
                Ok(Ext4InlineMmapWrite::Retry(wait)) => {
                    pfm.set_retry_wait(wait);
                    return VmFaultReason::VM_FAULT_RETRY;
                }
                Err(SystemError::EAGAIN_OR_EWOULDBLOCK) => {
                    let wait = match inode.mmap_write_retry_wait(&vma) {
                        Ok(wait) => wait,
                        Err(error) => return pfm.allocation_failure(error.into()),
                    };
                    pfm.set_retry_wait(wait);
                    return VmFaultReason::VM_FAULT_RETRY;
                }
                Err(error) => return pfm.allocation_failure(error.into()),
            }
        }
        let Some(preparation) = preparation else {
            let wait = match inode.mmap_write_preparation(page_index, &vma, page) {
                Ok(wait) => wait,
                Err(error) => return pfm.allocation_failure(error.into()),
            };
            pfm.set_retry_wait(wait);
            return VmFaultReason::VM_FAULT_RETRY;
        };
        let prepare_guard = match inode.try_finish_mmap_write(page_index, page, preparation) {
            Ok(guard) => guard,
            Err(SystemError::EAGAIN_OR_EWOULDBLOCK) => {
                let wait = match inode.mmap_write_retry_wait(&vma) {
                    Ok(wait) => wait,
                    Err(error) => return pfm.allocation_failure(error.into()),
                };
                pfm.set_retry_wait(wait);
                return VmFaultReason::VM_FAULT_RETRY;
            }
            Err(error) => return pfm.allocation_failure(error.into()),
        };
        PageFaultHandler::filemap_page_mkwrite_with_stable_size(pfm, prepare_guard.file_size)
    }

    unsafe fn map_pages(
        &self,
        pfm: &mut PageFaultMessage,
        start_pgoff: usize,
        end_pgoff: usize,
    ) -> VmFaultReason {
        PageFaultHandler::filemap_map_pages(pfm, start_pgoff, end_pgoff)
    }

    fn periodic_writeback(&self) -> Result<(), vfs::WritebackError> {
        // Linux checks periodically but expires dirty inodes after 30 seconds.
        const DIRTY_EXPIRE_NS: u64 = 30_000_000_000;
        let Some(cutoff) = crate::time::deadline::now_ns().checked_sub(DIRTY_EXPIRE_NS) else {
            return Ok(());
        };
        self.flush_dirty_inodes(Some(cutoff))
    }

    fn sync_fs(&self, wait: bool) -> Result<(), vfs::WritebackError> {
        let _sync_request = wait.then(|| self.begin_journal_sync());
        let flush_result = self.flush_dirty_inodes(None);
        let eviction_epoch = wait.then(|| {
            // Capture after dirty metadata flush: releasing the last AsyncWork
            // owner can publish reclaim, and this sync boundary must include it.
            EvictionEpoch::new(self.eviction_queue.lock().next_epoch)
        });
        let result = if let Some(epoch) = eviction_epoch {
            // Finish the snapshotted asynchronous metadata work even if inode
            // writeback failed, while preserving that earlier error for the
            // caller and the superblock writeback error sequence.
            let eviction_result = self.drain_evictions_through(epoch);
            flush_result.and(eviction_result)
        } else {
            flush_result
        };
        result?;
        if wait {
            self.finish_sync_durability_boundary()
        } else {
            Ok(())
        }
    }

    fn on_umount(&self) {
        let mut holder = self.device_mount_holder.lock();
        if holder.is_none() {
            return;
        }
        self.shutdown_on_umount();
        // All final filesystem I/O and journal workers have completed before
        // VFS publishes shutdown completion and permits a new device binding.
        drop(holder.take());
    }

    fn seal_eviction_queue(&self) -> EvictionEpoch {
        let mut queue = self.eviction_queue.lock();
        queue.sealed = true;
        EvictionEpoch::new(queue.next_epoch)
    }

    fn drain_evictions_through(&self, epoch: EvictionEpoch) -> Result<(), vfs::WritebackError> {
        self.eviction_wait
            .wait_until(|| {
                let queue = self.eviction_queue.lock();
                (queue.completed_epoch >= epoch.value()).then(|| queue.error.clone())
            })
            .map_or(Ok(()), Err)
    }
}

impl Ext4FileSystem {
    pub(super) fn is_read_only(&self) -> bool {
        self._mount_options.read_only
    }

    fn shutdown_on_umount(&self) {
        if self._mount_options.read_only {
            return;
        }
        let flush = self.flush_dirty_inodes(None);
        // Always drain/join, including a preceding metadata error. Published
        // completion owners cannot be discarded by an early-return error path.
        let drained = self
            .journal
            .as_ref()
            .map_or(Ok(()), |journal| journal.shutdown(self));
        if let Err(error) = flush.map_err(SystemError::from).and(drained) {
            log::error!("ext4: final journal drain failed: {:?}", error);
            self.fail_stop_lifecycle();
            self.terminalize_idle_delalloc_after_fail_stop();
            return;
        }
        if let Err(error) = self.fs.shutdown_writable() {
            log::error!("ext4: failed to mark journal clean on unmount: {:?}", error);
        }
    }

    pub(super) fn wait_metadata_mutation_progress(&self, observed: u64) -> Result<(), SystemError> {
        self.wait_metadata_mutation_progress_raw(observed)
            .map_err(SystemError::from)
    }

    pub(super) fn wait_metadata_mutation_progress_raw(
        &self,
        observed: u64,
    ) -> Result<(), another_ext4::Ext4Error> {
        let rejection = || {
            self.fs.metadata_mutation_rejection().or_else(|| {
                self.lifecycle_error
                    .lock()
                    .is_some()
                    .then(|| another_ext4::Ext4Error::new(another_ext4::ErrCode::EIO))
            })
        };
        if let Some(error) = rejection() {
            return Err(error);
        }
        if self.fs.metadata_mutation_generation() != observed {
            return Ok(());
        }

        self.metadata_mutation_wait.wait_queue.wait_until_io(|| {
            if let Some(error) = rejection() {
                Some(Err(error))
            } else if self.fs.metadata_mutation_generation() != observed {
                Some(Ok(()))
            } else {
                None
            }
        })
    }

    pub(super) fn retry_metadata_contention<T>(
        &self,
        operation: impl FnMut() -> core::result::Result<T, another_ext4::Ext4Error>,
    ) -> Result<T, SystemError> {
        self.retry_metadata_operation(operation, true)
            .map_err(SystemError::from)
    }

    pub(super) fn retry_metadata_writeback<T>(
        &self,
        operation: impl FnMut() -> Result<T, another_ext4::Ext4Error>,
        writer: bool,
    ) -> Result<T, vfs::WritebackError> {
        self.retry_metadata_operation(operation, writer)
            .map_err(|error| self.metadata_writeback_error(error))
    }

    pub(super) fn metadata_writeback_error(
        &self,
        error: another_ext4::Ext4Error,
    ) -> vfs::WritebackError {
        if error.is_journal_abort() {
            // Lower may expose the terminal rejection before the disk worker
            // has copied it to the domain. Use the same one-time publication.
            self.record_journal_writeback_failure();
            vfs::WritebackError::SuperblockReported(SystemError::from(error))
        } else {
            SystemError::from(error).into()
        }
    }

    pub(super) fn record_journal_writeback_failure(&self) {
        self.writeback_domain
            .record_terminal_writeback_error(SystemError::EIO);
    }

    /// Writer retries distinguish live blocking owners from the failed
    /// attempt's own release notifications in the lower metadata domain.
    pub(super) fn prepare_metadata_writer_wait(
        &self,
    ) -> core::result::Result<another_ext4::MetadataWriterRetry<'_>, another_ext4::Ext4Error> {
        self.fs.prepare_metadata_writer_retry()
    }

    pub(super) fn retry_metadata_read_contention<T>(
        &self,
        operation: impl FnMut() -> core::result::Result<T, another_ext4::Ext4Error>,
    ) -> Result<T, SystemError> {
        self.retry_metadata_operation(operation, false)
            .map_err(SystemError::from)
    }

    fn retry_metadata_operation<T>(
        &self,
        mut operation: impl FnMut() -> core::result::Result<T, another_ext4::Ext4Error>,
        writer: bool,
    ) -> Result<T, another_ext4::Ext4Error> {
        let mut writer_wait = None;
        loop {
            let observed = self.fs.metadata_mutation_generation();
            let result = operation();
            // A preference spans one wait and the following attempt only.
            // Capacity waits at an idle gate must not block public readers.
            drop(writer_wait.take());
            match result {
                Ok(value) => return Ok(value),
                Err(error) if error.code() == another_ext4::ErrCode::EAGAIN => {
                    let observed = if writer {
                        match self.prepare_metadata_writer_wait()? {
                            another_ext4::MetadataWriterRetry::Retry => continue,
                            another_ext4::MetadataWriterRetry::Wait { observed, intent } => {
                                writer_wait = intent;
                                observed
                            }
                        }
                    } else {
                        observed
                    };
                    self.wait_metadata_mutation_progress_raw(observed)?;
                }
                Err(error) => return Err(error),
            }
        }
    }

    pub(super) fn supports_delalloc(&self) -> bool {
        self.delalloc_mapper_authority.is_some()
            || (!self.is_read_only() && self.fs.supports_direct_range_stage())
    }

    pub(super) fn delalloc_admission_open(&self) -> bool {
        self.supports_delalloc()
            && self.delalloc_admission_open.load(Ordering::Acquire)
            && self.lifecycle_error.lock().is_none()
    }

    pub(super) fn register_delalloc_inode(
        &self,
        inode_num: u32,
        inode: Arc<LockedExt4Inode>,
    ) -> Result<(), SystemError> {
        let mut owners = self.delalloc_inodes.lock();
        if !self.delalloc_admission_open() {
            return Err(SystemError::EROFS);
        }
        if owners.contains_key(&inode_num) {
            return Err(SystemError::EIO);
        }
        let entry = PreparedNode::try_new(inode_num, inode).map_err(|_| SystemError::ENOMEM)?;
        owners.insert_prepared(entry);
        Ok(())
    }

    /// Keep admission and first Ready publication atomic with mount close.
    /// Failed attempts never leave an empty entry visible to the drain.
    pub(super) fn try_publish_delalloc_inode(
        &self,
        inode_num: u32,
        inode: Arc<LockedExt4Inode>,
        publish: impl FnOnce() -> Result<(), SystemError>,
    ) -> Result<(), SystemError> {
        let mut owners = self
            .delalloc_inodes
            .try_lock()
            .map_err(|_| SystemError::EAGAIN_OR_EWOULDBLOCK)?;
        let lifecycle = self
            .lifecycle_error
            .try_lock()
            .map_err(|_| SystemError::EAGAIN_OR_EWOULDBLOCK)?;
        if !self.delalloc_admission_open.load(Ordering::Acquire) || lifecycle.is_some() {
            return Err(SystemError::EROFS);
        }
        drop(lifecycle);
        if owners.contains_key(&inode_num) {
            return Err(SystemError::EIO);
        }
        let entry = PreparedNode::try_new(inode_num, inode).map_err(|_| SystemError::ENOMEM)?;
        publish()?;
        owners.insert_prepared(entry);
        Ok(())
    }

    /// Called only after dropping the address-space lock, and never while
    /// holding another mount or inode lock.
    pub(super) fn wait_mmap_admission_locks(&self) {
        drop(self.delalloc_inodes.lock());
        drop(self.lifecycle_error.lock());
        drop(self.dirty_inodes.lock());
    }

    pub(super) fn unregister_delalloc_inode(&self, inode_num: u32) {
        self.delalloc_inodes.lock().remove(&inode_num);
        self.delalloc_wait.wake_all();
    }

    fn close_delalloc_admission(&self) {
        // Serialize the open->registry publication with close.  Storing the
        // fence while holding the registry lock guarantees that a producer is
        // either fully visible to the subsequent drain or observes closed
        // admission; it cannot publish into an already-emptied registry.
        let _owners = self.delalloc_inodes.lock();
        self.delalloc_admission_open.store(false, Ordering::Release);
    }

    fn delalloc_inode_after(&self, previous: Option<u32>) -> Option<(u32, Arc<LockedExt4Inode>)> {
        let owners = self.delalloc_inodes.lock();
        match previous {
            Some(previous) => owners.upper_bound(&previous),
            None => owners.get_first(),
        }
        .map(|(&inode_num, inode)| (inode_num, inode.clone()))
    }

    fn drain_registered_delalloc(&self) -> Result<(), vfs::WritebackError> {
        // Admission is closed. Reacquire the registry only to pin the next
        // inode, so draining works even without space for a snapshot.
        let mut previous = None;
        while let Some((inode_num, inode)) = self.delalloc_inode_after(previous) {
            previous = Some(inode_num);
            inode.drain_delalloc_for_writeback()?;
        }
        self.delalloc_wait
            .wait_until(|| self.delalloc_inodes.lock().is_empty().then_some(()));
        Ok(())
    }

    pub(super) fn terminalize_idle_delalloc_after_fail_stop(&self) {
        loop {
            let mut progressed = false;
            let mut previous = None;
            loop {
                // Fail-stop closes admission under this same registry lock,
                // so no new owner can appear behind the cursor. Hold only
                // one existing Arc while entering inode locks; a full Vec
                // snapshot could fail precisely when retiring after ENOMEM.
                let Some((inode_num, inode)) = self.delalloc_inode_after(previous) else {
                    break;
                };
                previous = Some(inode_num);
                progressed |= inode.terminalize_idle_delalloc_after_fail_stop(self);
            }
            if !progressed {
                return;
            }
        }
    }

    /// Complete an explicit fsync/fdatasync/O_SYNC durability boundary.
    ///
    /// Linux ext4 performs the nojournal barrier after data and metadata
    /// writeback, rather than flushing every ordinary metadata transaction.
    /// Read-only and `nobarrier` mounts do not issue a device flush.
    pub(super) fn finish_sync_durability_boundary(&self) -> Result<(), vfs::WritebackError> {
        if self._mount_options.read_only {
            return Ok(());
        }
        if let Some(journal) = &self.journal {
            let target = self
                .fs
                .batch_progress()
                .expect("journal worker requires batch mode")
                .accepted;
            journal.wait_through(target)?;
        }
        if self._mount_options.write_barrier {
            self.fs.flush_device().map_err(SystemError::from)?;
            Ok(())
        } else {
            Ok(())
        }
    }

    pub(super) fn begin_journal_sync(&self) -> Option<Ext4JournalSyncRequest> {
        self.journal.as_ref().map(Ext4Journal::sync_request)
    }

    pub(super) fn schedule_inode_eviction(
        self: &Arc<Self>,
        inode: Arc<LockedExt4Inode>,
    ) -> Result<(), SystemError> {
        let fs = self.clone();
        {
            // Linearize epoch allocation with FIFO publication so concurrent
            // producers cannot invert completion epochs.
            let mut queue = self.eviction_queue.lock();
            if queue.sealed {
                return Err(SystemError::EBUSY);
            }
            queue.next_epoch = queue
                .next_epoch
                .checked_add(1)
                .ok_or(SystemError::EOVERFLOW)?;
            let epoch = queue.next_epoch;
            EXT4_EVICTION_WQ.enqueue(Work::new(move || {
                let result = inode.run_deferred_eviction();
                let mut queue = fs.eviction_queue.lock();
                if let Err(error) = result {
                    queue.error.get_or_insert(error);
                }
                queue.completed_epoch = epoch;
                drop(queue);
                fs.eviction_wait.wake_all();
            }));
        }
        Ok(())
    }

    pub(super) fn begin_allocation(&self) -> Result<RwSemReadGuard<'_, ()>, SystemError> {
        let guard = self.inode_reuse_barrier.read();
        if let Some(error) = self.lifecycle_error.lock().clone() {
            return Err(error);
        }
        Ok(guard)
    }

    pub(super) fn begin_reclaim(&self) -> RwSemWriteGuard<'_, ()> {
        self.inode_reuse_barrier.write()
    }

    pub(super) fn fail_stop_lifecycle(&self) {
        self.fs.fail_stop_mutations();
        *self.lifecycle_error.lock() = Some(SystemError::EIO);
        self.close_delalloc_admission();
        // lower fail-stop already broadcasts its generation. This second
        // broadcast closes the upper lifecycle transition as well and is
        // harmless because every waiter rechecks the predicate.
        self.metadata_mutation_wait.wait_queue.wake_all();
    }

    /// The caller holds the parent namespace read lock and has validated
    /// the directory version. Never publish a number from a dying inode.
    pub(super) fn directory_inode_id(
        &self,
        number: u32,
    ) -> Result<Option<vfs::InodeId>, SystemError> {
        let mut table = self.inode_table.lock();
        let slot = table
            .entry(number)
            .or_insert_with(CanonicalInodeSlot::reserve);
        if let Some(entry) = &slot.materialized {
            match entry.lifecycle.state() {
                Ext4InodeLifecycleState::Live => {}
                Ext4InodeLifecycleState::Poisoned(error) => return Err(error),
                _ => return Ok(None),
            }
        }
        Ok(Some(slot.id))
    }

    pub(super) fn get_or_create_inode(
        self: &Arc<Self>,
        inode_num: u32,
        dname: DName,
        parent: Option<Weak<LockedExt4Inode>>,
    ) -> Result<Arc<LockedExt4Inode>, SystemError> {
        self.get_or_create_inode_inner(inode_num, dname, parent, false, None)
    }

    pub(super) fn publish_allocated_inode(
        self: &Arc<Self>,
        attr: another_ext4::FileAttr,
        dname: DName,
        parent: Option<Weak<LockedExt4Inode>>,
        _reuse_guard: &RwSemReadGuard<'_, ()>,
    ) -> Result<Arc<LockedExt4Inode>, SystemError> {
        self.get_or_create_inode_inner(attr.ino, dname, parent, true, Some(attr))
    }

    fn get_or_create_inode_inner(
        self: &Arc<Self>,
        inode_num: u32,
        dname: DName,
        parent: Option<Weak<LockedExt4Inode>>,
        reuse_guard_held: bool,
        allocated_attr: Option<another_ext4::FileAttr>,
    ) -> Result<Arc<LockedExt4Inode>, SystemError> {
        let mut candidate = None;
        let mut admission_guard = None;
        loop {
            let wait_lifecycle = {
                let mut table = self.inode_table.lock();
                match table
                    .get(&inode_num)
                    .and_then(|slot| slot.materialized.as_ref())
                {
                    Some(entry) => match entry.lifecycle.state() {
                        Ext4InodeLifecycleState::Live => {
                            if let Some(inode) = entry.inode.upgrade() {
                                return Ok(inode);
                            }
                            entry.lifecycle.set_state(Ext4InodeLifecycleState::Retired);
                            table.get_mut(&inode_num).unwrap().materialized = None;
                            None
                        }
                        Ext4InodeLifecycleState::Freeing => {
                            candidate = None;
                            drop(admission_guard.take());
                            Some(entry.lifecycle.clone())
                        }
                        Ext4InodeLifecycleState::Retired => {
                            candidate = None;
                            drop(admission_guard.take());
                            table.remove(&inode_num);
                            None
                        }
                        Ext4InodeLifecycleState::Poisoned(error) => return Err(error),
                    },
                    None => {
                        if candidate.is_none() {
                            // New names are serialized by the parent writer. Do
                            // not leave a reservation if creation rolls back.
                            let id = if allocated_attr.is_some() {
                                vfs::vcore::generate_inode_id()
                            } else {
                                table
                                    .entry(inode_num)
                                    .or_insert_with(CanonicalInodeSlot::reserve)
                                    .id
                            };
                            drop(table);
                            if !reuse_guard_held {
                                admission_guard = Some(self.inode_reuse_barrier.read());
                            }
                            candidate = Some((
                                id,
                                if let Some(attr) = allocated_attr.as_ref() {
                                    LockedExt4Inode::new_with_attr(
                                        inode_num,
                                        id,
                                        Arc::downgrade(self),
                                        dname.clone(),
                                        parent.clone(),
                                        attr,
                                    )?
                                } else {
                                    LockedExt4Inode::new(
                                        inode_num,
                                        id,
                                        Arc::downgrade(self),
                                        dname.clone(),
                                        parent.clone(),
                                    )?
                                },
                            ));
                            continue;
                        }
                        let (id, inode) = candidate.take().expect("candidate checked above");
                        let expected = allocated_attr.is_none().then_some(id);
                        if table.get(&inode_num).map(|slot| slot.id) != expected {
                            return Err(SystemError::ESTALE);
                        }
                        table.insert(inode_num, CanonicalInodeSlot::published(id, &inode));
                        drop(admission_guard.take());
                        return Ok(inode);
                    }
                }
            };

            if let Some(lifecycle) = wait_lifecycle {
                match lifecycle.wait_while_freeing() {
                    Ext4InodeLifecycleState::Poisoned(error) => return Err(error),
                    _ => continue,
                }
            }
        }
    }

    pub(super) fn validate_inode(&self, inode: &Arc<LockedExt4Inode>) -> Result<(), SystemError> {
        let inode_num = inode.inner.lock().inner_inode_num;
        let table = self.inode_table.lock();
        let entry = table
            .get(&inode_num)
            .and_then(|slot| slot.materialized.as_ref())
            .ok_or(SystemError::ESTALE)?;
        if !Weak::ptr_eq(&entry.inode, &Arc::downgrade(inode))
            || !Arc::ptr_eq(&entry.lifecycle, inode.lifecycle())
        {
            return Err(SystemError::ESTALE);
        }
        inode.lifecycle().begin_operation().map(drop)
    }

    /// Cache-only counterpart: no lock may wait behind a cold lookup or
    /// reclaim operation that could be performing filesystem I/O.
    pub(super) fn validate_inode_cached(
        &self,
        inode: &Arc<LockedExt4Inode>,
    ) -> Result<(), SystemError> {
        let inode_num = inode
            .inner
            .try_lock()
            .map_err(|_| SystemError::EAGAIN_OR_EWOULDBLOCK)?
            .inner_inode_num;
        let table = self
            .inode_table
            .try_lock()
            .map_err(|_| SystemError::EAGAIN_OR_EWOULDBLOCK)?;
        let entry = table
            .get(&inode_num)
            .and_then(|slot| slot.materialized.as_ref())
            .ok_or(SystemError::EAGAIN_OR_EWOULDBLOCK)?;
        if !Weak::ptr_eq(&entry.inode, &Arc::downgrade(inode))
            || !Arc::ptr_eq(&entry.lifecycle, inode.lifecycle())
        {
            return Err(SystemError::EAGAIN_OR_EWOULDBLOCK);
        }
        inode.lifecycle().try_begin_operation().map(drop)
    }

    pub(super) fn begin_freeing(
        self: &Arc<Self>,
        inode: &Arc<LockedExt4Inode>,
    ) -> Result<Ext4InodeTombstone, SystemError> {
        let inode_num = inode.inner.lock().inner_inode_num;
        {
            let table = self.inode_table.lock();
            let entry = table
                .get(&inode_num)
                .and_then(|slot| slot.materialized.as_ref())
                .ok_or(SystemError::ESTALE)?;
            if !Weak::ptr_eq(&entry.inode, &Arc::downgrade(inode))
                || !Arc::ptr_eq(&entry.lifecycle, inode.lifecycle())
            {
                return Err(SystemError::ESTALE);
            }
            entry.lifecycle.begin_freeing()?;
        }
        inode.lifecycle().wait_for_quiescent();
        Ok(Ext4InodeTombstone {
            fs: Arc::downgrade(self),
            inode_num,
            lifecycle: inode.lifecycle().clone(),
            resolved: false,
        })
    }

    fn finish_tombstone(
        &self,
        tombstone: &mut Ext4InodeTombstone,
        state: Ext4InodeLifecycleState,
        remove: bool,
    ) -> Result<(), SystemError> {
        let mut table = self.inode_table.lock();
        let entry = table
            .get(&tombstone.inode_num)
            .and_then(|slot| slot.materialized.as_ref())
            .ok_or(SystemError::ESTALE)?;
        if !Arc::ptr_eq(&entry.lifecycle, &tombstone.lifecycle) {
            return Err(SystemError::ESTALE);
        }
        tombstone.lifecycle.set_state(state);
        if remove {
            table.remove(&tombstone.inode_num);
        }
        tombstone.resolved = true;
        Ok(())
    }

    pub(super) fn complete_freeing(
        &self,
        mut tombstone: Ext4InodeTombstone,
    ) -> Result<(), SystemError> {
        self.finish_tombstone(&mut tombstone, Ext4InodeLifecycleState::Retired, true)
    }

    pub(super) fn abort_freeing(
        &self,
        mut tombstone: Ext4InodeTombstone,
    ) -> Result<(), SystemError> {
        self.finish_tombstone(&mut tombstone, Ext4InodeLifecycleState::Live, false)
    }

    pub(super) fn poison_freeing(
        &self,
        mut tombstone: Ext4InodeTombstone,
        _error: SystemError,
    ) -> Result<(), SystemError> {
        let poison = SystemError::EIO;
        // An unresolved canonical inode tombstone makes the filesystem-wide
        // lifecycle unsafe, not merely this one inode. Use the same ordered
        // lower-poison/proof/cleanup publication as delayed mapper failures
        // so queued leases cannot continue retrying on a nominally failed FS.
        self.fail_stop_lifecycle();
        self.finish_tombstone(
            &mut tombstone,
            Ext4InodeLifecycleState::Poisoned(poison),
            false,
        )
    }

    pub(super) fn mark_inode_dirty(
        inode: &Arc<LockedExt4Inode>,
        dirty: InodeDirtyState,
    ) -> Result<(), SystemError> {
        Self::mark_inode_dirty_with(inode, dirty, |_| {})
    }

    /// Primary file_modified time publication, before user faults or DIO
    /// alignment errors. Background data replay must not call this.
    pub(super) fn mark_inode_modified(
        inode: &Arc<LockedExt4Inode>,
        time: u32,
    ) -> Result<(), SystemError> {
        Self::mark_inode_dirty_if(
            inode,
            InodeDirtyState::MTIME_DIRTY | InodeDirtyState::CTIME_DIRTY,
            |_| true,
            |guard| {
                let mtime = guard
                    .cached_mtime_version
                    .checked_add(1)
                    .ok_or(SystemError::EOVERFLOW)?;
                let ctime = guard
                    .cached_ctime_version
                    .checked_add(1)
                    .ok_or(SystemError::EOVERFLOW)?;
                guard.cached_times.mtime = time;
                guard.cached_times.ctime = time;
                guard.cached_mtime_version = mtime;
                guard.cached_ctime_version = ctime;
                Ok(())
            },
        )
    }

    /// Fault admission already pins the inode and must not wait for the
    /// metadata queue while holding an address-space write lock.
    pub(super) fn try_mark_mmap_modified(
        &self,
        inode: &Arc<LockedExt4Inode>,
        time: u32,
    ) -> Result<(), SystemError> {
        let mut dirty_inodes = self
            .dirty_inodes
            .try_lock()
            .map_err(|_| SystemError::EAGAIN_OR_EWOULDBLOCK)?;
        let mut guard = inode
            .inner
            .try_lock()
            .map_err(|_| SystemError::EAGAIN_OR_EWOULDBLOCK)?;
        let mtime = guard
            .cached_mtime_version
            .checked_add(1)
            .ok_or(SystemError::EOVERFLOW)?;
        let ctime = guard
            .cached_ctime_version
            .checked_add(1)
            .ok_or(SystemError::EOVERFLOW)?;
        if !guard
            .dirty_state
            .intersects(InodeDirtyState::QUEUED | InodeDirtyState::WRITEBACK)
        {
            dirty_inodes
                .try_reserve(1)
                .map_err(|_| SystemError::ENOMEM)?;
            inode.retain(InodeRetentionKind::AsyncWork)?;
            guard.dirty_state.insert(InodeDirtyState::QUEUED);
            dirty_inodes.push(inode.clone());
        }
        guard.cached_times.mtime = time;
        guard.cached_times.ctime = time;
        guard.cached_mtime_version = mtime;
        guard.cached_ctime_version = ctime;
        inode.mark_metadata_dirty(
            &mut guard,
            InodeDirtyState::MTIME_DIRTY | InodeDirtyState::CTIME_DIRTY,
        );
        Ok(())
    }

    pub(super) fn mark_inode_atime_dirty(
        inode: &Arc<LockedExt4Inode>,
        atime: u32,
        relatime: bool,
    ) -> Result<(), SystemError> {
        let now = crate::time::PosixTimeSpec::new(atime.into(), 0);
        Self::mark_inode_dirty_if(
            inode,
            InodeDirtyState::ATIME_DIRTY,
            |guard| {
                let times = guard.cached_times;
                vfs::should_update_atime(
                    crate::time::PosixTimeSpec::new(times.atime.into(), 0),
                    crate::time::PosixTimeSpec::new(times.mtime.into(), 0),
                    crate::time::PosixTimeSpec::new(times.ctime.into(), 0),
                    now,
                    relatime,
                )
            },
            |guard| {
                let atime_version = guard
                    .cached_atime_version
                    .checked_add(1)
                    .ok_or(SystemError::EOVERFLOW)?;
                guard.cached_times.atime = atime;
                guard.cached_atime_version = atime_version;
                Ok(())
            },
        )
    }

    fn mark_inode_dirty_with<F>(
        inode: &Arc<LockedExt4Inode>,
        dirty: InodeDirtyState,
        update_cached_metadata: F,
    ) -> Result<(), SystemError>
    where
        F: FnOnce(&mut super::inode::Ext4Inode),
    {
        Self::mark_inode_dirty_if(
            inode,
            dirty,
            |_| true,
            |guard| {
                update_cached_metadata(guard);
                Ok(())
            },
        )
    }

    fn mark_inode_dirty_if<P, F>(
        inode: &Arc<LockedExt4Inode>,
        dirty: InodeDirtyState,
        should_update: P,
        update_cached_metadata: F,
    ) -> Result<(), SystemError>
    where
        P: FnOnce(&super::inode::Ext4Inode) -> bool,
        F: FnOnce(&mut super::inode::Ext4Inode) -> Result<(), SystemError>,
    {
        let _operation = inode.lifecycle().begin_operation()?;
        // Acquire a prospective queue ownership before publishing dirty state.
        // If the inode is already queued, the existing AsyncWork owner prevents
        // this temporary retain/release pair from creating a false-zero edge.
        inode.retain(InodeRetentionKind::AsyncWork)?;
        let queue_fs = {
            let mut guard = inode.inner.lock();
            if !should_update(&guard) {
                drop(guard);
                inode.release(InodeRetentionKind::AsyncWork);
                return Ok(());
            }
            let should_queue = !guard
                .dirty_state
                .intersects(InodeDirtyState::QUEUED | InodeDirtyState::WRITEBACK);
            let queue_fs = if should_queue {
                let Some(fs) = guard.fs_ptr.upgrade() else {
                    drop(guard);
                    inode.release(InodeRetentionKind::AsyncWork);
                    return Err(SystemError::EIO);
                };
                Some(fs)
            } else {
                None
            };
            if let Err(error) = update_cached_metadata(&mut guard) {
                drop(guard);
                inode.release(InodeRetentionKind::AsyncWork);
                return Err(error);
            }
            inode.mark_metadata_dirty(&mut guard, dirty);
            if should_queue {
                guard.dirty_state.insert(InodeDirtyState::QUEUED);
            }
            queue_fs
        };

        if let Some(fs) = queue_fs {
            fs.dirty_inodes.lock().push(inode.clone());
        } else {
            inode.release(InodeRetentionKind::AsyncWork);
        }
        Ok(())
    }

    pub(super) fn release_clean_queued_inode(&self, inode: &Arc<LockedExt4Inode>) {
        {
            let mut dirty_inodes = self.dirty_inodes.lock();
            let Some(position) = dirty_inodes
                .iter()
                .position(|queued| Arc::ptr_eq(queued, inode))
            else {
                // flush_dirty_inodes() already owns this queue entry and will
                // release its AsyncWork retention after observing it clean.
                return;
            };

            let mut guard = inode.inner.lock();
            if !guard.dirty_state.contains(InodeDirtyState::QUEUED)
                || guard
                    .dirty_state
                    .intersects(InodeDirtyState::PERSISTENT_DIRTY | InodeDirtyState::WRITEBACK)
            {
                return;
            }

            dirty_inodes.swap_remove(position);
            guard.dirty_state.remove(InodeDirtyState::QUEUED);
        }

        inode.release(InodeRetentionKind::AsyncWork);
    }

    fn publish_requeued_inodes(&self, requeue: Vec<Arc<LockedExt4Inode>>) {
        let mut clean = Vec::new();
        {
            let mut dirty_inodes = self.dirty_inodes.lock();
            for inode in requeue {
                let mut guard = inode.inner.lock();
                if guard
                    .dirty_state
                    .intersects(InodeDirtyState::PERSISTENT_DIRTY)
                {
                    guard.dirty_state.insert(InodeDirtyState::QUEUED);
                    drop(guard);
                    dirty_inodes.push(inode);
                } else {
                    guard.dirty_state.remove(InodeDirtyState::QUEUED);
                    drop(guard);
                    clean.push(inode);
                }
            }
        }

        for inode in clean {
            inode.release(InodeRetentionKind::AsyncWork);
        }
    }

    fn flush_dirty_inodes(&self, dirtied_before: Option<u64>) -> Result<(), vfs::WritebackError> {
        // An explicit sync must join any pass which already owns queue entries.
        let _writeback = if dirtied_before.is_some() {
            let Ok(guard) = self.metadata_writeback.try_lock() else {
                return Ok(());
            };
            guard
        } else {
            self.metadata_writeback.lock()
        };
        let mut single = None;
        let dirty: Vec<Arc<LockedExt4Inode>> = {
            let mut guard = self.dirty_inodes.lock();
            if guard.is_empty() {
                return Ok(());
            }
            match dirtied_before {
                Some(cutoff) => {
                    let count = guard
                        .iter()
                        .filter(|inode| inode.metadata_due(cutoff))
                        .count();
                    if count == 0 {
                        return Ok(());
                    }
                    if count == guard.len() {
                        core::mem::take(&mut *guard)
                    } else {
                        let mut expired = Vec::new();
                        if expired.try_reserve_exact(count).is_err() {
                            // Still make progress under memory pressure.
                            if let Some(idx) =
                                guard.iter().position(|inode| inode.metadata_due(cutoff))
                            {
                                single = Some(guard.swap_remove(idx));
                            }
                        } else {
                            expired
                                .extend(guard.extract_if(.., |inode| inode.metadata_due(cutoff)));
                        }
                        expired
                    }
                }
                None => core::mem::take(&mut *guard),
            }
        };

        let mut last_err = Ok(());
        let mut requeue: Vec<Arc<LockedExt4Inode>> = Vec::new();
        for inode in dirty.into_iter().chain(single) {
            let mut should_requeue = false;
            let mut release_async_owner = false;
            let has_dirty_metadata = {
                let mut guard = inode.inner.lock();
                let has_dirty = guard
                    .dirty_state
                    .intersects(InodeDirtyState::PERSISTENT_DIRTY);
                if has_dirty && dirtied_before.is_some_and(|cutoff| !inode.metadata_due(cutoff)) {
                    drop(guard);
                    requeue.push(inode);
                    continue;
                }
                if !has_dirty {
                    guard
                        .dirty_state
                        .remove(InodeDirtyState::QUEUED | InodeDirtyState::WRITEBACK);
                    release_async_owner = true;
                }
                has_dirty
            };

            if !has_dirty_metadata {
                if release_async_owner {
                    inode.release(InodeRetentionKind::AsyncWork);
                }
                continue;
            }

            let operation = match inode.lifecycle().begin_operation() {
                Ok(operation) => operation,
                Err(error @ (SystemError::ESTALE | SystemError::EIO)) => {
                    log::error!(
                        "ext4: rejecting stale metadata writeback before disk access: {:?}",
                        error
                    );
                    let page_cache = {
                        let mut guard = inode.inner.lock();
                        guard.dirty_state.remove(
                            InodeDirtyState::PERSISTENT_DIRTY
                                | InodeDirtyState::QUEUED
                                | InodeDirtyState::WRITEBACK,
                        );
                        guard.page_cache.clone()
                    };
                    last_err = Err(if let Some(page_cache) = page_cache {
                        page_cache.record_writeback_error_with_superblock(error.clone());
                        vfs::WritebackError::SuperblockReported(error)
                    } else {
                        error.into()
                    });
                    inode.release(InodeRetentionKind::AsyncWork);
                    continue;
                }
                Err(error) => {
                    requeue.push(inode);
                    last_err = Err(error.into());
                    continue;
                }
            };

            // The metadata worker must obey the same ordered publication gate
            // as fsync/truncate: no cached size/time snapshot may overtake the
            // single delayed append which owns the next durable EOF.
            let _delalloc_admission = match inode.close_production_delalloc_admission() {
                Ok(guard) => guard,
                Err(error) => {
                    requeue.push(inode.clone());
                    last_err = Err(error.into());
                    continue;
                }
            };
            if let Err(error) = inode.drain_delalloc_for_writeback() {
                requeue.push(inode.clone());
                last_err = Err(error);
                continue;
            }

            let result = {
                let _operation = operation;
                let _io_guard = inode.io_lock.lock();
                let _metadata_commit = inode.metadata_commit_lock.lock();
                let (
                    fs,
                    inode_num,
                    snapshot_dirty,
                    cached_size,
                    cached_times,
                    cached_atime_version,
                    cached_mtime_version,
                    cached_ctime_version,
                ) = {
                    let mut guard = inode.inner.lock();
                    guard.dirty_state.remove(InodeDirtyState::QUEUED);
                    let snapshot_dirty = guard
                        .dirty_state
                        .intersection(InodeDirtyState::PERSISTENT_DIRTY);
                    if snapshot_dirty.is_empty() {
                        guard.dirty_state.remove(InodeDirtyState::WRITEBACK);
                        release_async_owner = true;
                    }
                    if !snapshot_dirty.is_empty() {
                        guard.dirty_state.insert(InodeDirtyState::WRITEBACK);
                    }
                    (
                        guard.fs_ptr.upgrade(),
                        guard.inner_inode_num,
                        snapshot_dirty,
                        guard.cached_file_size,
                        guard.cached_times,
                        guard.cached_atime_version,
                        guard.cached_mtime_version,
                        guard.cached_ctime_version,
                    )
                };

                if snapshot_dirty.is_empty() {
                    Ok(())
                } else {
                    let result = if let Some(fs) = fs {
                        let size = if snapshot_dirty.contains(InodeDirtyState::SIZE_DIRTY) {
                            match cached_size {
                                Some(size) => Ok(Some(size)),
                                None => fs
                                    .fs
                                    .getattr(inode_num)
                                    .map(|attr| Some(attr.size))
                                    .map_err(SystemError::from),
                            }
                        } else {
                            Ok(None)
                        };
                        size.map_err(vfs::WritebackError::from).and_then(|size| {
                            let mtime = if snapshot_dirty.contains(InodeDirtyState::MTIME_DIRTY) {
                                Some(cached_times.mtime)
                            } else {
                                None
                            };
                            let atime = if snapshot_dirty.contains(InodeDirtyState::ATIME_DIRTY) {
                                Some(cached_times.atime)
                            } else {
                                None
                            };
                            let ctime = if snapshot_dirty.contains(InodeDirtyState::CTIME_DIRTY) {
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
                            )
                        })
                    } else {
                        Err(SystemError::EIO.into())
                    };

                    let mut guard = inode.inner.lock();
                    if result.is_ok() {
                        if snapshot_dirty.contains(InodeDirtyState::MTIME_DIRTY) {
                            guard.durable_mtime_version =
                                guard.durable_mtime_version.max(cached_mtime_version);
                        }
                        if snapshot_dirty.contains(InodeDirtyState::ATIME_DIRTY) {
                            guard.durable_atime_version =
                                guard.durable_atime_version.max(cached_atime_version);
                        }
                        if snapshot_dirty.contains(InodeDirtyState::CTIME_DIRTY) {
                            guard.durable_ctime_version =
                                guard.durable_ctime_version.max(cached_ctime_version);
                        }
                        if snapshot_dirty.contains(InodeDirtyState::SIZE_DIRTY)
                            && guard.cached_file_size == cached_size
                        {
                            guard.dirty_state.remove(InodeDirtyState::SIZE_DIRTY);
                        }
                        if snapshot_dirty.contains(InodeDirtyState::MTIME_DIRTY)
                            && guard.cached_mtime_version == cached_mtime_version
                        {
                            guard.dirty_state.remove(InodeDirtyState::MTIME_DIRTY);
                        }
                        if snapshot_dirty.contains(InodeDirtyState::ATIME_DIRTY)
                            && guard.cached_atime_version == cached_atime_version
                        {
                            guard.dirty_state.remove(InodeDirtyState::ATIME_DIRTY);
                        }
                        if snapshot_dirty.contains(InodeDirtyState::CTIME_DIRTY)
                            && guard.cached_ctime_version == cached_ctime_version
                        {
                            guard.dirty_state.remove(InodeDirtyState::CTIME_DIRTY);
                        }
                    }
                    guard.dirty_state.remove(InodeDirtyState::WRITEBACK);
                    if guard
                        .dirty_state
                        .intersects(InodeDirtyState::PERSISTENT_DIRTY)
                    {
                        guard.dirty_state.insert(InodeDirtyState::QUEUED);
                        should_requeue = true;
                    } else {
                        guard.dirty_state.remove(InodeDirtyState::QUEUED);
                        release_async_owner = true;
                    }
                    result
                }
            };

            if let Err(e) = result {
                log::warn!("flush_dirty_inodes: 元数据刷盘失败: {:?}", e);
                last_err = Err(e);
            }
            if should_requeue {
                requeue.push(inode.clone());
            } else if release_async_owner {
                inode.release(InodeRetentionKind::AsyncWork);
            }
        }
        if !requeue.is_empty() {
            self.publish_requeued_inodes(requeue);
        }
        last_err
    }

    fn read_statfs_from_superblock(&self) -> Result<vfs::SuperBlock, SystemError> {
        let (ext4_sb, bfree) =
            self.retry_metadata_read_contention(|| self.fs.super_block_for_stat())?;
        let block_size = ext4_sb.block_size();
        let blocks = ext4_sb.block_count();
        let overhead_blocks = ext4_sb.clusters_to_blocks(ext4_sb.overhead_clusters() as u64);
        let reserved = ext4_sb.reserved_blocks_count();

        let mut sb = vfs::SuperBlock::new(Magic::EXT4_MAGIC, block_size, 255);
        // Linux ext4 语义：f_blocks 不包含元数据开销。
        sb.blocks = blocks.saturating_sub(overhead_blocks);
        sb.bfree = bfree;
        sb.bavail = bfree.saturating_sub(reserved);
        sb.files = ext4_sb.inode_count() as u64;
        sb.ffree = ext4_sb.free_inodes_count() as u64;
        sb.frsize = block_size;
        Ok(sb)
    }

    /// 探测 gendisk 是否包含 ext4 文件系统
    pub fn probe(gendisk: &Arc<GenDisk>) -> Result<bool, SystemError> {
        Ok(another_ext4::Ext4::load(gendisk.clone())
            .map(|_| true)
            .unwrap_or(false))
    }

    pub fn from_gendisk_with_options(
        mount_data: Arc<GenDisk>,
        mount_options: Ext4MountOptions,
    ) -> Result<Arc<dyn FileSystem>, SystemError> {
        mount_options.validate_error_behavior()?;
        let device_mount_holder = mount_data.acquire_mount_holder(Magic::EXT4_MAGIC)?;

        // Worker creation may sleep and must never happen from final-release
        // publication while inode/eviction locks are held.
        lazy_static::initialize(&EXT4_EVICTION_WQ);
        let raw_dev = mount_data.device_num();
        let mount_domain = ext4_mount_domain(raw_dev.data() as usize);
        let owner = ProcessManager::current_user_ns();
        let mut canonical = mount_domain.canonical.lock();
        loop {
            let Some(existing) = canonical.upgrade() else {
                break;
            };
            let existing_state = existing.mount_state.lock().clone();
            if let Some(state) = existing_state {
                if state.shutdown_started() {
                    // Final shutdown may need the filesystem/device domain.
                    // Never wait for it while holding the factory lock.
                    drop(canonical);
                    state.wait_for_shutdown_if_started();
                    canonical = mount_domain.canonical.lock();
                    if canonical
                        .upgrade()
                        .is_some_and(|current| Arc::ptr_eq(&current, &existing))
                    {
                        *canonical = Weak::new();
                    }
                    continue;
                }
            }
            if existing._mount_options.read_only != mount_options.read_only
                || !Arc::ptr_eq(&existing.mount_owner, &owner)
            {
                return Err(SystemError::EBUSY);
            }
            // Like get_tree_bdev, a compatible mount reuses the existing
            // configuration and never replays a live filesystem's journal.
            return Ok(existing);
        }
        let dax_access = if mount_options.read_only && mount_options.dax != Some(Ext4DaxMode::Never)
        {
            // Like Linux fs_dax_get_by_bdev(), reject unaligned partitions
            // before publishing DAX policy; their byte access remains valid.
            mount_data.direct_access()?.filter(|access| {
                access.len().is_multiple_of(MMArch::PAGE_SIZE) && access.page_paddr(0).is_ok()
            })
        } else {
            None
        };
        // another_ext4 supports 4KiB filesystem blocks; negotiate that same
        // geometry before its block-device adapter begins loading metadata.
        device_mount_holder.set_min_block_size(4096)?;
        // Writable mounts recover the journal and the validated legacy orphan
        // chain before this filesystem is published to the VFS.
        let prospective = (|| {
            let fs = if mount_options.read_only {
                another_ext4::Ext4::load_read_only_checked(mount_data.clone())?
            } else {
                another_ext4::Ext4::load_writable_with_options(
                    mount_data.clone(),
                    mount_options.write_barrier,
                )?
            };
            let root_attr = fs.getattr(another_ext4::EXT4_ROOT_INO)?;
            Ok::<_, SystemError>((fs, root_attr))
        })();
        let (mut fs, root_attr) = prospective?;
        // Recovery is complete. Every runtime metadata path now uses the
        // authoritative batch view before this mount becomes visible.
        fs.enable_batching(256)?;
        let metadata_mutation_wait = Arc::new(Ext4MetadataMutationWait::new());
        fs.install_metadata_mutation_waker(metadata_mutation_wait.clone())?;
        let delalloc_mapper_authority = if mount_options.read_only {
            None
        } else {
            fs.delalloc_append_mapper_authority().ok()
        };
        // Journal geometry is fixed for this mount. Size writeback batches
        // from that geometry, leaving live failure checks to claim and submit.
        let writeback_batch_pages = match &delalloc_mapper_authority {
            Some(authority) => fs
                .max_delalloc_append_batch_blocks_authorized(authority)
                .map_err(SystemError::from),
            None => Ok(super::gendisk::EXT4_BLOCKS_PER_BULK_IO),
        };
        let journal = fs
            .batch_progress()
            .map(|_| Ext4Journal::new(metadata_mutation_wait.clone()))
            .transpose()?;
        if let Some(journal) = &journal {
            fs.install_batch_progress_waker(journal.progress_waker());
        }
        let root_inode: Arc<LockedExt4Inode> =
            Arc::new_cyclic(|self_ref: &Weak<LockedExt4Inode>| LockedExt4Inode {
                dirtied_at_ns: core::sync::atomic::AtomicU64::new(0),
                dax_enabled: false,
                inner: Mutex::new(Ext4Inode::new_mount_root(
                    self_ref.clone(),
                    Ext4InodeTimes::from(&root_attr),
                )),
                io_lock: Mutex::new(()),
                mapping_io: super::inode::Ext4MappingIoDomain::new(),
                metadata_commit_lock: Mutex::new(()),
                size_lock: RwSem::new(()),
                size_change_lock: RwSem::new(()),
                namespace_lock: RwSem::new(0),
                link_mutation_coordinator: vfs::LinkMutationCoordinator::new(),
                lifecycle: Ext4InodeLifecycle::new(),
                retention: vfs::InodeRetentionState::new(),
                pending_reclaim: SpinLock::new(None),
                pending_removal_token: SpinLock::new(None),
                tmpfile_linkable: AtomicBool::new(false),
                write_capability_absent: AtomicBool::new(false),
                eviction_scheduled: SpinLock::new(false),
                retention_callback_self: self_ref.clone(),
                eviction_filesystem: SpinLock::new(Weak::new()),
                delalloc_progress: super::inode::Ext4DelallocProgress::new(),
                delalloc_pool: Mutex::new(None),
            });

        let fs = Arc::new(Ext4FileSystem {
            journal,
            writeback_domain: PageCacheWritebackDomain::new(),
            fs,
            raw_dev,
            gendisk: mount_data,
            dax_access,
            device_mount_holder: Mutex::new(Some(device_mount_holder)),
            root_inode,
            metadata_writeback: Mutex::new(()),
            dirty_inodes: Mutex::new(Vec::new()),
            inode_table: Mutex::new(BTreeMap::new()),
            _mount_domain: mount_domain.clone(),
            mount_owner: owner,
            mount_state: Mutex::new(None),
            delalloc_mapper_authority,
            writeback_batch_pages,
            delalloc_inodes: Mutex::new(RBTree::new()),
            delalloc_wait: WaitQueue::default(),
            delalloc_admission_open: AtomicBool::new(true),
            delalloc_submit_lock: Mutex::new(()),
            metadata_mutation_wait,
            inode_reuse_barrier: RwSem::new(()),
            lifecycle_error: Mutex::new(None),
            quarantined_reclaims: SpinLock::new(Vec::new()),
            eviction_queue: SpinLock::new(Ext4EvictionQueueState::default()),
            eviction_wait: WaitQueue::default(),
            _mount_options: mount_options,
        });
        let mut guard = fs.root_inode.inner.lock();
        guard.fs_ptr = Arc::downgrade(&fs);
        guard.cached_file_size = Some(root_attr.size);
        let root_id = guard.vfs_inode_id;
        drop(guard);
        *fs.root_inode.eviction_filesystem.lock() = Arc::downgrade(&fs);
        fs.inode_table.lock().insert(
            another_ext4::EXT4_ROOT_INO,
            CanonicalInodeSlot::published(root_id, &fs.root_inode),
        );

        if let Some(journal) = &fs.journal {
            journal.start(&fs)?;
        }
        // Publish only after root back-pointers and canonical identity exist.
        *canonical = Arc::downgrade(&fs);
        drop(canonical);
        let mut stats_registry = EXT4_STATS_REGISTRY.lock();
        stats_registry.retain(|entry| entry.strong_count() != 0);
        stats_registry.push(Arc::downgrade(&fs));
        drop(stats_registry);

        Ok(fs)
    }
}

impl Drop for Ext4InodeTombstone {
    fn drop(&mut self) {
        if self.resolved {
            return;
        }
        if let Some(fs) = self.fs.upgrade() {
            let error = SystemError::EIO;
            fs.fail_stop_lifecycle();
            if fs
                .finish_tombstone(
                    self,
                    Ext4InodeLifecycleState::Poisoned(error.clone()),
                    false,
                )
                .is_err()
            {
                // The canonical table may itself be inconsistent. Always wake waiters on
                // the tombstone's original lifecycle before fail-stopping the filesystem.
                self.lifecycle
                    .set_state(Ext4InodeLifecycleState::Poisoned(error));
            }
            log::error!(
                "ext4: unresolved inode tombstone for inode {}, filesystem fail-stopped",
                self.inode_num
            );
        } else {
            self.lifecycle
                .set_state(Ext4InodeLifecycleState::Poisoned(SystemError::EIO));
        }
    }
}

impl Drop for Ext4FileSystem {
    fn drop(&mut self) {
        if let Some(journal) = &self.journal {
            if let Err(error) = journal.stop_and_join() {
                log::error!("ext4: journal worker cleanup failed: {:?}", error);
            }
        }
        if self.delalloc_inodes.lock().is_empty() {
            return;
        }
        // The final Arc owner proves that no claimed submission remains:
        // every submission holds its own strong filesystem reference.  Idle
        // Prepared/Ready owners must nevertheless be detached explicitly
        // before their linear reservation fields are destroyed.
        self.fs.fail_stop_mutations();
        self.delalloc_admission_open.store(false, Ordering::Release);
        self.terminalize_idle_delalloc_after_fail_stop();
        debug_assert!(
            self.delalloc_inodes.lock().is_empty(),
            "last ext4 owner cannot retain a claimed delayed submission"
        );
    }
}

impl MountableFileSystem for Ext4FileSystem {
    const SUPPORTS_FSCONFIG_LEGACY_OPTIONS: bool = true;

    fn make_fs_with_flags(
        data: Option<&dyn FileSystemMakerData>,
        mount_flags: MountFlags,
    ) -> Result<Arc<dyn FileSystem + 'static>, SystemError> {
        let mount_data = data
            .and_then(|d| d.as_any().downcast_ref::<Ext4MountData>())
            .ok_or(SystemError::EINVAL)?;
        let mut options = mount_data.options;
        options.read_only = mount_flags.contains(MountFlags::RDONLY);
        Self::from_gendisk_with_options(mount_data.gendisk.clone(), options)
    }

    fn make_fs(
        data: Option<&dyn FileSystemMakerData>,
    ) -> Result<Arc<dyn FileSystem + 'static>, SystemError> {
        let mount_data = data
            .and_then(|d| d.as_any().downcast_ref::<Ext4MountData>())
            .ok_or(SystemError::EINVAL)?;

        Self::from_gendisk_with_options(mount_data.gendisk.clone(), mount_data.options)
    }
    fn make_mount_data(
        raw_data: Option<&str>,
        source: &str,
    ) -> Result<
        Option<Arc<dyn FileSystemMakerData + 'static>>,
        crate::mm::allocation::MemoryAllocationError,
    > {
        let options = Ext4MountOptions::parse(raw_data)?;
        let mount_data = Ext4MountData::from_source(source, options).map_err(|e| {
            log::error!(
                "Failed to create Ext4 mount data from source '{}': {:?}",
                source,
                e
            );
            e
        })?;
        Ok(Some(Arc::new(mount_data)))
    }
}

register_mountable_fs!(Ext4FileSystem, EXT4FSMAKER, "ext4");

pub struct Ext4MountData {
    gendisk: Arc<GenDisk>,
    options: Ext4MountOptions,
}

impl FileSystemMakerData for Ext4MountData {
    fn as_any(&self) -> &dyn core::any::Any {
        self
    }
}

impl Ext4MountData {
    fn from_source(
        path: &str,
        options: Ext4MountOptions,
    ) -> Result<Self, crate::mm::allocation::MemoryAllocationError> {
        let pcb = ProcessManager::current_pcb();
        let (current_node, rest_path) = user_path_at(&pcb, AtFlags::AT_FDCWD.bits(), path)?;
        let inode = current_node.lookup_follow_symlink(&rest_path, VFS_MAX_FOLLOW_SYMLINK_TIMES)?;
        if !inode.metadata()?.file_type.eq(&vfs::FileType::BlockDevice) {
            return Err(SystemError::ENOTBLK.into());
        }

        let disk = inode.dname()?;

        if let Some(gendisk) = try_find_gendisk(disk.0.as_str()) {
            return Ok(Self { gendisk, options });
        }
        Err(SystemError::ENOENT.into())
    }
}

impl core::fmt::Debug for Ext4FileSystem {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        write!(f, "ext4")
    }
}

#[cfg(test)]
mod mount_options_tests {
    use super::{Ext4ErrorsBehavior, Ext4MountOptions};
    use system_error::SystemError;

    #[test]
    fn barrier_defaults_to_enabled() {
        assert!(Ext4MountOptions::parse(None).unwrap().write_barrier);
        assert!(Ext4MountOptions::parse(Some("")).unwrap().write_barrier);
    }

    #[test]
    fn barrier_aliases_and_last_value_win() {
        assert!(
            Ext4MountOptions::parse(Some("barrier=0,barrier"))
                .unwrap()
                .write_barrier
        );
        assert!(
            !Ext4MountOptions::parse(Some("barrier=1,nobarrier"))
                .unwrap()
                .write_barrier
        );
        assert!(
            !Ext4MountOptions::parse(Some("barrier, barrier=0,"))
                .unwrap()
                .write_barrier
        );
    }

    #[test]
    fn unknown_and_invalid_options_are_rejected() {
        assert!(Ext4MountOptions::parse(Some("discard")).is_err());
        assert!(Ext4MountOptions::parse(Some("barrier=2")).is_err());
        assert!(Ext4MountOptions::parse(Some("barrier=")).is_err());
        assert!(Ext4MountOptions::parse(Some("dax=invalid")).is_err());
        assert!(Ext4MountOptions::parse(Some("errors=invalid")).is_err());
    }

    #[test]
    fn dax_options_follow_linux_semantics() {
        use super::Ext4DaxMode;
        assert_eq!(
            Ext4MountOptions::parse(Some("dax")).unwrap().dax,
            Some(Ext4DaxMode::Always)
        );
        assert_eq!(
            Ext4MountOptions::parse(Some("dax=always")).unwrap().dax,
            Some(Ext4DaxMode::Always)
        );
        assert_eq!(
            Ext4MountOptions::parse(Some("dax=inode")).unwrap().dax,
            Some(Ext4DaxMode::Inode)
        );
        assert_eq!(
            Ext4MountOptions::parse(Some("dax=never")).unwrap().dax,
            Some(Ext4DaxMode::Never)
        );
        // dax must compose with other options.
        assert_eq!(
            Ext4MountOptions::parse(Some("dax,errors=remount-ro"))
                .unwrap()
                .dax,
            Some(Ext4DaxMode::Always)
        );
    }

    #[test]
    fn existing_read_only_rootflags_are_supported() {
        let options = Ext4MountOptions::parse(Some("errors=remount-ro")).unwrap();
        assert_eq!(options.errors, Ext4ErrorsBehavior::RemountRo);
        assert!(options.write_barrier);

        let mut read_only = options;
        read_only.read_only = true;
        assert!(read_only.validate_error_behavior().is_ok());
        assert_eq!(
            options.validate_error_behavior(),
            Err(SystemError::EOPNOTSUPP_OR_ENOTSUP.into())
        );
    }

    #[test]
    fn error_modes_are_last_value_wins() {
        let options = Ext4MountOptions::parse(Some("errors=panic,errors=continue")).unwrap();
        assert_eq!(options.errors, Ext4ErrorsBehavior::Continue);
        assert!(options.validate_error_behavior().is_ok());
    }

    #[test]
    fn unsupported_panic_behavior_is_rejected() {
        let mut options = Ext4MountOptions::parse(Some("errors=panic")).unwrap();
        assert_eq!(
            options.validate_error_behavior(),
            Err(SystemError::EOPNOTSUPP_OR_ENOTSUP.into())
        );
        options.read_only = true;
        assert_eq!(
            options.validate_error_behavior(),
            Err(SystemError::EOPNOTSUPP_OR_ENOTSUP.into())
        );
    }
}
