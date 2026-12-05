use alloc::{sync::Arc, vec::Vec};
use core::{mem::size_of, sync::atomic::Ordering};

use system_error::SystemError;

use crate::{
    arch::MMArch,
    exception::workqueue::{schedule_work, Work},
    filesystem::epoll::{event_poll::EventPoll, EPollEventType},
    mm::MemoryManagementArch,
    process::ProcessManager,
};

use super::super::protocol::{
    fuse_pack_struct, fuse_read_struct, FuseAttrOut, FuseEntryOut, FuseForgetIn, FuseGetxattrIn,
    FuseGetxattrOut, FuseInHeader, FuseInitIn, FuseInitOut, FuseInterruptIn, FuseOpenOut,
    FuseOutHeader, FuseReadIn, FuseStatfsOut, FuseWriteOut, FUSE_ACCESS, FUSE_CREATE, FUSE_DESTROY,
    FUSE_FALLOCATE, FUSE_FLUSH, FUSE_FORGET, FUSE_FSYNC, FUSE_FSYNCDIR, FUSE_GETATTR,
    FUSE_GETXATTR, FUSE_INIT, FUSE_INTERRUPT, FUSE_KERNEL_MINOR_VERSION, FUSE_KERNEL_VERSION,
    FUSE_LINK, FUSE_LISTXATTR, FUSE_LOOKUP, FUSE_MKDIR, FUSE_MKNOD, FUSE_OPEN, FUSE_OPENDIR,
    FUSE_READ, FUSE_READDIR, FUSE_READDIRPLUS, FUSE_READLINK, FUSE_RELEASE, FUSE_RELEASEDIR,
    FUSE_REMOVEMAPPING, FUSE_REMOVEXATTR, FUSE_RENAME, FUSE_RENAME2, FUSE_RMDIR, FUSE_SETATTR,
    FUSE_SETUPMAPPING, FUSE_SETXATTR, FUSE_STATFS, FUSE_SYMLINK, FUSE_UNLINK, FUSE_WRITE,
};
use super::{
    stats, trace, FuseCompletionKind, FuseConn, FusePendingResult, FusePendingState,
    FuseReplyCapacity, FuseReplyCapacitySource, FuseReplyContract, FuseRequest, FuseRequestCred,
    FuseRequestTransport, FuseWaitMode,
};
use crate::filesystem::fuse::reply::FuseReply;
use crate::filesystem::{
    fuse::reply::FuseReadPagesReply,
    page_cache::{PageCacheDomainIoPermit, PageCacheReadDmaReservation},
};

/// How the reply for a request being built should be delivered back.
///
/// This folds the former separate `no_reply` flag and optional page-cache DMA
/// destination into a single value so the two can never disagree: a
/// [`FuseReplyRouting::ReadPages`] request is always a reply-bearing
/// `FUSE_READ`, validated in [`FuseConn::build_request`].
pub(super) enum FuseReplyRouting {
    /// Deliver the reply into the connection's reply buffer.
    Normal,
    /// No reply is expected (e.g. `FUSE_FORGET`).
    NoReply,
    /// DMA the `FUSE_READ` reply directly into the reserved page-cache pages.
    ReadPages(Arc<PageCacheReadDmaReservation>),
}

pub(crate) enum FuseDaxRequestOutcome {
    Success,
    NeverSubmitted(SystemError),
    DaemonError(SystemError),
    OutcomeUnknown(SystemError),
    Disconnected(SystemError),
}

/// Bundled context for a background read-pages request.
pub(crate) struct BackgroundReadPagesCtx {
    pub wait_after_publish: bool,
    pub destination: Arc<PageCacheReadDmaReservation>,
    pub node: alloc::sync::Weak<super::super::inode::FuseNode>,
    pub start_page: usize,
    pub requested: usize,
    pub observed_size: usize,
    pub observed_attr_version: u64,
    pub open_pin: super::super::private_data::FuseOpenLifetimePin,
    pub domain_io: Option<PageCacheDomainIoPermit>,
}

impl FuseConn {
    #[cfg(test)]
    pub(crate) fn install_pending_for_test(
        &self,
        unique: u64,
        opcode: u32,
    ) -> Arc<FusePendingState> {
        let pending = Arc::new(FusePendingState::new(unique, opcode));
        self.lock_inner().processing.insert(unique, pending.clone());
        pending
    }

    pub(crate) fn mark_pending_outcome_unknown(&self, unique: u64) {
        if let Some(pending) = self.lock_inner().processing.get(&unique).cloned() {
            pending.mark_outcome_unknown();
        }
    }

    pub(crate) fn complete_pending_never_submitted(
        &self,
        unique: u64,
        error: SystemError,
    ) -> Result<(), SystemError> {
        let pending = self
            .lock_inner()
            .processing
            .remove(&unique)
            .ok_or(SystemError::ENOENT)?;
        let reply_error = error.to_posix_errno();
        if pending.complete_never_submitted(error) {
            stats::on_fuse_reply_complete(pending.opcode, reply_error, 0);
            trace::trace_fuse_reply_complete(unique, pending.opcode, reply_error, 0);
        }
        Ok(())
    }

    pub(crate) fn request_dax_mapping(
        self: &Arc<Self>,
        opcode: u32,
        nodeid: u64,
        payload: &[u8],
    ) -> FuseDaxRequestOutcome {
        let cred = ProcessManager::current_cred();
        if !self.allow_current_process(&cred) {
            return FuseDaxRequestOutcome::NeverSubmitted(SystemError::EACCES);
        }
        if let Err(error) = self.wait_initialized() {
            return FuseDaxRequestOutcome::NeverSubmitted(error);
        }
        // Abort cannot wait synchronously for the caller's own DAX admission.
        // Prepare its owner before publishing a request which may need cleanup.
        let abort_work = match self.prepare_dax_abort() {
            Ok(work) => work,
            Err(error) => return FuseDaxRequestOutcome::NeverSubmitted(error),
        };
        let pending = match self.enqueue_request(opcode, nodeid, payload) {
            Ok(pending) => pending,
            Err(error) => return FuseDaxRequestOutcome::NeverSubmitted(error),
        };
        let (result, kind) = match pending.wait_result_with_kind_uninterruptible() {
            Ok(result) => result,
            Err(_) => {
                // The DAX caller still owns an admission guard. Synchronous
                // abort would wait for that same guard and self-deadlock, so
                // defer connection teardown until this stack has unwound.
                schedule_work(abort_work);
                return FuseDaxRequestOutcome::Disconnected(SystemError::ENOTCONN);
            }
        };
        match (result, kind) {
            (Ok(FusePendingResult::Reply(_)), FuseCompletionKind::Success) => {
                FuseDaxRequestOutcome::Success
            }
            (Err(error), FuseCompletionKind::DaemonError) => {
                FuseDaxRequestOutcome::DaemonError(error)
            }
            (Err(error), FuseCompletionKind::NeverSubmitted) => {
                FuseDaxRequestOutcome::NeverSubmitted(error)
            }
            (Err(error), FuseCompletionKind::Disconnected) => {
                FuseDaxRequestOutcome::Disconnected(error)
            }
            (Err(error), FuseCompletionKind::OutcomeUnknown) => {
                FuseDaxRequestOutcome::OutcomeUnknown(error)
            }
            _ => FuseDaxRequestOutcome::OutcomeUnknown(SystemError::EIO),
        }
    }

    fn prepare_dax_abort(self: &Arc<Self>) -> Result<Arc<Work>, SystemError> {
        let conn = self.clone();
        Work::try_new(move || conn.abort())
    }

    fn is_high_priority_opcode(opcode: u32) -> bool {
        matches!(opcode, FUSE_FORGET | FUSE_INTERRUPT)
    }

    fn alloc_unique(&self) -> u64 {
        self.next_unique.fetch_add(2, Ordering::Relaxed)
    }
    /// Queue a FORGET message (no reply expected).
    pub fn queue_forget(&self, nodeid: u64, nlookup: u64) -> Result<(), SystemError> {
        if nodeid == 0 || nlookup == 0 {
            return Ok(());
        }
        let can_send = {
            let g = self.lock_inner();
            g.connected && g.mounted && g.initialized
        };
        if !can_send {
            return Ok(());
        }
        let inarg = FuseForgetIn { nlookup };
        self.enqueue_noreply(FUSE_FORGET, nodeid, fuse_pack_struct(&inarg))
    }

    pub(super) fn queue_interrupt(&self, unique: u64) -> Result<(), SystemError> {
        if unique == 0 {
            return Ok(());
        }
        let can_send = {
            let g = self.lock_inner();
            g.connected
                && g.mounted
                && g.initialized
                && !g.no_interrupt
                && g.processing.get(&unique).is_some_and(|pending| {
                    pending.delivery.load(Ordering::Acquire)
                        == (FusePendingState::SENT | FusePendingState::INTERRUPTED)
                })
        };
        if !can_send {
            return Ok(());
        }
        let inarg = FuseInterruptIn { unique };
        let req = self.build_request(
            unique | Self::FUSE_INT_REQ_BIT,
            FUSE_INTERRUPT,
            0,
            fuse_pack_struct(&inarg),
            FuseRequestCred::nocreds(),
            FuseReplyRouting::Normal,
        )?;
        self.push_request(req, None, unique | Self::FUSE_INT_REQ_BIT)
    }
    pub fn enqueue_init(&self) -> Result<(), SystemError> {
        let flags = self.lock_inner().init_flags;
        let init_in = FuseInitIn {
            major: FUSE_KERNEL_VERSION,
            minor: FUSE_KERNEL_MINOR_VERSION,
            max_readahead: Self::DEFAULT_MAX_READAHEAD as u32,
            flags: flags as u32,
            flags2: (flags >> 32) as u32,
            unused: [0; 11],
        };
        self.enqueue_request(FUSE_INIT, 0, fuse_pack_struct(&init_in))
            .map(|_| ())
    }

    pub fn request(
        &self,
        opcode: u32,
        nodeid: u64,
        payload: &[u8],
    ) -> Result<FuseReply, SystemError> {
        self.request_with_guard(opcode, nodeid, payload, |_| Ok(()))
    }

    pub(in crate::filesystem::fuse) fn request_with_guard<G>(
        &self,
        opcode: u32,
        nodeid: u64,
        payload: &[u8],
        acquire: impl FnOnce(u64) -> Result<G, SystemError>,
    ) -> Result<FuseReply, SystemError> {
        let _guard = if opcode != FUSE_INIT {
            self.check_allow_current_process()?;
            Some(acquire(self.wait_initialized()?)?)
        } else {
            None
        };
        let pending = self.enqueue_request(opcode, nodeid, payload)?;
        self.wait_request_complete(opcode, pending)
    }

    pub fn request_nocreds(
        &self,
        opcode: u32,
        nodeid: u64,
        payload: &[u8],
    ) -> Result<FuseReply, SystemError> {
        if opcode != FUSE_INIT {
            self.wait_initialized()?;
        }
        let pending =
            self.enqueue_request_with_cred(opcode, nodeid, payload, FuseRequestCred::nocreds())?;
        self.wait_request_complete(opcode, pending)
    }

    /// Writeback owns dirty data until the daemon publishes a terminal result.
    pub(crate) fn request_forced_writeback(
        &self,
        nodeid: u64,
        payload: &[u8],
        req_cred: FuseRequestCred,
    ) -> Result<FuseReply, SystemError> {
        self.wait_initialized()?;
        let pending = self.enqueue_request_with_cred(FUSE_WRITE, nodeid, payload, req_cred)?;
        match self.wait_request_result(&pending, true)? {
            FusePendingResult::Reply(reply) => Ok(reply),
            FusePendingResult::ReadPagesDirect { .. } => Err(SystemError::EIO),
        }
    }

    /// Enqueue a cache READ without waiting so one caller can build a bounded
    /// pipeline. `Ok(None)` means a purely speculative request was suppressed
    /// by the negotiated congestion threshold.
    pub(crate) fn enqueue_background_read_pages(
        &self,
        nodeid: u64,
        payload: &[u8],
        req_cred: FuseRequestCred,
        speculative: bool,
        ctx: BackgroundReadPagesCtx,
    ) -> Result<Option<Arc<FusePendingState>>, SystemError> {
        self.enqueue_read_pages(nodeid, payload, req_cred, Some(speculative), ctx)
    }

    /// Submit one cache READ without background credit.  This is the FUSE
    /// `ASYNC_READ=0` transport: callers must wait for this request before
    /// submitting the next chunk, while retaining the same DMA completion and
    /// page-cache publication path as asynchronous READs.
    pub(crate) fn enqueue_synchronous_read_pages(
        &self,
        nodeid: u64,
        payload: &[u8],
        req_cred: FuseRequestCred,
        ctx: BackgroundReadPagesCtx,
    ) -> Result<Arc<FusePendingState>, SystemError> {
        self.enqueue_read_pages(nodeid, payload, req_cred, None, ctx)?
            .ok_or(SystemError::EIO)
    }

    fn enqueue_read_pages(
        &self,
        nodeid: u64,
        payload: &[u8],
        req_cred: FuseRequestCred,
        background_speculative: Option<bool>,
        ctx: BackgroundReadPagesCtx,
    ) -> Result<Option<Arc<FusePendingState>>, SystemError> {
        self.wait_initialized()?;
        let credit = match background_speculative {
            Some(speculative) => {
                let Some(credit) = self.acquire_background_credit(speculative)? else {
                    return Ok(None);
                };
                Some(credit)
            }
            None => None,
        };
        let unique = self.alloc_unique();
        let pending = Arc::try_new(FusePendingState::new_with_credit(
            unique,
            FUSE_READ,
            credit,
            Some(super::FuseReadCompletion {
                target: ctx.destination.clone(),
                node: ctx.node,
                start_page: ctx.start_page,
                requested: ctx.requested,
                observed_size: ctx.observed_size,
                observed_attr_version: ctx.observed_attr_version,
                open_pin: crate::libs::spinlock::SpinLock::new(Some(ctx.open_pin)),
                domain_io: crate::libs::spinlock::SpinLock::new(ctx.domain_io),
            }),
        ))
        .map_err(|_| SystemError::ENOMEM)?;
        let req = self.build_request(
            unique,
            FUSE_READ,
            nodeid,
            payload,
            req_cred,
            FuseReplyRouting::ReadPages(ctx.destination),
        )?;
        self.push_request_with_wait_hint(
            req,
            Some(pending.clone()),
            unique,
            ctx.wait_after_publish,
        )?;
        Ok(Some(pending))
    }

    pub(crate) fn wait_background_read_pages(
        &self,
        pending: &Arc<FusePendingState>,
    ) -> Result<FuseReadPagesReply, SystemError> {
        self.wait_request_result(pending, false)
            .map(|result| match result {
                FusePendingResult::Reply(reply) => FuseReadPagesReply::Contiguous(reply),
                FusePendingResult::ReadPagesDirect { bytes } => {
                    FuseReadPagesReply::Direct { bytes }
                }
            })
    }

    pub fn request_nocreds_background(
        self: &Arc<Self>,
        opcode: u32,
        nodeid: u64,
        payload: &[u8],
    ) -> Result<(), SystemError> {
        if opcode != FUSE_INIT {
            self.wait_initialized()?;
        }
        let (req, pending) =
            self.prepare_request(opcode, nodeid, payload, FuseRequestCred::nocreds())?;
        let unique = pending.unique();
        let published_pending = pending.clone();
        let conn = self.clone();
        let work = Work::try_new(move || {
            if let Err(err) = conn.wait_request_complete(opcode, pending.clone()) {
                if matches!(err, SystemError::ENOTCONN | SystemError::ENOENT) {
                    log::debug!(
                        "fuse: background request aborted opcode={} nodeid={} err={:?}",
                        opcode,
                        nodeid,
                        err
                    );
                } else {
                    log::warn!(
                        "fuse: background request failed opcode={} nodeid={} err={:?}",
                        opcode,
                        nodeid,
                        err
                    );
                }
            }
        })?;
        self.push_request(req, Some(published_pending), unique)?;
        schedule_work(work);
        Ok(())
    }

    fn wait_request_complete(
        &self,
        opcode: u32,
        pending: Arc<FusePendingState>,
    ) -> Result<FuseReply, SystemError> {
        let forced = matches!(opcode, FUSE_FLUSH | FUSE_RELEASE | FUSE_RELEASEDIR);
        match self.wait_request_result(&pending, forced)? {
            FusePendingResult::Reply(reply) => Ok(reply),
            FusePendingResult::ReadPagesDirect { .. } => Err(SystemError::EIO),
        }
    }

    /// Linux request_wait_answer(): interruption requests cancellation; only
    /// the original request's terminal result establishes its actual outcome.
    pub(super) fn wait_request_result(
        &self,
        pending: &Arc<FusePendingState>,
        forced: bool,
    ) -> Result<FusePendingResult, SystemError> {
        let no_interrupt = self.lock_inner().no_interrupt;
        if !no_interrupt {
            match pending.wait_terminal(FuseWaitMode::Interruptible) {
                Ok((result, _)) => return result,
                Err(SystemError::EINTR | SystemError::ERESTARTSYS) => {}
                Err(error) => return Err(error),
            }
            if pending.mark_interrupted() {
                let _ = self.queue_interrupt(pending.unique());
            }
        }
        if !forced {
            match pending.wait_terminal(FuseWaitMode::Killable) {
                Ok((result, _)) => return result,
                Err(SystemError::EINTR | SystemError::ERESTARTSYS) => {}
                Err(error) => return Err(error),
            }
            self.cancel_queued_request(pending);
        }
        pending.wait_terminal(FuseWaitMode::Uninterruptible)?.0
    }

    /// Called only after successful userspace delivery or virtqueue submission.
    /// Never hold conn.inner while queuing the matching interrupt.
    pub(crate) fn mark_request_sent(&self, unique: u64) {
        let pending = self.lock_inner().processing.get(&unique).cloned();
        if pending.is_some_and(|pending| pending.mark_sent()) {
            let _ = self.queue_interrupt(unique);
        }
    }

    fn cancel_queued_request(&self, expected: &Arc<FusePendingState>) {
        let retired = {
            let mut inner = self.lock_inner();
            if !inner
                .processing
                .get(&expected.unique())
                .is_some_and(|pending| Arc::ptr_eq(pending, expected))
            {
                return;
            }
            let Some(position) = inner
                .pending
                .iter()
                .position(|req| req.unique == expected.unique())
            else {
                // Dequeue transfers ownership to the transport, including
                // virtiofs QueueFull retries before descriptor submission.
                // Like Linux FR_PENDING, connection-side cancellation ends
                // here; only the transport may retire the request.
                return;
            };
            let request = inner.pending.remove(position).unwrap();
            let pending = inner.processing.remove(&expected.unique()).unwrap();
            (request, pending)
        };
        // Retire data/DMA pins and accounting outside the connection lock.
        let (request, pending) = retired;
        if pending.complete_never_submitted(SystemError::EINTR) {
            stats::on_fuse_reply_complete(pending.opcode, SystemError::EINTR.to_posix_errno(), 0);
            trace::trace_fuse_reply_complete(
                pending.unique(),
                pending.opcode,
                SystemError::EINTR.to_posix_errno(),
                0,
            );
        }
        drop(request);
    }

    fn enqueue_noreply(&self, opcode: u32, nodeid: u64, payload: &[u8]) -> Result<(), SystemError> {
        debug_assert_eq!(opcode, FUSE_FORGET);
        let unique = self.alloc_unique();
        let req = self.build_request(
            unique,
            opcode,
            nodeid,
            payload,
            FuseRequestCred {
                uid: 0,
                gid: 0,
                pid: 0,
            },
            FuseReplyRouting::NoReply,
        )?;
        self.push_request(req, None, unique)?;
        Ok(())
    }

    fn enqueue_request(
        &self,
        opcode: u32,
        nodeid: u64,
        payload: &[u8],
    ) -> Result<Arc<FusePendingState>, SystemError> {
        let cred = ProcessManager::current_cred();
        if !self.allow_current_process(&cred) {
            return Err(SystemError::EACCES);
        }
        self.enqueue_request_with_cred(opcode, nodeid, payload, FuseRequestCred::from_current())
    }

    pub(super) fn enqueue_request_with_cred(
        &self,
        opcode: u32,
        nodeid: u64,
        payload: &[u8],
        req_cred: FuseRequestCred,
    ) -> Result<Arc<FusePendingState>, SystemError> {
        let (req, pending_state) = self.prepare_request(opcode, nodeid, payload, req_cred)?;
        self.push_request(req, Some(pending_state.clone()), pending_state.unique())?;
        Ok(pending_state)
    }

    /// Prepare the complete local owners before any daemon can observe them.
    fn prepare_request(
        &self,
        opcode: u32,
        nodeid: u64,
        payload: &[u8],
        req_cred: FuseRequestCred,
    ) -> Result<(Arc<FuseRequest>, Arc<FusePendingState>), SystemError> {
        let unique = self.alloc_unique();
        let pending_state =
            Arc::try_new(FusePendingState::new(unique, opcode)).map_err(|_| SystemError::ENOMEM)?;
        let req = self.build_request(
            unique,
            opcode,
            nodeid,
            payload,
            req_cred,
            FuseReplyRouting::Normal,
        )?;
        Ok((req, pending_state))
    }

    fn reply_capacity(
        &self,
        opcode: u32,
        payload: &[u8],
    ) -> Result<Option<FuseReplyCapacity>, SystemError> {
        let minor = self.reply_layout_minor.load(Ordering::Acquire);
        let header = size_of::<FuseOutHeader>();
        let exact = |payload_len: usize,
                     normalized_payload_len: usize|
         -> Result<Option<FuseReplyCapacity>, SystemError> {
            let bytes = header
                .checked_add(payload_len)
                .ok_or(SystemError::EOVERFLOW)?;
            if self.backend_reply_limit.is_some_and(|limit| bytes > limit) {
                return Err(SystemError::EOVERFLOW);
            }
            Ok(Some(FuseReplyCapacity {
                bytes,
                retained_bytes: bytes.max(normalized_payload_len),
                source: FuseReplyCapacitySource::Exact,
            }))
        };

        let entry_size = if minor < 9 {
            Self::FUSE_COMPAT_ENTRY_OUT_SIZE
        } else {
            size_of::<FuseEntryOut>()
        };
        let attr_size = if minor < 9 {
            Self::FUSE_COMPAT_ATTR_OUT_SIZE
        } else {
            size_of::<FuseAttrOut>()
        };

        let fixed_payload = match opcode {
            FUSE_LOOKUP | FUSE_SYMLINK | FUSE_MKNOD | FUSE_MKDIR | FUSE_LINK => Some(entry_size),
            FUSE_GETATTR | FUSE_SETATTR => Some(attr_size),
            FUSE_OPEN | FUSE_OPENDIR => Some(size_of::<FuseOpenOut>()),
            FUSE_WRITE => Some(size_of::<FuseWriteOut>()),
            FUSE_STATFS => Some(if minor < 4 {
                Self::FUSE_COMPAT_STATFS_SIZE
            } else {
                size_of::<FuseStatfsOut>()
            }),
            FUSE_CREATE => Some(
                entry_size
                    .checked_add(size_of::<FuseOpenOut>())
                    .ok_or(SystemError::EOVERFLOW)?,
            ),
            FUSE_INIT => Some(size_of::<FuseInitOut>()),
            FUSE_UNLINK | FUSE_RMDIR | FUSE_RENAME | FUSE_RENAME2 | FUSE_RELEASE | FUSE_FSYNC
            | FUSE_SETXATTR | FUSE_REMOVEXATTR | FUSE_FLUSH | FUSE_RELEASEDIR | FUSE_FSYNCDIR
            | FUSE_ACCESS | FUSE_INTERRUPT | FUSE_DESTROY | FUSE_FALLOCATE => Some(0),
            FUSE_SETUPMAPPING | FUSE_REMOVEMAPPING => Some(0),
            _ => None,
        };
        if let Some(payload_len) = fixed_payload {
            let normalized_payload_len = if minor < 4 && opcode == FUSE_STATFS {
                size_of::<FuseStatfsOut>()
            } else {
                payload_len
            };
            return exact(payload_len, normalized_payload_len);
        }

        let requested = match opcode {
            FUSE_READ | FUSE_READDIR | FUSE_READDIRPLUS => {
                let read_in: FuseReadIn = fuse_read_struct(payload)?;
                let requested = read_in.size as usize;
                let (max_read, max_pages) = {
                    let g = self.lock_inner();
                    (g.max_read as usize, g.init.max_pages as usize)
                };
                let max_pages_bytes = max_pages
                    .checked_mul(MMArch::PAGE_SIZE)
                    .ok_or(SystemError::EOVERFLOW)?;
                if requested > max_read || requested > max_pages_bytes {
                    return Err(SystemError::EINVAL);
                }
                requested
            }
            FUSE_GETXATTR | FUSE_LISTXATTR => {
                let getxattr_in: FuseGetxattrIn = fuse_read_struct(payload)?;
                let requested = getxattr_in.size as usize;
                if requested > Self::XATTR_SIZE_MAX {
                    return Err(SystemError::EINVAL);
                }
                if requested == 0 {
                    size_of::<FuseGetxattrOut>()
                } else {
                    requested
                }
            }
            FUSE_READLINK => MMArch::PAGE_SIZE
                .checked_sub(1)
                .ok_or(SystemError::EOVERFLOW)?,
            _ => {
                return match self.backend_reply_limit {
                    Some(bytes) if bytes >= header => Ok(Some(FuseReplyCapacity {
                        bytes,
                        retained_bytes: bytes,
                        source: FuseReplyCapacitySource::ExplicitFallback,
                    })),
                    Some(_) => Err(SystemError::EOVERFLOW),
                    None => Ok(None),
                };
            }
        };

        let bytes = header
            .checked_add(requested)
            .ok_or(SystemError::EOVERFLOW)?;
        if self.backend_reply_limit.is_some_and(|limit| bytes > limit) {
            return Err(SystemError::EOVERFLOW);
        }
        Ok(Some(FuseReplyCapacity {
            bytes,
            retained_bytes: bytes,
            source: FuseReplyCapacitySource::RequestBounded,
        }))
    }

    pub(super) fn build_request(
        &self,
        unique: u64,
        opcode: u32,
        nodeid: u64,
        payload: &[u8],
        req_cred: FuseRequestCred,
        reply_routing: FuseReplyRouting,
    ) -> Result<Arc<FuseRequest>, SystemError> {
        let (no_reply, read_pages_destination) = match reply_routing {
            FuseReplyRouting::Normal => (false, None),
            FuseReplyRouting::NoReply => (true, None),
            FuseReplyRouting::ReadPages(destination) => {
                if opcode != FUSE_READ {
                    return Err(SystemError::EINVAL);
                }
                (false, Some(destination))
            }
        };
        let request_len = size_of::<FuseInHeader>()
            .checked_add(payload.len())
            .ok_or(SystemError::EOVERFLOW)?;
        let request_len = u32::try_from(request_len).map_err(|_| SystemError::EOVERFLOW)?;
        let reply_contract = if no_reply {
            FuseReplyContract::NoReply
        } else {
            FuseReplyContract::Reply {
                capacity: self.reply_capacity(opcode, payload)?,
            }
        };
        let hdr = FuseInHeader {
            len: request_len,
            opcode,
            unique,
            nodeid,
            uid: req_cred.uid,
            gid: req_cred.gid,
            pid: req_cred.pid,
            total_extlen: 0,
            padding: 0,
        };

        let mut bytes = Vec::new();
        bytes
            .try_reserve_exact(hdr.len as usize)
            .map_err(|_| SystemError::ENOMEM)?;
        bytes.extend_from_slice(fuse_pack_struct(&hdr));
        bytes.extend_from_slice(payload);
        let track_direct_read_stats = read_pages_destination
            .as_ref()
            .is_some_and(|target| target.tracks_direct_read_stats());
        Arc::try_new(FuseRequest {
            bytes,
            unique,
            opcode,
            reply_contract,
            read_pages_destination,
            track_direct_read_stats,
            stats_owner: Default::default(),
            retired_next: crate::libs::spinlock::SpinLock::new(None),
        })
        .map_err(|_| SystemError::ENOMEM)
    }

    pub(super) fn push_request(
        &self,
        req: Arc<FuseRequest>,
        pending_state: Option<Arc<FusePendingState>>,
        unique: u64,
    ) -> Result<(), SystemError> {
        self.push_request_with_wait_hint(req, pending_state, unique, false)
    }

    fn push_request_with_wait_hint(
        &self,
        req: Arc<FuseRequest>,
        pending_state: Option<Arc<FusePendingState>>,
        unique: u64,
        wait_after_publish: bool,
    ) -> Result<(), SystemError> {
        let req_len = req.bytes.len();
        let opcode = req.opcode;
        let hiprio = self.request_transport == FuseRequestTransport::VirtioFs
            && Self::is_high_priority_opcode(opcode);
        let no_reply = matches!(req.reply_contract, FuseReplyContract::NoReply);
        debug_assert_eq!(
            no_reply,
            pending_state.is_none() && opcode != FUSE_INTERRUPT
        );
        {
            let mut g = self.lock_inner();
            if !g.connected {
                return Err(SystemError::ENOTCONN);
            }
            if g.teardown_started && opcode != FUSE_DESTROY {
                return Err(SystemError::ENOTCONN);
            }
            // Reserve every fallible container before publishing either owner.
            // An error may retain spare capacity, but never a visible request.
            if hiprio {
                g.hiprio_pending
                    .try_reserve(1)
                    .map_err(|_| SystemError::ENOMEM)?;
            } else {
                g.pending.try_reserve(1).map_err(|_| SystemError::ENOMEM)?;
            }
            if pending_state.is_some() {
                g.processing
                    .try_reserve(1)
                    .map_err(|_| SystemError::ENOMEM)?;
            }
            // Publish under the dequeue lock so a fast consumer cannot retire
            // an owner before its acquisition is observable.
            req.stats_mark_queued();
            stats::on_fuse_request_queued(req_len, no_reply);
            if hiprio {
                g.hiprio_pending.push_back(req);
            } else {
                g.pending.push_back(req);
            }
            if let Some(pending) = pending_state {
                pending.mark_processing_owner();
                g.processing.insert(unique, pending);
            }
        }

        trace::trace_fuse_request_queue(unique, opcode, req_len as u64, no_reply as u8);
        match self.request_transport {
            FuseRequestTransport::Device => {
                self.read_wait.wakeup(None);
                let _ = EventPoll::wakeup_epoll(
                    &self.epitems,
                    EPollEventType::EPOLLIN | EPollEventType::EPOLLRDNORM,
                );
            }
            FuseRequestTransport::VirtioFs => {
                self.bridge_wake.signal(
                    stats::VirtioFsBridgeWakeSource::Request,
                    true,
                    wait_after_publish,
                );
            }
        }
        Ok(())
    }
}
#[cfg(test)]
pub(super) fn reply_capacity_for_test(
    conn: &FuseConn,
    opcode: u32,
    payload: &[u8],
) -> Result<Option<FuseReplyCapacity>, SystemError> {
    conn.reply_capacity(opcode, payload)
}

#[cfg(any(test, feature = "mm_selftest"))]
pub(super) fn queue_test_request(
    conn: &Arc<FuseConn>,
    opcode: u32,
    nodeid: u64,
    payload: &[u8],
    pending_reply: bool,
) -> (u64, *const u8, Option<Arc<FusePendingState>>) {
    let unique = conn.alloc_unique();
    let req = conn
        .build_request(
            unique,
            opcode,
            nodeid,
            payload,
            FuseRequestCred::nocreds(),
            if pending_reply {
                FuseReplyRouting::Normal
            } else {
                FuseReplyRouting::NoReply
            },
        )
        .unwrap();
    let request_ptr = req.bytes().as_ptr();
    let pending = pending_reply.then(|| Arc::new(FusePendingState::new(unique, opcode)));
    conn.push_request(req, pending.clone(), unique).unwrap();
    (unique, request_ptr, pending)
}

#[cfg(test)]
mod tests {
    use alloc::{sync::Arc, vec, vec::Vec};
    use core::{mem::size_of, sync::atomic::Ordering};

    use system_error::SystemError;

    use super::*;

    #[test]
    fn delivery_interruption_handshake_queues_initial_interrupt_exactly_once() {
        for sent_first in [false, true] {
            let pending = FusePendingState::new(2, FUSE_LOOKUP);
            let initial = if sent_first {
                assert!(!pending.mark_sent());
                pending.mark_interrupted()
            } else {
                assert!(!pending.mark_interrupted());
                pending.mark_sent()
            };
            assert!(initial);
            assert!(!pending.mark_sent());
            assert!(!pending.mark_interrupted());
        }
    }

    #[test]
    fn interrupted_request_is_not_announced_until_transport_delivery() {
        let conn = FuseConn::new_for_virtiofs(8192, 8192);
        {
            let mut inner = conn.lock_inner();
            inner.mounted = true;
            inner.initialized = true;
        }
        let (unique, _, pending) = queue_test_request(&conn, FUSE_LOOKUP, 1, b"name\0", true);
        let pending = pending.unwrap();
        let retry = FuseOutHeader {
            len: size_of::<FuseOutHeader>() as u32,
            error: SystemError::EAGAIN_OR_EWOULDBLOCK.to_posix_errno(),
            unique: unique | FuseConn::FUSE_INT_REQ_BIT,
        };
        conn.write_reply(fuse_pack_struct(&retry)).unwrap();
        assert!(conn.lock_inner().hiprio_pending.is_empty());
        assert!(!pending.mark_interrupted());
        conn.queue_interrupt(unique).unwrap();
        assert!(conn.lock_inner().hiprio_pending.is_empty());
        let request = conn.dequeue_virtiofs_ordinary_request(8192).unwrap();
        assert!(conn.lock_inner().hiprio_pending.is_empty());
        conn.mark_request_sent(unique);
        conn.mark_request_sent(unique);
        {
            let inner = conn.lock_inner();
            assert_eq!(inner.hiprio_pending.len(), 1);
            let interrupt = inner.hiprio_pending.front().unwrap();
            assert_eq!(interrupt.opcode, FUSE_INTERRUPT);
            assert_eq!(FuseConn::interrupt_target_unique(interrupt.unique), unique);
        }
        conn.disconnect_requests();
        drop(request);
    }

    #[test]
    fn queued_cancellation_retires_only_the_original_owner() {
        let conn = FuseConn::new_for_virtiofs(8192, 8192);
        let (unique, _, pending) = queue_test_request(&conn, FUSE_LOOKUP, 1, b"name\0", true);
        let pending = pending.unwrap();
        conn.cancel_queued_request(&pending);
        assert!(!conn.has_pending_ordinary_requests());
        assert!(!conn.has_processing_request(unique));
        let (result, kind) = pending
            .wait_terminal(FuseWaitMode::Uninterruptible)
            .unwrap();
        assert!(matches!(result, Err(SystemError::EINTR)));
        assert_eq!(kind, FuseCompletionKind::NeverSubmitted);
        conn.cancel_queued_request(&pending);
        assert!(!pending.complete(Ok(FuseReply::from_bytes(Vec::new()))));
    }

    #[test]
    fn transport_owned_unsent_request_survives_queued_cancellation() {
        let conn = FuseConn::new_for_virtiofs(8192, 8192);
        let (unique, _, pending) = queue_test_request(&conn, FUSE_LOOKUP, 1, b"name\0", true);
        let pending = pending.unwrap();
        let request = conn.dequeue_virtiofs_ordinary_request(8192).unwrap();
        assert_eq!(
            pending.delivery.load(Ordering::Acquire) & FusePendingState::SENT,
            0
        );
        conn.cancel_queued_request(&pending);
        assert!(conn.has_processing_request(unique));
        assert!(pending.take_ready().is_none());
        conn.disconnect_requests();
        assert!(matches!(
            conn.wait_request_result(&pending, false),
            Err(SystemError::ENOTCONN)
        ));
        drop(request);
    }

    #[test]
    fn terminal_daemon_interruption_does_not_enqueue_an_interrupt() {
        let conn = FuseConn::new_for_virtiofs(8192, 8192);
        let pending = Arc::new(FusePendingState::new(2, FUSE_LOOKUP));
        pending.complete_daemon_error(SystemError::EINTR);
        assert!(matches!(
            conn.wait_request_result(&pending, false),
            Err(SystemError::EINTR)
        ));
        assert_eq!(pending.delivery.load(Ordering::Acquire), 0);
        assert!(conn.lock_inner().pending.is_empty());
    }

    fn set_minor(conn: &FuseConn, minor: u32) {
        conn.lock_inner().init.minor = minor;
        conn.reply_layout_minor.store(minor, Ordering::Release);
    }

    fn capacity(conn: &FuseConn, opcode: u32, payload: &[u8]) -> (usize, FuseReplyCapacitySource) {
        let capacity = conn.reply_capacity(opcode, payload).unwrap().unwrap();
        (capacity.bytes, capacity.source)
    }

    #[test]
    fn reply_capacity_covers_every_supported_opcode_without_fallback() {
        let conn = FuseConn::new_for_virtiofs(256 * 1024, 256 * 1024);
        set_minor(&conn, 39);
        let header = size_of::<FuseOutHeader>();
        let fixed = [
            (FUSE_LOOKUP, size_of::<FuseEntryOut>()),
            (FUSE_SYMLINK, size_of::<FuseEntryOut>()),
            (FUSE_MKNOD, size_of::<FuseEntryOut>()),
            (FUSE_MKDIR, size_of::<FuseEntryOut>()),
            (FUSE_LINK, size_of::<FuseEntryOut>()),
            (FUSE_GETATTR, size_of::<FuseAttrOut>()),
            (FUSE_SETATTR, size_of::<FuseAttrOut>()),
            (FUSE_OPEN, size_of::<FuseOpenOut>()),
            (FUSE_OPENDIR, size_of::<FuseOpenOut>()),
            (FUSE_WRITE, size_of::<FuseWriteOut>()),
            (FUSE_STATFS, size_of::<FuseStatfsOut>()),
            (
                FUSE_CREATE,
                size_of::<FuseEntryOut>() + size_of::<FuseOpenOut>(),
            ),
            (FUSE_INIT, size_of::<FuseInitOut>()),
        ];
        for (opcode, payload_len) in fixed {
            assert_eq!(
                capacity(&conn, opcode, &[]),
                (header + payload_len, FuseReplyCapacitySource::Exact)
            );
        }

        let header_only = [
            FUSE_UNLINK,
            FUSE_RMDIR,
            FUSE_RENAME,
            FUSE_RENAME2,
            FUSE_RELEASE,
            FUSE_FSYNC,
            FUSE_SETXATTR,
            FUSE_REMOVEXATTR,
            FUSE_FLUSH,
            FUSE_RELEASEDIR,
            FUSE_FSYNCDIR,
            FUSE_ACCESS,
            FUSE_INTERRUPT,
            FUSE_DESTROY,
            FUSE_FALLOCATE,
        ];
        for opcode in header_only {
            assert_eq!(
                capacity(&conn, opcode, &[]),
                (header, FuseReplyCapacitySource::Exact)
            );
        }

        let read_in = FuseReadIn {
            fh: 0,
            offset: 0,
            size: 4096,
            read_flags: 0,
            lock_owner: 0,
            flags: 0,
            padding: 0,
        };
        for opcode in [FUSE_READ, FUSE_READDIR, FUSE_READDIRPLUS] {
            assert_eq!(
                capacity(&conn, opcode, fuse_pack_struct(&read_in)),
                (header + 4096, FuseReplyCapacitySource::RequestBounded)
            );
        }
        assert_eq!(
            capacity(&conn, FUSE_READLINK, &[]),
            (
                header + <crate::arch::MMArch as crate::mm::MemoryManagementArch>::PAGE_SIZE - 1,
                FuseReplyCapacitySource::RequestBounded
            )
        );

        for opcode in [FUSE_GETXATTR, FUSE_LISTXATTR] {
            let query = FuseGetxattrIn {
                size: 0,
                padding: 0,
            };
            assert_eq!(
                capacity(&conn, opcode, fuse_pack_struct(&query)),
                (
                    header + size_of::<FuseGetxattrOut>(),
                    FuseReplyCapacitySource::RequestBounded
                )
            );
            let value = FuseGetxattrIn {
                size: 64 * 1024,
                padding: 0,
            };
            assert_eq!(
                capacity(&conn, opcode, fuse_pack_struct(&value)),
                (header + 64 * 1024, FuseReplyCapacitySource::RequestBounded)
            );
        }

        assert_eq!(
            capacity(&conn, 63, &[]),
            (256 * 1024, FuseReplyCapacitySource::ExplicitFallback)
        );
    }

    #[test]
    fn reply_contract_rejects_malformed_and_out_of_bounds_variable_requests() {
        let conn = FuseConn::new_for_virtiofs(256 * 1024, 256 * 1024);
        conn.configure_mount(0, 0, true, 4096);
        assert_eq!(
            conn.reply_capacity(FUSE_READ, &[]),
            Err(SystemError::EINVAL)
        );
        assert_eq!(
            conn.reply_capacity(FUSE_GETXATTR, &[]),
            Err(SystemError::EINVAL)
        );

        let too_large_read = FuseReadIn {
            fh: 0,
            offset: 0,
            size: 4097,
            read_flags: 0,
            lock_owner: 0,
            flags: 0,
            padding: 0,
        };
        assert_eq!(
            conn.reply_capacity(FUSE_READ, fuse_pack_struct(&too_large_read)),
            Err(SystemError::EINVAL)
        );
        let too_large_xattr = FuseGetxattrIn {
            size: 64 * 1024 + 1,
            padding: 0,
        };
        assert_eq!(
            conn.reply_capacity(FUSE_GETXATTR, fuse_pack_struct(&too_large_xattr)),
            Err(SystemError::EINVAL)
        );

        let undersized = FuseConn::new_for_virtiofs(8192, size_of::<FuseOutHeader>() - 1);
        assert_eq!(
            undersized.reply_capacity(63, &[]),
            Err(SystemError::EOVERFLOW)
        );
    }

    #[test]
    fn forget_is_no_reply_while_interrupt_and_destroy_have_header_capacity() {
        let conn = FuseConn::new_for_virtiofs(8192, 8192);
        let unique = conn.alloc_unique();
        let forget = conn
            .build_request(
                unique,
                FUSE_FORGET,
                1,
                &[],
                FuseRequestCred::nocreds(),
                FuseReplyRouting::NoReply,
            )
            .unwrap();
        assert_eq!(forget.reply_contract(), FuseReplyContract::NoReply);

        for opcode in [FUSE_INTERRUPT, FUSE_DESTROY] {
            let req = conn
                .build_request(
                    conn.alloc_unique(),
                    opcode,
                    0,
                    &[],
                    FuseRequestCred::nocreds(),
                    FuseReplyRouting::Normal,
                )
                .unwrap();
            assert!(matches!(
                req.reply_contract(),
                FuseReplyContract::Reply {
                    capacity: Some(capacity)
                } if capacity.bytes == size_of::<FuseOutHeader>()
            ));
        }
    }
}

#[cfg(feature = "mm_selftest")]
#[path = "selftest_birth.rs"]
mod selftest_birth;

#[cfg(feature = "mm_selftest")]
pub(super) fn heap_denied_birth_selftest() -> Result<bool, SystemError> {
    selftest_birth::run()
}
