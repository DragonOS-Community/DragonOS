use super::{
    pc_stats, schedule_pagecache_io, Arc, AtomicBool, AtomicU64, AtomicUsize, Box, FilePrivateData,
    IndexNode, InodeRetentionGuard, InodeRetentionKind, MMArch, MemoryManagementArch, Mutex,
    Ordering, Page, PageCache, PageCacheDirtyCertificate, PageCacheManager,
    PageCacheWritebackProtocol, PageCacheWritebackProtocolState, PageCacheWritebackRange,
    PageEntry, PageFlags, PageIoWaiter, PageState, SystemError, Vec, VecDeque, WaitQueue, Weak,
    Work, WorkQueue, WritebackControl, PAGECACHE_IO_WORKERS,
};
use crate::{
    cgroup::memory::io::MemoryIoSource,
    filesystem::vfs::WritebackError,
    libs::resource_wait::{ResourceMutex, ResourceMutexGuard},
};

static PAGE_CACHE_WRITEBACK_TAG_EPOCH: AtomicU64 = AtomicU64::new(1);
const MAX_ASYNC_WRITEBACK_BATCHES: usize = PAGECACHE_IO_WORKERS * 2;
pub(crate) const DOMAIN_WRITEBACK_WINDOW: usize = MAX_ASYNC_WRITEBACK_BATCHES;

/// A frozen range must survive a partially failed start: earlier batches may
/// already be owned by workers and still need draining by a domain sync.
struct StartedWriteback<T> {
    frozen: T,
    range: PageCacheWritebackRange,
    error: Option<SystemError>,
}

impl<T> StartedWriteback<T> {
    fn into_result(self) -> Result<(T, PageCacheWritebackRange), SystemError> {
        match self.error {
            Some(error) => Err(error),
            None => Ok((self.frozen, self.range)),
        }
    }
}

/// Pins the canonical inode through data completion and metadata writeback.
/// A range alone only owns a Weak<PageCache>; the last dirty-page completion
/// may otherwise release the inode's last retention owner before write_inode.
pub(crate) struct PageCacheDomainWriteback {
    cache: Arc<PageCache>,
    inode: Arc<dyn IndexNode>,
    _retention: InodeRetentionGuard,
    started: StartedWriteback<()>,
    error_since: crate::libs::errseq::ErrSeqValue,
}

impl PageCacheDomainWriteback {
    pub(crate) fn finish(self) -> Result<(), SystemError> {
        // Wait for earlier accepted I/O even when this dispatch failed.
        let waited = self.started.range.wait_for_completion();
        if let Some(error) = self.started.error {
            // Dispatch either recorded the error or retired closed admission.
            return Err(error);
        }
        if let Err(error) = waited {
            // Preserve the superblock reporting for a range-wait error.
            // The mapping errseq query below only observes prior reports.
            if let Some(domain) = self.cache.writeback_domain.as_ref().and_then(Weak::upgrade) {
                domain.record_writeback_error(error.clone());
            }
            return Err(error);
        }
        if let Some(error) = self.cache.check_writeback_error_since(self.error_since) {
            return Err(error);
        }
        write_inode_for_sync(&self.cache, &self.inode)
    }
}

fn write_inode_for_sync(cache: &PageCache, inode: &Arc<dyn IndexNode>) -> Result<(), SystemError> {
    match inode.write_inode(&WritebackControl::sync_all_for_sync()) {
        Ok(()) => Ok(()),
        Err(WritebackError::SuperblockReported(error)) => Err(error),
        Err(WritebackError::Unreported(error)) => {
            cache.record_writeback_error_with_superblock(error.clone());
            Err(error)
        }
    }
}

static ASYNC_WRITEBACK_BATCHES: AtomicUsize = AtomicUsize::new(0);
static ASYNC_WRITEBACK_COMPLETIONS: AtomicU64 = AtomicU64::new(0);
static ASYNC_WRITEBACK_WAIT: WaitQueue = WaitQueue::default();
/// Execution and admission belong to the filesystem dependency domain. A
/// stacked device must never consume the worker or slots needed by its backing
/// filesystem. One lazy owned worker is sufficient because token submissions
/// defer same-domain dependencies instead of waiting for queued successors.
#[derive(Debug)]
pub(crate) struct WritebackExecutor {
    queue: Arc<WorkQueue>,
    budget: ResourceMutex<WritebackBudget>,
}

#[derive(Debug)]
struct WritebackBudget {
    in_flight: usize,
    retries: VecDeque<Arc<AsyncWritebackRetryTicket>>,
}

impl WritebackExecutor {
    pub(super) fn try_new() -> Result<Arc<Self>, SystemError> {
        Arc::try_new(Self {
            queue: WorkQueue::try_new_owned("pagecache-wb")?,
            budget: ResourceMutex::new(WritebackBudget {
                in_flight: 0,
                retries: VecDeque::new(),
            }),
        })
        .map_err(|_| SystemError::ENOMEM)
    }

    fn budget(&self) -> ResourceMutexGuard<'_, WritebackBudget> {
        ResourceMutexGuard::lock(&self.budget)
    }

    fn cancel_retry(&self, ticket: &Arc<AsyncWritebackRetryTicket>) {
        self.budget()
            .retries
            .retain(|queued| !Arc::ptr_eq(ticket, queued));
    }
}

static UNOWNED_WRITEBACK_EXECUTOR: Mutex<Option<Arc<WritebackExecutor>>> = Mutex::new(None);

pub(super) fn unowned_writeback_executor() -> Result<Arc<WritebackExecutor>, SystemError> {
    let mut slot = UNOWNED_WRITEBACK_EXECUTOR.lock();
    if slot.is_none() {
        *slot = Some(WritebackExecutor::try_new()?);
    }
    Ok(slot.as_ref().expect("initialized executor").clone())
}

pub(super) fn existing_unowned_writeback_executor() -> Option<Arc<WritebackExecutor>> {
    UNOWNED_WRITEBACK_EXECUTOR
        .try_lock()
        .ok()?
        .as_ref()
        .cloned()
}

pub(crate) fn schedule_pagecache_writeback(executor: &WritebackExecutor, work: Arc<Work>) {
    executor.queue.enqueue(work);
}

#[derive(PartialEq, Eq)]
pub(super) enum BatchAdmission {
    Busy,
    Started,
    LastSlot,
}

struct AsyncWritebackPermit {
    executor: Arc<WritebackExecutor>,
}

impl AsyncWritebackPermit {
    fn try_acquire(executor: &Arc<WritebackExecutor>) -> Option<Self> {
        Self::try_acquire_with_capacity(executor).map(|(permit, _)| permit)
    }

    fn try_acquire_with_capacity(executor: &Arc<WritebackExecutor>) -> Option<(Self, bool)> {
        let mut budget = ResourceMutexGuard::try_lock(&executor.budget)?;
        if !budget.retries.is_empty() {
            return None;
        }
        let permit = Self::try_acquire_locked(executor, &mut budget)?;
        Some((permit, budget.in_flight == MAX_ASYNC_WRITEBACK_BATCHES))
    }

    fn try_acquire_locked(
        executor: &Arc<WritebackExecutor>,
        budget: &mut WritebackBudget,
    ) -> Option<Self> {
        if budget.in_flight >= MAX_ASYNC_WRITEBACK_BATCHES {
            return None;
        }
        budget.in_flight += 1;
        ASYNC_WRITEBACK_BATCHES.fetch_add(1, Ordering::AcqRel);
        Some(Self {
            executor: executor.clone(),
        })
    }

    fn acquire_all_for_selftest(executor: &Arc<WritebackExecutor>) -> Vec<Self> {
        ASYNC_WRITEBACK_WAIT.wait_until(|| {
            let mut budget = executor.budget();
            if !budget.retries.is_empty() || budget.in_flight != 0 {
                return None;
            }
            let mut permits = Vec::with_capacity(MAX_ASYNC_WRITEBACK_BATCHES);
            for _ in 0..MAX_ASYNC_WRITEBACK_BATCHES {
                permits.push(
                    Self::try_acquire_locked(executor, &mut budget)
                        .expect("idle domain budget has every slot available"),
                );
            }
            Some(permits)
        })
    }

    fn register_retry(retry: Arc<AsyncWritebackRetryTicket>) {
        let Some(executor) = retry.executor.upgrade() else {
            return;
        };
        let permit = {
            let mut budget = executor.budget();
            if retry.cancelled.load(Ordering::Acquire) {
                None
            } else if budget.retries.is_empty() {
                match Self::try_acquire_locked(&executor, &mut budget) {
                    Some(permit) => Some(permit),
                    None => {
                        budget.retries.push_back(retry.clone());
                        None
                    }
                }
            } else {
                budget.retries.push_back(retry.clone());
                None
            }
        };
        if let Some(permit) = permit {
            retry.dispatch(permit);
        }
    }
}

impl Drop for AsyncWritebackPermit {
    fn drop(&mut self) {
        let retry = {
            let mut budget = self.executor.budget();
            let mut next = None;
            while let Some(candidate) = budget.retries.pop_front() {
                if !candidate.cancelled.load(Ordering::Acquire) {
                    next = Some(candidate);
                    break;
                }
            }
            if next.is_none() {
                debug_assert!(budget.in_flight > 0, "async writeback permit underflow");
                budget.in_flight -= 1;
                ASYNC_WRITEBACK_BATCHES.fetch_sub(1, Ordering::AcqRel);
            }
            next
        };
        ASYNC_WRITEBACK_COMPLETIONS.fetch_add(1, Ordering::AcqRel);
        crate::mm::memory_notify::request_oom_progress();
        ASYNC_WRITEBACK_WAIT.wake_all();
        crate::mm::page::reclaim_wait::request_writeback_progress();
        if let Some(retry) = retry {
            // Transfer this exact domain slot, without decrement/reacquire.
            retry.dispatch(AsyncWritebackPermit {
                executor: self.executor.clone(),
            });
        }
    }
}

/// Exercise the domain-budget scheduler without a filesystem backend.  The
/// fixture owns all slots, so retry registration must return immediately and
/// leave tickets queued; it verifies per-cache/epoch coalescing and Drop
/// cancellation, FIFO permit handoff, and that cancelled tickets never
/// receive a grant.
pub(super) fn run_async_writeback_budget_retry_selftest() -> bool {
    let executor = match unowned_writeback_executor() {
        Ok(executor) => executor,
        Err(_) => return false,
    };
    let mut permits = AsyncWritebackPermit::acquire_all_for_selftest(&executor);
    // Saturation in an upper filesystem cannot consume its backing domain's
    // slots, even though both contribute to the reclaim completion counters.
    let backing = match WritebackExecutor::try_new() {
        Ok(executor) => executor,
        Err(_) => return false,
    };
    let independent = AsyncWritebackPermit::try_acquire(&executor).is_none()
        && AsyncWritebackPermit::try_acquire(&backing).is_some();

    let cache = PageCache::new_unowned(None, None);
    let predecessor_page = match cache.get_or_create_page_zero(0) {
        Ok(page) => page,
        Err(_) => {
            drop(permits);
            return false;
        }
    };
    let tagged_page = match cache.get_or_create_page_zero(1) {
        Ok(page) => page,
        Err(_) => {
            drop(permits);
            return false;
        }
    };
    {
        let _tagged_writeback = cache.tagged_writeback_lock.lock();
        let mut inner = cache.inner.lock();
        let (Some(predecessor), Some(entry)) = (inner.get_entry(0), inner.get_entry(1)) else {
            drop(permits);
            return false;
        };
        predecessor.page.write().add_flags(PageFlags::PG_DIRTY);
        let predecessor_old_state = predecessor.state();
        predecessor.account_state_transition(predecessor_old_state, PageState::Dirty);
        predecessor.set_state(PageState::Dirty);
        predecessor.set_writeback_tag(0x69ff);
        inner.set_index(0, 1, true);
        entry.page.write().add_flags(PageFlags::PG_DIRTY);
        let old_state = entry.state();
        entry.account_state_transition(old_state, PageState::Dirty);
        entry.set_state(PageState::Dirty);
        entry.set_writeback_tag(0x6a00);
        inner.set_index(1, 1, true);
    }
    let coalesced =
        PageCacheManager::arm_tagged_writeback_budget_retry(&cache, None, 0, 2, 0x6a00, 2)
            .expect("first budget retry must create its ticket");
    let duplicate =
        PageCacheManager::arm_tagged_writeback_budget_retry(&cache, None, 0, 2, 0x6a00, 0)
            .is_none();
    AsyncWritebackPermit::register_retry(coalesced.clone());
    let coalesced_once = duplicate
        && cache.tagged_writeback_budget_retries.lock().len() == 1
        && cache
            .tagged_writeback_budget_retries
            .lock()
            .get(&0x6a00)
            .is_some_and(|retry| retry.cursor == 0);
    // Keep an older epoch in the same frozen range. A ticket belongs only to
    // its exact epoch: truncate must cancel 0x6a00 after removing page 1,
    // rather than treating the surviving 0x69ff tag as its work.
    let truncated = cache.truncate_locked(MMArch::PAGE_SIZE).ok() == Some(true);
    let exact_epoch_rejected =
        PageCacheManager::arm_tagged_writeback_budget_retry(&cache, None, 0, 2, 0x6a00, 0)
            .is_none();
    let truncate_cancelled = truncated
        && exact_epoch_rejected
        && coalesced.cancelled.load(Ordering::Acquire)
        && cache.tagged_writeback_budget_retries.lock().is_empty()
        && executor.budget().retries.is_empty();
    drop(predecessor_page);
    drop(tagged_page);
    drop(cache);

    let drop_cache = PageCache::new_unowned(None, None);
    let drop_page = match drop_cache.get_or_create_page_zero(0) {
        Ok(page) => page,
        Err(_) => {
            drop(permits);
            return false;
        }
    };
    {
        let _tagged_writeback = drop_cache.tagged_writeback_lock.lock();
        let mut inner = drop_cache.inner.lock();
        let Some(entry) = inner.get_entry(0) else {
            drop(permits);
            return false;
        };
        entry.page.write().add_flags(PageFlags::PG_DIRTY);
        let old_state = entry.state();
        entry.account_state_transition(old_state, PageState::Dirty);
        entry.set_state(PageState::Dirty);
        entry.set_writeback_tag(0x6a04);
        inner.set_index(0, 1, true);
    }
    let drop_ticket =
        PageCacheManager::arm_tagged_writeback_budget_retry(&drop_cache, None, 0, 0, 0x6a04, 0)
            .expect("drop selftest must create its ticket");
    AsyncWritebackPermit::register_retry(drop_ticket.clone());
    drop(drop_page);
    {
        #[cfg(feature = "mm_selftest")]
        let _deny = crate::mm::oom::denial::Scope::enter(true);
        drop(drop_cache);
    }
    let cache_drop_cancelled =
        drop_ticket.cancelled.load(Ordering::Acquire) && executor.budget().retries.is_empty();

    let first = Arc::new(AsyncWritebackRetryTicket::new(
        &executor,
        Weak::new(),
        0x6a01,
    ));
    let second = Arc::new(AsyncWritebackRetryTicket::new(
        &executor,
        Weak::new(),
        0x6a02,
    ));
    AsyncWritebackPermit::register_retry(first.clone());
    AsyncWritebackPermit::register_retry(second.clone());
    let queued_fifo = {
        let budget = executor.budget();
        let retries = &budget.retries;
        retries.len() == 2
            && retries
                .front()
                .is_some_and(|ticket| Arc::ptr_eq(ticket, &first))
            && retries
                .back()
                .is_some_and(|ticket| Arc::ptr_eq(ticket, &second))
            && first.dispatches.load(Ordering::Acquire) == 0
            && second.dispatches.load(Ordering::Acquire) == 0
    };

    // The weak cache makes dispatch immediately return its transferred
    // permit. This deterministically exercises first -> second handoff with
    // no worker or backend timing dependency.
    drop(permits.pop());
    let fifo_handoff = first.dispatches.load(Ordering::Acquire) == 1
        && second.dispatches.load(Ordering::Acquire) == 1
        && executor.budget().retries.is_empty();
    drop(permits);

    let mut cancel_permits = Vec::with_capacity(MAX_ASYNC_WRITEBACK_BATCHES);
    for slot in 1..=MAX_ASYNC_WRITEBACK_BATCHES {
        let Some((permit, last_slot)) = AsyncWritebackPermit::try_acquire_with_capacity(&executor)
        else {
            return false;
        };
        if last_slot != (slot == MAX_ASYNC_WRITEBACK_BATCHES) {
            return false;
        }
        cancel_permits.push(permit);
    }
    let cancelled = Arc::new(AsyncWritebackRetryTicket::new(
        &executor,
        Weak::new(),
        0x6a03,
    ));
    AsyncWritebackPermit::register_retry(cancelled.clone());
    cancelled.cancelled.store(true, Ordering::Release);
    drop(cancel_permits.pop());
    let cancelled_not_granted =
        cancelled.dispatches.load(Ordering::Acquire) == 0 && executor.budget().retries.is_empty();
    drop(cancel_permits);

    independent
        && coalesced_once
        && truncate_cancelled
        && cache_drop_cancelled
        && queued_fifo
        && fifo_handoff
        && cancelled_not_granted
        && executor.budget().in_flight == 0
}

/// Capture the completion generation before a reclaim scan schedules dirty
/// writeback. The fixed reclaimer pairs it with its prepared progress wait so a fast
/// completion between the scan and the wait cannot be lost.
pub(crate) fn async_writeback_progress_snapshot() -> u64 {
    ASYNC_WRITEBACK_COMPLETIONS.load(Ordering::Acquire)
}

/// Snapshot only: the fixed background reclaimer owns its prepared waiting
/// resources and bounded pause policy, rather than allocating an I/O timer here.
pub(crate) fn async_writeback_in_flight() -> bool {
    ASYNC_WRITEBACK_BATCHES.load(Ordering::Acquire) != 0
}

pub(super) struct ReclaimerRunnerGuard {
    cache: Arc<PageCache>,
}

impl ReclaimerRunnerGuard {
    pub(super) fn try_acquire(cache: &Arc<PageCache>) -> Option<Self> {
        cache
            .reclaimer_writeback_active
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .ok()
            .map(|_| Self {
                cache: cache.clone(),
            })
    }
}

impl Drop for ReclaimerRunnerGuard {
    fn drop(&mut self) {
        self.cache
            .reclaimer_writeback_active
            .store(false, Ordering::Release);
    }
}

/// Immutable description of one contiguous PageCache batch selected for
/// writeback.
///
/// PageCache constructs this only after it has validated every fallible
/// page-cache condition, but before it publishes any page as `Writeback`.
/// A filesystem-specific backend may use it to bind an opaque submission
/// token to the precise logical range.  `valid_bytes` is the stable-EOF
/// clipped payload length; it can be zero when an already-dirty page lies
/// wholly beyond the captured EOF.  In that case PageCache does not invoke
/// `bind_writeback_submission()`: it retires the page with an empty payload
/// and never permits a filesystem-private token to be created.
/// A non-zero `writeback_generation` is a mapping-local claim identity for a
/// Token-protocol descriptor. It is assigned before the binding hook and is
/// stable through the paired submit/cancel path. Legacy and zero-payload
/// descriptors carry zero because they never create a submission token; this
/// keeps the eager writeback hot path free of unnecessary generation work.
/// The identity does not by itself describe per-page redirty state; a
/// filesystem which owns a persistent delayed-allocation ticket still has to
/// bind that ticket to this generation (or a stricter certificate).
#[derive(Debug, Eq, PartialEq)]
pub struct PageCacheWritebackDescriptor {
    first_index: usize,
    last_index: usize,
    file_size: usize,
    valid_bytes: usize,
    writeback_generation: u64,
    /// One exact Dirty-incarnation certificate per page in a non-empty Token
    /// batch. Legacy and zero-payload descriptors keep this vector empty.
    dirty_certificates: Vec<PageCacheDirtyCertificate>,
}

impl PageCacheWritebackDescriptor {
    pub const fn first_index(&self) -> usize {
        self.first_index
    }

    pub const fn last_index(&self) -> usize {
        self.last_index
    }

    pub const fn file_size(&self) -> usize {
        self.file_size
    }

    pub const fn valid_bytes(&self) -> usize {
        self.valid_bytes
    }

    /// Mapping-local identity for this Token-protocol Dirty -> Writeback
    /// claim, or zero for Legacy/zero-payload descriptors.
    pub const fn writeback_generation(&self) -> u64 {
        self.writeback_generation
    }

    pub(crate) fn dirty_certificates(&self) -> &[PageCacheDirtyCertificate] {
        &self.dirty_certificates
    }

    pub(crate) fn dirty_certificate(&self) -> Option<PageCacheDirtyCertificate> {
        let [certificate] = self.dirty_certificates.as_slice() else {
            return None;
        };
        Some(*certificate)
    }
}

/// A backend-owned wait ticket for a writeback operation which deliberately
/// deferred instead of failing.
///
/// The backend must arrange a concrete producer before returning this ticket.
/// `wait_for_progress()` must return only after that producer has changed the
/// condition which made the batch ineligible; it is not a polling hint.  The
/// ticket owns the producer's sequence/predicate recheck so a wake before the
/// caller begins sleeping is still observed as progress.  The ticket may be
/// waited only after PageCache has released its invalidate,
/// admission, page and index locks.  This keeps a delayed-allocation mapper
/// from recreating the PageCache/MM lock inversions that writeback avoids.
#[derive(Clone, Debug)]
pub enum PageCacheWritebackProgressOutcome {
    /// The backend's predicate advanced; PageCache may revalidate and retry.
    Progress,
    /// The deferred queue head was invalidated by truncate/unlink teardown.
    /// PageCache revalidates from that head; it never assumes later frozen
    /// pages were also cancelled.
    Cancelled,
    /// The producer could not start I/O. Current waiters need the error,
    /// but background reclaim can leave the data dirty for a later pass.
    Retryable(SystemError),
    /// The backend cannot safely retry. PageCache must report the terminal
    /// error rather than turning it into another Deferred loop.
    Failed(SystemError),
    /// The failure belongs to a batch whose error is already in this mapping.
    FailedRecorded(SystemError),
}

pub trait PageCacheWritebackProgress: Send + Sync {
    /// Arm the concrete producer after PageCache has released every
    /// invalidate/admission/page/index guard. Backends whose producer is
    /// already running may keep the default no-op implementation.
    fn arm(&self) {}

    fn wait_for_progress(&self) -> PageCacheWritebackProgressOutcome;

    /// Register a non-blocking continuation which must be invoked exactly
    /// once after this ticket reaches either producer progress or a terminal
    /// cancellation/poison transition. A terminal ticket must never later
    /// return Deferred for the same head: `Cancelled` makes that head absent
    /// or ineligible before the callback, while `Failed` carries the one
    /// reportable error. Registration and the producer's
    /// sequence publication must share one linearization point: a callback
    /// registered before it belongs to that transition's callback set, while
    /// a callback registered after it observes the new sequence and runs
    /// immediately.  The callback must not run while the backend still holds
    /// a lock needed by PageCache retry; PageCache always revalidates cache
    /// identity, epoch and queue head after it runs.
    ///
    /// Async writeback and reclaimer use this instead of parking a bounded
    /// PageCache worker on an unbounded filesystem condition.  Backends must
    /// treat truncate, unlink and poison as a terminal ticket transition and
    /// invoke the callback with its explicit outcome, even when no normal
    /// mapping progress is possible.
    fn register_retry(&self, retry: Arc<dyn Fn(PageCacheWritebackProgressOutcome) + Send + Sync>);
}

/// Claim-time outcome of `PageCacheBackend::bind_writeback_submission()`.
///
/// `Deferred` is intentionally decided before PageCache changes any page from
/// Dirty to Writeback.  It is used for queue followers: their pages remain
/// retryable and no later batch may overtake the blocked queue head.
///
/// `Legacy` is a whole-backend opt-out from this protocol.  A backend which
/// returns `Submission` or `Deferred` for one non-empty descriptor must use
/// the token protocol for every non-empty descriptor in that mapping; mixing
/// `Legacy` with an ordered delayed-allocation queue would make it impossible
/// to preserve the token queue-head ordering across independently claimed legacy work.
pub enum PageCacheWritebackBindResult {
    /// Use the ordinary backend `write_pages()` path.
    Legacy,
    /// Own a precise filesystem-private claim through normal submission.
    Submission(Box<dyn PageCacheWritebackSubmission>),
    /// Leave every candidate Dirty and wait for the backend's producer.
    Deferred(Arc<dyn PageCacheWritebackProgress>),
    /// The backend's writeback domain has already recorded this terminal
    /// failure. Leave these pages Dirty and publish it once to the mapping.
    DomainFailed(SystemError),
}

struct WritebackCompletionState {
    result: Option<(Result<(), SystemError>, bool)>,
    batch: Option<ClaimedWritebackBatch>,
    registered: bool,
}

/// One accepted writeback's terminal notification. The producer must retain
/// this handle and complete it on success, failure, cancellation and shutdown.
/// Publication and registration share a lock, so either ordering invokes the
/// consumer exactly once. Duplicate producer notifications are ignored.
///
/// `complete` may synchronously finish PageCache entries, release inode
/// retention and dispatch retries. Call it outside filesystem transaction,
/// inode, admission and PageCache locks; those paths may acquire these locks.
pub struct PageCacheWritebackCompletion {
    state: Mutex<WritebackCompletionState>,
}

impl PageCacheWritebackCompletion {
    pub fn new() -> Arc<Self> {
        Arc::new(Self {
            state: Mutex::new(WritebackCompletionState {
                result: None,
                batch: None,
                registered: false,
            }),
        })
    }

    /// Returns true only for the first terminal notification.
    pub fn complete(&self, result: Result<(), SystemError>) -> bool {
        self.complete_inner(result, false)
    }

    /// Finish an accepted failure whose producer has already recorded the
    /// mapping error and has handled its superblock notification.
    pub(crate) fn complete_recorded_failure(&self, error: SystemError) -> bool {
        self.complete_inner(Err(error), true)
    }

    fn complete_inner(&self, result: Result<(), SystemError>, recorded: bool) -> bool {
        let batch = {
            let mut state = self.state.lock();
            if state.result.is_some() {
                return false;
            }
            state.result = Some((result.clone(), recorded));
            state.batch.take()
        };
        if let Some(batch) = batch {
            PageCacheManager::finish_submitted_writeback(batch, result, recorded);
        }
        true
    }

    fn register(&self, batch: ClaimedWritebackBatch) {
        let (result, recorded) = {
            let mut state = self.state.lock();
            assert!(!state.registered, "writeback completion registered twice");
            state.registered = true;
            match state.result.clone() {
                Some(result) => result,
                None => {
                    state.batch = Some(batch);
                    return;
                }
            }
        };
        PageCacheManager::finish_submitted_writeback(batch, result, recorded);
    }
}

/// Exercise writeback using real claim/snapshot/page completion, including
/// separate tagged start and completion predicates and error publication.
pub(super) fn run_submitted_writeback_selftest() -> Result<bool, SystemError> {
    struct Submission(Arc<PageCacheWritebackCompletion>);
    impl PageCacheWritebackSubmission for Submission {
        fn submit(
            self: Box<Self>,
            _descriptor: &PageCacheWritebackDescriptor,
            _data: &[u8],
        ) -> Result<PageCacheWritebackSubmitResult, SystemError> {
            Ok(PageCacheWritebackSubmitResult::Submitted(self.0))
        }
        fn cancel(self: Box<Self>, _context: PageCacheWritebackCancellationContext) {}
    }

    struct SynchronousFailure {
        cache: Arc<PageCache>,
        cursor: Arc<Mutex<(crate::libs::errseq::ErrSeqValue, Option<SystemError>)>>,
    }
    impl PageCacheWritebackSubmission for SynchronousFailure {
        fn submit(
            self: Box<Self>,
            _descriptor: &PageCacheWritebackDescriptor,
            _data: &[u8],
        ) -> Result<PageCacheWritebackSubmitResult, SystemError> {
            Ok(PageCacheWritebackSubmitResult::Failed {
                error: SystemError::EIO,
                notification: self,
            })
        }
        fn cancel(self: Box<Self>, _context: PageCacheWritebackCancellationContext) {}
    }
    impl PageCacheWritebackFailure for SynchronousFailure {
        fn error_recorded(self: Box<Self>, _error: &SystemError) {
            let mut cursor = self.cursor.lock();
            cursor.1 = self.cache.check_and_advance_writeback_error(&mut cursor.0);
        }
    }

    for (early, redirty, failed, synchronous, recorded) in [
        (true, false, false, false, false),
        (false, false, false, false, false),
        (false, true, false, false, false),
        (false, false, true, false, false),
        (false, false, true, true, false),
        (true, false, true, false, true),
        (false, false, true, false, true),
    ] {
        let cache = PageCache::new_unowned(None, None);
        let page = cache.get_or_create_page_zero(0)?;
        let epoch = 0x6b00;
        let entry = {
            let _transition = cache.tagged_writeback_lock.lock();
            let mut inner = cache.inner.lock();
            let entry = inner.get_entry(0).ok_or(SystemError::EIO)?;
            page.write().add_flags(PageFlags::PG_DIRTY);
            entry.account_state_transition(entry.state(), PageState::Dirty);
            entry.set_state(PageState::Dirty);
            entry.set_writeback_tag(epoch);
            inner.set_index(0, 1, true);
            entry
        };
        let claim = {
            let _invalidate = cache.invalidate_read();
            PageCacheManager::claim_and_snapshot_tagged_locked(
                &cache,
                WritebackBatchRange::new(0, 0),
                MMArch::PAGE_SIZE,
                &entry,
                epoch,
                false,
                None,
            )?
        };
        let WritebackClaimOutcome::Claimed(mut batch) = claim else {
            return Ok(false);
        };
        if synchronous {
            let cursor = Arc::new(Mutex::new((cache.sample_writeback_error(), None)));
            batch.submission = Some(Box::new(SynchronousFailure {
                cache: cache.clone(),
                cursor: cursor.clone(),
            }));
            if !matches!(
                PageCacheManager::submit_writeback_batch(batch)?,
                WritebackSubmitOutcome::Failed(SystemError::EIO)
            ) {
                return Ok(false);
            }
            let (seen, observed) = &mut *cursor.lock();
            if *observed != Some(SystemError::EIO)
                || cache.check_and_advance_writeback_error(seen).is_some()
                || entry.state() != PageState::Dirty
                || !cache.tagged_writeback_submissions.lock().is_empty()
            {
                return Ok(false);
            }
            continue;
        }
        let completion = PageCacheWritebackCompletion::new();
        batch.submission = Some(Box::new(Submission(completion.clone())));
        let mut seen = cache.sample_writeback_error();
        let mut complete = || {
            if recorded {
                cache.record_terminal_writeback_error(SystemError::EIO);
                // Make a second registration observable as a new errseq.
                if cache.check_and_advance_writeback_error(&mut seen) != Some(SystemError::EIO) {
                    return false;
                }
                cache.record_terminal_writeback_error(SystemError::EIO);
                completion.complete_recorded_failure(SystemError::EIO)
            } else {
                completion.complete(if failed {
                    Err(SystemError::EIO)
                } else {
                    Ok(())
                })
            }
        };
        if early && !complete() {
            return Ok(false);
        }
        if !matches!(
            PageCacheManager::submit_writeback_batch(batch)?,
            WritebackSubmitOutcome::Submitted
        ) {
            return Ok(false);
        }
        if !early {
            if entry.state() != PageState::Writeback
                || PageCacheManager::has_pending_tagged_writeback_submission(
                    &cache, 0, 0, epoch, false,
                )
                || !PageCacheManager::has_pending_tagged_writeback_submission(
                    &cache, 0, 0, epoch, true,
                )
            {
                completion.complete(Err(SystemError::EIO));
                return Ok(false);
            }
            // The start boundary must return while completion is outstanding.
            PageCacheManager::wait_tagged_writeback_submission(&cache, 0, 0, epoch)?;
            if redirty {
                page.write().add_flags(PageFlags::PG_DIRTY);
            }
            if !complete() {
                return Ok(false);
            }
        }
        let expected = if redirty || failed {
            PageState::Dirty
        } else {
            PageState::UpToDate
        };
        if completion.complete(Ok(()))
            || (recorded && cache.check_and_advance_writeback_error(&mut seen).is_some())
            || entry.state() != expected
            || !cache.tagged_writeback_submissions.lock().is_empty()
            || page.read().flags().contains(PageFlags::PG_ERROR) != failed
        {
            return Ok(false);
        }
        if recorded {
            // A new writeback failure can have the same errno as the old
            // journal termination and must remain independently observable.
            cache.record_writeback_error_with_superblock(SystemError::EIO);
            if cache.check_and_advance_writeback_error(&mut seen) != Some(SystemError::EIO) {
                return Ok(false);
            }
        }
    }
    Ok(true)
}

/// Submission-time outcome of a previously bound writeback token.
///
/// Unlike `Err`, `Deferred` is not a writeback failure: PageCache returns the
/// batch to Dirty without setting PG_error or recording errseq, then lets a
/// synchronous caller wait for the supplied progress ticket before retrying.
pub enum PageCacheWritebackSubmitResult {
    Completed,
    /// Accepted; pages and exact-generation ownership remain in Writeback.
    Submitted(Arc<PageCacheWritebackCompletion>),
    Deferred(Arc<dyn PageCacheWritebackProgress>),
    /// The token restored its private claim without publishing I/O.
    Retryable(SystemError),
    /// Synchronous failure that has dependent waiters. PageCache records the
    /// error before returning the submission's storage to the backend.
    Failed {
        error: SystemError,
        notification: Box<dyn PageCacheWritebackFailure>,
    },
    /// The producer already published the terminal failure to both errseqs.
    FailedRecorded(SystemError),
}

pub trait PageCacheWritebackFailure: Send {
    /// Complete backend cleanup and notify dependents of the recorded error.
    /// Called outside PageCache locks and before the claimed pages are redirtied.
    fn error_recorded(self: Box<Self>, error: &SystemError);
}

/// PageCache lock context in which a bound submission token must release its
/// filesystem-private claim.  The context is explicit because a backend may
/// return an admission error only after its callback has published a batch.
/// A token must never infer that invalidate-read is still held from the fact
/// that backend admission is no longer held.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PageCacheWritebackCancellationContext {
    /// Snapshotting failed while the original backend admission remains held.
    BeforeSubmitWithAdmission,
    /// The split ext4-style path released backend admission but retains
    /// invalidate-read through cancellation.
    AfterAdmissionWithInvalidateRead,
    /// A legacy/within-admission backend returned an error after its callback
    /// succeeded. Both its admission and invalidate-read may already be
    /// released; this context must not reacquire locks based on the split-path
    /// contract.
    AfterAdmissionWithoutInvalidateRead,
}

/// Filesystem-owned continuation for a PageCache batch which needs a
/// writeback-time mapping or other submission work.
///
/// Binding happens while PageCache holds the backend's write admission and
/// before it changes page state from Dirty to Writeback.  `submit()` runs only
/// after the PageCache invalidate/admission guards have been dropped, so it
/// must not reacquire either of those guards.  It owns any filesystem-private
/// claim until it explicitly resolves that claim on every success or error
/// path.
///
/// `Completed` permits immediate PageCache completion. `Submitted` transfers
/// completion to the supplied one-shot handle: the backend must own its data
/// and private claim until terminal notification, without borrowing `data` or
/// `descriptor`. `Deferred` means no accepted I/O and remains a retry.
/// Backends must bound their accepted in-flight resources before returning
/// Submitted; the PageCache worker slot is released after registration.
///
/// `cancel()` receives the exact lock context. In particular, only
/// `AfterAdmissionWithInvalidateRead` may use the split ext4 finalizer which
/// reacquires `size -> io`; `AfterAdmissionWithoutInvalidateRead` must be
/// independently safe after both guards have gone away. Both paths are
/// infallible: an internal state mismatch is fail-stop, never a reason to
/// silently discard a reservation.
///
/// A `submit()` error is a terminal writeback failure: before returning it,
/// the token must have finalized its private claim because PageCache will
/// record errseq and re-dirty the pages.  `Deferred(ticket)` likewise requires
/// the token to resolve its private claim before returning, but it is an
/// ordinary retry rather than an error.  The ticket must satisfy
/// `PageCacheWritebackProgress`'s no-polling contract. Return
/// `Failed { notification, .. }` if cleanup must notify other scopes
/// of the same failure after PageCache records it.
pub trait PageCacheWritebackSubmission: Send {
    fn submit(
        self: Box<Self>,
        descriptor: &PageCacheWritebackDescriptor,
        data: &[u8],
    ) -> Result<PageCacheWritebackSubmitResult, SystemError>;

    fn cancel(self: Box<Self>, context: PageCacheWritebackCancellationContext);
}

pub trait PageCacheBackend: Send + Sync + core::fmt::Debug + 'static {
    /// Whether ordinary page-cache writeback has a backing destination.
    /// This capability must be fixed before the mapping is published. Resident
    /// RAM backends keep their dirty pages without creating backing I/O.
    fn supports_writeback(&self) -> bool {
        true
    }

    /// Buffer validity/dirty granule. Normal files retain whole-page I/O.
    fn cache_block_size(&self) -> usize {
        MMArch::PAGE_SIZE
    }

    fn read_page_range(
        &self,
        index: usize,
        offset: usize,
        bytes: &mut [u8],
    ) -> Result<usize, SystemError> {
        if offset != 0 || bytes.len() != MMArch::PAGE_SIZE {
            return Err(SystemError::EINVAL);
        }
        self.read_page(index, bytes)
    }

    /// Clear only blocks whose payload has been confirmed. The caller owns
    /// this mask through completion/cancellation, including partial failures.
    fn write_page_blocks(
        &self,
        index: usize,
        bytes: &[u8],
        remaining: &mut u8,
    ) -> Result<(), SystemError> {
        if *remaining != super::ALL_BLOCKS {
            return Err(SystemError::EINVAL);
        }
        if self.write_page(index, bytes)? != bytes.len() {
            return Err(SystemError::EIO);
        }
        *remaining = 0;
        Ok(())
    }

    fn read_page(&self, index: usize, buf: &mut [u8]) -> Result<usize, SystemError>;
    fn write_page(&self, index: usize, buf: &[u8]) -> Result<usize, SystemError>;
    fn npages(&self) -> usize;

    /// Filesystems normally retain failed dirty data for retry. Raw block
    /// mappings may complete a terminal failed write without resubmitting it,
    /// while retaining the cached bytes and reporting the error through errseq.
    fn retry_writeback_error(&self, _error: SystemError) -> bool {
        true
    }

    /// A stacked Legacy mapping must claim and submit in the same worker:
    /// preclaimed payload queued behind an upper I/O could deadlock that I/O.
    /// Stable-size laundering may take over its still-tagged dirty pages.
    /// Token backends retain their existing ordered admission protocol.
    fn writeback_claim_in_worker(&self) -> bool {
        false
    }

    /// Clip a speculative read window against a stable backend EOF. PageCache
    /// calls this while holding invalidate_read, before it inserts Loading
    /// pages, so a backend whose size writers take invalidate_write can return
    /// one authoritative bound for reservation and submission.
    fn read_window_limit(
        &self,
        start_index: usize,
        requested_pages: usize,
    ) -> Result<usize, SystemError> {
        let start = start_index
            .checked_mul(MMArch::PAGE_SIZE)
            .ok_or(SystemError::EOVERFLOW)?;
        let requested = requested_pages
            .checked_mul(MMArch::PAGE_SIZE)
            .ok_or(SystemError::EOVERFLOW)?;
        let size = self
            .npages()
            .checked_mul(MMArch::PAGE_SIZE)
            .ok_or(SystemError::EOVERFLOW)?;
        Ok(size.saturating_sub(start).min(requested))
    }

    /// Maximum number of pages this backend can usefully submit together.
    /// The default preserves the existing per-page workqueue behavior.
    fn read_batch_pages(&self) -> usize {
        1
    }

    /// Accept ownership of every Loading slot in `completion`. Planning or
    /// submission failures are reported through per-page completion; there is
    /// deliberately no second caller-side rollback result.
    fn submit_read_batch(
        self: Arc<Self>,
        request: super::PageCacheReadBatchRequest,
        completion: super::PageCacheReadBatchCompletion,
    ) {
        super::read_batch::submit_default_read_batch(self, request, completion);
    }

    /// Reserve one filesystem block before publishing a new cache page.
    fn reserve_page(&self) -> Result<(), SystemError> {
        Ok(())
    }

    /// Release the reservation owned by one removed cache page.
    fn release_page(&self) {}

    /// Maximum number of consecutive pages which are useful in one backend
    /// write request.  Backends are single-page by default.
    fn write_batch_pages(&self) -> Result<usize, SystemError> {
        Ok(1)
    }

    /// Maximum useful batch beginning at the already identified first Dirty
    /// page. PageCache invokes this without its inner lock and revalidates the
    /// first page afterwards, so an ordered backend may inspect private queue
    /// state without introducing a PageCache -> filesystem lock inversion.
    fn write_batch_pages_from(&self, _first_index: usize) -> Result<usize, SystemError> {
        self.write_batch_pages()
    }

    /// Write a stable, i_size-clipped snapshot beginning at `start_index`.
    /// All chunks except the final one are full pages.
    fn write_pages(&self, start_index: usize, data: &[u8]) -> Result<(), SystemError> {
        for (page_offset, chunk) in data.chunks(MMArch::PAGE_SIZE).enumerate() {
            let index = start_index
                .checked_add(page_offset)
                .ok_or(SystemError::EOVERFLOW)?;
            match self.write_page(index, chunk) {
                Ok(written) if written == chunk.len() => {}
                Ok(_) => return Err(SystemError::EIO),
                Err(error) => return Err(error),
            }
        }
        Ok(())
    }

    /// Select the lock order used to run writeback admission.
    ///
    /// The default preserves the established backend contract, in which a
    /// filesystem-specific admission barrier is acquired before PageCache's
    /// invalidate read lock.  FUSE relies on that ordering when host
    /// invalidation holds its barrier write lock before taking
    /// `invalidate_write`.  A backend which needs to acquire inode size/I/O
    /// serialization after invalidation (the future ext4 delalloc backend)
    /// must opt in explicitly.
    fn writeback_admission_order(&self) -> PageCacheWritebackAdmissionOrder {
        PageCacheWritebackAdmissionOrder::AdmissionBeforeInvalidate
    }

    /// Select the snapshot scope after a successful claim/bind. Backends that
    /// choose `AfterAdmission` must also opt into
    /// `InvalidateBeforeAdmission`; otherwise PageCache rejects the
    /// incompatible lock contract before publishing Dirty -> Writeback.
    fn writeback_snapshot_phase(&self) -> PageCacheWritebackSnapshotPhase {
        PageCacheWritebackSnapshotPhase::WithinAdmission
    }

    /// Run the page-cache claim while the filesystem's write admission is
    /// held.  The relative position of the PageCache invalidate read lock is
    /// selected by `writeback_admission_order()`.
    fn with_write_admission(
        &self,
        claim: &mut dyn FnMut() -> Result<(), SystemError>,
    ) -> Result<(), SystemError> {
        claim()
    }

    /// Try-only counterpart of `with_write_admission`.  Returning `false`
    /// means no page state was changed and the candidate remains Dirty.
    fn try_with_write_admission(
        &self,
        claim: &mut dyn FnMut() -> Result<(), SystemError>,
    ) -> Result<bool, SystemError> {
        claim()?;
        Ok(true)
    }

    /// Read authoritative i_size while filesystem admission and the page
    /// cache invalidate read lock are both held.
    fn stable_writeback_size(&self, inode: &Arc<dyn IndexNode>) -> Result<usize, SystemError> {
        Ok(inode.metadata()?.size.max(0) as usize)
    }

    /// Try-only counterpart of `stable_writeback_size()` for the reclaimer
    /// path.  `None` means the backend could not obtain a stable EOF without
    /// waiting; PageCache leaves the candidate Dirty and treats this round as
    /// having made no progress.  Legacy backends retain their existing
    /// behavior by delegating to the blocking-size implementation, while a
    /// backend which opts into a nonblocking admission protocol must override
    /// this and never issue I/O or wait for a contended lock.
    fn try_stable_writeback_size(
        &self,
        inode: &Arc<dyn IndexNode>,
    ) -> Result<Option<usize>, SystemError> {
        self.stable_writeback_size(inode).map(Some)
    }

    /// Declare the stable writeback protocol for every non-empty descriptor
    /// in this mapping. PageCache locks this value before invoking
    /// `bind_writeback_submission()`, so an implementation cannot create a
    /// private token and only then discover that an earlier batch used the
    /// incompatible Legacy path.
    ///
    /// Existing generic, FUSE and eager ext4 backends remain `Legacy`.
    /// A delayed-allocation backend must return `Token` even when its current
    /// queue head will answer `Deferred` rather than `Submission`.
    fn writeback_submission_protocol(&self) -> PageCacheWritebackProtocol {
        PageCacheWritebackProtocol::Legacy
    }

    /// Optionally bind a filesystem-private submission token to a fully
    /// validated PageCache candidate.
    ///
    /// PageCache calls this while its inner lock and this backend's write
    /// admission are held, immediately before Dirty -> Writeback publication.
    /// Therefore an implementation must not wait, take PageCache locks, or
    /// reacquire its admission lock.  A returned error leaves all PageCache
    /// pages Dirty.  `Submission(token)` transfers the exact-once
    /// responsibility for the descriptor to that token; `Legacy` preserves
    /// the existing `write_pages()` path. The result must match
    /// `writeback_submission_protocol()`; PageCache rejects a mismatch before
    /// publishing any page state and cancels a mismatching Submission while
    /// the admission guard is still held. `Deferred(ticket)` must leave no
    /// tentative private claim behind and must already have armed the ticket's
    /// producer; it leaves every candidate Dirty so queue followers cannot
    /// overtake it. If this function returns `Err`, it must itself roll back
    /// every tentative filesystem-private claim before doing so: PageCache has
    /// no token with which to cancel it.
    /// PageCache deliberately skips this hook for a descriptor with zero
    /// valid bytes, so EOF-exterior dirty pages cannot acquire a mapping or
    /// reservation token.
    fn bind_writeback_submission(
        &self,
        _descriptor: &PageCacheWritebackDescriptor,
    ) -> Result<PageCacheWritebackBindResult, SystemError> {
        Ok(PageCacheWritebackBindResult::Legacy)
    }

    fn read_page_async(&self, index: usize, page: &Arc<Page>, waiter: &Arc<PageIoWaiter>) {
        let result = {
            let mut guard = page.write();
            let dst = unsafe { guard.as_slice_mut() };
            self.read_page(index, dst)
        };
        waiter.complete(result);
    }

    fn write_page_async(&self, index: usize, page: &Arc<Page>, len: usize) -> Arc<PageIoWaiter> {
        let waiter = PageIoWaiter::new();
        let result = {
            let guard = page.read();
            let src = unsafe { guard.as_slice() };
            let write_len = core::cmp::min(len, src.len());
            self.write_page(index, &src[..write_len])
        };
        waiter.complete(result);
        waiter
    }
}

/// Fixed lock orders supported by PageCache writeback admission.
///
/// This is deliberately a two-value protocol rather than an arbitrary backend
/// callback: every page-cache claim site follows one of these audited orders.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PageCacheWritebackAdmissionOrder {
    /// Preserve the legacy order used by generic and FUSE backends.
    AdmissionBeforeInvalidate,
    /// For an inode backend whose admission acquires locks ordered after
    /// PageCache invalidation, such as ext4's future `size_lock -> io_lock`.
    InvalidateBeforeAdmission,
}

/// Selects whether PageCache snapshots claimed pages while the backend's
/// admission is still held.
///
/// Most backends retain the historical `WithinAdmission` behavior. A future
/// ext4 delayed-allocation backend needs `AfterAdmission`: its claim/bind
/// phase holds `size_lock -> io_lock`, but `snapshot_writeback_batch()` may
/// acquire an AddressSpace lock through `mkclean_page()`. PageCache keeps its
/// invalidate read lock in that mode while releasing the backend admission
/// before snapshotting, so truncate cannot pass the claimed batch in between.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PageCacheWritebackSnapshotPhase {
    /// Preserve the existing backend admission and snapshot scope.
    WithinAdmission,
    /// Snapshot after backend admission is released, while invalidate-read is
    /// still held. Only valid with `InvalidateBeforeAdmission`.
    AfterAdmission,
}

#[derive(Debug)]
pub struct AsyncPageCacheBackend {
    inode: Weak<dyn IndexNode>,
    write_batch_pages: usize,
}

impl AsyncPageCacheBackend {
    pub fn new(inode: Weak<dyn IndexNode>) -> Self {
        Self::with_write_batch_pages(inode, 1)
    }

    pub(crate) fn with_write_batch_pages(
        inode: Weak<dyn IndexNode>,
        write_batch_pages: usize,
    ) -> Self {
        Self {
            inode,
            write_batch_pages,
        }
    }
}

impl PageCacheBackend for AsyncPageCacheBackend {
    fn write_batch_pages(&self) -> Result<usize, SystemError> {
        Ok(self.write_batch_pages)
    }

    fn write_pages(&self, start_index: usize, data: &[u8]) -> Result<(), SystemError> {
        let offset = start_index
            .checked_mul(MMArch::PAGE_SIZE)
            .ok_or(SystemError::EOVERFLOW)?;
        let written = self
            .inode
            .upgrade()
            .ok_or(SystemError::EIO)?
            .write_sync(offset, data)?;
        if written != data.len() {
            return Err(SystemError::EIO);
        }
        Ok(())
    }

    fn read_page(&self, index: usize, buf: &mut [u8]) -> Result<usize, SystemError> {
        let inode = self.inode.upgrade().ok_or(SystemError::EIO)?;
        inode.read_sync(index * MMArch::PAGE_SIZE, buf)
    }

    fn write_page(&self, index: usize, buf: &[u8]) -> Result<usize, SystemError> {
        let inode = self.inode.upgrade().ok_or(SystemError::EIO)?;
        inode.write_sync(index * MMArch::PAGE_SIZE, buf)
    }

    fn npages(&self) -> usize {
        let inode = match self.inode.upgrade() {
            Some(inode) => inode,
            None => return 0,
        };
        match inode.metadata() {
            Ok(metadata) => {
                let size = metadata.size.max(0) as usize;
                if size == 0 {
                    0
                } else {
                    (size + MMArch::PAGE_SIZE - 1) >> MMArch::PAGE_SHIFT
                }
            }
            Err(_) => 0,
        }
    }

    fn read_page_async(&self, index: usize, page: &Arc<Page>, waiter: &Arc<PageIoWaiter>) {
        let inode = self.inode.clone();
        let page = page.clone();
        let waiter_cb = waiter.clone();
        let work = Work::new(move || {
            let inode = match inode.upgrade() {
                Some(inode) => inode,
                None => {
                    waiter_cb.complete(Err(SystemError::EIO));
                    return;
                }
            };
            let mut guard = page.write();
            let dst = unsafe { guard.as_slice_mut() };
            let res = inode.read_sync(index * MMArch::PAGE_SIZE, dst);
            waiter_cb.complete(res);
        });
        schedule_pagecache_io(work);
    }

    fn write_page_async(&self, index: usize, page: &Arc<Page>, len: usize) -> Arc<PageIoWaiter> {
        let waiter = PageIoWaiter::new();
        let executor = self
            .inode
            .upgrade()
            .ok_or(SystemError::EIO)
            .and_then(|inode| match inode.fs().page_cache_writeback_domain() {
                Some(domain) => domain.writeback_executor(),
                None => unowned_writeback_executor(),
            });
        let executor = match executor {
            Ok(executor) => executor,
            Err(error) => {
                waiter.complete(Err(error));
                return waiter;
            }
        };
        let inode = self.inode.clone();
        let page = page.clone();
        let waiter_cb = waiter.clone();
        // This legacy entry has no batch permit. Retain the owned executor
        // until its queued waiter is completed even if the FS owner departs.
        let queued_executor = executor.clone();
        let work = Work::new(move || {
            let _executor = &queued_executor;
            let inode = match inode.upgrade() {
                Some(inode) => inode,
                None => {
                    waiter_cb.complete(Err(SystemError::EIO));
                    return;
                }
            };
            let data = {
                let guard = page.read();
                let src = unsafe { guard.as_slice() };
                let write_len = core::cmp::min(len, src.len());
                src[..write_len].to_vec()
            };
            let res = inode.write_sync(index * MMArch::PAGE_SIZE, &data);
            waiter_cb.complete(res);
        });
        schedule_pagecache_writeback(&executor, work);
        waiter
    }
}

#[derive(Debug)]
pub(super) struct TaggedWritebackSubmission {
    accepted: bool,
    epoch: u64,
    first_index: usize,
    last_index: usize,
}

#[derive(Clone, Copy, Debug)]
struct TaggedWritebackCursor {
    start_index: usize,
    frozen_end: usize,
    epoch: u64,
    cursor: usize,
}

#[derive(Debug)]
pub(super) struct TaggedWritebackIncarnationRetry {
    entry: Arc<PageEntry>,
    observed_incarnation: u64,
    inode: Weak<dyn IndexNode>,
    continuation: TaggedWritebackCursor,
}

#[derive(Debug)]
struct AsyncWritebackRetryTicket {
    executor: Weak<WritebackExecutor>,
    cache: Weak<PageCache>,
    epoch: u64,
    cancelled: AtomicBool,
    dispatches: AtomicUsize,
}

impl AsyncWritebackRetryTicket {
    fn new(executor: &Arc<WritebackExecutor>, cache: Weak<PageCache>, epoch: u64) -> Self {
        Self {
            executor: Arc::downgrade(executor),
            cache,
            epoch,
            cancelled: AtomicBool::new(false),
            dispatches: AtomicUsize::new(0),
        }
    }

    fn dispatch(self: &Arc<Self>, permit: AsyncWritebackPermit) {
        let previous = self.dispatches.fetch_add(1, Ordering::AcqRel);
        debug_assert_eq!(previous, 0, "async writeback retry ticket dispatched twice");
        if self.cancelled.load(Ordering::Acquire) {
            return;
        }
        let Some(cache) = self.cache.upgrade() else {
            return;
        };
        cache
            .manager
            .resume_tagged_writeback_budget_retry(&cache, self, permit);
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum TaggedWritebackBudgetRetryState {
    Queued,
    Granted,
}

#[derive(Debug)]
pub(super) struct TaggedWritebackBudgetRetry {
    ticket: Arc<AsyncWritebackRetryTicket>,
    inode: Option<Weak<dyn IndexNode>>,
    pub(super) start_index: usize,
    pub(super) frozen_end: usize,
    cursor: usize,
    state: TaggedWritebackBudgetRetryState,
}

impl Drop for PageCache {
    fn drop(&mut self) {
        // Detach before taking writeback locks, including the no-retry path.
        super::unregister_page_cache(self);
        // Publish all cancellations before touching the executor. Move the
        // existing table out so the last reference never allocates a batch.
        let retries = {
            let mut pending = self.tagged_writeback_budget_retries.lock();
            if pending.is_empty() {
                return;
            }
            for retry in pending.values() {
                retry.ticket.cancelled.store(true, Ordering::Release);
            }
            core::mem::take(&mut *pending)
        };
        for retry in retries.into_values() {
            let ticket = retry.ticket;
            if let Some(executor) = ticket.executor.upgrade() {
                executor.cancel_retry(&ticket);
            }
        }
    }
}

/// RAII guard: ensures that a page entering Writeback state always calls
/// `finish_writeback_entry` on any early-exit path, preventing pages from
/// permanently stuck in Writeback.
struct WritebackGuard {
    cache: Arc<PageCache>,
    page_index: usize,
    entry: Arc<PageEntry>,
    page: Arc<Page>,
    disarmed: bool,
    remaining_blocks: u8,
}

impl WritebackGuard {
    fn new(
        cache: Arc<PageCache>,
        page_index: usize,
        entry: Arc<PageEntry>,
        page: Arc<Page>,
        remaining_blocks: u8,
    ) -> Self {
        Self {
            cache,
            page_index,
            entry,
            page,
            disarmed: false,
            remaining_blocks,
        }
    }

    /// Called on successful writeback completion to prevent Drop from re-processing.
    fn disarm(&mut self) {
        self.disarmed = true;
    }
}

impl Drop for WritebackGuard {
    fn drop(&mut self) {
        if !self.disarmed {
            // Page stuck in Writeback due to unexpected error; revert to Dirty for retry.
            PageCacheManager::cancel_writeback_entry(
                self.cache.clone(),
                self.page_index,
                self.entry.clone(),
                self.page.clone(),
                self.remaining_blocks,
            );
        }
    }
}

pub(super) struct ClaimedWritebackBatch {
    cache: Arc<PageCache>,
    _domain_io: Option<super::PageCacheDomainIoPermit>,
    backend: Option<Arc<dyn PageCacheBackend>>,
    first_index: usize,
    pub(super) descriptor: PageCacheWritebackDescriptor,
    submission: Option<Box<dyn PageCacheWritebackSubmission>>,
    retry_writeback_tag: Option<u64>,
    writeback_incarnation: u64,
    entries: Vec<(usize, Arc<PageEntry>, Arc<Page>)>,
    guards: Vec<WritebackGuard>,
    source: Option<MemoryIoSource>,
    data: Vec<u8>,
}

#[derive(Clone, Copy)]
pub(super) struct WritebackBatchRange {
    start_index: usize,
    end_index: usize,
}

impl WritebackBatchRange {
    pub(super) const fn new(start_index: usize, end_index: usize) -> Self {
        Self {
            start_index,
            end_index,
        }
    }
}

/// Internal result of inspecting one dirty run.  A deferred claim has not
/// altered any page state, while a deferred submission has already restored
/// its claimed batch to Dirty.
///
/// Keep the claimed batch inline. It is consumed immediately and already
/// owns the buffers used by writeback; boxing it would add an allocation to
/// every actual I/O batch and deepen the PageCache/workqueue auto-trait cycle.
#[allow(clippy::large_enum_variant)]
pub(super) enum WritebackClaimOutcome {
    NoBatch,
    Claimed(ClaimedWritebackBatch),
    Deferred(Arc<dyn PageCacheWritebackProgress>),
    /// The failed claim or batch has already published the error to the
    /// mapping and superblock. Frozen generations must retire their
    /// remaining tags without reporting it again.
    FailedRecorded(SystemError),
}

pub(super) enum WritebackSubmitOutcome {
    Completed,
    Submitted,
    Failed(SystemError),
    Deferred(Arc<dyn PageCacheWritebackProgress>),
}

enum WritebackNextBatchOutcome {
    NoBatch,
    /// A batch was completed or accepted; range waits own completion.
    Progress,
    Deferred(Arc<dyn PageCacheWritebackProgress>),
    FailedRecorded(SystemError),
}

/// Result of one non-blocking filesystem-driven writeback attempt.
///
/// This deliberately does not expose the deferred ticket: the filesystem
/// progress producer already owns the obligation which caused the attempt and
/// must reschedule itself without ever waiting on that same ticket.
pub(crate) enum PageCacheWritebackDispatchOutcome {
    Idle,
    Progress,
    Deferred,
    FailedRecorded(SystemError),
}

enum TaggedWritebackSearch {
    Done,
    Advance(usize),
    Target {
        index: usize,
        entry: Arc<PageEntry>,
        end: usize,
    },
}

impl PageCacheWritebackRange {
    /// Wait until every page frozen by this range has returned from its
    /// backend writeout start path or has terminally retired. This is Linux's
    /// `WAIT_BEFORE|WRITE` boundary: it does not add a second wait for an
    /// already-published Writeback request, although a Legacy backend whose
    /// `write_pages()` itself is synchronous can make its start path wait.
    pub fn wait_for_submission(&self) -> Result<(), SystemError> {
        let cache = self.cache.upgrade().ok_or(SystemError::EIO)?;
        PageCacheManager::wait_tagged_writeback_submission(
            &cache,
            self.start_index,
            self.frozen_end
                .unwrap_or(self.start_index.saturating_sub(1)),
            self.epoch,
        )
    }

    /// Wait until every page tagged by this or an earlier still-pending range
    /// in the requested interval has either been submitted or terminally
    /// completed, and then wait for the resulting writeback I/O.
    pub fn wait_for_completion(&self) -> Result<(), SystemError> {
        let cache = self.cache.upgrade().ok_or(SystemError::EIO)?;
        PageCacheManager::wait_tagged_writeback_range(
            &cache,
            self.start_index,
            self.frozen_end,
            self.writeback_frontier,
            self.epoch,
        )
    }
}

impl PageCacheManager {
    pub(crate) fn start_sync_for_domain(
        &self,
    ) -> Result<Option<PageCacheDomainWriteback>, SystemError> {
        let cache = self.upgrade()?;
        if !cache.supports_writeback() {
            return Ok(None);
        }

        // A domain snapshot pins the mapping, not its inode. Take our own
        // pin before completion can detach the last dirty owner. A mapping
        // cleaned since the snapshot needs no inode lookup at all.
        let inner = cache.inner.lock();
        if inner.dirty_pages.is_empty() && inner.writeback_pages.is_empty() {
            return Ok(None);
        }
        let inode = cache
            .inode()
            .and_then(|inode| inode.upgrade())
            .ok_or(SystemError::EIO)?;
        let retention = InodeRetentionGuard::new(inode.clone(), InodeRetentionKind::AsyncWork);
        drop(inner);
        let retention = retention?;
        let error_since = cache.sample_writeback_error();
        let started = self.start_writeback_range_impl(
            0,
            usize::MAX,
            || Ok(()),
            crate::sched::sched_yield,
            true,
        )?;
        Ok(Some(PageCacheDomainWriteback {
            cache,
            inode,
            _retention: retention,
            started,
            error_since,
        }))
    }

    fn lock_writeback_protocol(
        cache: &PageCache,
        protocol: PageCacheWritebackProtocol,
    ) -> Result<(), SystemError> {
        let expected = match protocol {
            PageCacheWritebackProtocol::Legacy => PageCacheWritebackProtocolState::Legacy as u8,
            PageCacheWritebackProtocol::Token => PageCacheWritebackProtocolState::Token as u8,
        };
        let mut observed = cache.writeback_protocol.load(Ordering::Acquire);
        loop {
            if observed == expected {
                return Ok(());
            }
            if observed != PageCacheWritebackProtocolState::Unset as u8 {
                // This must be checked before entering the backend bind hook.
                // A Submission result may already own a private reservation,
                // and turning that contract violation into an assert here
                // would leak it outside PageCache's cancellation boundary.
                return Err(SystemError::EIO);
            }
            match cache.writeback_protocol.compare_exchange_weak(
                observed,
                expected,
                Ordering::AcqRel,
                Ordering::Acquire,
            ) {
                Ok(_) => return Ok(()),
                Err(current) => observed = current,
            }
        }
    }

    pub(super) fn claim_next_writeback_batch(
        cache: &Arc<PageCache>,
        start_index: usize,
        end_index: usize,
        file_size: usize,
        required_first: Option<(usize, &Arc<PageEntry>, u64)>,
        bind_submission: bool,
        admitted: Option<&super::PageCacheDomainIoPermit>,
    ) -> Result<WritebackClaimOutcome, SystemError> {
        if !cache.supports_writeback() {
            return Ok(WritebackClaimOutcome::NoBatch);
        }
        let domain_io = match admitted {
            Some(permit) => Some(permit.derive()),
            None => cache.try_acquire_domain_io()?,
        };
        if start_index > end_index {
            return Ok(WritebackClaimOutcome::NoBatch);
        }
        // A tagged claim changes the wait predicate from
        // `Dirty(tagged)` to `Writeback(submission-record)`.  Serialize that
        // hand-off with the same lock used by waiters and generation tagging:
        // exposing a cleared tag before the record exists would let a
        // concurrent WAIT_BEFORE observe a false completed predicate.
        let _tagged_writeback_transition = required_first
            .as_ref()
            .map(|_| cache.tagged_writeback_lock.lock());
        let backend = cache.backend();
        if !bind_submission
            && (cache.writeback_protocol.load(Ordering::Acquire)
                == PageCacheWritebackProtocolState::Token as u8
                || backend.as_ref().is_some_and(|backend| {
                    backend.writeback_submission_protocol() == PageCacheWritebackProtocol::Token
                }))
        {
            // Launder/stable-size callers do not hold the token admission
            // contract. A mapping which has opted into (or declares) ordered
            // tokens must never silently fall back to write_pages() through
            // that side path, even before its first normal bind.
            return Err(SystemError::EIO);
        }
        // Locate only the prospective first page while holding PageCache
        // inner, then release it before asking an ordered backend for a
        // queue-aware bound. The full selector below revalidates this exact
        // identity, state and tag before publishing any Writeback state.
        let first_candidate = {
            let inner = cache.inner.lock();
            if let Some((required_index, required_entry, epoch)) = required_first {
                let Some(current) = inner.pages.get(&required_index) else {
                    return Ok(WritebackClaimOutcome::NoBatch);
                };
                if required_index < start_index
                    || required_index > end_index
                    || !Arc::ptr_eq(current, required_entry)
                    || !inner.dirty_pages.contains(&required_index)
                    || current.writeback_tag() != epoch
                    || !matches!(
                        current.state(),
                        PageState::UpToDate | PageState::Dirty | PageState::Error
                    )
                {
                    return Ok(WritebackClaimOutcome::NoBatch);
                }
                Some((required_index, current.clone()))
            } else {
                inner
                    .dirty_pages
                    .range(start_index..=end_index)
                    .find_map(|index| {
                        let entry = inner.pages.get(index)?;
                        (entry.writeback_tag() == 0
                            && matches!(
                                entry.state(),
                                PageState::UpToDate | PageState::Dirty | PageState::Error
                            ))
                        .then(|| (*index, entry.clone()))
                    })
            }
        };
        let Some((prospective_first_index, prospective_first_entry)) = first_candidate else {
            return Ok(WritebackClaimOutcome::NoBatch);
        };
        let reported_pages = match backend.as_ref() {
            Some(backend) => backend.write_batch_pages_from(prospective_first_index)?,
            None => 1,
        };
        if reported_pages == 0 {
            return Err(SystemError::EIO);
        }
        let batch_pages = reported_pages.min(64);
        let max_data_len = batch_pages
            .checked_mul(MMArch::PAGE_SIZE)
            .ok_or(SystemError::EOVERFLOW)?;
        let token_protocol = bind_submission
            && backend.as_ref().is_some_and(|backend| {
                backend.writeback_submission_protocol() == PageCacheWritebackProtocol::Token
            });

        let mut candidates = Vec::new();
        candidates
            .try_reserve_exact(batch_pages)
            .map_err(|_| SystemError::ENOMEM)?;
        let mut prepared = Vec::new();
        let mut guards = Vec::new();
        let mut data = Vec::new();
        let mut dirty_certificates = Vec::new();
        prepared
            .try_reserve_exact(batch_pages)
            .map_err(|_| SystemError::ENOMEM)?;
        guards
            .try_reserve_exact(batch_pages)
            .map_err(|_| SystemError::ENOMEM)?;
        data.try_reserve_exact(max_data_len)
            .map_err(|_| SystemError::ENOMEM)?;
        if token_protocol {
            dirty_certificates
                .try_reserve_exact(batch_pages)
                .map_err(|_| SystemError::ENOMEM)?;
        }

        let (first_index, descriptor, submission, writeback_incarnation) = {
            let mut inner = cache.inner.lock();
            if let Some((required_index, required_entry, epoch)) = required_first {
                let Some(current) = inner.pages.get(&required_index) else {
                    return Ok(WritebackClaimOutcome::NoBatch);
                };
                if required_index < start_index
                    || required_index > end_index
                    || !Arc::ptr_eq(current, required_entry)
                    || !inner.dirty_pages.contains(&required_index)
                    || current.writeback_tag() != epoch
                    || !matches!(
                        current.state(),
                        PageState::UpToDate | PageState::Dirty | PageState::Error
                    )
                {
                    return Ok(WritebackClaimOutcome::NoBatch);
                }
            }
            let mut expected = None;
            for index in inner.dirty_pages.range(start_index..=end_index) {
                if candidates.len() == batch_pages {
                    break;
                }
                let Some(entry) = inner.pages.get(index).cloned() else {
                    if candidates.is_empty() {
                        continue;
                    }
                    break;
                };
                let eligible = matches!(
                    entry.state(),
                    PageState::UpToDate | PageState::Dirty | PageState::Error
                );
                let tagged = required_first
                    .map(|(_, _, epoch)| entry.writeback_tag() == epoch)
                    .unwrap_or_else(|| entry.writeback_tag() == 0);
                if !eligible || !tagged {
                    if candidates.is_empty() {
                        continue;
                    }
                    break;
                }
                if let Some(expected) = expected {
                    if *index != expected {
                        break;
                    }
                }
                candidates.push((*index, entry));
                expected = index.checked_add(1);
            }
            let Some((first_index, _)) = candidates.first() else {
                return Ok(WritebackClaimOutcome::NoBatch);
            };
            let first_index = *first_index;
            if first_index != prospective_first_index
                || !Arc::ptr_eq(&candidates[0].1, &prospective_first_entry)
            {
                return Ok(WritebackClaimOutcome::NoBatch);
            }

            // Validate every fallible condition before publishing any member
            // as Writeback.  The state/identity recheck and dirty-set removal
            // below then happen under this same inner critical section.
            for (page_index, entry) in candidates.iter() {
                page_index
                    .checked_mul(MMArch::PAGE_SIZE)
                    .ok_or(SystemError::EOVERFLOW)?;
                let Some(current) = inner.pages.get(page_index) else {
                    return Ok(WritebackClaimOutcome::NoBatch);
                };
                if !Arc::ptr_eq(current, entry) {
                    return Ok(WritebackClaimOutcome::NoBatch);
                }
                if current.state() == PageState::Error {
                    return Err(SystemError::EIO);
                }
            }

            let last_index = candidates
                .last()
                .map(|(index, _)| *index)
                .expect("non-empty writeback candidate lost its tail");
            let first_offset = first_index
                .checked_mul(MMArch::PAGE_SIZE)
                .ok_or(SystemError::EOVERFLOW)?;
            let end_offset = last_index
                .checked_add(1)
                .and_then(|index| index.checked_mul(MMArch::PAGE_SIZE))
                .ok_or(SystemError::EOVERFLOW)?;
            let covered_bytes = end_offset
                .checked_sub(first_offset)
                .ok_or(SystemError::EOVERFLOW)?;
            let valid_bytes = file_size.saturating_sub(first_offset).min(covered_bytes);
            // Only a non-empty Token-protocol descriptor needs a generation:
            // generic/FUSE/eager-ext4 Legacy writeback neither binds nor
            // carries a submission token. The protocol is locked before the
            // generation is allocated so a backend cannot make this decision
            // after it has observed a descriptor.
            let token_protocol = match (bind_submission, backend.as_ref(), valid_bytes) {
                (true, Some(backend), valid_bytes) if valid_bytes != 0 => {
                    let protocol = backend.writeback_submission_protocol();
                    Self::lock_writeback_protocol(cache, protocol)?;
                    Some(protocol)
                }
                _ => None,
            };
            let writeback_generation = if token_protocol == Some(PageCacheWritebackProtocol::Token)
            {
                inner.allocate_writeback_generation()?
            } else {
                0
            };
            if token_protocol == Some(PageCacheWritebackProtocol::Token) {
                for (page_index, entry) in candidates.iter() {
                    dirty_certificates
                        .push(entry.current_dirty_certificate(cache.instance_id, *page_index)?);
                }
            }
            let claim_descriptor = PageCacheWritebackDescriptor {
                first_index,
                last_index,
                file_size,
                valid_bytes,
                writeback_generation,
                dirty_certificates,
            };

            // The backend's binding hook runs only after every PageCache
            // fallible precondition above has succeeded, but before any
            // Dirty page is published as Writeback.  Backends which return a
            // token have already entered write admission through the caller;
            // they may update their own small in-memory state here but must
            // not wait for PageCache or admission locks.
            let claim_submission = match (bind_submission, backend.as_ref()) {
                // A page wholly beyond the stable EOF still needs the normal
                // Dirty -> Writeback -> clean retirement, but it has no
                // payload to map or submit.  Do not delegate this case to a
                // filesystem hook: a buggy delayed-allocation backend must
                // not be able to manufacture a reservation token for it.
                (true, Some(_)) if claim_descriptor.valid_bytes() == 0 => None,
                (true, Some(backend)) => {
                    // The mode is a stable mapping capability, so check and
                    // lock it before the hook can manufacture a private
                    // token.  A backend which violates its own declaration
                    // is rejected as EIO while admission is still held.
                    let protocol = token_protocol
                        .expect("non-empty bind must have locked its writeback protocol");
                    match (
                        protocol,
                        backend.bind_writeback_submission(&claim_descriptor)?,
                    ) {
                        (
                            PageCacheWritebackProtocol::Legacy,
                            PageCacheWritebackBindResult::Legacy,
                        ) => None,
                        (
                            PageCacheWritebackProtocol::Token,
                            PageCacheWritebackBindResult::Submission(submission),
                        ) => Some(submission),
                        (
                            PageCacheWritebackProtocol::Token,
                            PageCacheWritebackBindResult::Deferred(progress),
                        ) => return Ok(WritebackClaimOutcome::Deferred(progress)),
                        (_, PageCacheWritebackBindResult::DomainFailed(error)) => {
                            cache.record_terminal_writeback_error(error.clone());
                            return Ok(WritebackClaimOutcome::FailedRecorded(error));
                        }
                        (
                            PageCacheWritebackProtocol::Legacy,
                            PageCacheWritebackBindResult::Submission(submission),
                        ) => {
                            submission.cancel(
                                PageCacheWritebackCancellationContext::BeforeSubmitWithAdmission,
                            );
                            return Err(SystemError::EIO);
                        }
                        (
                            PageCacheWritebackProtocol::Legacy,
                            PageCacheWritebackBindResult::Deferred(_),
                        )
                        | (
                            PageCacheWritebackProtocol::Token,
                            PageCacheWritebackBindResult::Legacy,
                        ) => return Err(SystemError::EIO),
                    }
                }
                _ => None,
            };

            let writeback_incarnation = inner.allocate_writeback_incarnation()?;
            for (page_index, entry) in candidates.drain(..) {
                let old_state = entry.state();
                if old_state == PageState::UpToDate {
                    entry.account_state_transition(PageState::UpToDate, PageState::Dirty);
                    entry.set_state(PageState::Dirty);
                }
                debug_assert_eq!(entry.state(), PageState::Dirty);
                entry
                    .writeback_incarnation
                    .store(writeback_incarnation, Ordering::Release);
                entry.set_state(PageState::Writeback);
                if required_first.is_some() {
                    entry.set_writeback_tag(0);
                }
                entry.account_state_transition(PageState::Dirty, PageState::Writeback);
                inner.set_index(page_index, 2, true);
                inner.set_index(page_index, 1, false);
                let page = entry.page.clone();
                guards.push(WritebackGuard::new(
                    cache.clone(),
                    page_index,
                    entry.clone(),
                    page.clone(),
                    {
                        let blocks = entry.dirty_blocks.swap(0, Ordering::Relaxed);
                        if blocks == 0
                            && backend.as_ref().is_none_or(|backend| {
                                backend.cache_block_size() == MMArch::PAGE_SIZE
                            })
                        {
                            super::ALL_BLOCKS
                        } else {
                            blocks
                        }
                    },
                ));
                prepared.push((page_index, entry, page));
            }
            (
                first_index,
                claim_descriptor,
                claim_submission,
                writeback_incarnation,
            )
        };

        let retry_writeback_tag = required_first.map(|(_, _, epoch)| epoch);
        if retry_writeback_tag.is_some() {
            // Publish the record before notifying the tag clear.  The
            // transition lock above is also held by the waiter predicate, so
            // it cannot observe a moment in which this tagged batch is
            // neither Dirty-tagged nor represented by a pending record.
            Self::begin_tagged_writeback_submission_locked(
                cache,
                retry_writeback_tag,
                first_index,
                descriptor.last_index(),
            );
            Self::notify_tagged_writeback_progress(cache);
        }
        Ok(WritebackClaimOutcome::Claimed(ClaimedWritebackBatch {
            cache: cache.clone(),
            _domain_io: domain_io,
            backend,
            first_index,
            descriptor,
            submission,
            retry_writeback_tag,
            writeback_incarnation,
            entries: prepared,
            source: None,
            guards,
            data,
        }))
    }

    pub(super) fn complete_writeback_batch(
        batch: ClaimedWritebackBatch,
        result: Result<(), SystemError>,
    ) -> Result<(), SystemError> {
        if let Err(error) = result.as_ref() {
            batch
                .cache
                .record_writeback_error_with_superblock(error.clone());
        }
        Self::finish_writeback_batch_entries(batch, result)
    }

    fn finish_writeback_batch_entries(
        mut batch: ClaimedWritebackBatch,
        result: Result<(), SystemError>,
    ) -> Result<(), SystemError> {
        let mut first_error = result.as_ref().err().cloned();
        for (guard, (page_index, entry, page)) in
            batch.guards.iter_mut().zip(batch.entries.drain(..))
        {
            guard.disarm();
            if let Err(error) = Self::finish_writeback_entry_state(
                batch.cache.clone(),
                page_index,
                entry,
                page,
                result.clone(),
                false,
                guard.remaining_blocks,
            ) {
                first_error.get_or_insert(error);
            }
        }
        first_error.map_or(Ok(()), Err)
    }

    fn finish_submitted_writeback(
        batch: ClaimedWritebackBatch,
        result: Result<(), SystemError>,
        recorded: bool,
    ) {
        let cache = batch.cache.clone();
        let epoch = batch.retry_writeback_tag;
        let first = batch.first_index;
        let last = batch.descriptor.last_index();
        // Publish page state and errseq before retiring the exact tagged
        // completion obligation. No filesystem or completion-state lock is held.
        let _ = if recorded {
            Self::finish_writeback_batch_entries(batch, result)
        } else {
            Self::complete_writeback_batch(batch, result)
        };
        Self::finish_tagged_writeback_submission(&cache, epoch, first, last);
    }

    /// Return an intentionally deferred batch to the Dirty set without
    /// reporting a writeback error.  The submission token has already
    /// finalized its filesystem-private claim and supplied the progress ticket
    /// which permits a later retry.
    ///
    /// All page flags are restored before the single `inner` critical section
    /// publishes *any* member as Dirty.  This is important for a filesystem
    /// token whose descriptor names one queue-head segment: exposing a Dirty
    /// prefix while the suffix is still Writeback would let a concurrent
    /// claim split that segment.  The page -> inner lock order is the same as
    /// ordinary completion; the transition is merely batched between those
    /// two phases.
    fn defer_writeback_batch(mut batch: ClaimedWritebackBatch) {
        // Capture the batch identity being retired before publishing Dirty. A
        // successor claim may allocate a new incarnation immediately after
        // the inner lock is released, and retries for the old owner must not
        // be mistaken for that successor.
        let completed_incarnation = batch.writeback_incarnation;
        for (guard, (_page_index, _entry, page)) in
            batch.guards.iter_mut().zip(batch.entries.iter())
        {
            guard.disarm();
            // A defer has performed no successful I/O.  In particular, it
            // must not erase PG_ERROR left by an earlier terminal submission;
            // only a later successful completion may acknowledge that bit.
            page.write().add_flags(PageFlags::PG_DIRTY);
        }

        {
            let mut inner = batch.cache.inner.lock();
            for ((page_index, entry, _page), guard) in batch.entries.iter().zip(batch.guards.iter())
            {
                Self::redirty_writeback_entry_locked(
                    &mut inner,
                    *page_index,
                    entry,
                    guard.remaining_blocks,
                );
                if let Some(tag) = batch.retry_writeback_tag {
                    entry.set_writeback_tag(tag);
                }
            }
        }

        for (_page_index, entry, _page) in batch.entries.drain(..) {
            entry.notify_waiters();
            Self::dispatch_writeback_incarnation_retries(
                &batch.cache,
                &entry,
                completed_incarnation,
            );
        }
    }

    /// Resolve a bound filesystem submission with its exact PageCache lock
    /// context. The context is selected by the caller's state machine, never
    /// inferred by a token from a generic "after admission" label.
    fn cancel_submission(
        batch: &mut ClaimedWritebackBatch,
        context: PageCacheWritebackCancellationContext,
    ) {
        if let Some(submission) = batch.submission.take() {
            submission.cancel(context);
        }
    }

    pub(super) fn snapshot_writeback_batch(
        batch: &mut ClaimedWritebackBatch,
    ) -> Result<(), SystemError> {
        for (position, ((page_index, entry, page), guard)) in
            batch.entries.iter().zip(batch.guards.iter()).enumerate()
        {
            let page_start = page_index
                .checked_mul(MMArch::PAGE_SIZE)
                .ok_or(SystemError::EOVERFLOW)?;
            let len = batch
                .descriptor
                .file_size()
                .saturating_sub(page_start)
                .min(MMArch::PAGE_SIZE);
            // Every entry in this batch has already transitioned from Dirty
            // to Writeback.  Even when a concurrent size change leaves the
            // page wholly beyond the stable EOF, complete the dirty snapshot
            // transition so completion can retire it instead of observing
            // PG_DIRTY and requeueing it forever.  A zero length only omits
            // payload; it does not undo the claimed writeback state.
            batch.cache.mkclean_page(*page_index, false)?;
            let mut page_guard = page.write();
            // Submission must not reacquire a page lock. Preserve the first
            // owner even for an empty payload or an uncharged first page.
            if position == 0 {
                batch.source = page_guard
                    .memory_account()
                    .zip(entry.storage.object_account())
                    .map(|(account, objects)| MemoryIoSource::from_owners(account, objects));
            }
            // A front writer and this clear-for-I/O transition both hold the
            // exact page lock.  Recheck dirty-set membership under `inner`
            // before clearing: if a writer already published a successor
            // incarnation after this batch claimed the old one, its PG_DIRTY
            // must remain set for the next writeback scan.
            let has_successor = {
                let inner = batch.cache.inner.lock();
                inner
                    .pages
                    .get(page_index)
                    .is_some_and(|current| Arc::ptr_eq(current, entry))
                    && inner.dirty_pages.contains(page_index)
            };
            if !has_successor {
                page_guard.remove_flags(PageFlags::PG_DIRTY);
            }
            if len == 0 {
                continue;
            }
            if guard.remaining_blocks & !entry.valid_blocks.load(Ordering::Acquire) != 0 {
                return Err(SystemError::EIO);
            }
            let src = unsafe { page_guard.as_slice() };
            batch.data.extend_from_slice(&src[..len]);
        }
        Ok(())
    }

    /// Submit an already snapshotted batch.  This function must never acquire
    /// invalidate/admission locks: async callers may run after a truncate has
    /// started waiting for the published Writeback entries.
    pub(super) fn submit_writeback_batch(
        mut batch: ClaimedWritebackBatch,
    ) -> Result<WritebackSubmitOutcome, SystemError> {
        // A worker's actual cgroup is not the producer of these dirty pages.
        // Keep the first page/entry's existing receipts as the allocation
        // source for stacked lower I/O, matching Linux's first-bio choice.
        // Mixed-owner batches do not migrate already charged upper pages.
        let _source_scope = batch.source.as_ref().map(MemoryIoSource::enter);
        let submission = batch.submission.take();
        let submission_cache = batch.cache.clone();
        let submission_epoch = batch.retry_writeback_tag;
        let submission_first = batch.first_index;
        let submission_last = batch.descriptor.last_index();
        let result = if let Some(submission) = submission {
            assert_eq!(
                batch.data.len(),
                batch.descriptor.valid_bytes(),
                "writeback snapshot violated its stable descriptor"
            );
            submission.submit(&batch.descriptor, &batch.data)
        } else if batch.data.is_empty() {
            Ok(PageCacheWritebackSubmitResult::Completed)
        } else if let Some(backend) = batch.backend.as_ref() {
            let result = if backend.cache_block_size() < MMArch::PAGE_SIZE {
                let mut result = Ok(());
                for ((page_index, _, _), guard) in batch.entries.iter().zip(batch.guards.iter_mut())
                {
                    let start = (page_index - batch.first_index) * MMArch::PAGE_SIZE;
                    if start >= batch.data.len() {
                        guard.remaining_blocks = 0;
                        continue;
                    }
                    let end = (start + MMArch::PAGE_SIZE).min(batch.data.len());
                    if let Err(error) = backend.write_page_blocks(
                        *page_index,
                        &batch.data[start..end],
                        &mut guard.remaining_blocks,
                    ) {
                        result = Err(error);
                        break;
                    }
                }
                result
            } else {
                backend.write_pages(batch.first_index, &batch.data)
            };
            result.map(|_| PageCacheWritebackSubmitResult::Completed)
        } else {
            let inode = batch
                .cache
                .inode()
                .and_then(|inode| inode.upgrade())
                .ok_or(SystemError::EIO);
            let offset = batch
                .first_index
                .checked_mul(MMArch::PAGE_SIZE)
                .ok_or(SystemError::EOVERFLOW);
            match (inode, offset) {
                (Ok(inode), Ok(offset)) => inode
                    .write_direct(
                        offset,
                        batch.data.len(),
                        &batch.data,
                        Mutex::new(FilePrivateData::Unused).lock(),
                    )
                    .and_then(|written| {
                        if written == batch.data.len() {
                            Ok(())
                        } else {
                            Err(SystemError::EIO)
                        }
                    })
                    .map(|_| PageCacheWritebackSubmitResult::Completed),
                (Err(error), _) | (_, Err(error)) => Err(error),
            }
        };
        match result {
            Ok(PageCacheWritebackSubmitResult::Completed) => {
                let completion = Self::complete_writeback_batch(batch, Ok(()));
                // A legacy write_pages() reports a synchronous start error
                // only on return. Keep the record through completion so
                // WAIT_BEFORE|WRITE observes the result it asked us to start.
                // Plain WRITE still returns promptly because this entire
                // path runs in a worker.
                Self::finish_tagged_writeback_submission(
                    &submission_cache,
                    submission_epoch,
                    submission_first,
                    submission_last,
                );
                completion?;
                Ok(WritebackSubmitOutcome::Completed)
            }
            Ok(PageCacheWritebackSubmitResult::Submitted(completion)) => {
                // Publish acceptance before registration: an already-complete
                // handle may immediately retire the same tagged record.
                Self::accept_tagged_writeback_submission(
                    &submission_cache,
                    submission_epoch,
                    submission_first,
                    submission_last,
                );
                completion.register(batch);
                Ok(WritebackSubmitOutcome::Submitted)
            }
            Ok(PageCacheWritebackSubmitResult::Deferred(progress)) => {
                Self::defer_writeback_batch(batch);
                Self::finish_tagged_writeback_submission(
                    &submission_cache,
                    submission_epoch,
                    submission_first,
                    submission_last,
                );
                Ok(WritebackSubmitOutcome::Deferred(progress))
            }
            Ok(PageCacheWritebackSubmitResult::Failed {
                error,
                notification,
            }) => {
                submission_cache.record_writeback_error_with_superblock(error.clone());
                notification.error_recorded(&error);
                let completion = Self::finish_writeback_batch_entries(batch, Err(error.clone()));
                Self::finish_tagged_writeback_submission(
                    &submission_cache,
                    submission_epoch,
                    submission_first,
                    submission_last,
                );
                debug_assert!(completion.is_err());
                Ok(WritebackSubmitOutcome::Failed(error))
            }
            Ok(PageCacheWritebackSubmitResult::FailedRecorded(error)) => {
                Self::finish_submitted_writeback(batch, Err(error.clone()), true);
                Ok(WritebackSubmitOutcome::Failed(error))
            }
            Ok(PageCacheWritebackSubmitResult::Retryable(error)) if submission_epoch.is_none() => {
                // Return the start error to the caller without manufacturing
                // a completion error. A tagged request still owes WAIT_AFTER
                // a report, so it follows the recorded failure path below.
                Self::defer_writeback_batch(batch);
                Err(error)
            }
            Err(error) | Ok(PageCacheWritebackSubmitResult::Retryable(error)) => {
                // Completion deliberately reports the supplied terminal
                // error after it has restored every page to Dirty. That
                // return value is not a second failure of cleanup: consume
                // it here so callers can distinguish one recorded backend
                // error (`Failed`) from an internal PageCache failure.
                let completion = Self::complete_writeback_batch(batch, Err(error.clone()));
                Self::finish_tagged_writeback_submission(
                    &submission_cache,
                    submission_epoch,
                    submission_first,
                    submission_last,
                );
                debug_assert!(completion.is_err());
                Ok(WritebackSubmitOutcome::Failed(error))
            }
        }
    }

    fn claim_and_snapshot_with_stable_size(
        cache: &Arc<PageCache>,
        start_index: usize,
        end_index: usize,
        file_size: usize,
    ) -> Result<WritebackClaimOutcome, SystemError> {
        let _invalidate = cache.invalidate_read();
        Self::claim_and_snapshot_locked(cache, start_index, end_index, file_size, false)
    }

    /// Complete a claimed batch which has failed after Dirty -> Writeback was
    /// already published.  The terminal error is recorded exactly once here;
    /// callers receive `FailedRecorded` so tagged writeback can retire its
    /// generation without treating this as a bind-before-publication error.
    fn fail_claimed_batch_with_recorded_error(
        mut batch: ClaimedWritebackBatch,
        error: SystemError,
        cancellation_context: PageCacheWritebackCancellationContext,
    ) -> WritebackClaimOutcome {
        let submission_cache = batch.cache.clone();
        let submission_epoch = batch.retry_writeback_tag;
        let submission_first = batch.first_index;
        let submission_last = batch.descriptor.last_index();
        Self::cancel_submission(&mut batch, cancellation_context);
        let completion = Self::complete_writeback_batch(batch, Err(error.clone()));
        // The record was installed together with the tag clear, before
        // snapshotting. Retire it after PageCache completion and errseq
        // publication so a waiter cannot be stranded on a batch that will
        // never reach a worker.
        Self::finish_tagged_writeback_submission(
            &submission_cache,
            submission_epoch,
            submission_first,
            submission_last,
        );
        match completion {
            Err(completion_error) => {
                debug_assert_eq!(completion_error, error);
            }
            Ok(()) => panic!("failed writeback batch completed without an error"),
        }
        WritebackClaimOutcome::FailedRecorded(error)
    }

    /// Turn a backend admission error into an explicit completed failure when
    /// its callback had already bound a token.  A backend may discover an
    /// unlock/final-validation error only after the callback returns; at this
    /// point backend admission is no longer held, so the token must use its
    /// post-admission finalizer rather than be dropped unresolved.
    fn fail_claim_after_admission_error(
        claim: WritebackClaimOutcome,
        error: SystemError,
        cancellation_context: PageCacheWritebackCancellationContext,
    ) -> Result<WritebackClaimOutcome, SystemError> {
        match claim {
            WritebackClaimOutcome::Claimed(batch) => Ok(
                Self::fail_claimed_batch_with_recorded_error(batch, error, cancellation_context),
            ),
            // No Dirty -> Writeback transition was published, so this stays
            // a normal admission/bind error for the caller to report.
            WritebackClaimOutcome::NoBatch | WritebackClaimOutcome::Deferred(_) => Err(error),
            WritebackClaimOutcome::FailedRecorded(recorded) => {
                // A snapshot failure was already fully completed and
                // recorded inside the callback. A later backend error must
                // not manufacture a second error event for that batch.
                Ok(WritebackClaimOutcome::FailedRecorded(recorded))
            }
        }
    }

    /// Run a snapshot action after a claim and retain its token cleanup as a
    /// PageCache-owned state transition. The explicit cancellation context is
    /// selected solely by the PageCache lock state, never by a token.
    fn snapshot_claimed_batch_with(
        claim: WritebackClaimOutcome,
        snapshot: impl FnOnce(&mut ClaimedWritebackBatch) -> Result<(), SystemError>,
        cancellation_context: PageCacheWritebackCancellationContext,
    ) -> Result<WritebackClaimOutcome, SystemError> {
        let mut batch = match claim {
            WritebackClaimOutcome::Claimed(batch) => batch,
            WritebackClaimOutcome::NoBatch => return Ok(WritebackClaimOutcome::NoBatch),
            WritebackClaimOutcome::Deferred(progress) => {
                return Ok(WritebackClaimOutcome::Deferred(progress));
            }
            WritebackClaimOutcome::FailedRecorded(error) => {
                return Ok(WritebackClaimOutcome::FailedRecorded(error));
            }
        };
        if let Err(error) = snapshot(&mut batch) {
            return Ok(Self::fail_claimed_batch_with_recorded_error(
                batch,
                error,
                cancellation_context,
            ));
        }
        Ok(WritebackClaimOutcome::Claimed(batch))
    }

    /// Claim a batch and run its snapshot action while the caller still owns
    /// the relevant invalidate/admission guards. Keeping the error cleanup
    /// here makes the token cancellation order part of the production state
    /// machine rather than an obligation of individual claim callers.
    pub(super) fn claim_and_snapshot_locked_with(
        cache: &Arc<PageCache>,
        range: WritebackBatchRange,
        file_size: usize,
        required_first: Option<(usize, &Arc<PageEntry>, u64)>,
        bind_submission: bool,
        admitted: Option<&super::PageCacheDomainIoPermit>,
        snapshot: impl FnOnce(&mut ClaimedWritebackBatch) -> Result<(), SystemError>,
    ) -> Result<WritebackClaimOutcome, SystemError> {
        let claim = Self::claim_next_writeback_batch(
            cache,
            range.start_index,
            range.end_index,
            file_size,
            required_first,
            bind_submission,
            admitted,
        )?;
        Self::snapshot_claimed_batch_with(
            claim,
            snapshot,
            PageCacheWritebackCancellationContext::BeforeSubmitWithAdmission,
        )
    }

    /// Claim and snapshot with the invalidate read lock already held.
    pub(super) fn claim_and_snapshot_locked(
        cache: &Arc<PageCache>,
        start_index: usize,
        end_index: usize,
        file_size: usize,
        bind_submission: bool,
    ) -> Result<WritebackClaimOutcome, SystemError> {
        Self::claim_and_snapshot_locked_with(
            cache,
            WritebackBatchRange::new(start_index, end_index),
            file_size,
            None,
            bind_submission,
            None,
            Self::snapshot_writeback_batch,
        )
    }

    fn claim_and_snapshot_tagged_locked(
        cache: &Arc<PageCache>,
        range: WritebackBatchRange,
        file_size: usize,
        required_entry: &Arc<PageEntry>,
        epoch: u64,
        bind_submission: bool,
        admitted: Option<&super::PageCacheDomainIoPermit>,
    ) -> Result<WritebackClaimOutcome, SystemError> {
        Self::claim_and_snapshot_locked_with(
            cache,
            range,
            file_size,
            Some((range.start_index, required_entry, epoch)),
            bind_submission,
            admitted,
            Self::snapshot_writeback_batch,
        )
    }

    fn writeback_next_batch_with_stable_size(
        cache: &Arc<PageCache>,
        start_index: usize,
        end_index: usize,
        file_size: usize,
    ) -> Result<bool, SystemError> {
        let claim =
            Self::claim_and_snapshot_with_stable_size(cache, start_index, end_index, file_size)?;
        let batch = match claim {
            WritebackClaimOutcome::Claimed(batch) => batch,
            WritebackClaimOutcome::NoBatch => return Ok(false),
            WritebackClaimOutcome::Deferred(_) => {
                unreachable!("stable-size writeback must not bind a deferred submission")
            }
            WritebackClaimOutcome::FailedRecorded(error) => return Err(error),
        };
        match Self::submit_writeback_batch(batch)? {
            WritebackSubmitOutcome::Completed | WritebackSubmitOutcome::Submitted => Ok(true),
            WritebackSubmitOutcome::Failed(error) => Err(error),
            WritebackSubmitOutcome::Deferred(_) => {
                panic!("stable-size writeback must not submit a deferred token")
            }
        }
    }

    /// Run one page-cache writeback claim in the backend's audited admission
    /// order.  Submission deliberately runs after both guards have been
    /// dropped.
    pub(super) fn with_writeback_admission(
        cache: &Arc<PageCache>,
        backend: &Arc<dyn PageCacheBackend>,
        claim: &mut dyn FnMut() -> Result<(), SystemError>,
    ) -> Result<(), SystemError> {
        match backend.writeback_admission_order() {
            PageCacheWritebackAdmissionOrder::AdmissionBeforeInvalidate => backend
                .with_write_admission(&mut || {
                    let _invalidate = cache.invalidate_read();
                    claim()
                }),
            PageCacheWritebackAdmissionOrder::InvalidateBeforeAdmission => {
                let _invalidate = cache.invalidate_read();
                backend.with_write_admission(claim)
            }
        }
    }

    /// Try-only counterpart used by reclaimer workers.  It makes no page-state
    /// change unless both sides of the selected lock order have admitted the
    /// claim.
    pub(super) fn try_with_writeback_admission(
        cache: &Arc<PageCache>,
        backend: &Arc<dyn PageCacheBackend>,
        claim: &mut dyn FnMut() -> Result<(), SystemError>,
    ) -> Result<bool, SystemError> {
        match backend.writeback_admission_order() {
            PageCacheWritebackAdmissionOrder::AdmissionBeforeInvalidate => {
                let mut invalidate_acquired = false;
                let admitted = backend.try_with_write_admission(&mut || {
                    let Some(_invalidate) = cache.try_invalidate_read() else {
                        return Ok(());
                    };
                    invalidate_acquired = true;
                    claim()
                })?;
                Ok(admitted && invalidate_acquired)
            }
            PageCacheWritebackAdmissionOrder::InvalidateBeforeAdmission => {
                let Some(_invalidate) = cache.try_invalidate_read() else {
                    return Ok(false);
                };
                backend.try_with_write_admission(claim)
            }
        }
    }

    /// Bind a candidate while the backend admission is held, then snapshot it
    /// after that admission has been released but before invalidate-read is
    /// released. This is intentionally restricted to the ext4-style lock
    /// order: changing the legacy/FUSE order would recreate its invalidation
    /// ABBA rather than solve the ext4 mmap one.
    pub(super) fn claim_and_snapshot_after_admission_with(
        cache: &Arc<PageCache>,
        backend: &Arc<dyn PageCacheBackend>,
        range: WritebackBatchRange,
        required_first: Option<(usize, &Arc<PageEntry>, u64)>,
        admitted: Option<&super::PageCacheDomainIoPermit>,
        mut stable_size: impl FnMut() -> Result<usize, SystemError>,
        snapshot: impl FnOnce(&mut ClaimedWritebackBatch) -> Result<(), SystemError>,
    ) -> Result<WritebackClaimOutcome, SystemError> {
        debug_assert_eq!(
            backend.writeback_admission_order(),
            PageCacheWritebackAdmissionOrder::InvalidateBeforeAdmission
        );
        let _invalidate = cache.invalidate_read();
        let mut claim = WritebackClaimOutcome::NoBatch;
        let admission = backend.with_write_admission(&mut || {
            let file_size = stable_size()?;
            claim = Self::claim_next_writeback_batch(
                cache,
                range.start_index,
                range.end_index,
                file_size,
                required_first,
                true,
                admitted,
            )?;
            Ok(())
        });
        if let Err(error) = admission {
            return Self::fail_claim_after_admission_error(
                claim,
                error,
                PageCacheWritebackCancellationContext::AfterAdmissionWithInvalidateRead,
            );
        }
        Self::snapshot_claimed_batch_with(
            claim,
            snapshot,
            PageCacheWritebackCancellationContext::AfterAdmissionWithInvalidateRead,
        )
    }

    /// Try-only variant of `claim_and_snapshot_after_admission_with()`. No
    /// state changes when invalidate-read, backend admission, or stable EOF
    /// cannot be obtained immediately.
    pub(super) fn try_claim_and_snapshot_after_admission_with(
        cache: &Arc<PageCache>,
        backend: &Arc<dyn PageCacheBackend>,
        start_index: usize,
        end_index: usize,
        admitted: Option<&super::PageCacheDomainIoPermit>,
        mut stable_size: impl FnMut() -> Result<Option<usize>, SystemError>,
        snapshot: impl FnOnce(&mut ClaimedWritebackBatch) -> Result<(), SystemError>,
    ) -> Result<WritebackClaimOutcome, SystemError> {
        debug_assert_eq!(
            backend.writeback_admission_order(),
            PageCacheWritebackAdmissionOrder::InvalidateBeforeAdmission
        );
        let Some(_invalidate) = cache.try_invalidate_read() else {
            return Ok(WritebackClaimOutcome::NoBatch);
        };
        let mut claim = WritebackClaimOutcome::NoBatch;
        let mut stable_size_available = false;
        let admitted = match backend.try_with_write_admission(&mut || {
            let Some(file_size) = stable_size()? else {
                return Ok(());
            };
            stable_size_available = true;
            claim = Self::claim_next_writeback_batch(
                cache,
                start_index,
                end_index,
                file_size,
                None,
                true,
                admitted,
            )?;
            Ok(())
        }) {
            Ok(admitted) => admitted,
            Err(error) => {
                return Self::fail_claim_after_admission_error(
                    claim,
                    error,
                    PageCacheWritebackCancellationContext::AfterAdmissionWithInvalidateRead,
                );
            }
        };
        if !admitted || !stable_size_available {
            return Ok(WritebackClaimOutcome::NoBatch);
        }
        Self::snapshot_claimed_batch_with(
            claim,
            snapshot,
            PageCacheWritebackCancellationContext::AfterAdmissionWithInvalidateRead,
        )
    }

    fn claim_next_batch_with_admission(
        &self,
        cache: &Arc<PageCache>,
        inode: &Arc<dyn IndexNode>,
        start_index: usize,
        end_index: usize,
        admitted: Option<&super::PageCacheDomainIoPermit>,
    ) -> Result<WritebackClaimOutcome, SystemError> {
        let Some(backend) = cache.backend() else {
            let _invalidate = cache.invalidate_read();
            let file_size = inode.metadata()?.size.max(0) as usize;
            return Self::claim_and_snapshot_locked_with(
                cache,
                WritebackBatchRange::new(start_index, end_index),
                file_size,
                None,
                false,
                admitted,
                Self::snapshot_writeback_batch,
            );
        };
        if backend.writeback_snapshot_phase() == PageCacheWritebackSnapshotPhase::AfterAdmission {
            if backend.writeback_admission_order()
                != PageCacheWritebackAdmissionOrder::InvalidateBeforeAdmission
            {
                return Err(SystemError::EINVAL);
            }
            return Self::claim_and_snapshot_after_admission_with(
                cache,
                &backend,
                WritebackBatchRange::new(start_index, end_index),
                None,
                admitted,
                || backend.stable_writeback_size(inode),
                Self::snapshot_writeback_batch,
            );
        }
        let mut claimed = WritebackClaimOutcome::NoBatch;
        let admission = Self::with_writeback_admission(cache, &backend, &mut || {
            let file_size = backend.stable_writeback_size(inode)?;
            claimed = Self::claim_and_snapshot_locked_with(
                cache,
                WritebackBatchRange::new(start_index, end_index),
                file_size,
                None,
                true,
                admitted,
                Self::snapshot_writeback_batch,
            )?;
            Ok(())
        });
        if let Err(error) = admission {
            return Self::fail_claim_after_admission_error(
                claimed,
                error,
                PageCacheWritebackCancellationContext::AfterAdmissionWithoutInvalidateRead,
            );
        }
        Ok(claimed)
    }

    fn claim_tagged_batch_with_admission(
        &self,
        cache: &Arc<PageCache>,
        inode: &Arc<dyn IndexNode>,
        range: WritebackBatchRange,
        required_entry: &Arc<PageEntry>,
        epoch: u64,
        admitted: Option<&super::PageCacheDomainIoPermit>,
    ) -> Result<WritebackClaimOutcome, SystemError> {
        let Some(backend) = cache.backend() else {
            let _invalidate = cache.invalidate_read();
            let file_size = inode.metadata()?.size.max(0) as usize;
            return Self::claim_and_snapshot_tagged_locked(
                cache,
                range,
                file_size,
                required_entry,
                epoch,
                false,
                admitted,
            );
        };
        if backend.writeback_snapshot_phase() == PageCacheWritebackSnapshotPhase::AfterAdmission {
            if backend.writeback_admission_order()
                != PageCacheWritebackAdmissionOrder::InvalidateBeforeAdmission
            {
                return Err(SystemError::EINVAL);
            }
            return Self::claim_and_snapshot_after_admission_with(
                cache,
                &backend,
                range,
                Some((range.start_index, required_entry, epoch)),
                admitted,
                || backend.stable_writeback_size(inode),
                Self::snapshot_writeback_batch,
            );
        }
        let mut claimed = WritebackClaimOutcome::NoBatch;
        let admission = Self::with_writeback_admission(cache, &backend, &mut || {
            let file_size = backend.stable_writeback_size(inode)?;
            claimed = Self::claim_and_snapshot_tagged_locked(
                cache,
                range,
                file_size,
                required_entry,
                epoch,
                true,
                admitted,
            )?;
            Ok(())
        });
        if let Err(error) = admission {
            return Self::fail_claim_after_admission_error(
                claimed,
                error,
                PageCacheWritebackCancellationContext::AfterAdmissionWithoutInvalidateRead,
            );
        }
        Ok(claimed)
    }

    fn try_claim_next_batch_with_admission(
        &self,
        cache: &Arc<PageCache>,
        inode: &Arc<dyn IndexNode>,
        start_index: usize,
        end_index: usize,
        admitted: Option<&super::PageCacheDomainIoPermit>,
    ) -> Result<WritebackClaimOutcome, SystemError> {
        let Some(backend) = cache.backend() else {
            let Some(_invalidate) = cache.try_invalidate_read() else {
                return Ok(WritebackClaimOutcome::NoBatch);
            };
            let file_size = inode.metadata()?.size.max(0) as usize;
            return Self::claim_and_snapshot_locked(
                cache,
                start_index,
                end_index,
                file_size,
                false,
            );
        };
        if backend.writeback_snapshot_phase() == PageCacheWritebackSnapshotPhase::AfterAdmission {
            if backend.writeback_admission_order()
                != PageCacheWritebackAdmissionOrder::InvalidateBeforeAdmission
            {
                return Err(SystemError::EINVAL);
            }
            return Self::try_claim_and_snapshot_after_admission_with(
                cache,
                &backend,
                start_index,
                end_index,
                admitted,
                || backend.try_stable_writeback_size(inode),
                Self::snapshot_writeback_batch,
            );
        }
        Self::try_claim_and_snapshot_within_admission_with_stable_size(
            cache,
            &backend,
            start_index,
            end_index,
            admitted,
            || backend.try_stable_writeback_size(inode),
        )
    }

    /// Try to claim one batch after a backend has supplied an immediately
    /// available stable EOF.  `None` is a normal reclaimer skip: the backend
    /// may have observed an inode lock or a cold metadata cache, and PageCache
    /// must leave every candidate Dirty without issuing I/O or waiting.
    pub(super) fn try_claim_and_snapshot_within_admission_with_stable_size(
        cache: &Arc<PageCache>,
        backend: &Arc<dyn PageCacheBackend>,
        start_index: usize,
        end_index: usize,
        admitted: Option<&super::PageCacheDomainIoPermit>,
        mut stable_size: impl FnMut() -> Result<Option<usize>, SystemError>,
    ) -> Result<WritebackClaimOutcome, SystemError> {
        // This helper is deliberately unavailable to split-phase backends:
        // calling it would silently move `mkclean_page()` back under
        // size/I/O admission and recreate the ext4 mmap lock hazard.
        if backend.writeback_snapshot_phase() != PageCacheWritebackSnapshotPhase::WithinAdmission {
            return Err(SystemError::EINVAL);
        }
        let mut claimed = WritebackClaimOutcome::NoBatch;
        let admitted = match Self::try_with_writeback_admission(cache, backend, &mut || {
            let Some(file_size) = stable_size()? else {
                return Ok(());
            };
            claimed = Self::claim_and_snapshot_locked_with(
                cache,
                WritebackBatchRange::new(start_index, end_index),
                file_size,
                None,
                true,
                admitted,
                Self::snapshot_writeback_batch,
            )?;
            Ok(())
        }) {
            Ok(admitted) => admitted,
            Err(error) => {
                return Self::fail_claim_after_admission_error(
                    claimed,
                    error,
                    PageCacheWritebackCancellationContext::AfterAdmissionWithoutInvalidateRead,
                );
            }
        };
        if !admitted {
            return Ok(WritebackClaimOutcome::NoBatch);
        }
        Ok(claimed)
    }

    fn writeback_next_batch(
        &self,
        cache: &Arc<PageCache>,
        inode: &Arc<dyn IndexNode>,
        start_index: usize,
        end_index: usize,
        admitted: Option<&super::PageCacheDomainIoPermit>,
    ) -> Result<WritebackNextBatchOutcome, SystemError> {
        let claim =
            self.claim_next_batch_with_admission(cache, inode, start_index, end_index, admitted)?;
        Self::submit_next_writeback_claim(claim)
    }

    fn submit_next_writeback_claim(
        claim: WritebackClaimOutcome,
    ) -> Result<WritebackNextBatchOutcome, SystemError> {
        match claim {
            WritebackClaimOutcome::NoBatch => Ok(WritebackNextBatchOutcome::NoBatch),
            WritebackClaimOutcome::Deferred(progress) => {
                Ok(WritebackNextBatchOutcome::Deferred(progress))
            }
            WritebackClaimOutcome::FailedRecorded(error) => {
                Ok(WritebackNextBatchOutcome::FailedRecorded(error))
            }
            WritebackClaimOutcome::Claimed(batch) => match Self::submit_writeback_batch(batch)? {
                WritebackSubmitOutcome::Completed | WritebackSubmitOutcome::Submitted => {
                    Ok(WritebackNextBatchOutcome::Progress)
                }
                WritebackSubmitOutcome::Failed(error) => {
                    Ok(WritebackNextBatchOutcome::FailedRecorded(error))
                }
                WritebackSubmitOutcome::Deferred(progress) => {
                    Ok(WritebackNextBatchOutcome::Deferred(progress))
                }
            },
        }
    }

    fn wait_data_range_clean(
        cache: &Arc<PageCache>,
        start_index: usize,
        end_index: usize,
    ) -> Result<bool, SystemError> {
        if start_index > end_index {
            return Ok(true);
        }
        Self::wait_writeback_range_bounded(cache, start_index, end_index)?;
        let inner = cache.inner.lock();
        let has_dirty = inner
            .dirty_pages
            .range(start_index..=end_index)
            .next()
            .is_some();
        let has_writeback = inner
            .writeback_pages
            .range(start_index..=end_index)
            .next()
            .is_some();
        Ok(!has_dirty && !has_writeback)
    }

    fn wait_writeback_range_bounded(
        cache: &Arc<PageCache>,
        start_index: usize,
        end_index: usize,
    ) -> Result<(), SystemError> {
        Self::wait_writeback_range_bounded_through(cache, start_index, end_index, None)
    }

    /// Wait only for writeback incarnations which existed at a frozen
    /// boundary. A later redirty/claim at the same index has a larger
    /// incarnation and must not extend an older fsync.
    fn wait_writeback_range_bounded_through(
        cache: &Arc<PageCache>,
        start_index: usize,
        end_index: usize,
        frontier: Option<u64>,
    ) -> Result<(), SystemError> {
        if start_index > end_index {
            return Ok(());
        }
        const WAIT_BATCH_ENTRIES: usize = 64;
        const WAIT_SCAN_INDICES: usize = 256;
        let mut cursor = start_index;
        let mut first_error = None;
        loop {
            if cursor > end_index {
                break;
            }
            let (entries, last_scanned) = {
                let inner = cache.inner.lock();
                // Completion must remain drainable under memory pressure.
                // In particular a domain-sync handle must not lose earlier
                // untagged I/O merely because its wait cannot allocate.
                let mut entries: [Option<(Arc<PageEntry>, u64)>; WAIT_BATCH_ENTRIES] =
                    [const { None }; WAIT_BATCH_ENTRIES];
                let mut entry_count = 0;
                let mut last_scanned = None;
                let mut scanned = 0usize;
                for index in inner.page_indices.range(cursor..=end_index) {
                    last_scanned = Some(*index);
                    scanned += 1;
                    let Some(entry) = inner.pages.get(index) else {
                        if scanned == WAIT_SCAN_INDICES {
                            break;
                        }
                        continue;
                    };
                    let incarnation = entry.writeback_incarnation.load(Ordering::Acquire);
                    if entry.state() == PageState::Writeback
                        && frontier.is_none_or(|frontier| incarnation <= frontier)
                    {
                        entries[entry_count] = Some((entry.clone(), incarnation));
                        entry_count += 1;
                    }
                    if entry_count == WAIT_BATCH_ENTRIES || scanned == WAIT_SCAN_INDICES {
                        break;
                    }
                }
                (entries, last_scanned)
            };
            let Some(last_scanned) = last_scanned else {
                break;
            };
            for (entry, incarnation) in entries.into_iter().flatten() {
                if let Err(error) = Self::wait_writeback_entry_incarnation(entry, incarnation) {
                    first_error.get_or_insert(error);
                }
            }
            if last_scanned == usize::MAX {
                break;
            }
            cursor = last_scanned + 1;
            crate::sched::sched_yield();
        }
        first_error.map_or(Ok(()), Err)
    }

    fn sync_data_with_stable_size(
        &self,
        start_index: usize,
        end_index: usize,
        file_size: usize,
    ) -> Result<(), SystemError> {
        let cache = self.upgrade()?;
        if !cache.supports_writeback() {
            return Ok(());
        }
        loop {
            while Self::writeback_next_batch_with_stable_size(
                &cache,
                start_index,
                end_index,
                file_size,
            )? {}
            if Self::wait_data_range_clean(&cache, start_index, end_index)? {
                return Ok(());
            }
        }
    }

    fn sync_data_admitted(
        &self,
        start_index: usize,
        end_index: usize,
        file_size: usize,
    ) -> Result<(), SystemError> {
        self.sync_data_with_stable_size(start_index, end_index, file_size)
    }

    pub(crate) fn sync_data(
        &self,
        start_index: usize,
        end_index: usize,
    ) -> Result<(), WritebackError> {
        let cache = self.upgrade()?;
        if !cache.supports_writeback() {
            return Ok(());
        }
        let inode = cache
            .inode()
            .and_then(|inode| inode.upgrade())
            .ok_or(SystemError::EIO)?;
        loop {
            loop {
                match self.writeback_next_batch(&cache, &inode, start_index, end_index, None)? {
                    WritebackNextBatchOutcome::NoBatch => break,
                    WritebackNextBatchOutcome::Progress => continue,
                    WritebackNextBatchOutcome::FailedRecorded(error) => {
                        return Err(WritebackError::SuperblockReported(error));
                    }
                    WritebackNextBatchOutcome::Deferred(progress) => {
                        // `writeback_next_batch()` has completed the token
                        // transition and released all PageCache/admission
                        // guards.  Waiting here therefore cannot block a
                        // mapper which needs any of those locks to make its
                        // promised progress.
                        progress.arm();
                        match progress.wait_for_progress() {
                            PageCacheWritebackProgressOutcome::Retryable(error)
                            | PageCacheWritebackProgressOutcome::Failed(error) => {
                                return Err(error.into());
                            }
                            PageCacheWritebackProgressOutcome::FailedRecorded(error) => {
                                return Err(WritebackError::SuperblockReported(error));
                            }
                            _ => break,
                        }
                    }
                }
            }
            if Self::wait_data_range_clean(&cache, start_index, end_index)? {
                return Ok(());
            }
        }
    }

    pub fn sync(&self) -> Result<(), SystemError> {
        let cache = self.upgrade()?;
        // Keep the canonical inode alive across the boundary between the last
        // page completing writeback and write_inode(). The aggregated dirty
        // owner may be released by finish_writeback_entry(), but eviction must
        // not enter that false-zero window before metadata is committed.
        let Some(sync_inode) = cache.inode().and_then(|inode| inode.upgrade()) else {
            cache.record_writeback_error_with_superblock(SystemError::EIO);
            return Err(SystemError::EIO);
        };
        let _sync_retention =
            match InodeRetentionGuard::new(sync_inode.clone(), InodeRetentionKind::AsyncWork) {
                Ok(guard) => guard,
                Err(error) => {
                    cache.record_writeback_error_with_superblock(error.clone());
                    return Err(error);
                }
            };
        self.sync_data(0, usize::MAX)?;

        write_inode_for_sync(&cache, &sync_inode).inspect_err(|error| {
            log::warn!("write_inode failed: {:?}", error);
        })
    }

    /// Synchronize after the filesystem has already blocked new dirty-page
    /// admission and supplied the authoritative i_size.  Callers must not use
    /// this as a substitute for `PageCacheBackend::with_write_admission`.
    pub(crate) fn sync_with_stable_size(&self, file_size: usize) -> Result<(), SystemError> {
        let cache = self.upgrade()?;
        let Some(sync_inode) = cache.inode().and_then(|inode| inode.upgrade()) else {
            cache.record_writeback_error_with_superblock(SystemError::EIO);
            return Err(SystemError::EIO);
        };
        let _sync_retention =
            match InodeRetentionGuard::new(sync_inode.clone(), InodeRetentionKind::AsyncWork) {
                Ok(guard) => guard,
                Err(error) => {
                    cache.record_writeback_error_with_superblock(error.clone());
                    return Err(error);
                }
            };
        self.sync_data_admitted(0, usize::MAX, file_size)?;

        write_inode_for_sync(&cache, &sync_inode)
    }

    /// Write and wait for every dirty or in-flight page in an inclusive range.
    ///
    /// Unlike `writeback_range`, this is a data-integrity operation: pages
    /// already under writeback when the call starts must complete before the
    /// caller may issue a backend fsync request.
    pub fn sync_range(&self, start_index: usize, end_index: usize) -> Result<(), SystemError> {
        self.sync_data(start_index, end_index)
            .map_err(SystemError::from)
    }

    /// Range counterpart of `sync_with_stable_size` for filesystem-private
    /// wrappers which already hold their write admission barrier.
    pub(crate) fn sync_range_with_stable_size(
        &self,
        start_index: usize,
        end_index: usize,
        file_size: usize,
    ) -> Result<(), SystemError> {
        self.sync_data_admitted(start_index, end_index, file_size)
    }

    pub fn writeback_range(&self, start_index: usize, end_index: usize) -> Result<(), SystemError> {
        self.sync_data(start_index, end_index)
            .map_err(SystemError::from)
    }

    /// Try one batch for a ready writeback dependency without waiting for progress.
    ///
    /// A frozen range may stop at an earlier page that depends on this batch.
    /// If the dependency's first page is tagged, claim it in its original
    /// epoch so that the frozen range still observes its submission.
    pub(crate) fn dispatch_writeback_dependency_once(
        &self,
        start_index: usize,
        end_index: usize,
        admitted: &super::PageCacheDomainIoPermit,
    ) -> Result<PageCacheWritebackDispatchOutcome, SystemError> {
        let cache = self.upgrade()?;
        let inode = cache
            .inode()
            .and_then(|inode| inode.upgrade())
            .ok_or(SystemError::EIO)?;
        let tagged_page = {
            let inner = cache.inner.lock();
            inner.pages.get(&start_index).and_then(|entry| {
                let epoch = entry.writeback_tag();
                (epoch != 0).then(|| (entry.clone(), epoch))
            })
        };
        let outcome = if let Some((entry, epoch)) = tagged_page {
            let claim = self.claim_tagged_batch_with_admission(
                &cache,
                &inode,
                WritebackBatchRange::new(start_index, end_index),
                &entry,
                epoch,
                Some(admitted),
            )?;
            Self::submit_next_writeback_claim(claim)?
        } else {
            self.writeback_next_batch(&cache, &inode, start_index, end_index, Some(admitted))?
        };
        match outcome {
            WritebackNextBatchOutcome::NoBatch => Ok(PageCacheWritebackDispatchOutcome::Idle),
            WritebackNextBatchOutcome::Progress => Ok(PageCacheWritebackDispatchOutcome::Progress),
            WritebackNextBatchOutcome::Deferred(_) => {
                Ok(PageCacheWritebackDispatchOutcome::Deferred)
            }
            WritebackNextBatchOutcome::FailedRecorded(error) => {
                Ok(PageCacheWritebackDispatchOutcome::FailedRecorded(error))
            }
        }
    }

    pub fn wait_writeback_range(
        &self,
        start_index: usize,
        end_index: usize,
    ) -> Result<(), SystemError> {
        let cache = self.upgrade()?;
        Self::wait_writeback_range_bounded(&cache, start_index, end_index)
    }

    fn claims_in_worker(cache: &PageCache) -> Result<bool, SystemError> {
        let Some(backend) = cache.backend() else {
            return Ok(false);
        };
        let enabled = backend.writeback_claim_in_worker();
        if enabled && backend.writeback_submission_protocol() != PageCacheWritebackProtocol::Legacy
        {
            return Err(SystemError::EIO);
        }
        Ok(enabled)
    }

    /// Launder a complete range for best-effort cache invalidation.
    ///
    /// Ordinary range writeback is fail-fast. Invalidation instead mirrors
    /// Linux invalidate_inode_pages2_range(): retain the first error but keep
    /// processing every later page in the range.
    pub(crate) fn launder_range_for_invalidate_with_stable_size(
        &self,
        start_index: usize,
        end_index: usize,
        file_size: usize,
    ) -> Result<(), SystemError> {
        if start_index > end_index {
            return Ok(());
        }
        let cache = self.upgrade()?;
        if !cache.supports_writeback() {
            return Ok(());
        }
        let claims_in_worker = Self::claims_in_worker(&cache)?;
        let mut first_error = None;
        loop {
            let mut cursor = start_index;
            while cursor <= end_index {
                let prepared = {
                    let _invalidate = cache.invalidate_read();
                    // An exclusive mapping owner must not wait for queued
                    // workers which need its admission gate. Take over tagged
                    // Legacy work through the normal tag-to-submission handoff.
                    let tagged = if claims_in_worker {
                        let inner = cache.inner.lock();
                        inner
                            .dirty_pages
                            .range(cursor..=end_index)
                            .find_map(|index| {
                                let entry = inner.pages.get(index)?;
                                matches!(
                                    entry.state(),
                                    PageState::UpToDate | PageState::Dirty | PageState::Error
                                )
                                .then(|| (*index, entry.clone(), entry.writeback_tag()))
                            })
                            .filter(|(_, _, epoch)| *epoch != 0)
                    } else {
                        None
                    };
                    match Self::claim_next_writeback_batch(
                        &cache,
                        cursor,
                        end_index,
                        file_size,
                        tagged
                            .as_ref()
                            .map(|(index, entry, epoch)| (*index, entry, *epoch)),
                        false,
                        None,
                    ) {
                        Ok(WritebackClaimOutcome::Claimed(mut batch)) => {
                            pc_stats::record_invalidation_launder_batch(batch.entries.len());
                            let last_index = batch
                                .entries
                                .last()
                                .map(|(index, _, _)| *index)
                                .unwrap_or(cursor);
                            let snapshot_result = Self::snapshot_writeback_batch(&mut batch);
                            Ok(Some((batch, last_index, snapshot_result)))
                        }
                        Ok(WritebackClaimOutcome::NoBatch) => Ok(None),
                        Ok(WritebackClaimOutcome::Deferred(_)) => {
                            unreachable!("invalidation laundering does not bind writeback tokens")
                        }
                        Ok(WritebackClaimOutcome::FailedRecorded(error)) => Err(error),
                        Err(error) => Err(error),
                    }
                };
                let Some((batch, last_index, snapshot_result)) = (match prepared {
                    Ok(prepared) => prepared,
                    Err(error) => {
                        first_error.get_or_insert(error);
                        break;
                    }
                }) else {
                    break;
                };
                let result = match snapshot_result {
                    Ok(()) => Self::submit_writeback_batch(batch),
                    Err(error) => {
                        // A stable owner may have claimed a tagged raw batch.
                        // Snapshot failure must retire its submission record as
                        // well as complete the page/errseq state transition.
                        Self::finish_submitted_writeback(batch, Err(error.clone()), false);
                        Err(error)
                    }
                };
                match result {
                    Err(error) | Ok(WritebackSubmitOutcome::Failed(error)) => {
                        first_error.get_or_insert(error);
                    }
                    Ok(WritebackSubmitOutcome::Completed | WritebackSubmitOutcome::Submitted) => {}
                    Ok(WritebackSubmitOutcome::Deferred(_)) => {
                        unreachable!("stable-size laundering cannot defer a token")
                    }
                }
                if last_index == usize::MAX {
                    break;
                }
                cursor = last_index + 1;
            }

            if let Err(error) = Self::wait_writeback_range_bounded(&cache, start_index, end_index) {
                first_error.get_or_insert(error);
            }
            if let Some(error) = first_error.take() {
                return Err(error);
            }

            let inner = cache.inner.lock();
            let has_dirty = inner
                .dirty_pages
                .range(start_index..=end_index)
                .next()
                .is_some();
            let has_writeback = inner
                .writeback_pages
                .range(start_index..=end_index)
                .next()
                .is_some();
            if !has_dirty && !has_writeback {
                return Ok(());
            }
            // A generation may have been redirtied behind an older Writeback
            // before the filesystem barrier became exclusive. The old
            // completion restores it to Dirty; restart from the range head so
            // invalidation cannot report success with that generation left.
        }
    }
}

impl PageCacheManager {
    pub(super) fn notify_tagged_writeback_progress(cache: &PageCache) {
        cache
            .tagged_writeback_progress
            .fetch_add(1, Ordering::AcqRel);
        cache.tagged_writeback_wait.wake_all();
    }

    /// Register the replacement predicate for a tag being cleared by a
    /// tagged claim.  The caller must hold `tagged_writeback_lock` from before
    /// the page-cache transition through this insertion.
    fn begin_tagged_writeback_submission_locked(
        cache: &PageCache,
        epoch: Option<u64>,
        first_index: usize,
        last_index: usize,
    ) {
        let Some(epoch) = epoch else {
            return;
        };
        cache
            .tagged_writeback_submissions
            .lock()
            .push(TaggedWritebackSubmission {
                accepted: false,
                epoch,
                first_index,
                last_index,
            });
    }

    fn accept_tagged_writeback_submission(
        cache: &PageCache,
        epoch: Option<u64>,
        first_index: usize,
        last_index: usize,
    ) {
        let Some(epoch) = epoch else {
            return;
        };
        {
            let _transition = cache.tagged_writeback_lock.lock();
            let mut pending = cache.tagged_writeback_submissions.lock();
            let submission = pending
                .iter_mut()
                .find(|submission| {
                    submission.epoch == epoch
                        && submission.first_index == first_index
                        && submission.last_index == last_index
                })
                .expect("accepted writeback lost its tagged registration");
            submission.accepted = true;
        }
        Self::notify_tagged_writeback_progress(cache);
    }

    fn finish_tagged_writeback_submission(
        cache: &PageCache,
        epoch: Option<u64>,
        first_index: usize,
        last_index: usize,
    ) {
        let Some(epoch) = epoch else {
            return;
        };
        let _tagged_writeback_transition = cache.tagged_writeback_lock.lock();
        let mut pending = cache.tagged_writeback_submissions.lock();
        let Some(position) = pending.iter().position(|submission| {
            submission.epoch == epoch
                && submission.first_index == first_index
                && submission.last_index == last_index
        }) else {
            // Every tagged batch registers after snapshot and finishes once
            // its PageCache completion and errseq publication are visible. A missing record is an internal
            // state-machine violation, not a condition to mask with retry.
            panic!("tagged writeback submission completion lost its registration");
        };
        pending.swap_remove(position);
        drop(pending);
        drop(_tagged_writeback_transition);
        Self::notify_tagged_writeback_progress(cache);
    }

    fn has_pending_tagged_writeback_submission(
        cache: &PageCache,
        start_index: usize,
        end_index: usize,
        epoch: u64,
        include_accepted: bool,
    ) -> bool {
        cache
            .tagged_writeback_submissions
            .lock()
            .iter()
            .any(|submission| {
                (include_accepted || !submission.accepted)
                    && submission.epoch != 0
                    && submission.epoch <= epoch
                    && submission.first_index <= end_index
                    && start_index <= submission.last_index
            })
    }

    /// Return whether this exact frozen generation still owns a Dirty tag.
    ///
    /// `WAIT_AFTER` intentionally treats an earlier epoch as pending for a
    /// later waiter, but a retry ticket must never inherit that earlier
    /// generation's work.  Ticket admission and truncate cancellation use
    /// this exact-owner predicate to avoid retaining a retry after its own
    /// final page disappears.
    pub(super) fn has_exact_tagged_writeback(
        cache: &PageCache,
        start_index: usize,
        end_index: usize,
        epoch: u64,
    ) -> bool {
        if start_index > end_index || epoch == 0 {
            return false;
        }
        let inner = cache.inner.lock();
        inner
            .dirty_pages
            .range(start_index..=end_index)
            .any(|index| {
                inner
                    .pages
                    .get(index)
                    .is_some_and(|entry| entry.writeback_tag() == epoch)
            })
    }

    /// Exact-owner variant of the submission predicate for retry tickets.
    /// See [`Self::has_exact_tagged_writeback`].
    pub(super) fn has_exact_tagged_writeback_submission(
        cache: &PageCache,
        start_index: usize,
        end_index: usize,
        epoch: u64,
    ) -> bool {
        epoch != 0
            && cache
                .tagged_writeback_submissions
                .lock()
                .iter()
                .any(|submission| {
                    submission.epoch == epoch
                        && submission.first_index <= end_index
                        && start_index <= submission.last_index
                })
    }

    fn abandon_tagged_writeback_generation(
        cache: &Arc<PageCache>,
        start_index: usize,
        frozen_end: usize,
        epoch: u64,
        error: SystemError,
    ) {
        // A bind failure happens before Dirty -> Writeback publication, so
        // there is no page-state transition to complete.  It is nevertheless
        // a writeback-start failure visible to an asynchronous caller; record
        // it in the mapping errseq and retire this generation's tags so a
        // WAIT_AFTER handle cannot sleep forever on untouched Dirty pages.
        cache.record_writeback_error_with_superblock(error);
        Self::retire_tagged_writeback_generation(cache, start_index, frozen_end, epoch);
    }

    /// Retire a frozen generation without creating another errseq event.
    /// Callers use this after a terminal cancellation (where bytes became
    /// ineligible) or after a submission error which was already recorded by
    /// normal batch completion.
    pub(super) fn retire_tagged_writeback_generation(
        cache: &Arc<PageCache>,
        start_index: usize,
        frozen_end: usize,
        epoch: u64,
    ) {
        Self::cancel_tagged_writeback_budget_retry(cache, epoch);
        let _tagged_writeback_transition = cache.tagged_writeback_lock.lock();
        let inner = cache.inner.lock();
        for index in inner.dirty_pages.range(start_index..=frozen_end) {
            if let Some(entry) = inner.pages.get(index) {
                if entry.writeback_tag() == epoch {
                    entry.set_writeback_tag(0);
                }
            }
        }
        drop(inner);
        drop(_tagged_writeback_transition);
        Self::notify_tagged_writeback_progress(cache);
    }

    fn has_pending_tagged_writeback(
        cache: &PageCache,
        start_index: usize,
        end_index: usize,
        epoch: u64,
    ) -> bool {
        if start_index > end_index {
            return false;
        }
        let inner = cache.inner.lock();
        inner
            .dirty_pages
            .range(start_index..=end_index)
            .any(|index| {
                inner.pages.get(index).is_some_and(|entry| {
                    let tag = entry.writeback_tag();
                    // Tags are never overwritten while a request owns them.
                    // A smaller non-zero epoch therefore belongs to an
                    // earlier request whose deferred work this caller must
                    // not overtake; a later epoch is concurrent redirty and
                    // intentionally outside this request's frozen set.
                    tag != 0 && tag <= epoch
                })
            })
    }

    fn wait_tagged_writeback_range(
        cache: &Arc<PageCache>,
        start_index: usize,
        frozen_end: Option<usize>,
        writeback_frontier: u64,
        epoch: u64,
    ) -> Result<(), SystemError> {
        let Some(end_index) = frozen_end else {
            return Ok(());
        };
        loop {
            Self::wait_tagged_writeback_pending(cache, start_index, end_index, epoch, true)?;

            // Claim clears the tag immediately before publishing Writeback.
            // A submission-time defer can restore it after this wait, so the
            // final predicate must be checked again rather than trusting an
            // empty Writeback set as operation completion.
            Self::wait_writeback_range_bounded_through(
                cache,
                start_index,
                end_index,
                Some(writeback_frontier),
            )?;
            let _tagged_writeback_transition = cache.tagged_writeback_lock.lock();
            if !Self::has_pending_tagged_writeback(cache, start_index, end_index, epoch)
                && !Self::has_pending_tagged_writeback_submission(
                    cache,
                    start_index,
                    end_index,
                    epoch,
                    true,
                )
            {
                return Ok(());
            }
        }
    }

    pub(super) fn wait_tagged_writeback_submission(
        cache: &Arc<PageCache>,
        start_index: usize,
        end_index: usize,
        epoch: u64,
    ) -> Result<(), SystemError> {
        Self::wait_tagged_writeback_pending(cache, start_index, end_index, epoch, false)
    }

    fn wait_tagged_writeback_pending(
        cache: &Arc<PageCache>,
        start_index: usize,
        end_index: usize,
        epoch: u64,
        include_accepted: bool,
    ) -> Result<(), SystemError> {
        loop {
            let observed = {
                let _tagged_writeback_transition = cache.tagged_writeback_lock.lock();
                let pending =
                    Self::has_pending_tagged_writeback(cache, start_index, end_index, epoch)
                        || Self::has_pending_tagged_writeback_submission(
                            cache,
                            start_index,
                            end_index,
                            epoch,
                            include_accepted,
                        );
                if !pending {
                    return Ok(());
                }
                cache.tagged_writeback_progress.load(Ordering::Acquire)
            };
            // Recheck the exact predicate after sampling its sequence.
            // A deferred ticket's continuation advances this sequence
            // only after its producer has progressed and before the
            // retry revalidates PageCache state, closing both lost-wake
            // and Dirty-page polling holes.
            cache.tagged_writeback_wait.wait_until(|| {
                let _tagged_writeback_transition = cache.tagged_writeback_lock.lock();
                if (!Self::has_pending_tagged_writeback(cache, start_index, end_index, epoch)
                    && !Self::has_pending_tagged_writeback_submission(
                        cache,
                        start_index,
                        end_index,
                        epoch,
                        include_accepted,
                    ))
                    || cache.tagged_writeback_progress.load(Ordering::Acquire) != observed
                {
                    Some(())
                } else {
                    None
                }
            });
        }
    }

    fn find_tagged_writeback_target(
        cache: &Arc<PageCache>,
        cursor: usize,
        frozen_end: usize,
        epoch: u64,
    ) -> TaggedWritebackSearch {
        const WRITEBACK_TAG_CHUNK: usize = 256;
        if cursor > frozen_end {
            return TaggedWritebackSearch::Done;
        }
        let inner = cache.inner.lock();
        let mut last_scanned = None;
        for index in inner
            .dirty_pages
            .range(cursor..=frozen_end)
            .take(WRITEBACK_TAG_CHUNK)
        {
            last_scanned = Some(*index);
            let Some(entry) = inner.pages.get(index) else {
                continue;
            };
            if entry.writeback_tag() != epoch {
                continue;
            }
            let mut tagged_end = *index;
            for next in inner
                .dirty_pages
                .range(*index..=frozen_end)
                .skip(1)
                .take(WRITEBACK_TAG_CHUNK - 1)
            {
                if *next != tagged_end.saturating_add(1) {
                    break;
                }
                let Some(next_entry) = inner.pages.get(next) else {
                    break;
                };
                if next_entry.writeback_tag() != epoch {
                    break;
                }
                tagged_end = *next;
            }
            return TaggedWritebackSearch::Target {
                index: *index,
                entry: entry.clone(),
                end: tagged_end,
            };
        }
        match last_scanned {
            Some(index) if index < frozen_end && index != usize::MAX => {
                TaggedWritebackSearch::Advance(index + 1)
            }
            _ => TaggedWritebackSearch::Done,
        }
    }

    /// Register an exact completion continuation for a tagged page redirtied
    /// behind an older Writeback incarnation.
    ///
    /// Registration precedes the completion recheck. The completion path and
    /// this recheck both remove under the same retry lock, so a racing old I/O
    /// either observes the continuation or has already made it dispatchable;
    /// neither side can lose or dispatch it twice.
    fn register_tagged_writeback_incarnation_retry(
        cache: &Arc<PageCache>,
        inode: Weak<dyn IndexNode>,
        entry: Arc<PageEntry>,
        observed_incarnation: u64,
        continuation: TaggedWritebackCursor,
    ) -> Result<(), SystemError> {
        {
            let mut pending = cache.writeback_incarnation_retries.lock();
            pending.try_reserve(1).map_err(|_| SystemError::ENOMEM)?;
            pending.push(TaggedWritebackIncarnationRetry {
                entry: entry.clone(),
                observed_incarnation,
                inode,
                continuation,
            });
        }
        Self::dispatch_writeback_incarnation_retries(cache, &entry, observed_incarnation);
        Ok(())
    }

    fn dispatch_writeback_incarnation_retries(
        cache: &Arc<PageCache>,
        completed_entry: &Arc<PageEntry>,
        completed_incarnation: u64,
    ) {
        loop {
            let retry = {
                let mut pending = cache.writeback_incarnation_retries.lock();
                pending
                    .iter()
                    .position(|retry| {
                        Arc::ptr_eq(&retry.entry, completed_entry)
                            && retry.observed_incarnation == completed_incarnation
                            && Self::writeback_incarnation_result(
                                &retry.entry,
                                retry.observed_incarnation,
                            )
                            .is_some()
                    })
                    .map(|index| pending.swap_remove(index))
            };
            let Some(retry) = retry else {
                break;
            };
            let TaggedWritebackCursor {
                start_index,
                frozen_end,
                epoch,
                cursor,
            } = retry.continuation;
            Self::schedule_tagged_writeback_drain_with_permit(
                Arc::downgrade(cache),
                retry.inode,
                start_index,
                frozen_end,
                epoch,
                cursor,
                None,
            );
        }
    }

    fn schedule_tagged_writeback_drain_with_permit(
        cache: Weak<PageCache>,
        inode: Weak<dyn IndexNode>,
        start_index: usize,
        frozen_end: usize,
        epoch: u64,
        cursor: usize,
        permit: Option<AsyncWritebackPermit>,
    ) {
        let Some(cache_arc) = cache.upgrade() else {
            return;
        };
        let domain_io = match cache_arc.try_acquire_domain_io_classified() {
            Ok(permit) => permit,
            Err(super::PageCacheDomainIoAdmissionError::Closed) => {
                Self::cancel_tagged_writeback_budget_retry(&cache_arc, epoch);
                Self::retire_tagged_writeback_generation(
                    &cache_arc,
                    start_index,
                    frozen_end,
                    epoch,
                );
                return;
            }
            Err(super::PageCacheDomainIoAdmissionError::Unavailable(error)) => {
                Self::cancel_tagged_writeback_budget_retry(&cache_arc, epoch);
                Self::abandon_tagged_writeback_generation(
                    &cache_arc,
                    start_index,
                    frozen_end,
                    epoch,
                    error,
                );
                return;
            }
        };
        let executor = match cache_arc.writeback_executor() {
            Ok(executor) => executor,
            Err(error) => {
                Self::abandon_tagged_writeback_generation(
                    &cache_arc,
                    start_index,
                    frozen_end,
                    epoch,
                    error,
                );
                return;
            }
        };
        drop(cache_arc);
        let work_state = Mutex::new(Some((permit, domain_io)));
        schedule_pagecache_writeback(
            &executor,
            Work::new(move || {
                let Some((permit, domain_io)) = work_state.lock().take() else {
                    return;
                };
                let Some(cache) = cache.upgrade() else {
                    return;
                };
                let Some(inode) = inode.upgrade() else {
                    Self::cancel_tagged_writeback_budget_retry(&cache, epoch);
                    Self::abandon_tagged_writeback_generation(
                        &cache,
                        start_index,
                        frozen_end,
                        epoch,
                        SystemError::EIO,
                    );
                    return;
                };
                let manager = cache.manager.clone();
                manager.drain_tagged_writeback(
                    &cache,
                    &inode,
                    TaggedWritebackCursor {
                        start_index,
                        frozen_end,
                        epoch,
                        cursor,
                    },
                    permit,
                    domain_io,
                );
            }),
        );
    }

    /// Queue one exact-cursor retry for this frozen generation.  The cache
    /// coalesces repeated saturation observations into one ticket and a
    /// release transfers its permit to that ticket in FIFO order.
    fn schedule_tagged_writeback_budget_retry(
        cache: &Arc<PageCache>,
        inode: &Arc<dyn IndexNode>,
        start_index: usize,
        frozen_end: usize,
        epoch: u64,
        cursor: usize,
    ) {
        let Some(ticket) = Self::arm_tagged_writeback_budget_retry(
            cache,
            Some(Arc::downgrade(inode)),
            start_index,
            frozen_end,
            epoch,
            cursor,
        ) else {
            return;
        };
        AsyncWritebackPermit::register_retry(ticket);
    }

    /// Create the one retry ticket owned by a frozen generation, or merge a
    /// duplicate saturation observation into its earliest safe cursor.
    fn arm_tagged_writeback_budget_retry(
        cache: &Arc<PageCache>,
        inode: Option<Weak<dyn IndexNode>>,
        start_index: usize,
        frozen_end: usize,
        epoch: u64,
        cursor: usize,
    ) -> Option<Arc<AsyncWritebackRetryTicket>> {
        let executor = match cache.writeback_executor() {
            Ok(executor) => executor,
            Err(error) => {
                Self::abandon_tagged_writeback_generation(
                    cache,
                    start_index,
                    frozen_end,
                    epoch,
                    error,
                );
                return None;
            }
        };
        // Serialize the predicate check and ticket insertion with truncate's
        // final tagged-page removal.  Without this lock a drain could see a
        // tag, then truncate could remove it, and finally the drain could
        // append an orphan retry after truncate had already swept the queue.
        let _tagged_writeback_transition = cache.tagged_writeback_lock.lock();
        if !Self::has_exact_tagged_writeback(cache, start_index, frozen_end, epoch)
            && !Self::has_exact_tagged_writeback_submission(cache, start_index, frozen_end, epoch)
        {
            return None;
        }
        let ticket = {
            let mut retries = cache.tagged_writeback_budget_retries.lock();
            if let Some(existing) = retries.get_mut(&epoch) {
                // The generation has one immutable frozen range.  A racing
                // continuation may have advanced further, but retrying an
                // earlier cursor is always safe and cannot skip a tag.
                existing.cursor = existing.cursor.min(cursor);
                return None;
            }
            let ticket = Arc::new(AsyncWritebackRetryTicket::new(
                &executor,
                Arc::downgrade(cache),
                epoch,
            ));
            retries.insert(
                epoch,
                TaggedWritebackBudgetRetry {
                    ticket: ticket.clone(),
                    inode,
                    start_index,
                    frozen_end,
                    cursor,
                    state: TaggedWritebackBudgetRetryState::Queued,
                },
            );
            ticket
        };
        Some(ticket)
    }

    pub(super) fn cancel_tagged_writeback_budget_retry(cache: &PageCache, epoch: u64) {
        let ticket = cache
            .tagged_writeback_budget_retries
            .lock()
            .remove(&epoch)
            .map(|retry| retry.ticket);
        let Some(ticket) = ticket else {
            return;
        };
        ticket.cancelled.store(true, Ordering::Release);
        if let Some(executor) = ticket.executor.upgrade() {
            executor.cancel_retry(&ticket);
        }
    }

    fn resume_tagged_writeback_budget_retry(
        &self,
        cache: &Arc<PageCache>,
        ticket: &Arc<AsyncWritebackRetryTicket>,
        permit: AsyncWritebackPermit,
    ) {
        let retry = {
            let mut retries = cache.tagged_writeback_budget_retries.lock();
            let Some(retry) = retries.get_mut(&ticket.epoch) else {
                return;
            };
            if !Arc::ptr_eq(&retry.ticket, ticket)
                || retry.state != TaggedWritebackBudgetRetryState::Queued
            {
                return;
            }
            retry.state = TaggedWritebackBudgetRetryState::Granted;
            (
                retry.inode.clone(),
                retry.start_index,
                retry.frozen_end,
                retry.cursor,
            )
        };
        let Some(inode) = retry.0 else {
            Self::cancel_tagged_writeback_budget_retry(cache, ticket.epoch);
            return;
        };
        Self::schedule_tagged_writeback_drain_with_permit(
            Arc::downgrade(cache),
            inode,
            retry.1,
            retry.2,
            ticket.epoch,
            retry.3,
            Some(permit),
        );
    }

    fn schedule_tagged_writeback_submission(
        cache: Weak<PageCache>,
        inode: Weak<dyn IndexNode>,
        continuation: TaggedWritebackCursor,
        last_index: usize,
        permit: AsyncWritebackPermit,
        batch: ClaimedWritebackBatch,
    ) {
        let executor = permit.executor.clone();
        let work_state = Mutex::new(Some((permit, batch)));
        schedule_pagecache_writeback(
            &executor,
            Work::new(move || {
                let Some((permit, batch)) = work_state.lock().take() else {
                    return;
                };
                Self::run_tagged_writeback_submission(
                    cache.clone(),
                    inode.clone(),
                    continuation,
                    last_index,
                    permit,
                    batch,
                );
            }),
        );
    }

    fn run_tagged_writeback_submission(
        cache: Weak<PageCache>,
        inode: Weak<dyn IndexNode>,
        continuation: TaggedWritebackCursor,
        last_index: usize,
        permit: AsyncWritebackPermit,
        batch: ClaimedWritebackBatch,
    ) {
        let TaggedWritebackCursor {
            start_index,
            frozen_end,
            epoch,
            cursor: retry_cursor,
        } = continuation;
        let outcome = Self::submit_writeback_batch(batch);
        drop(permit);
        match outcome {
            Ok(WritebackSubmitOutcome::Completed | WritebackSubmitOutcome::Submitted) => {
                if last_index == usize::MAX {
                    if let Some(cache) = cache.upgrade() {
                        Self::notify_tagged_writeback_progress(&cache);
                    }
                    return;
                }
                Self::schedule_tagged_writeback_drain_with_permit(
                    cache.clone(),
                    inode.clone(),
                    start_index,
                    frozen_end,
                    epoch,
                    last_index + 1,
                    None,
                );
            }
            Ok(WritebackSubmitOutcome::Deferred(progress)) => {
                Self::schedule_tagged_writeback_retry(
                    progress,
                    cache.clone(),
                    inode.clone(),
                    start_index,
                    frozen_end,
                    epoch,
                    retry_cursor,
                );
            }
            Ok(WritebackSubmitOutcome::Failed(_)) => {
                if let Some(cache) = cache.upgrade() {
                    // Batch completion already recorded the error. Do not
                    // leave later tags waiting for a continuation that
                    // cannot be scheduled after a terminal failure.
                    Self::retire_tagged_writeback_generation(
                        &cache,
                        start_index,
                        frozen_end,
                        epoch,
                    );
                }
            }
            Err(error) => {
                if let Some(cache) = cache.upgrade() {
                    Self::abandon_tagged_writeback_generation(
                        &cache,
                        start_index,
                        frozen_end,
                        epoch,
                        error,
                    );
                }
            }
        }
    }

    fn schedule_tagged_writeback_retry(
        progress: Arc<dyn PageCacheWritebackProgress>,
        cache: Weak<PageCache>,
        inode: Weak<dyn IndexNode>,
        start_index: usize,
        frozen_end: usize,
        epoch: u64,
        cursor: usize,
    ) {
        progress.arm();
        let invoked = Arc::new(AtomicBool::new(false));
        progress.register_retry(Arc::new(move |outcome| {
            // The trait requires exactly once, but retain a PageCache-side
            // one-shot guard as a containment boundary for a buggy future
            // backend: duplicate callbacks must not create two head drains.
            if invoked.swap(true, Ordering::AcqRel) {
                return;
            }
            // The backend invokes this only after producer progress or a
            // terminal cancellation/poison transition.  No PageCache worker
            // is parked on the ticket; the retry below revalidates all state.
            let Some(cache_arc) = cache.upgrade() else {
                return;
            };
            match outcome {
                PageCacheWritebackProgressOutcome::Progress => {
                    Self::notify_tagged_writeback_progress(&cache_arc);
                    drop(cache_arc);
                    Self::schedule_tagged_writeback_drain_with_permit(
                        cache.clone(),
                        inode.clone(),
                        start_index,
                        frozen_end,
                        epoch,
                        cursor,
                        None,
                    );
                }
                PageCacheWritebackProgressOutcome::Cancelled => {
                    // A ticket owns only its queue head, not every later
                    // page in this frozen generation. Truncate/unlink may
                    // have removed that head while successors remain valid;
                    // revalidate from the same cursor instead of clearing
                    // the whole epoch and letting WAIT_AFTER finish early.
                    Self::notify_tagged_writeback_progress(&cache_arc);
                    drop(cache_arc);
                    Self::schedule_tagged_writeback_drain_with_permit(
                        cache.clone(),
                        inode.clone(),
                        start_index,
                        frozen_end,
                        epoch,
                        cursor,
                        None,
                    );
                }
                PageCacheWritebackProgressOutcome::Retryable(error)
                | PageCacheWritebackProgressOutcome::Failed(error) => {
                    match cache_arc.try_acquire_domain_io_classified() {
                        Ok(_permit) => Self::abandon_tagged_writeback_generation(
                            &cache_arc,
                            start_index,
                            frozen_end,
                            epoch,
                            error,
                        ),
                        Err(super::PageCacheDomainIoAdmissionError::Closed) => {
                            Self::retire_tagged_writeback_generation(
                                &cache_arc,
                                start_index,
                                frozen_end,
                                epoch,
                            );
                        }
                        Err(super::PageCacheDomainIoAdmissionError::Unavailable(error)) => {
                            Self::abandon_tagged_writeback_generation(
                                &cache_arc,
                                start_index,
                                frozen_end,
                                epoch,
                                error,
                            );
                        }
                    }
                }
                PageCacheWritebackProgressOutcome::FailedRecorded(_) => {
                    Self::retire_tagged_writeback_generation(
                        &cache_arc,
                        start_index,
                        frozen_end,
                        epoch,
                    );
                }
            }
        }));
    }

    fn schedule_reclaimer_deferred_retry(
        progress: Arc<dyn PageCacheWritebackProgress>,
        manager: PageCacheManager,
        start_index: usize,
        end_index: usize,
    ) {
        progress.arm();
        let invoked = Arc::new(AtomicBool::new(false));
        progress.register_retry(Arc::new(move |outcome| {
            if invoked.swap(true, Ordering::AcqRel) {
                return;
            }
            // Reclaim itself remains non-blocking.  The producer wake
            // re-enters the try-only path, which revalidates cache/inode/head
            // from scratch instead of trusting a stale ticket.
            match outcome {
                PageCacheWritebackProgressOutcome::Progress => {
                    let _ = manager.try_start_reclaimer_writeback_range(start_index, end_index);
                }
                PageCacheWritebackProgressOutcome::Cancelled
                | PageCacheWritebackProgressOutcome::Retryable(_)
                | PageCacheWritebackProgressOutcome::FailedRecorded(_) => {}
                PageCacheWritebackProgressOutcome::Failed(error) => {
                    if let Ok(cache) = manager.upgrade() {
                        match cache.try_acquire_domain_io_classified() {
                            Ok(_permit) => cache.record_writeback_error_with_superblock(error),
                            Err(super::PageCacheDomainIoAdmissionError::Closed) => {}
                            Err(super::PageCacheDomainIoAdmissionError::Unavailable(error)) => {
                                cache.record_writeback_error(error);
                            }
                        }
                    }
                }
            }
        }));
    }

    fn drain_tagged_writeback(
        &self,
        cache: &Arc<PageCache>,
        inode: &Arc<dyn IndexNode>,
        continuation: TaggedWritebackCursor,
        mut reserved_permit: Option<AsyncWritebackPermit>,
        domain_io: Option<super::PageCacheDomainIoPermit>,
    ) {
        let TaggedWritebackCursor {
            start_index,
            frozen_end,
            epoch,
            mut cursor,
        } = continuation;
        let executor = match cache.writeback_executor() {
            Ok(executor) => executor,
            Err(error) => {
                Self::abandon_tagged_writeback_generation(
                    cache,
                    start_index,
                    frozen_end,
                    epoch,
                    error,
                );
                return;
            }
        };
        // A granted ticket owns its permit until this worker begins.  Remove
        // the cache-side coalescing state before revalidation so every later
        // saturation can enqueue exactly one fresh ticket for the remaining
        // cursor, while a stale queued ticket cannot retain the cache.
        if reserved_permit.is_some() {
            Self::cancel_tagged_writeback_budget_retry(cache, epoch);
        }
        loop {
            let (target_index, target_entry, tagged_end) =
                match Self::find_tagged_writeback_target(cache, cursor, frozen_end, epoch) {
                    TaggedWritebackSearch::Done => {
                        Self::notify_tagged_writeback_progress(cache);
                        return;
                    }
                    TaggedWritebackSearch::Advance(next_cursor) => {
                        cursor = next_cursor;
                        crate::sched::sched_yield();
                        continue;
                    }
                    TaggedWritebackSearch::Target { index, entry, end } => (index, entry, end),
                };

            let permit = match reserved_permit.take() {
                Some(permit) => permit,
                None => match AsyncWritebackPermit::try_acquire(&executor) {
                    Some(permit) => permit,
                    None => {
                        // This drain is already executing on the bounded PageCache
                        // writeback pool. Never park that worker waiting for a slot:
                        // a FIFO permit handoff queues an exact-cursor retry instead.
                        Self::schedule_tagged_writeback_budget_retry(
                            cache,
                            inode,
                            start_index,
                            frozen_end,
                            epoch,
                            cursor,
                        );
                        return;
                    }
                },
            };
            let claim = match self.claim_tagged_batch_with_admission(
                cache,
                inode,
                WritebackBatchRange::new(target_index, tagged_end),
                &target_entry,
                epoch,
                domain_io.as_ref(),
            ) {
                Ok(claim) => claim,
                Err(error) => {
                    // Binding errors leave pages Dirty, but an asynchronous
                    // range has no caller stack on which to return them.
                    // Publish the mapping error and retire only this frozen
                    // generation; later dirty writeback may retry normally.
                    drop(permit);
                    Self::abandon_tagged_writeback_generation(
                        cache,
                        start_index,
                        frozen_end,
                        epoch,
                        error,
                    );
                    return;
                }
            };
            match claim {
                WritebackClaimOutcome::Deferred(progress) => {
                    drop(permit);
                    // No successor is examined until the exact queue-head
                    // ticket has progressed and this cursor is revalidated.
                    Self::schedule_tagged_writeback_retry(
                        progress,
                        Arc::downgrade(cache),
                        Arc::downgrade(inode),
                        start_index,
                        frozen_end,
                        epoch,
                        target_index,
                    );
                    return;
                }
                WritebackClaimOutcome::FailedRecorded(_) => {
                    drop(permit);
                    // PageCache completion already published the terminal
                    // error. Retire this frozen generation without creating
                    // a second errseq event.
                    Self::retire_tagged_writeback_generation(cache, start_index, frozen_end, epoch);
                    return;
                }
                WritebackClaimOutcome::NoBatch => {
                    drop(permit);
                    let retry_incarnation = {
                        let inner = cache.inner.lock();
                        inner.pages.get(&target_index).and_then(|current| {
                            (Arc::ptr_eq(current, &target_entry)
                                && inner.dirty_pages.contains(&target_index)
                                && current.writeback_tag() == epoch)
                                .then(|| current.writeback_incarnation.load(Ordering::Acquire))
                        })
                    };
                    if let Some(observed_incarnation) = retry_incarnation {
                        if let Err(error) = Self::register_tagged_writeback_incarnation_retry(
                            cache,
                            Arc::downgrade(inode),
                            target_entry,
                            observed_incarnation,
                            TaggedWritebackCursor {
                                start_index,
                                frozen_end,
                                epoch,
                                cursor: target_index,
                            },
                        ) {
                            Self::abandon_tagged_writeback_generation(
                                cache,
                                start_index,
                                frozen_end,
                                epoch,
                                error,
                            );
                        }
                        return;
                    }
                    if target_index == usize::MAX {
                        Self::notify_tagged_writeback_progress(cache);
                        return;
                    }
                    cursor = target_index + 1;
                }
                WritebackClaimOutcome::Claimed(batch) => {
                    let last_index = batch
                        .entries
                        .last()
                        .map(|(index, _, _)| *index)
                        .unwrap_or(target_index);
                    if batch.submission.is_none()
                        && !cache
                            .backend()
                            .is_some_and(|backend| backend.writeback_claim_in_worker())
                    {
                        // A Legacy backend has opted out of the token/defer
                        // protocol, so its write_pages() path cannot return
                        // Deferred. Legacy batches may all be queued, while
                        // token-backed batches advance only after acceptance
                        // of their exact queue head.
                        let executor = permit.executor.clone();
                        let work_state = Mutex::new(Some((permit, batch)));
                        schedule_pagecache_writeback(
                            &executor,
                            Work::new(move || {
                                let Some((permit, batch)) = work_state.lock().take() else {
                                    return;
                                };
                                let _permit = permit;
                                let _ = Self::submit_writeback_batch(batch);
                            }),
                        );
                        if last_index == usize::MAX {
                            Self::notify_tagged_writeback_progress(cache);
                            return;
                        }
                        cursor = last_index + 1;
                        continue;
                    }
                    match Self::submit_writeback_batch(batch) {
                        Ok(
                            WritebackSubmitOutcome::Completed | WritebackSubmitOutcome::Submitted,
                        ) => {
                            drop(permit);
                            if last_index == usize::MAX {
                                Self::notify_tagged_writeback_progress(cache);
                                return;
                            }
                            // Acceptance permits claiming a successor. An
                            // outstanding completion retains its own
                            // Writeback ownership.
                            cursor = last_index + 1;
                        }
                        Ok(WritebackSubmitOutcome::Deferred(progress)) => {
                            drop(permit);
                            Self::schedule_tagged_writeback_retry(
                                progress,
                                Arc::downgrade(cache),
                                Arc::downgrade(inode),
                                start_index,
                                frozen_end,
                                epoch,
                                target_index,
                            );
                            return;
                        }
                        Ok(WritebackSubmitOutcome::Failed(_)) => {
                            drop(permit);
                            // The failed batch has already recorded its
                            // errseq in normal completion. Leaving later
                            // tags behind would strand WAIT_AFTER forever;
                            // retire them without recording that same error
                            // a second time.
                            Self::retire_tagged_writeback_generation(
                                cache,
                                start_index,
                                frozen_end,
                                epoch,
                            );
                            return;
                        }
                        Err(_) => {
                            drop(permit);
                            Self::notify_tagged_writeback_progress(cache);
                            return;
                        }
                    }
                }
            }
        }
    }

    pub fn start_writeback_range(
        &self,
        start_index: usize,
        end_index: usize,
    ) -> Result<PageCacheWritebackRange, SystemError> {
        self.start_writeback_range_with_freeze(start_index, end_index, || Ok(()))
            .map(|(_, range)| range)
    }

    /// Freeze filesystem metadata and the matching page-cache dirty
    /// generation at one invalidate-write snapshot boundary.
    ///
    /// The callback must follow the filesystem's normal lock order below the
    /// PageCache invalidate lock. Tag publication then proceeds in bounded
    /// invalidate-write chunks. Dispatch begins only after the final chunk is
    /// released, because backend admission itself takes invalidate-read.
    pub(crate) fn start_writeback_range_with_freeze<T, F>(
        &self,
        start_index: usize,
        end_index: usize,
        freeze: F,
    ) -> Result<(T, PageCacheWritebackRange), SystemError>
    where
        F: FnOnce() -> Result<T, SystemError>,
    {
        self.start_writeback_range_with_freeze_and_chunk_release(
            start_index,
            end_index,
            freeze,
            || {
                crate::sched::sched_yield();
            },
        )
    }

    /// Internal form with an explicit action at each released chunk boundary.
    /// Production uses it to yield; the selftest uses it to verify that the
    /// invalidate writer is actually absent without relying on scheduler
    /// timing.
    pub(super) fn start_writeback_range_with_freeze_and_chunk_release<T, F, C>(
        &self,
        start_index: usize,
        end_index: usize,
        freeze: F,
        chunk_released: C,
    ) -> Result<(T, PageCacheWritebackRange), SystemError>
    where
        F: FnOnce() -> Result<T, SystemError>,
        C: FnMut(),
    {
        self.start_writeback_range_impl(start_index, end_index, freeze, chunk_released, false)?
            .into_result()
    }

    fn start_writeback_range_impl<T, F, C>(
        &self,
        start_index: usize,
        end_index: usize,
        freeze: F,
        mut chunk_released: C,
        submit_first_token_inline: bool,
    ) -> Result<StartedWriteback<T>, SystemError>
    where
        F: FnOnce() -> Result<T, SystemError>,
        C: FnMut(),
    {
        let cache = self.upgrade()?;
        // Keep one freeze scanner's epoch from being split by a later
        // scanner while `invalidate_write` is released between chunks.
        // Truncate and fault paths do not take this lock, so they can make
        // progress at every chunk boundary.
        let _tag_scan = cache.writeback_tag_scan_lock.lock();
        let mut invalidate = cache.invalidate_write();
        let frozen_filesystem_state = freeze()?;
        if start_index > end_index || !cache.supports_writeback() {
            return Ok(StartedWriteback {
                frozen: frozen_filesystem_state,
                range: PageCacheWritebackRange {
                    cache: Arc::downgrade(&cache),
                    start_index,
                    frozen_end: None,
                    writeback_frontier: 0,
                    epoch: 0,
                },
                error: None,
            });
        }

        // Freeze the caller-visible dirty set with an epoch tag, equivalent to
        // Linux's PAGECACHE_TAG_TOWRITE pass but without materializing an
        // unbounded Vec. A monotonic index walk bounds transient memory and
        // prevents a low-index redirtier from starving later pages.
        const WRITEBACK_TAG_CHUNK: usize = 256;
        let (preexisting_writeback_end, dirty_end) = {
            let inner = cache.inner.lock();
            (
                inner.writeback_pages.last_in_range(start_index..=end_index),
                inner.dirty_pages.last_in_range(start_index..=end_index),
            )
        };
        let epoch = {
            let _tagged_writeback = cache.tagged_writeback_lock.lock();
            // The numeric epoch is also the request-generation order used by
            // WAIT_AFTER.  It must therefore be assigned under the same lock
            // which linearizes tag publication; allocating it before this
            // point can invert two concurrent callers and make an earlier
            // waiter ignore the generation that actually froze first.
            let mut epoch = PAGE_CACHE_WRITEBACK_TAG_EPOCH.fetch_add(1, Ordering::AcqRel);
            if epoch == 0 {
                epoch = PAGE_CACHE_WRITEBACK_TAG_EPOCH.fetch_add(1, Ordering::AcqRel);
            }
            epoch
        };
        let Some(frozen_end) = dirty_end.into_iter().chain(preexisting_writeback_end).max() else {
            return Ok(StartedWriteback {
                frozen: frozen_filesystem_state,
                range: PageCacheWritebackRange {
                    cache: Arc::downgrade(&cache),
                    start_index,
                    frozen_end: None,
                    writeback_frontier: 0,
                    epoch,
                },
                error: None,
            });
        };
        let mut tagged_new = false;
        let mut tag_cursor = start_index;
        let writeback_frontier = loop {
            let last_scanned = {
                let _tagged_writeback = cache.tagged_writeback_lock.lock();
                {
                    let inner = cache.inner.lock();
                    let mut last = None;
                    for index in inner
                        .dirty_pages
                        .range(tag_cursor..=frozen_end)
                        .take(WRITEBACK_TAG_CHUNK)
                    {
                        if let Some(entry) = inner.pages.get(index) {
                            // Do not overwrite an earlier caller's frozen
                            // generation.  That caller may currently be
                            // waiting for a deferred queue head; both ranges
                            // can share the eventual writeback. A dependency
                            // producer must claim the page in its original epoch.
                            if entry.writeback_tag() == 0 {
                                entry.set_writeback_tag(epoch);
                                tagged_new = true;
                            }
                            last = Some(*index);
                        }
                    }
                    last
                }
            };
            let scan_complete = last_scanned.is_none_or(|last| last >= frozen_end);
            if scan_complete {
                // An ordinary writeback claimant may have moved an initially
                // dirty page to Writeback while invalidate-write was released
                // between chunks. Sample the final incarnation frontier while
                // the last writer exclusion is still held, so every such I/O
                // is either complete already or bounded by this operation.
                let inner = cache.inner.lock();
                break inner.next_writeback_incarnation.saturating_sub(1);
            }

            tag_cursor = last_scanned
                .expect("an incomplete tag scan must have examined an index")
                .checked_add(1)
                .expect("an incomplete tag scan cannot end at usize::MAX");
            drop(invalidate);
            // Match Linux tag_pages_for_writeback(): release the mapping
            // exclusion as well as the page-cache index lock between bounded
            // chunks, then allow queued faults and invalidators to run.
            chunk_released();
            invalidate = cache.invalidate_write();
        };
        let operation = PageCacheWritebackRange {
            cache: Arc::downgrade(&cache),
            start_index,
            frozen_end: Some(frozen_end),
            writeback_frontier,
            epoch,
        };
        // Backend claim/admission takes invalidate-read. Release the writer
        // only after both metadata and page tags have been frozen.
        drop(invalidate);
        drop(_tag_scan);
        if !tagged_new {
            return Ok(StartedWriteback {
                frozen: frozen_filesystem_state,
                range: operation,
                error: None,
            });
        }

        // Keep the frozen range even on a partially failed dispatch. Domain
        // sync must wait earlier accepted batches under its completion guard.
        let dispatch = (|| -> Result<(), SystemError> {
            // Empty and already-submitted ranges need no execution resource.
            // Prepare before claim, with no page/domain spin lock held.
            let executor = match cache.writeback_executor() {
                Ok(executor) => executor,
                Err(error) => {
                    Self::abandon_tagged_writeback_generation(
                        &cache,
                        start_index,
                        frozen_end,
                        epoch,
                        error.clone(),
                    );
                    return Err(error);
                }
            };
            let inode = match cache.inode().and_then(|inode| inode.upgrade()) {
                Some(inode) => inode,
                None => {
                    Self::abandon_tagged_writeback_generation(
                        &cache,
                        start_index,
                        frozen_end,
                        epoch,
                        SystemError::EIO,
                    );
                    return Err(SystemError::EIO);
                }
            };
            let _domain_io = match cache.try_acquire_domain_io_classified() {
                Ok(permit) => permit,
                Err(super::PageCacheDomainIoAdmissionError::Closed) => {
                    Self::retire_tagged_writeback_generation(
                        &cache,
                        start_index,
                        frozen_end,
                        epoch,
                    );
                    return Err(SystemError::ESTALE);
                }
                Err(super::PageCacheDomainIoAdmissionError::Unavailable(error)) => {
                    Self::abandon_tagged_writeback_generation(
                        &cache,
                        start_index,
                        frozen_end,
                        epoch,
                        error.clone(),
                    );
                    return Err(error);
                }
            };

            let claims_in_worker = Self::claims_in_worker(&cache).inspect_err(|error| {
                Self::abandon_tagged_writeback_generation(
                    &cache,
                    start_index,
                    frozen_end,
                    epoch,
                    error.clone(),
                );
            })?;
            if claims_in_worker {
                // No raw Writeback page may depend on payload queued behind
                // another stacked I/O. Leave the frozen tags Dirty until its
                // worker can claim and synchronously submit them together.
                Self::schedule_tagged_writeback_drain_with_permit(
                    Arc::downgrade(&cache),
                    Arc::downgrade(&inode),
                    start_index,
                    frozen_end,
                    epoch,
                    start_index,
                    None,
                );
                return Ok(());
            }

            // `SYNC_FILE_RANGE_WRITE` is an asynchronous writeout starter: it
            // publishes Dirty -> Writeback and queues legacy I/O, but must not
            // run a synchronous backend write_pages() to completion on the
            // syscall stack. Tagged batches additionally register a precise
            // submission-boundary record. WAIT_BEFORE|WRITE waits for workers to
            // cross that record, while ordinary WRITE returns after dispatch.
            //
            // A token queue stops after its first claimed head. Its submit result
            // or defer continuation is the only path allowed to inspect a
            // successor, preserving delayed-allocation head-first order.
            let mut cursor = start_index;
            loop {
                let (target_index, target_entry, tagged_end) =
                    match Self::find_tagged_writeback_target(&cache, cursor, frozen_end, epoch) {
                        TaggedWritebackSearch::Done => {
                            Self::notify_tagged_writeback_progress(&cache);
                            break;
                        }
                        TaggedWritebackSearch::Advance(next_cursor) => {
                            cursor = next_cursor;
                            crate::sched::sched_yield();
                            continue;
                        }
                        TaggedWritebackSearch::Target { index, entry, end } => (index, entry, end),
                    };

                let Some(permit) = AsyncWritebackPermit::try_acquire(&executor) else {
                    // WRITE is an asynchronous starter. A saturated batch budget
                    // leaves the next frozen tag Dirty and registers a one-shot
                    // drain retry; it must not wait for an older write_pages()
                    // call to finish on the syscall stack.
                    Self::schedule_tagged_writeback_budget_retry(
                        &cache,
                        &inode,
                        start_index,
                        frozen_end,
                        epoch,
                        cursor,
                    );
                    break;
                };
                let claim = match self.claim_tagged_batch_with_admission(
                    &cache,
                    &inode,
                    WritebackBatchRange::new(target_index, tagged_end),
                    &target_entry,
                    epoch,
                    _domain_io.as_ref(),
                ) {
                    Ok(claim) => claim,
                    Err(error) => {
                        drop(permit);
                        Self::abandon_tagged_writeback_generation(
                            &cache,
                            start_index,
                            frozen_end,
                            epoch,
                            error.clone(),
                        );
                        return Err(error);
                    }
                };
                match claim {
                    WritebackClaimOutcome::Deferred(progress) => {
                        drop(permit);
                        // The callback is registered before WRITE returns, so a
                        // claim-time defer has a producer-owned progress edge
                        // rather than relying on an unrelated later reclaim.
                        Self::schedule_tagged_writeback_retry(
                            progress,
                            Arc::downgrade(&cache),
                            Arc::downgrade(&inode),
                            start_index,
                            frozen_end,
                            epoch,
                            target_index,
                        );
                        break;
                    }
                    WritebackClaimOutcome::FailedRecorded(error) => {
                        drop(permit);
                        // The claimed batch has already been completed back to
                        // Dirty and its error recorded by PageCache. Only retire
                        // the remaining frozen tags here.
                        Self::retire_tagged_writeback_generation(
                            &cache,
                            start_index,
                            frozen_end,
                            epoch,
                        );
                        return Err(error);
                    }
                    WritebackClaimOutcome::NoBatch => {
                        drop(permit);
                        let retry_incarnation = {
                            let inner = cache.inner.lock();
                            inner.pages.get(&target_index).and_then(|current| {
                                (Arc::ptr_eq(current, &target_entry)
                                    && inner.dirty_pages.contains(&target_index)
                                    && current.writeback_tag() == epoch)
                                    .then(|| current.writeback_incarnation.load(Ordering::Acquire))
                            })
                        };
                        if let Some(observed_incarnation) = retry_incarnation {
                            if let Err(error) = Self::register_tagged_writeback_incarnation_retry(
                                &cache,
                                Arc::downgrade(&inode),
                                target_entry,
                                observed_incarnation,
                                TaggedWritebackCursor {
                                    start_index,
                                    frozen_end,
                                    epoch,
                                    cursor: target_index,
                                },
                            ) {
                                Self::abandon_tagged_writeback_generation(
                                    &cache,
                                    start_index,
                                    frozen_end,
                                    epoch,
                                    error.clone(),
                                );
                                return Err(error);
                            }
                            break;
                        }
                        if target_index == usize::MAX {
                            Self::notify_tagged_writeback_progress(&cache);
                            break;
                        }
                        cursor = target_index + 1;
                    }
                    WritebackClaimOutcome::Claimed(batch) => {
                        let last_index = batch
                            .entries
                            .last()
                            .map(|(index, _, _)| *index)
                            .unwrap_or(target_index);
                        if batch.submission.is_none() {
                            // Legacy has no Deferred outcome, so subsequent
                            // batches may be queued without a token edge. The
                            // worker clears the per-generation submission record
                            // only after PageCache completion and errseq
                            // publication make the batch result observable.
                            let executor = permit.executor.clone();
                            let work_state = Mutex::new(Some((permit, batch)));
                            schedule_pagecache_writeback(
                                &executor,
                                Work::new(move || {
                                    let Some((permit, batch)) = work_state.lock().take() else {
                                        return;
                                    };
                                    let _permit = permit;
                                    let _ = Self::submit_writeback_batch(batch);
                                }),
                            );
                            if last_index == usize::MAX {
                                break;
                            }
                            cursor = last_index + 1;
                            continue;
                        }

                        let submit = if submit_first_token_inline {
                            Self::run_tagged_writeback_submission
                        } else {
                            Self::schedule_tagged_writeback_submission
                        };
                        // Only the first Token head is run inline, after all
                        // scan/invalidate/admission locks have been released.
                        // Its successor uses the same asynchronous continuation.
                        submit(
                            Arc::downgrade(&cache),
                            Arc::downgrade(&inode),
                            TaggedWritebackCursor {
                                start_index,
                                frozen_end,
                                epoch,
                                cursor: target_index,
                            },
                            last_index,
                            permit,
                            batch,
                        );
                        break;
                    }
                }
            }

            Ok(())
        })();
        Ok(StartedWriteback {
            frozen: frozen_filesystem_state,
            range: operation,
            error: dispatch.err(),
        })
    }

    /// Schedule one bounded reclaimer batch without doing page/MM work on the
    /// reclaim thread. A busy runner or domain budget leaves pages Dirty for a
    /// later round; lock-taking claim/snapshot work runs in the I/O worker.
    pub(crate) fn try_start_reclaimer_writeback_range(
        &self,
        start_index: usize,
        end_index: usize,
    ) -> Result<bool, SystemError> {
        self.start_background_range(start_index, end_index)
            .map(|result| result != BatchAdmission::Busy)
    }

    pub(super) fn start_background_range(
        &self,
        start_index: usize,
        end_index: usize,
    ) -> Result<BatchAdmission, SystemError> {
        let cache = self.upgrade()?;
        if !cache.supports_writeback() {
            return Ok(BatchAdmission::Busy);
        }
        let domain_io = match cache.try_acquire_domain_io() {
            Ok(permit) => permit,
            Err(SystemError::ESTALE) => return Ok(BatchAdmission::Busy),
            Err(error) => return Err(error),
        };
        let Some(runner) = ReclaimerRunnerGuard::try_acquire(&cache) else {
            return Ok(BatchAdmission::Busy);
        };
        let Some(executor) = cache.existing_writeback_executor()? else {
            return Ok(BatchAdmission::Busy);
        };
        // Avoid allocating a work item for every queued inode when all
        // slots are busy. Admission is still rechecked after preparation.
        {
            let Some(budget) = ResourceMutexGuard::try_lock(&executor.budget) else {
                return Ok(BatchAdmission::Busy);
            };
            if budget.in_flight >= MAX_ASYNC_WRITEBACK_BATCHES || !budget.retries.is_empty() {
                return Ok(BatchAdmission::Busy);
            }
        }
        let inode = cache
            .inode()
            .and_then(|inode| inode.upgrade())
            .ok_or(SystemError::EIO)?;
        let manager = self.clone();
        // Every fallible object is prepared before owning a domain slot. An
        // allocation failure must not enter Permit::drop and dispatch a retry.
        let work_state = Arc::try_new(Mutex::new(None)).map_err(|_| SystemError::ENOMEM)?;
        let prepared_state = work_state.clone();
        let work = Work::try_new(move || {
            let Some((runner, permit, domain_io, cache, inode)) = prepared_state.lock().take()
            else {
                return;
            };
            crate::mm::allocator::reserve::with_writeback_reserve(|| {
                let _runner = runner;
                let _permit = permit;
                let _domain_io: Option<super::PageCacheDomainIoPermit> = domain_io;
                // Drain the caller's bounded scan range in file-offset order.
                // Keeping one runner per cache prevents overlapping reclaimer
                // workers, while advancing after each submitted batch avoids the
                // former one-batch-per-5-second throughput ceiling. A page dirtied
                // again behind the cursor is intentionally left for a later scan.
                let mut cursor = start_index;
                while cursor <= end_index {
                    let claim = match manager.try_claim_next_batch_with_admission(
                        &cache,
                        &inode,
                        cursor,
                        end_index,
                        _domain_io.as_ref(),
                    ) {
                        Ok(claim) => claim,
                        Err(_) => break,
                    };
                    let batch = match claim {
                        WritebackClaimOutcome::Claimed(batch) => batch,
                        WritebackClaimOutcome::NoBatch => break,
                        WritebackClaimOutcome::Deferred(progress) => {
                            // Reclaim must not wait, but it must not discard the
                            // producer edge either.  Re-enter this try-only path
                            // after progress so WRITE-only users are not reliant
                            // on an unrelated future reclaim round.
                            Self::schedule_reclaimer_deferred_retry(
                                progress,
                                manager.clone(),
                                start_index,
                                end_index,
                            );
                            break;
                        }
                        // The failure was already published and the claimed
                        // pages returned to Dirty; reclaim has no additional
                        // completion or errseq work to perform.
                        WritebackClaimOutcome::FailedRecorded(_) => break,
                    };
                    let Some(last_index) = batch.entries.last().map(|(index, _, _)| *index) else {
                        break;
                    };
                    match Self::submit_writeback_batch(batch) {
                        Ok(
                            WritebackSubmitOutcome::Completed | WritebackSubmitOutcome::Submitted,
                        ) if last_index != usize::MAX => {
                            cursor = last_index + 1;
                        }
                        Ok(
                            WritebackSubmitOutcome::Completed | WritebackSubmitOutcome::Submitted,
                        ) => break,
                        Ok(WritebackSubmitOutcome::Failed(_)) => break,
                        Ok(WritebackSubmitOutcome::Deferred(progress)) => {
                            Self::schedule_reclaimer_deferred_retry(
                                progress,
                                manager.clone(),
                                start_index,
                                end_index,
                            );
                            break;
                        }
                        Err(_) => break,
                    }
                }
            });
        })?;
        let Some((permit, last_slot)) = AsyncWritebackPermit::try_acquire_with_capacity(&executor)
        else {
            return Ok(BatchAdmission::Busy);
        };
        // Admission is the last step: no allocation or fallible operation
        // occurs between storing the permit and publishing the prepared work.
        *work_state.lock() = Some((runner, permit, domain_io, cache, inode));
        schedule_pagecache_writeback(&executor, work);
        Ok(if last_slot {
            BatchAdmission::LastSlot
        } else {
            BatchAdmission::Started
        })
    }
}

impl PageCacheManager {
    pub fn writeback_page(&self, page_index: usize) -> Result<(), SystemError> {
        self.sync_data(page_index, page_index)
            .map_err(SystemError::from)
    }

    pub(super) fn wait_writeback_entry(entry: Arc<PageEntry>) -> Result<(), SystemError> {
        entry.wait_until(|| match entry.state() {
            PageState::Writeback => None,
            PageState::Error => Some(Err(SystemError::EIO)),
            _ => Some(Ok(())),
        })
    }

    fn wait_writeback_entry_incarnation(
        entry: Arc<PageEntry>,
        observed_incarnation: u64,
    ) -> Result<(), SystemError> {
        entry.wait_until(|| Self::writeback_incarnation_result(&entry, observed_incarnation))
    }

    pub(super) fn writeback_incarnation_result(
        entry: &PageEntry,
        observed_incarnation: u64,
    ) -> Option<Result<(), SystemError>> {
        if entry.writeback_incarnation.load(Ordering::Acquire) != observed_incarnation {
            return Some(Ok(()));
        }
        match entry.state() {
            PageState::Writeback => None,
            PageState::Error => Some(Err(SystemError::EIO)),
            _ => Some(Ok(())),
        }
    }

    fn redirty_writeback_entry_locked(
        inner: &mut super::InnerPageCache,
        page_index: usize,
        entry: &Arc<PageEntry>,
        remaining_blocks: u8,
    ) {
        let attached = inner
            .pages
            .get(&page_index)
            .is_some_and(|current| Arc::ptr_eq(current, entry));
        if attached {
            entry
                .dirty_blocks
                .fetch_or(remaining_blocks, Ordering::Relaxed);
            entry.account_state_transition(PageState::Writeback, PageState::Dirty);
            inner.set_index(page_index, 1, true);
            inner.set_index(page_index, 2, false);
        }
        entry.set_state(PageState::Dirty);
    }

    fn cancel_writeback_entry(
        cache: Arc<PageCache>,
        page_index: usize,
        entry: Arc<PageEntry>,
        page: Arc<Page>,
        remaining_blocks: u8,
    ) {
        let completed = entry.writeback_incarnation.load(Ordering::Acquire);
        if remaining_blocks == 0 {
            let _ = Self::complete_writeback_entry_state(
                cache,
                page_index,
                entry,
                page,
                completed,
                Ok(()),
            );
            return;
        }
        page.write().add_flags(PageFlags::PG_DIRTY);
        {
            let mut inner = cache.inner.lock();
            Self::redirty_writeback_entry_locked(&mut inner, page_index, &entry, remaining_blocks);
        }
        entry.notify_waiters();
        Self::dispatch_writeback_incarnation_retries(&cache, &entry, completed);
    }

    pub(super) fn finish_writeback_entry_state(
        cache: Arc<PageCache>,
        page_index: usize,
        entry: Arc<PageEntry>,
        page: Arc<Page>,
        result: Result<(), SystemError>,
        record_error: bool,
        remaining_blocks: u8,
    ) -> Result<(), SystemError> {
        let completed_incarnation = entry.writeback_incarnation.load(Ordering::Acquire);
        if let Err(e) = result {
            if record_error {
                cache.record_writeback_error_with_superblock(e.clone());
            }
            let retry = cache
                .backend()
                .is_none_or(|backend| backend.retry_writeback_error(e.clone()));
            if !retry || remaining_blocks == 0 {
                // The submitted incarnation is finished. Complete through the
                // normal redirty check so a concurrent successor is preserved.
                page.write().add_flags(PageFlags::PG_ERROR);
                return Self::complete_writeback_entry_state(
                    cache,
                    page_index,
                    entry,
                    page,
                    completed_incarnation,
                    Err(e),
                );
            }
            {
                let mut guard = page.write();
                guard.add_flags(PageFlags::PG_ERROR | PageFlags::PG_DIRTY);
            }
            {
                let mut inner = cache.inner.lock();
                // A failed batch releases its permit but frees no dirty
                // memory. Pace only automatic retries of this mapping.
                if matches!(e, SystemError::EIO | SystemError::ENOSPC) {
                    inner.background_retry_ns =
                        crate::time::deadline::now_ns().saturating_add(200_000_000);
                }
                Self::redirty_writeback_entry_locked(
                    &mut inner,
                    page_index,
                    &entry,
                    remaining_blocks,
                );
            }
            entry.notify_waiters();
            Self::dispatch_writeback_incarnation_retries(&cache, &entry, completed_incarnation);
            return Err(e);
        }

        {
            let mut guard = page.write();
            guard.remove_flags(PageFlags::PG_ERROR);
        }

        Self::complete_writeback_entry_state(
            cache,
            page_index,
            entry,
            page,
            completed_incarnation,
            Ok(()),
        )
    }

    fn complete_writeback_entry_state(
        cache: Arc<PageCache>,
        page_index: usize,
        entry: Arc<PageEntry>,
        page: Arc<Page>,
        completed_incarnation: u64,
        result: Result<(), SystemError>,
    ) -> Result<(), SystemError> {
        let page_dirty = page.read().flags().contains(PageFlags::PG_DIRTY);
        {
            let mut inner = cache.inner.lock();
            let attached = inner
                .pages
                .get(&page_index)
                .is_some_and(|current| Arc::ptr_eq(current, &entry));
            if !attached {
                entry.set_state(if page_dirty {
                    PageState::Dirty
                } else {
                    PageState::UpToDate
                });
                drop(inner);
                entry.notify_waiters();
                Self::dispatch_writeback_incarnation_retries(&cache, &entry, completed_incarnation);
                drop(cache.detach_dirty_retention_if_idle());
                return result;
            }
            // `mark_page_dirty{,_prepared}()` publishes redirty through
            // `dirty_pages` while holding `inner`.  The PG_DIRTY sample above
            // must therefore be combined with that publication after taking
            // the same lock; otherwise a redirty registered between the
            // sample and this critical section would be overwritten as clean.
            // Do not read the page flags while holding `inner`: legacy
            // writeback paths acquire the page lock before updating the page
            // cache, so doing so would invert the established lock order.
            let redirtied = page_dirty || inner.dirty_pages.contains(&page_index);
            if redirtied {
                entry.account_state_transition(PageState::Writeback, PageState::Dirty);
                inner.set_index(page_index, 1, true);
                entry.set_state(PageState::Dirty);
            } else {
                entry.account_state_transition(PageState::Writeback, PageState::UpToDate);
                inner.set_index(page_index, 1, false);
                entry.set_state(PageState::UpToDate);
            }
            inner.set_index(page_index, 2, false);
        }
        entry.notify_waiters();
        Self::dispatch_writeback_incarnation_retries(&cache, &entry, completed_incarnation);
        drop(cache.detach_dirty_retention_if_idle());
        result
    }
}
