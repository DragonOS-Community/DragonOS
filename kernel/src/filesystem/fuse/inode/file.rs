use alloc::{
    sync::{Arc, Weak},
    vec::Vec,
};
use core::{mem::size_of, sync::atomic::Ordering};

use crate::cgroup::memory::{io::MemoryIoSource, object::ObjectAccount, MemoryAccount};
use crate::mm::allocation::MemoryAllocationError;
use system_error::SystemError;

use crate::{
    arch::MMArch,
    exception::workqueue::{schedule_work, Work},
    filesystem::{
        page_cache::{
            schedule_pagecache_io, PageCache, PageCacheBackend, PageCachePagePin,
            PageCacheReadDmaReservation, PageCacheWritebackAdmissionOrder,
        },
        vfs::{
            file::{File, FileFlags},
            FilePrivateData, FileType, IndexNode, Metadata, SetMetadataMask,
        },
    },
    libs::{mutex::Mutex, resource_wait::ResourceMutexGuard, rwsem::RwSemWriteGuard},
    mm::{
        fault::FaultRetryWait,
        readahead::{FileReadaheadState, ReadaheadControl},
        MemoryManagementArch,
    },
    time::PosixTimeSpec,
};

#[derive(Debug)]
struct FuseWritebackAdmissionRetryWait {
    node: Arc<FuseNode>,
}

impl FaultRetryWait for FuseWritebackAdmissionRetryWait {
    fn wait(&self) -> Result<(), MemoryAllocationError> {
        drop(self.node.writeback_barrier.read());
        Ok(())
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum FuseReadaheadEvent {
    SyncMissAtExpected,
    AsyncBoundary,
    RandomMiss,
    OrdinaryHit,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct FuseReadaheadPlan {
    event: FuseReadaheadEvent,
    fill: Option<(usize, usize)>,
    demand_end_for_wait: usize,
}

/// Advance one open file's FUSE readahead window without performing I/O.
///
/// The current window describes the pages whose async boundary may trigger the
/// *next* non-overlapping window. Cache hits before that boundary never slide
/// the window; this is the key property that prevents a saturated window from
/// degenerating into one new READ per 4 KiB userspace read.
fn plan_fuse_readahead(
    state: &mut FileReadaheadState,
    demand_start: usize,
    demand_end: usize,
    demand_ready: bool,
    eof_page_exclusive: usize,
    max_window_pages: usize,
) -> FuseReadaheadPlan {
    let demand_end = core::cmp::min(demand_end, eof_page_exclusive);
    let max_window_pages = core::cmp::max(1, max_window_pages);
    if demand_start >= demand_end {
        return FuseReadaheadPlan {
            event: FuseReadaheadEvent::OrdinaryHit,
            fill: None,
            demand_end_for_wait: demand_end,
        };
    }

    let old_end = state.start.saturating_add(state.size);
    let async_boundary = old_end.saturating_sub(core::cmp::min(state.async_size, state.size));
    let crosses_async_boundary =
        state.size != 0 && demand_start <= async_boundary && demand_end > async_boundary;
    let follows_previous = state.prev_index >= 0
        && (state.prev_index as usize)
            .checked_add(1)
            .is_some_and(|next| demand_start == next);
    let restart_sequential_window =
        !demand_ready && follows_previous && (demand_start >= old_end || demand_end <= state.start);
    let event = if state.size == 0 && !demand_ready {
        FuseReadaheadEvent::SyncMissAtExpected
    } else if crosses_async_boundary {
        if demand_ready {
            FuseReadaheadEvent::AsyncBoundary
        } else {
            FuseReadaheadEvent::SyncMissAtExpected
        }
    } else if (!demand_ready && demand_start == old_end) || restart_sequential_window {
        FuseReadaheadEvent::SyncMissAtExpected
    } else if !demand_ready {
        FuseReadaheadEvent::RandomMiss
    } else {
        FuseReadaheadEvent::OrdinaryHit
    };

    let plan = match event {
        FuseReadaheadEvent::OrdinaryHit => FuseReadaheadPlan {
            event,
            fill: None,
            demand_end_for_wait: demand_end,
        },
        FuseReadaheadEvent::RandomMiss => FuseReadaheadPlan {
            event,
            fill: Some((demand_start, demand_end)),
            demand_end_for_wait: demand_end,
        },
        FuseReadaheadEvent::SyncMissAtExpected if state.size == 0 || restart_sequential_window => {
            let demand_pages = demand_end - demand_start;
            let window_pages = core::cmp::max(
                demand_pages,
                core::cmp::min(
                    ReadaheadControl::get_init_ra_size(demand_pages, max_window_pages),
                    max_window_pages,
                ),
            );
            let window_end = core::cmp::min(
                eof_page_exclusive,
                demand_start.saturating_add(window_pages),
            );
            state.start = demand_start;
            state.size = window_end.saturating_sub(demand_start);
            state.async_size = state.size.saturating_sub(demand_pages);
            FuseReadaheadPlan {
                event,
                fill: (demand_start < window_end).then_some((demand_start, window_end)),
                demand_end_for_wait: demand_end,
            }
        }
        FuseReadaheadEvent::SyncMissAtExpected | FuseReadaheadEvent::AsyncBoundary => {
            let next_start = old_end;
            let next_pages = core::cmp::max(
                1,
                ReadaheadControl::get_next_ra_size(state.size, max_window_pages),
            );
            let required_pages = demand_end.saturating_sub(next_start);
            let window_pages = core::cmp::max(next_pages, required_pages);
            let window_end =
                core::cmp::min(eof_page_exclusive, next_start.saturating_add(window_pages));
            state.start = next_start;
            state.size = window_end.saturating_sub(next_start);
            state.async_size = state.size;
            let fill_start = if event == FuseReadaheadEvent::SyncMissAtExpected {
                core::cmp::min(demand_start, next_start)
            } else {
                next_start
            };
            FuseReadaheadPlan {
                event,
                fill: (fill_start < window_end).then_some((fill_start, window_end)),
                demand_end_for_wait: demand_end,
            }
        }
    };
    state.prev_index = core::cmp::min(demand_end.saturating_sub(1), i64::MAX as usize) as i64;
    plan
}

use super::super::{
    conn::{BackgroundReadPagesCtx, FuseRequestCred},
    private_data::{
        FuseFilePrivateData, FuseOpenContext, FuseOpenIoConfig, FuseOpenLifetime,
        FuseOpenPrivateData, FuseWritebackHandle,
    },
    protocol::{
        fuse_pack_struct, fuse_read_struct, FuseAttrOut, FuseFlushIn, FuseFsyncIn, FuseOpenIn,
        FuseOpenOut, FuseReadIn, FuseReleaseIn, FuseSetattrIn, FuseWriteIn, FuseWriteOut,
        FATTR_ATIME, FATTR_CTIME, FATTR_FH, FATTR_GID, FATTR_LOCKOWNER, FATTR_MODE, FATTR_MTIME,
        FATTR_SIZE, FATTR_UID, FOPEN_KEEP_CACHE, FOPEN_NOFLUSH, FUSE_FLUSH, FUSE_FSYNC,
        FUSE_FSYNCDIR, FUSE_FSYNC_FDATASYNC, FUSE_HANDLE_KILLPRIV, FUSE_OPEN, FUSE_OPENDIR,
        FUSE_READ, FUSE_READ_LOCKOWNER, FUSE_SETATTR, FUSE_WRITEBACK_CACHE, FUSE_WRITE_CACHE,
    },
    reply::FuseReadPagesReply,
};
use super::FuseNode;

#[derive(Debug)]
struct FusePageCacheBackend {
    node: Weak<FuseNode>,
}

struct FillPagesFileCtx {
    file_size: usize,
    fh: u64,
    file_flags: u32,
    lifetime: Arc<FuseOpenLifetime>,
    io_config: FuseOpenIoConfig,
}

impl FusePageCacheBackend {
    fn new(node: Weak<FuseNode>) -> Self {
        Self { node }
    }
}

fn max_pages_for_read(max_read: usize) -> usize {
    // Direct page-cache DMA publishes every reserved page as fully initialized.
    // A non-page-aligned tail therefore cannot be reserved unless the request
    // can transfer the whole page; otherwise the unread tail would be zeroed
    // and incorrectly exposed as valid file data.
    max_read / MMArch::PAGE_SIZE
}

fn should_defer_foreground_read_error(async_read: bool, completed_pages: usize) -> bool {
    !async_read && completed_pages > 0
}

impl PageCacheBackend for FusePageCacheBackend {
    fn read_page(&self, _index: usize, _buf: &mut [u8]) -> Result<usize, SystemError> {
        Err(SystemError::EIO)
    }

    fn write_page(&self, index: usize, buf: &[u8]) -> Result<usize, SystemError> {
        let node = self.node.upgrade().ok_or(SystemError::EIO)?;
        node.writeback_page_with_handle(index, buf)
    }

    fn write_batch_pages(&self) -> Result<usize, SystemError> {
        let node = self.node.upgrade().ok_or(SystemError::EIO)?;
        let max_pages = node.conn().max_pages();
        let max_write = node.conn().max_write();
        if max_pages == 0 || max_write < MMArch::PAGE_SIZE {
            return Err(SystemError::EIO);
        }
        let _ = max_pages
            .checked_mul(MMArch::PAGE_SIZE)
            .ok_or(SystemError::EOVERFLOW)?;
        let pages = core::cmp::min(max_pages, max_write / MMArch::PAGE_SIZE);
        if pages == 0 {
            return Err(SystemError::EIO);
        }
        Ok(pages)
    }

    fn write_pages(&self, start_index: usize, data: &[u8]) -> Result<(), SystemError> {
        let node = self.node.upgrade().ok_or(SystemError::EIO)?;
        match node.writeback_pages_with_handle(start_index, data) {
            Ok(written) if written == data.len() => Ok(()),
            Ok(_) => Err(SystemError::EIO),
            Err(error) => Err(error),
        }
    }

    /// FUSE host invalidation takes `writeback_barrier.write()` before it
    /// launders and invalidates PageCache entries.  Pin the corresponding
    /// writeback order instead of inheriting a future generic default: taking
    /// PageCache invalidate-read first would form an ABBA with that worker.
    fn writeback_admission_order(&self) -> PageCacheWritebackAdmissionOrder {
        PageCacheWritebackAdmissionOrder::AdmissionBeforeInvalidate
    }

    fn with_write_admission(
        &self,
        claim: &mut dyn FnMut() -> Result<(), SystemError>,
    ) -> Result<(), SystemError> {
        let node = self.node.upgrade().ok_or(SystemError::EIO)?;
        node.with_writeback_admission(claim)
    }

    fn try_with_write_admission(
        &self,
        claim: &mut dyn FnMut() -> Result<(), SystemError>,
    ) -> Result<bool, SystemError> {
        let node = self.node.upgrade().ok_or(SystemError::EIO)?;
        node.try_with_writeback_admission(claim)
    }

    fn stable_writeback_size(&self, _inode: &Arc<dyn IndexNode>) -> Result<usize, SystemError> {
        let node = self.node.upgrade().ok_or(SystemError::EIO)?;
        node.cached_metadata_snapshot()
            .ok_or(SystemError::EIO)
            .map(|metadata| metadata.size.max(0) as usize)
    }

    fn npages(&self) -> usize {
        let Some(node) = self.node.upgrade() else {
            return 0;
        };
        let Some(md) = node.cached_metadata_snapshot() else {
            return 0;
        };
        let size = md.size.max(0) as usize;
        if size == 0 {
            0
        } else {
            (size + MMArch::PAGE_SIZE - 1) >> MMArch::PAGE_SHIFT
        }
    }
}

impl FuseNode {
    pub(crate) fn notify_invalidate_pages(&self, offset: i64, len: i64) -> Result<(), SystemError> {
        self.invalidate_cached_metadata();
        if offset < 0 {
            return Ok(());
        }
        let start = offset as usize;
        let end_exclusive = if len <= 0 {
            None
        } else {
            Some(
                (offset as u64)
                    .saturating_add(len as u64)
                    .min(usize::MAX as u64) as usize,
            )
        };
        let start_index = start >> MMArch::PAGE_SHIFT;
        let end_index = if len <= 0 {
            usize::MAX
        } else {
            let last = (offset as u64).saturating_add(len as u64).saturating_sub(1);
            core::cmp::min(last, usize::MAX as u64) as usize >> MMArch::PAGE_SHIFT
        };
        let end_page_exclusive = end_index.checked_add(1);
        let page_cache = self.cached_page_cache();
        let blocker = if self.dax_active() {
            Some(self.dax_begin_host_invalidation()?)
        } else {
            None
        };

        // Linux unmap_mapping_pages(..., even_cows=false) preserves private
        // MAP_PRIVATE COW pages while zapping mappings backed by page cache.
        if let Some(cache) = page_cache.as_ref() {
            if let Err(error) = cache.unmap_mapping_pages(start_index, end_page_exclusive) {
                if blocker.is_some() {
                    self.conn().abort();
                }
                return Err(error);
            }
        }
        // Remove cache entries that need no daemon I/O before acknowledging the
        // notification. Dirty/loading/writeback entries remain pinned until the
        // deferred phase has made them safe to discard.
        if let Some(cache) = page_cache.as_ref() {
            let _invalidate = cache.invalidate_write();
            let _ = cache
                .manager()
                .discard_clean_range_nowait(start_index, end_index);
        }
        // Laundering a dirty FUSE page sends FUSE_WRITE and waits for the daemon.
        // A notification is itself written by that daemon, so doing this inline
        // deadlocks a single-threaded daemon before it can read the new request.
        // Finish invalidation after the notify write has returned.  The first
        // unmap above immediately prevents stale page-cache mappings from being
        // used while the work is pending.
        // This may block on userspace I/O, so use the dedicated page-cache I/O
        // pool rather than the single system workqueue.
        if page_cache.is_none() && blocker.is_none() {
            return Ok(());
        }
        let node = self.self_ref.upgrade().ok_or(SystemError::ENOENT)?;
        let dax_fail_closed = blocker.is_some();
        let blocker = Mutex::new(blocker);
        schedule_pagecache_io(Work::new(move || {
            let result = (|| {
                // Block buffered dirty admission while synchronizing and
                // invalidating the ordinary page cache. The host-invalidation
                // blocker independently prevents DAX window use/PTE publish.
                let layout = node.dax_layout_write();
                let mut first_error = None;
                if page_cache.is_some() {
                    // Match Linux invalidate_inode_pages2_range(): only the
                    // notified pages participate in laundering. An unrelated
                    // dirty-page error must not abort the FUSE connection.
                    if let Err(error) =
                        node.launder_cached_range_admitted(start_index, end_index, &layout)
                    {
                        first_error = Some(error);
                    }
                }
                // Even when laundering retained an errored/dirty page, evict
                // every page that was successfully cleaned. Otherwise a late
                // batch error could leave earlier clean cache entries stale
                // after the host notification has been acknowledged.
                if let Err(error) = node.invalidate_page_cache_range(
                    start,
                    end_exclusive
                        .and_then(|end| end.checked_sub(start))
                        .unwrap_or(usize::MAX - start),
                ) {
                    if first_error.is_none() {
                        first_error = Some(error);
                    }
                }
                drop(layout);

                if blocker.lock().is_some() {
                    drop(node.dax_layout_write_for_host_invalidation(start, end_exclusive)?);
                }
                if let Some(error) = first_error {
                    return Err(error);
                }
                Ok::<(), SystemError>(())
            })();
            if let Err(error) = result {
                if dax_fail_closed {
                    log::error!(
                        "fuse: host inode invalidation failed closed node={} offset={} len={} err={:?}",
                        node.nodeid(),
                        offset,
                        len,
                        error
                    );
                    node.conn().abort();
                } else {
                    // Linux treats reverse page-cache invalidation as
                    // best-effort and ignores invalidate_inode_pages2_range()
                    // failures. The page-cache writeback path retains the I/O
                    // error for later fsync reporting; it must not disconnect
                    // an otherwise healthy non-DAX FUSE session.
                    log::warn!(
                        "fuse: page-cache invalidation incomplete node={} offset={} len={} err={:?}",
                        node.nodeid(),
                        offset,
                        len,
                        error
                    );
                }
            }
            blocker.lock().take();
        }));
        Ok(())
    }

    pub(crate) fn with_writeback_admission<T>(&self, f: impl FnOnce() -> T) -> T {
        let _guard = self.writeback_barrier.read();
        f()
    }

    pub(crate) fn try_with_writeback_admission(
        &self,
        f: &mut dyn FnMut() -> Result<(), SystemError>,
    ) -> Result<bool, SystemError> {
        let Some(_guard) = self.writeback_barrier.try_read() else {
            return Ok(false);
        };
        f()?;
        Ok(true)
    }

    pub(crate) fn writeback_admission_retry_wait(&self) -> Arc<dyn FaultRetryWait> {
        Arc::new(FuseWritebackAdmissionRetryWait {
            node: self
                .self_ref
                .upgrade()
                .expect("live FuseNode must retain its self reference"),
        })
    }

    pub(crate) fn note_mmap_write(&self) {
        if !self.conn().has_init_flag(FUSE_WRITEBACK_CACHE) {
            return;
        }
        let now = PosixTimeSpec::now();
        if let Some(md) = self.cached_metadata.lock().as_mut() {
            md.mtime = now;
            md.ctime = now;
            self.bump_attr_version();
        }
    }

    pub(super) fn try_writeback_cache_write(
        &self,
        offset: usize,
        data: &[u8],
        open: &FuseOpenPrivateData,
        owner: &Arc<MemoryAccount>,
        creator: &Arc<ObjectAccount>,
    ) -> Result<usize, MemoryAllocationError> {
        if data.is_empty() {
            return Ok(0);
        }
        let end = offset
            .checked_add(data.len())
            .ok_or(SystemError::EOVERFLOW)?;
        let page_cache = self.ensure_page_cache()?;
        let file_size = self.cached_or_fetch_metadata()?.size.max(0) as usize;
        let start_page = offset >> MMArch::PAGE_SHIFT;
        let end_page = (end - 1) >> MMArch::PAGE_SHIFT;

        // Keep the open request context alive while partial pages are filled.
        let _lifetime = open.lifetime.clone();
        for page_index in start_page..=end_page {
            let page_start = page_index << MMArch::PAGE_SHIFT;
            let write_start = core::cmp::max(offset, page_start);
            let write_end = core::cmp::min(end, page_start + MMArch::PAGE_SIZE);
            let full_overwrite =
                write_start == page_start && write_end - write_start == MMArch::PAGE_SIZE;
            if full_overwrite {
                let _ = page_cache.manager().try_commit_page_for_write_with(
                    page_index,
                    owner,
                    creator,
                    |_, dst| {
                        dst.fill(0);
                        Ok(MMArch::PAGE_SIZE)
                    },
                )?;
                continue;
            }
            if page_cache.manager().peek_page(page_index).is_some() {
                continue;
            }

            if page_start >= file_size {
                let _ = page_cache.manager().try_commit_page_for_write_with(
                    page_index,
                    owner,
                    creator,
                    |_, dst| {
                        dst.fill(0);
                        Ok(MMArch::PAGE_SIZE)
                    },
                )?;
                continue;
            }

            self.check_not_stale()?;
            let generation = self.generation();
            if open.open_context.node_generation != 0
                && generation != 0
                && open.open_context.node_generation != generation
            {
                return Err(SystemError::ESTALE.into());
            }
            let _ = page_cache.manager().try_commit_page_for_write_with(
                page_index,
                owner,
                creator,
                |idx, dst| self.read_page_with_open(idx, dst, open.fh, open.open_flags),
            )?;
        }

        // Linux fuse_write_end() publishes the extended i_size before marking
        // the page dirty. Preserve the same invariant: writeback calculates
        // the last-page length from cached metadata, so it must never observe
        // dirty data while the old EOF is still visible.
        let written =
            page_cache.try_write_with_before_dirty(offset, data, owner, creator, |written| {
                self.note_successful_write(offset, written)
            })?;
        Ok(written)
    }

    pub(super) fn max_pages_bytes(&self) -> usize {
        core::cmp::max(1, self.conn().max_pages()).saturating_mul(MMArch::PAGE_SIZE)
    }

    pub(super) fn ensure_page_cache(&self) -> Result<Arc<PageCache>, SystemError> {
        let mut guard = self.page_cache.lock();
        if let Some(cache) = guard.as_ref() {
            return Ok(cache.clone());
        }
        let node = self.self_ref.upgrade().ok_or(SystemError::EIO)?;
        let inode: Arc<dyn IndexNode> = node;
        let backend = Arc::new(FusePageCacheBackend::new(self.self_ref.clone()));
        let domain = self
            .try_fs()
            .and_then(|fs| fs.page_cache_writeback_domain().cloned())
            .ok_or(SystemError::ESTALE)?;
        let cache = PageCache::new_file(Arc::downgrade(&inode), backend, &domain)?;
        *guard = Some(cache.clone());
        Ok(cache)
    }

    pub(super) fn cached_page_cache(&self) -> Option<Arc<PageCache>> {
        self.page_cache.lock().clone()
    }

    pub(crate) fn cached_metadata_snapshot(&self) -> Option<Metadata> {
        self.cached_metadata.lock().clone()
    }

    pub(super) fn invalidate_clean_page_cache(&self) -> Result<(), SystemError> {
        if let Some(cache) = self.cached_page_cache() {
            cache.unmap_mapping_pages(0, None)?;
            let _ = cache.manager().invalidate_all_clean_resched();
        }
        Ok(())
    }

    pub(crate) fn truncate_page_cache(&self, new_size: usize) -> Result<(), SystemError> {
        if let Some(cache) = self.cached_page_cache() {
            cache.truncate(new_size)?;
        }
        Ok(())
    }

    /// Invalidate page-cache state after the daemon changed the contents of a
    /// byte range (hole punch, zero range, or host notification). Dirty data
    /// must have been drained before this helper is called.
    pub(super) fn invalidate_page_cache_range(
        &self,
        offset: usize,
        len: usize,
    ) -> Result<(), SystemError> {
        if len == 0 {
            return Ok(());
        }
        let Some(cache) = self.cached_page_cache() else {
            return Ok(());
        };
        let end_byte = offset.checked_add(len - 1).ok_or(SystemError::EOVERFLOW)?;
        let start_index = offset >> MMArch::PAGE_SHIFT;
        let end_index = end_byte >> MMArch::PAGE_SHIFT;
        let end_exclusive = end_index.checked_add(1);
        cache.unmap_mapping_pages(start_index, end_exclusive)?;
        {
            let _invalidate = cache.invalidate_write();
            cache
                .manager()
                .discard_clean_range(start_index, end_index)?;
        }
        cache.unmap_mapping_pages(start_index, end_exclusive)
    }

    pub(crate) fn discard_completed_pages_beyond(
        &self,
        target: &PageCacheReadDmaReservation,
        eof: usize,
    ) {
        let Some(cache) = self.cached_page_cache() else {
            return;
        };
        for descriptor in target.descriptors() {
            if descriptor.page_index().saturating_mul(MMArch::PAGE_SIZE) >= eof {
                let _ = cache.manager().discard_clean_page(descriptor.page_index());
            }
        }
    }

    pub(super) fn setattr_size(
        &self,
        len: usize,
        lock_owner: Option<u64>,
        fh: Option<u64>,
        truncate_metadata: Option<(&Metadata, SetMetadataMask)>,
    ) -> Result<(), SystemError> {
        self.check_not_stale()?;
        let _setattr_guard = self.setattr_lock.lock();
        self.cached_or_fetch_metadata()?;
        let truncate_mask = truncate_metadata.map_or(SetMetadataMask::empty(), |(_, mask)| mask);
        let check_limit = || self.stable_writeback_size().map(|size| size as u64);
        // A denied growth should leave data and layout alone. Never run a
        // GETATTR with the writeback barrier held.
        crate::filesystem::vfs::vcore::check_truncate_size_limit(len, truncate_mask, || {
            let _barrier = self.writeback_barrier.write();
            check_limit()
        })?;
        self.resolve_pending_short_read_truncate(len)?;
        // Drain once before taking the exclusive admission barrier to reduce
        // hold time, then drain again under the barrier to close the race with
        // buffered writes and page_mkwrite.
        self.sync_dirty_cached_pages()?;
        let mut barrier = self.writeback_barrier.write();
        if self.dax_active() && len < self.stable_writeback_size()? {
            drop(barrier);
            barrier = self.dax_layout_write_for_truncate(len)?;
        }
        crate::filesystem::vfs::vcore::check_truncate_size_limit(len, truncate_mask, check_limit)?;
        self.sync_dirty_cached_pages_admitted(&barrier)?;
        let mut valid = FATTR_SIZE;
        if lock_owner.is_some() {
            valid |= FATTR_LOCKOWNER;
        }
        if fh.is_some() {
            valid |= FATTR_FH;
        }
        let mut mode = 0;
        let mut uid = 0;
        let mut gid = 0;
        let mut atime = 0;
        let mut mtime = 0;
        let mut ctime = 0;
        let mut atimensec = 0;
        let mut mtimensec = 0;
        let mut ctimensec = 0;
        if let Some((metadata, mask)) = truncate_metadata {
            let automatic = mask.contains(SetMetadataMask::WRITE_SIDE_EFFECT);
            let conn = self.conn();
            let daemon_handles_killpriv = conn.has_init_flag(FUSE_HANDLE_KILLPRIV);
            let trust_local_cmtime = conn.has_init_flag(FUSE_WRITEBACK_CACHE);

            // Linux sends truncate and its killpriv state in one SETATTR.
            // With HANDLE_KILLPRIV the daemon owns the mode transition.
            if mask.contains(SetMetadataMask::MODE) && !(automatic && daemon_handles_killpriv) {
                valid |= FATTR_MODE;
                mode = metadata.mode.bits();
            }
            if mask.contains(SetMetadataMask::UID) {
                valid |= FATTR_UID;
                uid = metadata.uid as u32;
            }
            if mask.contains(SetMetadataMask::GID) {
                valid |= FATTR_GID;
                gid = metadata.gid as u32;
            }
            if mask.contains(SetMetadataMask::ATIME) {
                valid |= FATTR_ATIME;
                atime = metadata.atime.tv_sec as u64;
                atimensec = metadata.atime.tv_nsec as u32;
            }
            // Under WRITEBACK_CACHE, Linux trusts the locally maintained cmtime;
            // otherwise accept the daemon-returned values for automatic truncate
            // instead of sending a second SETATTR without the file handle.
            if mask.contains(SetMetadataMask::MTIME) && (!automatic || trust_local_cmtime) {
                valid |= FATTR_MTIME;
                mtime = metadata.mtime.tv_sec as u64;
                mtimensec = metadata.mtime.tv_nsec as u32;
            }
            if mask.contains(SetMetadataMask::CTIME) && (!automatic || trust_local_cmtime) {
                valid |= FATTR_CTIME;
                ctime = metadata.ctime.tv_sec as u64;
                ctimensec = metadata.ctime.tv_nsec as u32;
            }
        }
        let inarg = FuseSetattrIn {
            valid,
            padding: 0,
            fh: fh.unwrap_or(0),
            size: len as u64,
            lock_owner: lock_owner.unwrap_or(0),
            atime,
            mtime,
            ctime,
            atimensec,
            mtimensec,
            ctimensec,
            mode,
            unused4: 0,
            uid,
            gid,
            unused5: 0,
        };
        let payload = self
            .conn()
            .request(FUSE_SETATTR, self.nodeid, fuse_pack_struct(&inarg))?;
        let out: FuseAttrOut = fuse_read_struct(&payload)?;
        let md = Self::attr_to_metadata(&out.attr);
        let new_size = md.size.max(0) as usize;
        self.set_cached_metadata_with_valid(
            md,
            out.attr_valid,
            out.attr_valid_nsec,
            out.attr.flags,
        );
        self.truncate_page_cache(new_size)?;
        Ok(())
    }

    pub(crate) fn note_short_read_eof(
        &self,
        page_index: usize,
        read_len: usize,
        observed_size: usize,
        observed_attr_version: u64,
    ) -> Result<(usize, bool), SystemError> {
        // Linux fuse_short_read() treats a short daemon read as a hole when
        // writeback-cache is active. Local i_size may include dirty sparse
        // extensions that the daemon has not observed yet, so shrinking it
        // here could discard valid dirty pages beyond the hole.
        if self.conn().has_init_flag(FUSE_WRITEBACK_CACHE) {
            return Ok((observed_size, false));
        }
        let eof = page_index
            .checked_mul(MMArch::PAGE_SIZE)
            .and_then(|start| start.checked_add(read_len))
            .ok_or(SystemError::EOVERFLOW)?;
        let mut should_truncate = false;
        {
            let mut guard = self.cached_metadata.lock();
            if let Some(md) = guard.as_mut() {
                let current_size = md.size.max(0) as usize;
                let current_version = self.attr_version();
                let first_from_snapshot =
                    current_version == observed_attr_version && current_size == observed_size;
                let continues_short_read_chain =
                    self.short_read_source_attr_version.load(Ordering::Acquire)
                        == observed_attr_version
                        && self.short_read_chain_attr_version.load(Ordering::Acquire)
                            == current_version
                        && current_size <= observed_size;
                if (first_from_snapshot || continues_short_read_chain) && eof < current_size {
                    md.size = eof as i64;
                    let chain_version = self.bump_attr_version();
                    self.short_read_source_attr_version
                        .store(observed_attr_version, Ordering::Release);
                    self.short_read_chain_attr_version
                        .store(chain_version, Ordering::Release);
                    self.pending_short_read_eof
                        .fetch_min(eof as u64, Ordering::AcqRel);
                    self.cached_metadata_deadline_ticks
                        .store(u64::MAX, Ordering::Relaxed);
                    if let Some(cache) = self.cached_page_cache() {
                        let start_page = eof / MMArch::PAGE_SIZE;
                        schedule_work(Work::new(move || {
                            if let Err(error) = cache.unmap_mapping_pages_even_cow(start_page, None)
                            {
                                log::warn!(
                                    "fuse: short-read mapping invalidation failed eof={} err={:?}",
                                    eof,
                                    error
                                );
                            }
                        }));
                    }
                    should_truncate = true;
                }
            }
        }
        Ok((eof, should_truncate))
    }

    /// Finish an inode-wide page-cache truncate only when a later metadata
    /// refresh grows the file past an EOF established by a short READ.
    ///
    /// Running `PageCache::truncate()` from the FUSE reply completion would
    /// deadlock a single-threaded daemon when it waits for another outstanding
    /// readahead page. Deferring it to the next operation that can expose or
    /// create data past that EOF preserves coherence without blocking the
    /// daemon's reply path.
    pub(super) fn resolve_pending_short_read_truncate(
        &self,
        visible_size: usize,
    ) -> Result<(), SystemError> {
        let eof = self.pending_short_read_eof.load(Ordering::Acquire);
        if eof == u64::MAX || visible_size <= eof as usize {
            return Ok(());
        }

        self.truncate_pending_short_read_eof(eof)?;
        Ok(())
    }

    fn truncate_pending_short_read_eof(&self, eof: u64) -> Result<(), SystemError> {
        self.truncate_page_cache(eof as usize)?;
        let _ = self.pending_short_read_eof.compare_exchange(
            eof,
            u64::MAX,
            Ordering::AcqRel,
            Ordering::Acquire,
        );
        Ok(())
    }

    /// Linux `fuse_send_open()` forwards file flags except creation-only bits.
    fn fuse_open_in_flags(&self, raw: u32) -> u32 {
        let mut flags = raw
            & !(FileFlags::O_CREAT.bits() | FileFlags::O_EXCL.bits() | FileFlags::O_NOCTTY.bits());
        if !self
            .conn
            .has_init_flag(super::super::protocol::FUSE_ATOMIC_O_TRUNC)
        {
            flags &= !FileFlags::O_TRUNC.bits();
        }
        flags
    }

    pub(super) fn fuse_file_private_snapshot(
        data: &FilePrivateData,
    ) -> Result<FuseOpenPrivateData, SystemError> {
        match data {
            FilePrivateData::Fuse(FuseFilePrivateData::File(p)) => Ok(p.clone()),
            _ => Err(SystemError::EBADF),
        }
    }

    fn open_flags_are_writable(open_flags: u32) -> bool {
        let flags = FileFlags::from_bits_truncate(open_flags);
        let access = flags.access_flags();
        access == FileFlags::O_WRONLY || access == FileFlags::O_RDWR
    }

    fn register_writeback_handle(
        &self,
        open_flags: u32,
        fh: u64,
        fopen_flags: u32,
        no_open: bool,
        open_context: FuseOpenContext,
    ) -> Option<Arc<FuseWritebackHandle>> {
        if !Self::open_flags_are_writable(open_flags) {
            return None;
        }
        let handle = Arc::new(FuseWritebackHandle::new(
            fh,
            open_flags,
            fopen_flags,
            no_open,
            open_context,
        ));
        self.writeback_handles.lock().push(handle.clone());
        Some(handle)
    }

    pub(super) fn unregister_writeback_handle(&self, handle: &Arc<FuseWritebackHandle>) {
        handle.mark_closing();
        self.writeback_handles
            .lock()
            .retain(|candidate| !Arc::ptr_eq(candidate, handle));
        handle.wait_inflight_zero();
    }

    pub(crate) fn sync_cached_pages(&self) -> Result<(), SystemError> {
        if let Some(page_cache) = self.cached_page_cache() {
            page_cache.manager().sync()?;
        }
        Ok(())
    }

    pub(super) fn sync_dirty_cached_pages(&self) -> Result<(), SystemError> {
        let Some(page_cache) = self.cached_page_cache() else {
            return Ok(());
        };
        page_cache.manager().sync()
    }

    fn stable_writeback_size(&self) -> Result<usize, SystemError> {
        Ok(self
            .cached_metadata_snapshot()
            .ok_or(SystemError::EIO)?
            .size
            .max(0) as usize)
    }

    pub(super) fn sync_dirty_cached_pages_admitted(
        &self,
        _guard: &RwSemWriteGuard<'_, ()>,
    ) -> Result<(), SystemError> {
        let Some(page_cache) = self.cached_page_cache() else {
            return Ok(());
        };
        page_cache
            .manager()
            .sync_with_stable_size(self.stable_writeback_size()?)
    }

    pub(super) fn sync_cached_range_admitted(
        &self,
        start_index: usize,
        end_index: usize,
        _guard: &RwSemWriteGuard<'_, ()>,
    ) -> Result<(), SystemError> {
        let Some(page_cache) = self.cached_page_cache() else {
            return Ok(());
        };
        page_cache.manager().sync_range_with_stable_size(
            start_index,
            end_index,
            self.stable_writeback_size()?,
        )
    }

    pub(super) fn launder_cached_range_admitted(
        &self,
        start_index: usize,
        end_index: usize,
        _guard: &RwSemWriteGuard<'_, ()>,
    ) -> Result<(), SystemError> {
        let Some(page_cache) = self.cached_page_cache() else {
            return Ok(());
        };
        page_cache
            .manager()
            .launder_range_for_invalidate_with_stable_size(
                start_index,
                end_index,
                self.stable_writeback_size()?,
            )
    }

    pub(super) fn check_and_advance_open_wb_error(
        &self,
        data: &FuseOpenPrivateData,
    ) -> Result<(), SystemError> {
        let Some(page_cache) = self.cached_page_cache() else {
            return Ok(());
        };
        let mut since = data.open_context.wb_errseq.lock();
        match page_cache.check_and_advance_writeback_error(&mut since) {
            Some(error) => Err(error),
            None => Ok(()),
        }
    }

    pub(super) fn flush_open_file(
        &self,
        data: &FuseOpenPrivateData,
        lock_owner: u64,
    ) -> Result<(), SystemError> {
        let writeback_cache = self.conn().has_init_flag(FUSE_WRITEBACK_CACHE);
        // Linux skips both data-cache writeback and protocol FLUSH for
        // FOPEN_NOFLUSH only when writeback-cache is disabled.
        if !writeback_cache && (data.fopen_flags & FOPEN_NOFLUSH) != 0 {
            return Ok(());
        }

        // Linux fuse_flush() drains inode writeback even when this particular
        // descriptor is read-only: another writable open may have admitted
        // dirty data for the same inode.
        let barrier = self.writeback_barrier.write();
        // Linux fuse_flush() calls write_inode_now() in both cache modes. This
        // matters when a shared mapping dirtied a cached page while the file
        // descriptor is being closed, even without WRITEBACK_CACHE.
        let writeback_result = self.sync_dirty_cached_pages_admitted(&barrier);
        // Linux leaves NOWRITE after fuse_sync_writes(), before the blocking
        // daemon FLUSH request. WRITE-before-FLUSH is already guaranteed by
        // the synchronous drain, so retaining the barrier would only block new
        // dirty admission and expose a notify/daemon reverse-wait cycle.
        drop(barrier);
        writeback_result?;
        self.check_and_advance_open_wb_error(data)?;

        // FOPEN_NOFLUSH only suppresses FLUSH when writeback-cache is disabled.
        // With writeback-cache Linux must still send FLUSH after draining dirty
        // pages so daemon-side flush/lock semantics and errors are preserved.
        if self.conn().no_flush() {
            return Ok(());
        }

        let flush_in = FuseFlushIn {
            fh: data.fh,
            unused: 0,
            padding: 0,
            lock_owner,
        };
        match self
            .conn()
            .request(FUSE_FLUSH, self.nodeid, fuse_pack_struct(&flush_in))
        {
            Err(SystemError::ENOSYS) => {
                self.conn().mark_no_flush();
                Ok(())
            }
            result => result.map(|_| ()),
        }
    }

    pub(crate) fn pin_writeback_handle(
        &self,
    ) -> Result<super::super::private_data::FuseWritebackHandlePin, SystemError> {
        // Pin one writable handle under the list lock, like
        // __fuse_write_file_get(). Unregistration waits only after unlinking.
        self.writeback_handles
            .lock()
            .iter()
            .find_map(FuseWritebackHandle::try_pin)
            .ok_or(SystemError::EIO)
    }

    #[cfg(feature = "mm_selftest")]
    pub(in crate::filesystem::fuse) fn check_writeback_pin(
        self: &Arc<Self>,
    ) -> Result<bool, SystemError> {
        use crate::{
            filesystem::fuse::conn::selftest_retirement::poll,
            libs::resource_wait::is_waiting_for_resource_for_test,
            mm::oom::denial,
            process::{
                kthread::{KernelThreadClosure, KernelThreadMechanism},
                ProcessManager,
            },
            smp::cpu::smp_cpu_manager,
        };
        use alloc::{boxed::Box, string::ToString};
        use core::sync::atomic::AtomicBool;

        let mut data = FilePrivateData::Unused;
        self.set_open_private_data(&mut data, FUSE_OPEN, 1, FileFlags::O_RDWR.bits(), 0, false)?;
        let FilePrivateData::Fuse(FuseFilePrivateData::File(open)) = data else {
            return Ok(false);
        };
        let handle = open.writeback_handle.ok_or(SystemError::EIO)?;
        let pin = {
            let _deny = denial::Scope::enter(true);
            self.pin_writeback_handle()?
        };
        let matched = core::ptr::eq(pin.handle(), handle.as_ref());
        let done = Arc::new(AtomicBool::new(false));
        let worker_done = done.clone();
        let node = self.clone();
        let wait_key = handle.wait_key_for_test();
        let cpu = smp_cpu_manager()
            .present_cpus()
            .iter_cpu()
            .find(|cpu| smp_cpu_manager().is_online_cpu(*cpu))
            .ok_or(SystemError::ENODEV)?;
        let worker = KernelThreadMechanism::create_on_cpu(
            KernelThreadClosure::EmptyClosure((
                Box::new(move || {
                    let _deny = denial::Scope::enter(true);
                    node.unregister_writeback_handle(&handle);
                    worker_done.store(denial::probe_denied(), Ordering::Release);
                    0
                }),
                (),
            )),
            "fuse-writeback-close".to_string(),
            cpu,
        )
        .ok_or(SystemError::ENOMEM)?;

        // Hold each obstacle until close has registered on the corresponding
        // resource. Dropping the final pin must wake close after unlink.
        let blocked = |key| {
            poll(|| {
                is_waiting_for_resource_for_test(&worker, key)
                    && worker.sched_info().state().is_blocked()
                    && !worker.sched_info().is_running()
            })
        };
        let handles = self.writeback_handles.lock();
        let contended =
            ProcessManager::wakeup(&worker).is_ok() && blocked(handles.resource_key_for_test());
        drop(handles);
        let draining = contended
            && blocked(wait_key)
            && matches!(self.pin_writeback_handle(), Err(SystemError::EIO));
        drop(pin);
        let finished = poll(|| done.load(Ordering::Acquire));
        if !finished {
            let _ = ProcessManager::wakeup(&worker);
            if !poll(|| done.load(Ordering::Acquire)) {
                let _ = KernelThreadMechanism::request_stop(&worker);
                return Ok(false);
            }
        }
        let joined = matches!(KernelThreadMechanism::stop(&worker), Ok(0));
        Ok(matched && draining && finished && joined)
    }

    fn writeback_pages_with_handle(
        &self,
        page_index: usize,
        buf: &[u8],
    ) -> Result<usize, SystemError> {
        self.check_not_stale()?;
        let pin = self.pin_writeback_handle()?;
        let handle = pin.handle();
        let current_generation = self.generation();
        if handle.open_context.node_generation != 0
            && current_generation != 0
            && handle.open_context.node_generation != current_generation
        {
            return Err(SystemError::ESTALE);
        }
        let max_write = core::cmp::min(self.conn().max_write(), self.max_pages_bytes());
        if max_write == 0 {
            return Err(SystemError::EIO);
        }

        let base_offset = page_index
            .checked_mul(MMArch::PAGE_SIZE)
            .ok_or(SystemError::EOVERFLOW)?;
        let mut total = 0usize;
        while total < buf.len() {
            self.check_not_stale()?;
            let current_generation = self.generation();
            if handle.open_context.node_generation != 0
                && current_generation != 0
                && handle.open_context.node_generation != current_generation
            {
                return Err(SystemError::ESTALE);
            }

            let chunk = core::cmp::min(max_write, buf.len() - total);
            let offset = base_offset
                .checked_add(total)
                .ok_or(SystemError::EOVERFLOW)?;
            let write_in = FuseWriteIn {
                fh: handle.fh,
                offset: offset as u64,
                size: chunk as u32,
                write_flags: FUSE_WRITE_CACHE,
                lock_owner: 0,
                flags: 0,
                padding: 0,
            };
            let mut payload_in = Vec::with_capacity(size_of::<FuseWriteIn>() + chunk);
            payload_in.extend_from_slice(fuse_pack_struct(&write_in));
            payload_in.extend_from_slice(&buf[total..total + chunk]);
            let payload = self.conn().request_forced_writeback(
                self.nodeid,
                &payload_in,
                handle.open_context.request_cred,
            )?;
            let out: FuseWriteOut = fuse_read_struct(&payload)?;
            if out.size as usize != chunk {
                return Err(SystemError::EIO);
            }
            self.check_not_stale()?;
            let reply_generation = self.generation();
            if handle.open_context.node_generation != 0
                && reply_generation != 0
                && handle.open_context.node_generation != reply_generation
            {
                return Err(SystemError::ESTALE);
            }
            if self.conn().has_init_flag(FUSE_HANDLE_KILLPRIV) {
                // Background I/O has no primary note_successful_write fence.
                self.bump_attr_version();
                self.expire_attributes_after_daemon_write();
            }
            total += chunk;
        }

        Ok(total)
    }

    fn writeback_page_with_handle(
        &self,
        page_index: usize,
        buf: &[u8],
    ) -> Result<usize, SystemError> {
        self.writeback_pages_with_handle(page_index, buf)
    }

    pub(super) fn set_open_private_data(
        &self,
        data: &mut FilePrivateData,
        opcode: u32,
        fh: u64,
        open_flags: u32,
        fopen_flags: u32,
        no_open: bool,
    ) -> Result<(), SystemError> {
        let conn_any: Arc<dyn core::any::Any + Send + Sync> = self.conn.clone();
        let node = self.self_ref.upgrade().ok_or(SystemError::EIO)?;
        let open_context = FuseOpenContext {
            request_cred: FuseRequestCred::from_current(),
            lock_owner: crate::filesystem::vfs::vcore::current_file_lock_owner_id(),
            node_generation: self.generation(),
            wb_errseq: Arc::new(Mutex::new(
                self.cached_page_cache()
                    .map(|page_cache| page_cache.sample_writeback_error())
                    .unwrap_or(0),
            )),
        };
        let writeback_handle = if opcode == FUSE_OPEN {
            self.register_writeback_handle(
                open_flags,
                fh,
                fopen_flags,
                no_open,
                open_context.clone(),
            )
        } else {
            None
        };
        let io_config = FuseOpenIoConfig::snapshot(&self.conn);
        *data = match opcode {
            FUSE_OPEN => FilePrivateData::Fuse(FuseFilePrivateData::File(FuseOpenPrivateData {
                conn: conn_any,
                node: node.clone(),
                fh,
                open_flags,
                fopen_flags,
                no_open,
                open_context,
                writeback_handle,
                io_config,
                readahead_state: Arc::new(crate::libs::spinlock::SpinLock::new(
                    FileReadaheadState::new(),
                )),
                lifetime: Arc::new(FuseOpenLifetime::new()),
            })),
            FUSE_OPENDIR => FilePrivateData::Fuse(FuseFilePrivateData::Dir(FuseOpenPrivateData {
                conn: conn_any,
                node,
                fh,
                open_flags,
                fopen_flags,
                no_open,
                open_context,
                writeback_handle: None,
                io_config,
                readahead_state: Arc::new(crate::libs::spinlock::SpinLock::new(
                    FileReadaheadState::new(),
                )),
                lifetime: Arc::new(FuseOpenLifetime::new()),
            })),
            _ => return Err(SystemError::EINVAL),
        };
        Ok(())
    }

    pub(super) fn finish_open_cache_state(
        &self,
        opcode: u32,
        flags: &FileFlags,
        fopen_flags: u32,
    ) -> Result<(), SystemError> {
        if opcode != FUSE_OPEN {
            return Ok(());
        }

        if flags.contains(FileFlags::O_TRUNC)
            && self
                .conn
                .has_init_flag(super::super::protocol::FUSE_ATOMIC_O_TRUNC)
        {
            self.truncate_page_cache(0)?;
            let mut guard = self.cached_metadata.lock();
            if let Some(md) = guard.as_mut() {
                md.size = 0;
                let now = PosixTimeSpec::now();
                md.mtime = now;
                md.ctime = now;
                self.bump_attr_version();
            }
            // The daemon owns the atomic truncate and any negotiated killpriv
            // transition. Force the next attribute read to observe its mode
            // and timestamps instead of retaining the pre-open TTL snapshot.
            self.cached_metadata_deadline_ticks
                .store(0, Ordering::Release);
            drop(guard);
        } else if (fopen_flags & FOPEN_KEEP_CACHE) == 0 {
            self.invalidate_clean_page_cache()?;
        }

        Ok(())
    }

    pub(super) fn open_common(
        &self,
        opcode: u32,
        data: &mut FilePrivateData,
        flags: &FileFlags,
    ) -> Result<(), SystemError> {
        self.check_not_stale()?;
        let atomic_dax_truncate = opcode == FUSE_OPEN
            && flags.contains(FileFlags::O_TRUNC)
            && self
                .conn
                .has_init_flag(super::super::protocol::FUSE_ATOMIC_O_TRUNC)
            && self.dax_active();
        if atomic_dax_truncate {
            self.sync_dirty_cached_pages()?;
        }
        let dax_truncate_layout = if atomic_dax_truncate {
            Some(self.dax_layout_write_for_all()?)
        } else {
            None
        };
        if atomic_dax_truncate {
            // Close dirty admission between the optimistic drain and layout
            // exclusivity before OPEN can atomically change the host file.
            self.sync_dirty_cached_pages_admitted(
                dax_truncate_layout
                    .as_ref()
                    .expect("atomic DAX truncate guard"),
            )?;
        }
        let file_flags = flags.bits();
        if self.conn.should_skip_open(opcode) {
            self.finish_open_cache_state(opcode, flags, FOPEN_KEEP_CACHE)?;
            return self.set_open_private_data(data, opcode, 0, file_flags, FOPEN_KEEP_CACHE, true);
        }

        let fuse_open_flags = self.fuse_open_in_flags(file_flags);
        let open_in = FuseOpenIn {
            flags: fuse_open_flags,
            open_flags: 0,
        };
        let payload = match self
            .conn()
            .request(opcode, self.nodeid, fuse_pack_struct(&open_in))
        {
            Ok(v) => v,
            Err(SystemError::ENOSYS) if self.conn.open_enosys_is_supported(opcode) => {
                self.conn.mark_no_open(opcode);
                self.finish_open_cache_state(opcode, flags, FOPEN_KEEP_CACHE)?;
                return self.set_open_private_data(
                    data,
                    opcode,
                    0,
                    file_flags,
                    FOPEN_KEEP_CACHE,
                    true,
                );
            }
            Err(e) => return Err(e),
        };
        let out: FuseOpenOut = fuse_read_struct(&payload)?;
        self.finish_open_cache_state(opcode, flags, out.open_flags)?;
        self.set_open_private_data(data, opcode, out.fh, file_flags, out.open_flags, false)
    }

    pub(super) fn release_common_for_node(
        &self,
        opcode: u32,
        nodeid: u64,
        fh: u64,
        file_flags: u32,
        lock_owner: u64,
    ) {
        let inarg = FuseReleaseIn {
            fh,
            flags: file_flags,
            release_flags: 0,
            lock_owner,
        };
        let conn = self.conn.clone();
        let payload = fuse_pack_struct(&inarg);
        if let Err(err) = conn.request_nocreds_background(opcode, nodeid, payload) {
            log::warn!(
                "fuse: queue async release failed opcode={} nodeid={} fh={} err={:?}",
                opcode,
                nodeid,
                fh,
                err
            );
        }
    }

    pub(in crate::filesystem::fuse) fn release_common(
        &self,
        opcode: u32,
        fh: u64,
        file_flags: u32,
        lock_owner: u64,
    ) {
        self.release_common_for_node(opcode, self.nodeid, fh, file_flags, lock_owner);
    }

    pub(super) fn ensure_regular(&self) -> Result<(), SystemError> {
        let md = self.cached_or_fetch_metadata()?;
        if md.file_type != FileType::File {
            return Err(SystemError::EINVAL);
        }
        Ok(())
    }

    pub(super) fn fsync_common(&self, datasync: bool) -> Result<(), SystemError> {
        self.check_not_stale()?;
        let md = self.cached_or_fetch_metadata()?;
        let opcode = match md.file_type {
            FileType::File => FUSE_FSYNC,
            FileType::Dir => FUSE_FSYNCDIR,
            _ => return Ok(()),
        };
        if self.conn().no_fsync(opcode) {
            return Ok(());
        }
        let inarg = FuseFsyncIn {
            fh: 0,
            fsync_flags: if datasync { FUSE_FSYNC_FDATASYNC } else { 0 },
            padding: 0,
        };
        match self
            .conn()
            .request(opcode, self.nodeid, fuse_pack_struct(&inarg))
        {
            Err(SystemError::ENOSYS) => {
                self.conn().mark_no_fsync(opcode);
                Ok(())
            }
            result => result.map(|_| ()),
        }
    }

    pub(super) fn fsync_with_fh(
        &self,
        opcode: u32,
        fh: u64,
        datasync: bool,
    ) -> Result<(), SystemError> {
        if self.conn().no_fsync(opcode) {
            return Ok(());
        }
        let inarg = FuseFsyncIn {
            fh,
            fsync_flags: if datasync { FUSE_FSYNC_FDATASYNC } else { 0 },
            padding: 0,
        };
        match self
            .conn()
            .request(opcode, self.nodeid, fuse_pack_struct(&inarg))
        {
            Err(SystemError::ENOSYS) => {
                self.conn().mark_no_fsync(opcode);
                Ok(())
            }
            result => result.map(|_| ()),
        }
    }

    pub(super) fn read_direct_with_open(
        &self,
        offset: usize,
        len: usize,
        buf: &mut [u8],
        fh: u64,
        file_flags: u32,
        lock_owner: u64,
    ) -> Result<usize, SystemError> {
        let max_read = self.conn().effective_read_payload_limit();
        if max_read == 0 {
            return Err(SystemError::EIO);
        }

        let mut total_read = 0usize;
        while total_read < len {
            let chunk = core::cmp::min(max_read, len - total_read);
            let Some(chunk_offset) = offset.checked_add(total_read) else {
                return if total_read > 0 {
                    Ok(total_read)
                } else {
                    Err(SystemError::EOVERFLOW)
                };
            };
            if chunk_offset > i64::MAX as usize {
                return if total_read > 0 {
                    Ok(total_read)
                } else {
                    Err(SystemError::EINVAL)
                };
            }
            let read_in = FuseReadIn {
                fh,
                offset: chunk_offset as u64,
                size: chunk as u32,
                read_flags: if lock_owner != 0 {
                    FUSE_READ_LOCKOWNER
                } else {
                    0
                },
                lock_owner,
                flags: file_flags,
                padding: 0,
            };
            let payload =
                match self
                    .conn()
                    .request(FUSE_READ, self.nodeid, fuse_pack_struct(&read_in))
                {
                    Ok(payload) => payload,
                    Err(_) if total_read > 0 => return Ok(total_read),
                    Err(err) => return Err(err),
                };
            if payload.len() > chunk {
                return if total_read > 0 {
                    Ok(total_read)
                } else {
                    Err(SystemError::EIO)
                };
            }
            let n = payload.len();
            buf[total_read..total_read + n].copy_from_slice(&payload);
            total_read += n;
            if n < chunk {
                break;
            }
        }

        Ok(total_read)
    }

    fn read_page_with_open(
        &self,
        page_index: usize,
        page_buf: &mut [u8],
        fh: u64,
        file_flags: u32,
    ) -> Result<usize, SystemError> {
        page_buf.fill(0);
        self.read_direct_with_open(
            page_index
                .checked_mul(MMArch::PAGE_SIZE)
                .ok_or(SystemError::EOVERFLOW)?,
            MMArch::PAGE_SIZE,
            page_buf,
            fh,
            file_flags,
            0,
        )
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "Keep cache, open identity and explicit allocation owner separate"
    )]
    fn fill_page_cache_range_with_open(
        &self,
        page_cache: &Arc<PageCache>,
        start_page: usize,
        end_page: usize,
        demand_end_page: usize,
        file_ctx: &FillPagesFileCtx,
        owner: &Arc<MemoryAccount>,
        creator: &Arc<ObjectAccount>,
    ) -> Result<(usize, Option<usize>, Option<SystemError>), MemoryAllocationError> {
        if start_page >= end_page || file_ctx.file_size == 0 {
            return Ok((0, None, None));
        }

        let max_read = file_ctx.io_config.max_read;
        let max_pages_by_read = max_pages_for_read(max_read);
        if max_pages_by_read == 0 {
            return Err(SystemError::EIO.into());
        }
        let max_pages = core::cmp::max(
            1,
            core::cmp::min(max_pages_by_read, file_ctx.io_config.max_pages),
        );
        let mut total_read = 0usize;
        let truncate_eof = None;
        let mut first_pending_read = None;
        let mut remaining_pending_reads = Vec::new();
        let mut first_error = None;
        let observed_attr_version = self.attr_version();
        let mut submitted_requests = 0usize;
        let async_read = file_ctx.io_config.async_read;

        let mut idx = start_page;
        while idx < end_page {
            if page_cache.is_page_ready(idx) {
                idx += 1;
                continue;
            }

            let run_start = idx;
            let mut run_end = run_start + 1;
            while run_end < end_page
                && run_end - run_start < max_pages
                && !page_cache.is_page_ready(run_end)
            {
                run_end += 1;
            }

            let read_offset = run_start
                .checked_mul(MMArch::PAGE_SIZE)
                .ok_or(SystemError::EOVERFLOW)?;
            if read_offset >= file_ctx.file_size {
                break;
            }

            let speculative = run_start >= demand_end_page;
            let domain_io = page_cache.try_acquire_domain_io()?;
            let track_direct_read_stats = super::super::stats::optional_read_stats_enabled();
            let prepare_target = |end: usize| {
                let target = page_cache.manager().try_reserve_read_dma(
                    run_start,
                    end - run_start,
                    track_direct_read_stats,
                    speculative,
                    owner,
                    creator,
                )?;
                // Failed wrapping drops the unpublished reservation and
                // rolls back its exact Loading markers and page receipts.
                Arc::try_new(target).map_err(|_| MemoryAllocationError::from(SystemError::ENOMEM))
            };
            let candidate = {
                let _prepare = if speculative {
                    let Some(guard) = ResourceMutexGuard::try_lock(&self.read_dma_prepare) else {
                        break;
                    };
                    guard
                } else {
                    ResourceMutexGuard::lock(&self.read_dma_prepare)
                };
                match prepare_target(run_end) {
                    Err(_) if !speculative && run_end > demand_end_page => {
                        // An advisory failure retired the entire candidate.
                        // Retry demand alone before entering quota recovery.
                        run_end = demand_end_page;
                        prepare_target(run_end)
                    }
                    candidate => candidate,
                }
            };
            let target = match candidate {
                Ok(target) => target,
                Err(MemoryAllocationError::System(SystemError::EEXIST)) => {
                    super::super::stats::on_readahead_reservation_conflict();
                    if speculative {
                        // The foreground read has no dependency on a conflicting
                        // speculative window. Do not inherit its latency or error.
                        break;
                    }
                    // A concurrent reader won the reservation race. Wait for an
                    // entry that actually conflicts with this range, then
                    // rebuild the missing run from current cache state. The
                    // conflict can disappear before lookup; that also just
                    // requires rediscovery, never insertion at `run_start`.
                    let _ = page_cache.wait_read_dma_conflict(run_start, run_end - run_start)?;
                    continue;
                }
                Err(_) if speculative => break,
                Err(error) => return Err(error),
            };
            // A fallback can shrink the reservation. Derive every transport
            // length from the successfully prepared range, never the rejected
            // full window, so the daemon cannot overwrite its DMA destination.
            let read_pages_len = (run_end - run_start)
                .checked_mul(MMArch::PAGE_SIZE)
                .ok_or(SystemError::EOVERFLOW)?;
            let read_len = core::cmp::min(
                core::cmp::min(read_pages_len, max_read),
                file_ctx.file_size - read_offset,
            );
            let read_in = FuseReadIn {
                fh: file_ctx.fh,
                offset: read_offset as u64,
                size: read_len as u32,
                read_flags: 0,
                lock_owner: 0,
                flags: file_ctx.file_flags,
                padding: 0,
            };
            let Some(open_pin) = file_ctx.lifetime.try_pin() else {
                let _ = target.rollback(SystemError::EIO);
                if !speculative {
                    first_error = Some(SystemError::EIO);
                }
                break;
            };
            let read_ctx = BackgroundReadPagesCtx {
                // The last foreground chunk leads straight to its own wait if
                // there are no earlier requests to join.
                wait_after_publish: async_read
                    && !speculative
                    && run_end == end_page
                    && first_pending_read.is_none(),
                destination: target.clone(),
                node: self.self_ref.clone(),
                start_page: run_start,
                requested: read_len,
                observed_size: file_ctx.file_size,
                observed_attr_version,
                open_pin,
                domain_io,
            };
            let pending = if async_read {
                self.conn().enqueue_background_read_pages(
                    self.nodeid,
                    fuse_pack_struct(&read_in),
                    FuseRequestCred::from_current(),
                    speculative,
                    read_ctx,
                )
            } else {
                self.conn()
                    .enqueue_synchronous_read_pages(
                        self.nodeid,
                        fuse_pack_struct(&read_in),
                        FuseRequestCred::from_current(),
                        read_ctx,
                    )
                    .map(Some)
            };
            let pending = match pending {
                Ok(Some(pending)) => pending,
                Ok(None) => {
                    let _ = target.rollback(SystemError::EIO);
                    break;
                }
                Err(error) => {
                    let _ = target.rollback(error.clone());
                    if !speculative {
                        first_error = Some(error);
                    }
                    break;
                }
            };
            submitted_requests += 1;
            if !async_read {
                let result = self.conn().wait_background_read_pages(&pending);
                match result {
                    Ok(FuseReadPagesReply::Direct { bytes }) if bytes <= read_len => {
                        total_read += bytes.div_ceil(MMArch::PAGE_SIZE);
                    }
                    Ok(FuseReadPagesReply::Contiguous(reply)) if reply.len() <= read_len => {
                        total_read += reply.len().div_ceil(MMArch::PAGE_SIZE);
                    }
                    Ok(_) => {
                        first_error = Some(SystemError::EIO);
                        break;
                    }
                    Err(error) => {
                        if !speculative {
                            first_error = Some(error);
                        }
                        break;
                    }
                }
            } else if !speculative {
                let read = (read_len, pending);
                if first_pending_read.is_none() {
                    first_pending_read = Some(read);
                } else {
                    remaining_pending_reads.push(read);
                }
            }
            idx = run_end;
        }

        super::super::stats::on_readahead_batch(
            end_page.saturating_sub(start_page),
            submitted_requests,
        );
        for (read_len, pending) in first_pending_read
            .into_iter()
            .chain(remaining_pending_reads)
        {
            let result = self.conn().wait_background_read_pages(&pending);
            let result = match result {
                Ok(result) => result,
                Err(error) => {
                    if first_error.is_none() {
                        first_error = Some(error);
                    }
                    continue;
                }
            };
            let bytes_read = match result {
                FuseReadPagesReply::Direct { bytes } => bytes,
                FuseReadPagesReply::Contiguous(reply) => reply.len(),
            };
            if bytes_read > read_len {
                return Err(SystemError::EIO.into());
            }
            total_read += bytes_read.div_ceil(MMArch::PAGE_SIZE);
        }

        if let Some(error) = first_error {
            if should_defer_foreground_read_error(async_read, total_read) {
                return Ok((total_read, truncate_eof, Some(error)));
            }
            return Err(error.into());
        }

        Ok((total_read, truncate_eof, None))
    }

    pub(super) fn try_prefetch_file_range(
        &self,
        file: &File,
        start_byte: usize,
        end_byte: usize,
    ) -> Result<(), MemoryAllocationError> {
        self.check_not_stale()?;
        let open = Self::fuse_file_private_snapshot(&file.private_data.lock())?;
        let window = file
            .get_ra_state()
            .ra_pages
            .min(open.io_config.max_readahead_pages);
        if window == 0 {
            return Ok(());
        }
        let cache = self.ensure_page_cache()?;
        let _invalidate = cache.invalidate_read();
        let Some(metadata) = self.cached_metadata_snapshot() else {
            return Ok(());
        };
        let file_size = metadata.size.max(0) as usize;
        if start_byte >= file_size
            || (file_size as u64) > self.pending_short_read_eof.load(Ordering::Acquire)
        {
            // If attributes report regrowth beyond a pending short READ,
            // demand I/O must finish the original truncation before filling.
            return Ok(());
        }
        let first = start_byte >> MMArch::PAGE_SHIFT;
        let last = end_byte.min(file_size - 1) >> MMArch::PAGE_SHIFT;
        let end = (last + 1).min(first.saturating_add(window));
        let file_ctx = FillPagesFileCtx {
            file_size,
            fh: open.fh,
            file_flags: open.open_flags,
            lifetime: open.lifetime.clone(),
            io_config: open.io_config,
        };
        let (owner, creator) = MemoryIoSource::current_allocation_owners();
        self.fill_page_cache_range_with_open(
            &cache, first, end, first, &file_ctx, &owner, &creator,
        )?;
        Ok(())
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "The cached read preserves explicit open and allocation provenance"
    )]
    pub(super) fn try_read_cached_with_open(
        &self,
        offset: usize,
        len: usize,
        buf: &mut [u8],
        open: &FuseOpenPrivateData,
        file_size: usize,
        owner: &Arc<MemoryAccount>,
        creator: &Arc<ObjectAccount>,
    ) -> Result<usize, MemoryAllocationError> {
        let fh = open.fh;
        let file_flags = open.open_flags;
        let ra_state = &open.readahead_state;
        self.resolve_pending_short_read_truncate(file_size)?;
        if offset >= file_size || len == 0 {
            return Ok(0);
        }

        let read_len = core::cmp::min(len, file_size - offset);
        let start_page_index = offset >> MMArch::PAGE_SHIFT;
        let end_page_index = (offset + read_len - 1) >> MMArch::PAGE_SHIFT;
        let page_cache = self.ensure_page_cache()?;
        let _invalidate = page_cache.invalidate_read();
        let last_file_page = (file_size - 1) >> MMArch::PAGE_SHIFT;
        let max_window = core::cmp::max(
            1,
            core::cmp::min(
                open.io_config.max_readahead_pages,
                FileReadaheadState::new().ra_pages,
            ),
        );
        let demand_end_page = end_page_index + 1;
        let demand_ready = page_cache.is_range_ready(start_page_index, demand_end_page);
        let plan = {
            let mut state = ra_state.lock();
            let old_end = state.start.saturating_add(state.size);
            let old_saturated = state.size >= max_window;
            let plan = plan_fuse_readahead(
                &mut state,
                start_page_index,
                demand_end_page,
                demand_ready,
                last_file_page + 1,
                max_window,
            );
            let new_end = plan.fill.map(|(_, end)| end).unwrap_or(old_end);
            super::super::stats::on_readahead_window_extension(
                new_end.saturating_sub(core::cmp::max(old_end, demand_end_page)),
                old_saturated,
            );
            plan
        };
        let file_ctx = FillPagesFileCtx {
            file_size,
            fh,
            file_flags,
            lifetime: open.lifetime.clone(),
            io_config: open.io_config,
        };
        let mut truncate_eof = None;
        let mut delayed_error = None;
        if let Some((fill_start, fill_end)) = plan.fill {
            let (_, observed_eof, fill_error) = self.fill_page_cache_range_with_open(
                &page_cache,
                fill_start,
                fill_end,
                plan.demand_end_for_wait,
                &file_ctx,
                owner,
                creator,
            )?;
            truncate_eof = observed_eof;
            delayed_error = fill_error;
        }
        let observed_attr_version = self.attr_version();
        // All demand READ completions are visible before this point and the
        // invalidate read lock excludes page-cache truncation.  Snapshot i_size
        // once for the copy loop: taking the inode metadata mutex once per page
        // made cached 4 KiB reads orders of magnitude slower than other filesystems.
        let mut copy_visible_size = self
            .cached_metadata_snapshot()
            .map(|md| md.size.max(0) as usize)
            .unwrap_or(file_size);

        let mut dst_offset = 0usize;
        for page_index in start_page_index..=end_page_index {
            let page_start = page_index << MMArch::PAGE_SHIFT;
            let page_end = page_start + MMArch::PAGE_SIZE;
            let copy_start = core::cmp::max(offset, page_start);
            let copy_end = core::cmp::min(offset + read_len, page_end);
            let copy_len = copy_end.saturating_sub(copy_start);
            if copy_len == 0 {
                continue;
            }

            let mut filled_len = None;
            let page = if let Some(page) = page_cache.get_ready_page(page_index) {
                page
            } else if delayed_error.is_some() {
                // A synchronous multi-chunk READ already failed after
                // publishing a contiguous prefix. Do not retry the failed
                // chunk here; return the copied prefix and defer the error to
                // a later read, as generic_file_read_iter() does.
                break;
            } else {
                match page_cache.manager().try_commit_page_with(
                    page_index,
                    owner,
                    creator,
                    |idx, dst| {
                        let read_len = self.read_page_with_open(idx, dst, fh, file_flags)?;
                        filled_len = Some(read_len);
                        Ok(read_len)
                    },
                ) {
                    Ok(page) => page,
                    Err(_) if dst_offset != 0 => break,
                    Err(error) => return Err(error),
                }
            };

            let mut copy_end = copy_end;
            if let Some(read_len) = filled_len {
                if read_len < MMArch::PAGE_SIZE {
                    let (eof, should_truncate) = self.note_short_read_eof(
                        page_index,
                        read_len,
                        file_size,
                        observed_attr_version,
                    )?;
                    copy_end = core::cmp::min(copy_end, eof);
                    if should_truncate {
                        truncate_eof = Some(eof);
                    }
                    copy_visible_size = core::cmp::min(copy_visible_size, eof);
                }
            }

            copy_end = core::cmp::min(copy_end, copy_visible_size);
            if copy_start >= copy_end {
                break;
            }

            let copy_len = copy_end.saturating_sub(copy_start);
            let page_guard = page.read();
            let page_offset = copy_start - page_start;
            unsafe {
                buf[dst_offset..dst_offset + copy_len]
                    .copy_from_slice(&page_guard.as_slice()[page_offset..page_offset + copy_len]);
            }
            dst_offset += copy_len;

            if (!open.io_config.writeback_cache
                && filled_len.is_some_and(|read_len| read_len < MMArch::PAGE_SIZE))
                || copy_visible_size <= page_end
            {
                break;
            }
        }
        if self.attr_version() != observed_attr_version {
            let latest_size = self
                .cached_metadata_snapshot()
                .map(|md| md.size.max(0) as usize)
                .unwrap_or(copy_visible_size);
            dst_offset = core::cmp::min(dst_offset, latest_size.saturating_sub(offset));
        }
        drop(_invalidate);

        if let Some(eof) = truncate_eof {
            if matches!(
                self.cached_metadata_snapshot(),
                Some(md) if md.size.max(0) as usize == eof
            ) {
                self.truncate_page_cache(eof)?;
            }
        }

        if dst_offset == 0 {
            if let Some(error) = delayed_error {
                return Err(error.into());
            }
        }

        Ok(dst_offset)
    }

    pub(crate) fn try_fault_page_with_open(
        &self,
        page_index: usize,
        fh: u64,
        file_flags: u32,
        owner: &Arc<MemoryAccount>,
        creator: &Arc<ObjectAccount>,
    ) -> Result<PageCachePagePin, MemoryAllocationError> {
        let md = self.cached_metadata_snapshot().ok_or(SystemError::EIO)?;
        let file_size = md.size.max(0) as usize;
        self.resolve_pending_short_read_truncate(file_size)?;
        if file_size == 0 || page_index.saturating_mul(MMArch::PAGE_SIZE) >= file_size {
            return Err(SystemError::EINVAL.into());
        }
        let page_cache = self.ensure_page_cache()?;
        let observed_attr_version = self.attr_version();
        let mut filled_len = None;
        let page = page_cache.manager().try_commit_page_with_pinned(
            page_index,
            owner,
            creator,
            |idx, dst| {
                let read_len = self.read_page_with_open(idx, dst, fh, file_flags)?;
                filled_len = Some(read_len);
                Ok(read_len)
            },
        )?;
        if let Some(read_len) = filled_len {
            if read_len < MMArch::PAGE_SIZE {
                let (eof, _) = self.note_short_read_eof(
                    page_index,
                    read_len,
                    file_size,
                    observed_attr_version,
                )?;
                if page_index.saturating_mul(MMArch::PAGE_SIZE) >= eof {
                    drop(page);
                    page_cache.manager().discard_clean_page(page_index)?;
                    return Err(SystemError::EINVAL.into());
                }
            }
        }
        let current_size = self
            .cached_metadata_snapshot()
            .map(|md| md.size.max(0) as usize)
            .unwrap_or(file_size);
        if page_index.saturating_mul(MMArch::PAGE_SIZE) >= current_size {
            drop(page);
            page_cache.manager().discard_clean_page(page_index)?;
            return Err(SystemError::EINVAL.into());
        }
        Ok(page)
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "Fault bounds, open identity and page owners are distinct inputs"
    )]
    pub(crate) fn try_fill_mmap_fault_with_open(
        &self,
        page_index: usize,
        readahead_file: Option<&File>,
        fh: u64,
        file_flags: u32,
        lifetime: Arc<FuseOpenLifetime>,
        owner: &Arc<MemoryAccount>,
        creator: &Arc<ObjectAccount>,
    ) -> Result<usize, MemoryAllocationError> {
        let md = self.cached_metadata_snapshot().ok_or(SystemError::EIO)?;
        let file_size = md.size.max(0) as usize;
        self.resolve_pending_short_read_truncate(file_size)?;
        if file_size == 0 {
            return Ok(0);
        }

        let last_file_page = (file_size - 1) >> MMArch::PAGE_SHIFT;
        if page_index > last_file_page {
            return Ok(0);
        }

        let page_cache = self.ensure_page_cache()?;
        let _invalidate = page_cache.invalidate_read();
        let io_config = FuseOpenIoConfig::snapshot(&self.conn);
        let max_pages_by_read = max_pages_for_read(io_config.max_read);
        if max_pages_by_read == 0 {
            return Err(SystemError::EIO.into());
        }
        let max_pages_by_conn = core::cmp::min(max_pages_by_read, io_config.max_pages);
        let state = readahead_file.map(|file| (file, file.get_ra_state()));
        let pages_to_read = if let Some((_, ra_state)) = &state {
            let max_pages = core::cmp::max(
                1,
                core::cmp::min(
                    ra_state.ra_pages,
                    core::cmp::min(max_pages_by_conn, io_config.max_readahead_pages),
                ),
            );
            // Keep mmap's existing 16-page starting/readaround window. The
            // read() initial-size heuristic can shrink a one-page fault to only
            // one or two pages under a small connection limit, adding READ trips.
            // Only a miss immediately after the previous window grows it; random
            // faults return to the base window. All connection limits still apply.
            let follows_previous = ra_state.prev_index >= 0
                && (ra_state.prev_index as usize)
                    .checked_add(1)
                    .is_some_and(|next| page_index == next);
            let window_pages = if ra_state.size != 0 && follows_previous {
                ReadaheadControl::get_next_ra_size(ra_state.size, max_pages)
            } else {
                16
            };
            core::cmp::min(max_pages, window_pages)
        } else {
            1
        };
        let end_page = core::cmp::min(last_file_page + 1, page_index.saturating_add(pages_to_read));

        let file_ctx = FillPagesFileCtx {
            file_size,
            fh,
            file_flags,
            lifetime,
            io_config,
        };
        let (total_read, truncate_eof, delayed_error) = self.fill_page_cache_range_with_open(
            &page_cache,
            page_index,
            end_page,
            page_index.saturating_add(1),
            &file_ctx,
            owner,
            creator,
        )?;
        drop(_invalidate);
        if let Some(error) = delayed_error {
            let demand_end = page_index.saturating_add(1);
            if !page_cache.is_range_ready(page_index, demand_end) {
                return Err(error.into());
            }
        }

        if let Some(eof) = truncate_eof {
            if matches!(
                self.cached_metadata_snapshot(),
                Some(md) if md.size.max(0) as usize == eof
            ) {
                self.truncate_page_cache(eof)?;
            }
        }

        if let Some((file, mut ra_state)) = state {
            ra_state.start = page_index;
            ra_state.size = end_page.saturating_sub(page_index);
            ra_state.async_size = ra_state.size.saturating_sub(1);
            ra_state.prev_index = end_page.saturating_sub(1) as i64;
            file.set_ra_state(ra_state)?;
        }

        Ok(total_read)
    }

    pub(super) fn update_cached_pages_after_write(
        &self,
        page_cache: &Arc<PageCache>,
        offset: usize,
        data: &[u8],
    ) -> Result<(), SystemError> {
        if data.is_empty() {
            return Ok(());
        }
        let end = offset
            .checked_add(data.len())
            .ok_or(SystemError::EOVERFLOW)?;

        let start_page_index = offset >> MMArch::PAGE_SHIFT;
        let end_page_index = (end - 1) >> MMArch::PAGE_SHIFT;
        for page_index in start_page_index..=end_page_index {
            let page_start = page_index << MMArch::PAGE_SHIFT;
            let page_end = page_start + MMArch::PAGE_SIZE;
            let write_start = core::cmp::max(offset, page_start);
            let write_end = core::cmp::min(end, page_end);
            let write_len = write_end.saturating_sub(write_start);
            if write_len == 0 {
                continue;
            }

            let src_offset = write_start - offset;
            let page_offset = write_start - page_start;
            let _ = page_cache.manager().update_ready_page(
                page_index,
                page_offset,
                &data[src_offset..src_offset + write_len],
            )?;
        }

        Ok(())
    }

    pub(super) fn prepare_cached_write_range(
        &self,
        page_cache: &Arc<PageCache>,
        offset: usize,
        len: usize,
    ) -> Result<(), SystemError> {
        let Some((start_page_index, end_page_index, _)) = Self::direct_io_page_range(offset, len)?
        else {
            return Ok(());
        };

        page_cache
            .manager()
            .wait_writeback_range(start_page_index, end_page_index)
    }

    pub(super) fn expire_attributes_after_daemon_write(&self) {
        self.cached_metadata_deadline_ticks
            .store(0, Ordering::Release);
    }

    pub(super) fn note_successful_write(
        &self,
        offset: usize,
        len: usize,
    ) -> Result<(), SystemError> {
        if len == 0 {
            return Ok(());
        }
        let end = offset.checked_add(len).ok_or(SystemError::EOVERFLOW)?;
        let mut metadata = self.cached_metadata.lock();
        if let Some(md) = metadata.as_mut() {
            if end > md.size.max(0) as usize {
                md.size = end as i64;
            }
            if self.conn().has_init_flag(FUSE_WRITEBACK_CACHE) {
                let now = PosixTimeSpec::now();
                md.mtime = now;
                md.ctime = now;
            }
        }
        // Every successful write is a mutation fence for READ replies issued
        // from an older metadata snapshot, even when it does not extend size.
        self.bump_attr_version();
        Ok(())
    }

    pub(super) fn invalidate_cached_pages_after_direct_write(
        &self,
        offset: usize,
        len: usize,
    ) -> Result<(), SystemError> {
        if len == 0 {
            return Ok(());
        }
        let Some(page_cache) = self.cached_page_cache() else {
            return Ok(());
        };
        let end = offset.checked_add(len).ok_or(SystemError::EOVERFLOW)?;
        let start_page_index = offset >> MMArch::PAGE_SHIFT;
        let end_page_index = (end - 1) >> MMArch::PAGE_SHIFT;
        let end_page_exclusive = end_page_index
            .checked_add(1)
            .ok_or(SystemError::EOVERFLOW)?;
        let _invalidate = page_cache.invalidate_write();
        page_cache.unmap_mapping_pages(start_page_index, Some(end_page_exclusive))?;
        let _ = page_cache
            .manager()
            .discard_clean_range(start_page_index, end_page_index)?;
        Ok(())
    }

    fn direct_io_page_range(
        offset: usize,
        len: usize,
    ) -> Result<Option<(usize, usize, usize)>, SystemError> {
        if len == 0 {
            return Ok(None);
        }
        let end = offset.checked_add(len).ok_or(SystemError::EOVERFLOW)?;
        let start_page_index = offset >> MMArch::PAGE_SHIFT;
        let end_page_index = (end - 1) >> MMArch::PAGE_SHIFT;
        let end_page_exclusive = end_page_index
            .checked_add(1)
            .ok_or(SystemError::EOVERFLOW)?;
        Ok(Some((start_page_index, end_page_index, end_page_exclusive)))
    }

    pub(super) fn prepare_direct_io_range(
        &self,
        offset: usize,
        len: usize,
        data: &FuseOpenPrivateData,
        discard_clean: bool,
        _guard: &RwSemWriteGuard<'_, ()>,
    ) -> Result<(), SystemError> {
        let Some((start_page_index, end_page_index, end_page_exclusive)) =
            Self::direct_io_page_range(offset, len)?
        else {
            return Ok(());
        };
        let Some(page_cache) = self.cached_page_cache() else {
            return Ok(());
        };

        page_cache.manager().sync_range_with_stable_size(
            start_page_index,
            end_page_index,
            self.stable_writeback_size()?,
        )?;
        self.check_and_advance_open_wb_error(data)?;

        if discard_clean {
            let _invalidate = page_cache.invalidate_write();
            page_cache.unmap_mapping_pages(start_page_index, Some(end_page_exclusive))?;
            let _ = page_cache
                .manager()
                .discard_clean_range(start_page_index, end_page_index)?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod readahead_tests {
    use super::*;

    fn state(start: usize, size: usize, async_size: usize) -> FileReadaheadState {
        FileReadaheadState {
            start,
            size,
            async_size,
            ra_pages: 128,
            prev_index: -1,
        }
    }

    #[test]
    fn initial_miss_builds_one_clipped_window() {
        let mut ra = FileReadaheadState::new();
        let plan = plan_fuse_readahead(&mut ra, 0, 1, false, 3, 128);
        assert_eq!(plan.event, FuseReadaheadEvent::SyncMissAtExpected);
        assert_eq!(plan.fill, Some((0, 3)));
        assert_eq!((ra.start, ra.size, ra.async_size), (0, 3, 2));
    }

    #[test]
    fn ordinary_hits_do_not_slide_or_fill_the_window() {
        let original = state(4, 16, 16);
        let mut ra = original.clone();
        let plan = plan_fuse_readahead(&mut ra, 2, 3, true, 1024, 128);
        assert_eq!(plan.event, FuseReadaheadEvent::OrdinaryHit);
        assert_eq!(plan.fill, None);
        assert_eq!((ra.start, ra.size, ra.async_size), (4, 16, 16));
    }

    #[test]
    fn async_boundary_advances_to_a_non_overlapping_window() {
        let mut ra = state(0, 4, 3);
        let plan = plan_fuse_readahead(&mut ra, 1, 2, true, 1024, 128);
        assert_eq!(plan.event, FuseReadaheadEvent::AsyncBoundary);
        assert_eq!(plan.fill, Some((4, 20)));
        assert_eq!((ra.start, ra.size, ra.async_size), (4, 16, 16));
    }

    #[test]
    fn random_access_after_async_boundary_does_not_advance_window() {
        let mut hit = state(0, 128, 64);
        let hit_plan = plan_fuse_readahead(&mut hit, 100, 101, true, 1024, 128);
        assert_eq!(hit_plan.event, FuseReadaheadEvent::OrdinaryHit);
        assert_eq!(hit_plan.fill, None);

        let mut miss = state(0, 128, 64);
        let miss_plan = plan_fuse_readahead(&mut miss, 100, 101, false, 1024, 128);
        assert_eq!(miss_plan.event, FuseReadaheadEvent::RandomMiss);
        assert_eq!(miss_plan.fill, Some((100, 101)));
    }

    #[test]
    fn multi_page_read_that_contains_boundary_advances_once() {
        let mut ra = state(0, 128, 64);
        let plan = plan_fuse_readahead(&mut ra, 60, 68, true, 1024, 128);
        assert_eq!(plan.event, FuseReadaheadEvent::AsyncBoundary);
        assert_eq!(plan.fill, Some((128, 256)));
    }

    #[test]
    fn random_miss_repairs_only_demand_without_polluting_window() {
        let mut ra = state(4, 16, 16);
        let plan = plan_fuse_readahead(&mut ra, 200, 202, false, 1024, 128);
        assert_eq!(plan.event, FuseReadaheadEvent::RandomMiss);
        assert_eq!(plan.fill, Some((200, 202)));
        assert_eq!((ra.start, ra.size, ra.async_size), (4, 16, 16));
    }

    #[test]
    fn second_adjacent_miss_after_random_access_restarts_a_window() {
        let mut ra = state(4, 16, 16);
        let first = plan_fuse_readahead(&mut ra, 200, 201, false, 1024, 128);
        assert_eq!(first.event, FuseReadaheadEvent::RandomMiss);
        let second = plan_fuse_readahead(&mut ra, 201, 202, false, 1024, 128);
        assert_eq!(second.event, FuseReadaheadEvent::SyncMissAtExpected);
        assert_eq!(second.fill, Some((201, 205)));
        assert_eq!((ra.start, ra.size, ra.async_size), (201, 4, 3));
    }

    #[test]
    fn same_page_retry_after_random_miss_stays_random() {
        let mut ra = state(4, 16, 16);
        let first = plan_fuse_readahead(&mut ra, 200, 201, false, 1024, 128);
        assert_eq!(first.event, FuseReadaheadEvent::RandomMiss);
        let retry = plan_fuse_readahead(&mut ra, 200, 201, false, 1024, 128);
        assert_eq!(retry.event, FuseReadaheadEvent::RandomMiss);
        assert_eq!(retry.fill, Some((200, 201)));
        assert_eq!((ra.start, ra.size, ra.async_size), (4, 16, 16));
    }

    #[test]
    fn reverse_adjacent_miss_after_random_access_stays_random() {
        let mut ra = state(4, 16, 16);
        let first = plan_fuse_readahead(&mut ra, 200, 201, false, 1024, 128);
        assert_eq!(first.event, FuseReadaheadEvent::RandomMiss);
        let reverse = plan_fuse_readahead(&mut ra, 199, 200, false, 1024, 128);
        assert_eq!(reverse.event, FuseReadaheadEvent::RandomMiss);
        assert_eq!(reverse.fill, Some((199, 200)));
        assert_eq!((ra.start, ra.size, ra.async_size), (4, 16, 16));
    }

    #[test]
    fn max_read_page_limit_only_counts_complete_dma_pages() {
        assert_eq!(max_pages_for_read(0), 0);
        assert_eq!(max_pages_for_read(MMArch::PAGE_SIZE - 1), 0);
        assert_eq!(max_pages_for_read(MMArch::PAGE_SIZE), 1);
        assert_eq!(max_pages_for_read(MMArch::PAGE_SIZE + 1), 1);
        assert_eq!(max_pages_for_read(2 * MMArch::PAGE_SIZE), 2);
        assert!(
            max_pages_for_read(2 * MMArch::PAGE_SIZE - 1) * MMArch::PAGE_SIZE
                <= 2 * MMArch::PAGE_SIZE - 1
        );
    }

    #[test]
    fn synchronous_foreground_error_is_deferred_after_ready_prefix() {
        assert!(!should_defer_foreground_read_error(false, 0));
        assert!(should_defer_foreground_read_error(false, 1));
        assert!(should_defer_foreground_read_error(false, 17));
    }

    #[test]
    fn asynchronous_read_error_is_never_converted_to_partial_success() {
        assert!(!should_defer_foreground_read_error(true, 0));
        assert!(!should_defer_foreground_read_error(true, 1));
    }

    #[test]
    fn saturated_sequential_reads_extend_only_at_window_boundaries() {
        let mut ra = state(0, 128, 128);
        let mut fills = Vec::new();
        for page in 0..256 {
            let plan = plan_fuse_readahead(&mut ra, page, page + 1, true, 4096, 128);
            if let Some(fill) = plan.fill {
                fills.push(fill);
            }
        }
        assert_eq!(fills, [(128, 256)]);
    }

    #[test]
    fn eof_and_usize_boundaries_do_not_overflow() {
        let start = usize::MAX - 2;
        let mut ra = FileReadaheadState::new();
        let plan = plan_fuse_readahead(&mut ra, start, usize::MAX, false, usize::MAX, usize::MAX);
        assert_eq!(plan.fill, Some((start, usize::MAX)));
        assert_eq!(ra.size, 2);
    }
}
