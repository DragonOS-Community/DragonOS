//! Shared superblock active references and the single final shutdown path.
//! An fs_context owns a root before it owns a mount entry (Linux s_active).

use alloc::sync::Arc;
use system_error::SystemError;

use super::{FileSystem, MountFlags, SuperBlockState, UserNamespace};
use crate::exception::workqueue::{schedule_embedded, EmbeddedWork, WorkLink};
use crate::filesystem::vfs::WritebackError;

/// A root held by a creation context participates in SB lifetime without
/// making an existing mount busy. Mounts and contexts use the same pin count.
#[derive(Debug)]
pub(crate) struct SuperBlockActiveGuard {
    fs: Arc<dyn FileSystem>,
    state: Arc<SuperBlockState>,
}

impl SuperBlockActiveGuard {
    pub(crate) fn filesystem(&self) -> Arc<dyn FileSystem> {
        self.fs.clone()
    }

    pub(crate) fn acquire_shared(
        fs: &Arc<dyn FileSystem>,
        flags: MountFlags,
        owner: &Arc<UserNamespace>,
    ) -> Result<Option<Self>, SystemError> {
        let Some(state) = fs.shared_mount_superblock_state(flags) else {
            return Ok(None);
        };
        if !Arc::ptr_eq(state.owner_user_ns(), fs.mount_context_user_ns(owner)) {
            return Err(SystemError::EBUSY);
        }
        if !state.try_add_external_pin() {
            return Err(SystemError::ESTALE);
        }
        let guard = Self {
            fs: fs.clone(),
            state,
        };
        if let Some(domain) = fs.page_cache_writeback_domain() {
            domain.bind(fs, &guard.state)?;
        }
        Ok(Some(guard))
    }
}

#[cfg(feature = "mm_selftest")]
pub(super) fn check_last_context_drop() -> Result<(), SystemError> {
    let state = Arc::new(SuperBlockState::new(MountFlags::empty()));
    if !state.try_add_external_pin() {
        return Err(SystemError::EIO);
    }
    let context = SuperBlockActiveGuard {
        fs: crate::filesystem::ramfs::RamFS::new(),
        state: state.clone(),
    };
    state
        .deny_shutdown_heap
        .store(true, core::sync::atomic::Ordering::Relaxed);
    let _deny = crate::mm::oom::denial::Scope::enter(true);
    drop(context);
    state.wait_for_shutdown_if_started();
    if state.lifecycle.lock_irqsave().state != super::SuperBlockLifecycleState::Dead {
        return Err(SystemError::EIO);
    }
    Ok(())
}

impl Drop for SuperBlockActiveGuard {
    fn drop(&mut self) {
        if self.state.remove_external_pin() {
            self.state
                .queue_shutdown(ShutdownOwner::Context(self.fs.clone()));
        }
    }
}

/// Hold exactly the object that won the last-reference transition. A
/// mount must survive its callback even when no other mount pins remain.
#[derive(Debug)]
pub(super) enum ShutdownOwner {
    Mount(Arc<super::MountFS>),
    Context(Arc<dyn FileSystem>),
}

impl SuperBlockState {
    pub(super) fn queue_shutdown(self: &Arc<Self>, owner: ShutdownOwner) {
        // Only the Active -> Dying winner can enqueue this superblock.
        let mut lifecycle = self.lifecycle.lock_irqsave();
        debug_assert!(lifecycle.shutdown_owner.is_none());
        lifecycle.shutdown_owner = Some(owner);
        drop(lifecycle);
        schedule_embedded(self.clone());
    }
}

impl EmbeddedWork for SuperBlockState {
    fn link(&self) -> &WorkLink {
        &self.shutdown_work
    }

    fn execute(self: Arc<Self>) {
        let owner = self
            .lifecycle
            .lock_irqsave()
            .shutdown_owner
            .take()
            .expect("shutdown work must retain its owner");
        let fs = match &owner {
            ShutdownOwner::Mount(mount) => &mount.inner_filesystem,
            ShutdownOwner::Context(fs) => fs,
        };
        #[cfg(feature = "mm_selftest")]
        let _deny = crate::mm::oom::denial::Scope::enter(
            self.deny_shutdown_heap
                .load(core::sync::atomic::Ordering::Relaxed),
        );
        finish_shutdown(fs, &self);
    }
}

pub(super) fn finish_shutdown(fs: &Arc<dyn FileSystem>, sb_state: &Arc<SuperBlockState>) {
    let _umount_guard = sb_state.umount_write();
    fs.close_external_inode_admission();
    if let Err(err) = sync_filesystem_locked(fs, sb_state) {
        log::warn!("final superblock sync failed during umount: {:?}", err);
    }
    if let Err(err) = record_sync_error(sb_state, fs.quiesce_page_cache_producers()) {
        log::warn!("final page-cache producer quiesce failed: {:?}", err);
    }
    if let Some(domain) = fs.page_cache_writeback_domain() {
        domain.close_background_admission();
        if let Err(err) = domain.wait_drained() {
            log::warn!("final page-cache I/O drain failed: {:?}", err);
            sb_state.record_wb_error(err);
        }
        for cache in domain.begin_sync_pass(true) {
            if let Err(err) = cache.retire_for_domain() {
                log::warn!("final page-cache retirement failed: {:?}", err);
                sb_state.record_wb_error(err);
            }
        }
    }
    if let Err(err) = fs.shrink_inode_cache_for_shutdown() {
        log::warn!("final inode cache shrink failed: {:?}", err);
        sb_state.record_wb_error(err);
    }
    if let Err(err) = fs.quiesce_async_inode_work() {
        log::warn!("final asynchronous inode quiesce failed: {:?}", err);
        sb_state.record_wb_error(err);
    }
    let epoch = fs.seal_eviction_queue();
    if let Err(err) = record_sync_error(sb_state, fs.drain_evictions_through(epoch)) {
        log::warn!("final superblock eviction drain failed: {:?}", err);
    }
    sb_state.drain_fsnotify_objects_for_unmount();
    fs.on_umount();
    sb_state.finish_shutdown();
}

pub(super) fn sync_inodes(
    fs: &Arc<dyn FileSystem>,
    sb_state: &SuperBlockState,
) -> Result<(), SystemError> {
    let Some(domain) = fs.page_cache_writeback_domain() else {
        return Ok(());
    };
    let mut last_err = Ok(());
    let mut members = domain
        .begin_sync_pass(sb_state.shutdown_started())
        .filter_map(|cache| cache.start_sync_for_domain().transpose());
    // Keep the same cross-mapping submission window without allocating a
    // vector at the last unmount. Finish each window before starting another.
    let mut pending = [const { None }; crate::filesystem::page_cache::DOMAIN_WRITEBACK_WINDOW];
    loop {
        let mut count = 0;
        for (slot, started) in pending.iter_mut().zip(&mut members) {
            count += 1;
            match started {
                Ok(writeback) => *slot = Some(writeback),
                Err(error) => {
                    sb_state.record_wb_error(error.clone());
                    last_err = Err(error);
                }
            }
        }
        if count == 0 {
            break;
        }
        fs.with_sync_writeback(&mut || {
            for writeback in pending[..count].iter_mut().filter_map(Option::take) {
                if let Err(error) = writeback.finish() {
                    log::warn!("sync_inodes_of_mount: page cache sync failed: {:?}", error);
                    last_err = Err(error);
                }
            }
            Ok(())
        })?;
    }
    last_err
}

/// The caller holds umount_lock. MountFS's blockdev-sync hook is currently a
/// no-op; data and metadata submission remain owned by the filesystem domain.
pub(super) fn sync_filesystem_locked(
    fs: &Arc<dyn FileSystem>,
    state: &SuperBlockState,
) -> Result<(), SystemError> {
    if state.flags().contains(MountFlags::RDONLY) {
        return Ok(());
    }
    let mut last_err = sync_inodes(fs, state);
    sync_fs(fs, state, false)?;
    if let Err(error) = sync_inodes(fs, state) {
        last_err = Err(error);
    }
    sync_fs(fs, state, true)?;
    last_err
}

pub(super) fn sync_fs(
    fs: &Arc<dyn FileSystem>,
    state: &SuperBlockState,
    wait: bool,
) -> Result<(), SystemError> {
    record_sync_error(state, fs.sync_fs(wait))
}

pub(super) fn record_sync_error(
    state: &SuperBlockState,
    result: Result<(), WritebackError>,
) -> Result<(), SystemError> {
    match result {
        Ok(()) => Ok(()),
        Err(WritebackError::SuperblockReported(error)) => Err(error),
        Err(WritebackError::Unreported(error)) => {
            state.record_wb_error(error.clone());
            Err(error)
        }
    }
}
