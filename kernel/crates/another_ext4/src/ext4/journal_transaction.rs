//! Synchronous, single-writer JBD2 transaction core.
//!
//! This module deliberately does not discover the journal inode.  Mount code
//! must validate the journal superblock and provide the complete logical to
//! physical block map.  Keeping mapping outside the commit path also ensures
//! that no filesystem spin lock is held while block I/O is in flight.
#![allow(dead_code)] // Activated only after every production metadata writer uses handles.

use super::journal_batch::{retire, reusable, reuse_restart, JournalBatchCore, RetiredRange};
use super::ShortSpinLock;
use crate::constants::BLOCK_SIZE;
use crate::ext4_defs::{Block, BlockDevice};
use crate::jbd2::{
    block_checksum, checksum_seed, commit_checksum, tag_checksum, BlockType, ChecksumMode,
    Features, Header, Superblock, BLOCK_TAIL_BYTES, CRC32C_CHKSUM, FLAG_ESCAPE, FLAG_LAST_TAG,
    FLAG_SAME_UUID, HEADER_BYTES, MAGIC,
};
use crate::prelude::*;
use core::sync::atomic::{AtomicBool, AtomicU8, Ordering};

const CLEAN: u8 = 0;
const POISONED: u8 = 1;
const MAX_COALESCED_WRITE_BLOCKS: usize = 64;

/// A fully validated journal mapping and its current allocation cursor.
///
/// `logical_blocks[n]` is the filesystem physical block containing journal
/// logical block `n`.  Entry zero is the JBD2 superblock.
pub struct JournalContext {
    pub superblock: Superblock,
    pub logical_blocks: Arc<[PBlockId]>,
    pub journal_blocks: Arc<BTreeSet<PBlockId>>,
    /// Number of addressable blocks on the filesystem device.
    pub target_blocks: u64,
    /// Next journal logical block to allocate.  It must be in the data ring.
    pub head: u32,
    /// Exact 1024-byte JBD2 superblock image read at mount.
    pub superblock_image: Box<[u8; 1024]>,
}

impl JournalContext {
    pub fn validate(&self) -> Result<()> {
        let sb = &self.superblock;
        if sb.block_size as usize != BLOCK_SIZE
            || (sb.features.checksum == ChecksumMode::V3 && sb.checksum_type != CRC32C_CHKSUM)
            || self.logical_blocks.len() != sb.max_len as usize
            || self.journal_blocks.len() < self.logical_blocks.len()
            || self.head < sb.first
            || self.head >= sb.max_len
            || self.target_blocks == 0
        {
            return Err(Ext4Error::new(ErrCode::ENOTSUP));
        }
        if self.logical_blocks.iter().any(|block| {
            *block == 0 || *block >= self.target_blocks || !self.journal_blocks.contains(block)
        }) {
            return Err(Ext4Error::new(ErrCode::EIO));
        }
        Ok(())
    }
}

/// A transaction-private metadata image.  It is intentionally not `Clone`:
/// callers cannot retain a second publishable copy past commit/abort.
pub struct StagedBlock {
    home: PBlockId,
    original: Option<Box<[u8; BLOCK_SIZE]>>,
    image: Box<[u8; BLOCK_SIZE]>,
}

impl StagedBlock {
    pub fn home(&self) -> PBlockId {
        self.home
    }

    pub fn bytes(&self) -> &[u8; BLOCK_SIZE] {
        &self.image
    }
}

/// Publishes metadata images at the selected backend's logical commit point.
/// Synchronous journal commits publish after a durable checkpoint; batch
/// operations publish at acceptance. Old batch checkpoints never republish.
/// Direct commits publish after every synchronous home write has succeeded.
pub(super) trait CachePublisher: Send + Sync {
    /// Publish the operation's final images to in-memory caches.
    ///
    /// This is an irrevocable logical publication, so it must not allocate,
    /// perform I/O, or otherwise fail.  Borrowing the transaction's map also
    /// lets publishers inspect the final image for a particular home block
    /// without building a temporary collection.
    fn publish(&self, blocks: &BTreeMap<PBlockId, StagedBlock>);

    fn publish_home_current(
        &self,
        blocks: &BTreeMap<PBlockId, StagedBlock>,
        _retired: &[RetiredRange],
    ) {
        self.publish(blocks);
    }

    /// Publish one batched transaction at its logical acceptance point. The
    /// default preserves publishers which only maintain decoded value caches.
    fn publish_accepted(
        &self,
        blocks: &BTreeMap<PBlockId, StagedBlock>,
        _sequence: u64,
        _retired: &[RetiredRange],
    ) {
        self.publish(blocks);
    }

    /// Notify discardable caches that the exact Frozen images reached their
    /// home blocks. Old checkpoints must never republish their payload.
    fn checkpoint(&self, _sequence: u64, _blocks: &[StagedBlock]) {}
}

pub(super) trait MetadataBlockSource {
    fn read_committed_metadata(&self, home: PBlockId) -> Result<Block>;
}

impl<T: BlockDevice + ?Sized> MetadataBlockSource for T {
    fn read_committed_metadata(&self, home: PBlockId) -> Result<Block> {
        self.read_block(home)
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum CommitFailure {
    /// No commit record was issued; recovery will ignore any log fragments.
    BeforeCommit,
    /// Commit write or its durability flush failed, so commit is uncertain.
    CommitUncertain,
    /// The transaction committed, but home blocks are not known durable.
    CheckpointFailed,
    /// Home blocks are durable, but the journal tail was not durably cleared.
    TailUpdateFailed,
}

#[derive(Debug)]
pub struct CommitError {
    pub error: Ext4Error,
    pub failure: CommitFailure,
    /// Whether this failure poisoned the transaction core. `BeforeCommit`
    /// alone is insufficient to decide retryability: format/capacity
    /// validation leaves the core usable, while an I/O failure after the
    /// active journal tail reached disk does not.
    pub poisoned: bool,
}

/// Owns the single-writer token and poison state.  The token is held only as
/// an atomic bit; no spin guard crosses a block-device operation.
pub struct JournalTransactionCore {
    writer: AtomicBool,
    poison: AtomicU8,
    context: ShortSpinLock<JournalContext>,
}

/// Synchronous nojournal transaction backend.
///
/// The writer bit is deliberately separate from the filesystem-wide metadata
/// mutation gate: the gate excludes legacy direct writers, while this token
/// owns one staged transaction within this backend.
pub struct DirectTransactionCore {
    writer: AtomicBool,
    poison: AtomicU8,
    target_blocks: u64,
}

impl DirectTransactionCore {
    pub fn new(target_blocks: u64) -> Result<Self> {
        if target_blocks == 0 {
            return Err(Ext4Error::new(ErrCode::EINVAL));
        }
        Ok(Self {
            writer: AtomicBool::new(false),
            poison: AtomicU8::new(CLEAN),
            target_blocks,
        })
    }

    pub(super) fn retry_is_blocked(&self) -> bool {
        self.writer.load(Ordering::Acquire)
    }

    pub fn is_poisoned(&self) -> bool {
        self.poison.load(Ordering::Acquire) != CLEAN
    }

    pub fn can_shutdown(&self) -> bool {
        !self.writer.load(Ordering::Acquire) && !self.is_poisoned()
    }

    pub fn start(&self, credits: usize) -> Result<Transaction<'_>> {
        self.start_with_originals(credits, false)
    }

    pub(super) fn start_direct_range(&self, credits: usize) -> Result<Transaction<'_>> {
        self.start_with_originals(credits, true)
    }

    fn start_with_originals(
        &self,
        credits: usize,
        preserve_originals: bool,
    ) -> Result<Transaction<'_>> {
        if credits == 0 || self.is_poisoned() {
            return Err(Ext4Error::new(if credits == 0 {
                ErrCode::EINVAL
            } else {
                ErrCode::EROFS
            }));
        }
        if self
            .writer
            .compare_exchange(false, true, Ordering::Acquire, Ordering::Relaxed)
            .is_err()
        {
            return Err(Ext4Error::new(ErrCode::EAGAIN));
        }
        Ok(Transaction::new(
            TransactionCoreRef::Direct(self),
            credits,
            preserve_originals,
        ))
    }

    fn poison(&self) {
        self.poison.store(POISONED, Ordering::Release);
    }
}

impl JournalTransactionCore {
    pub fn new(context: JournalContext) -> Result<Self> {
        context.validate()?;
        Ok(Self {
            writer: AtomicBool::new(false),
            poison: AtomicU8::new(CLEAN),
            context: ShortSpinLock::new(context),
        })
    }

    pub(super) fn retry_is_blocked(&self) -> bool {
        self.writer.load(Ordering::Acquire)
    }

    pub fn is_poisoned(&self) -> bool {
        self.poison.load(Ordering::Acquire) != CLEAN
    }

    /// Transfer the single recovered journal owner into batching. Recovery
    /// and host callers may continue using the original synchronous backend;
    /// a mounted filesystem cannot retain another owner of the same context.
    pub(super) fn into_batch(self, block_budget: usize) -> Result<JournalBatchCore> {
        if self.is_poisoned() {
            return Err(Ext4Error::new(ErrCode::EROFS));
        }
        if !self.can_shutdown() {
            return Err(Ext4Error::new(ErrCode::EAGAIN));
        }
        if self.context.lock().superblock.start != 0 {
            return Err(Ext4Error::new(ErrCode::EIO));
        }
        JournalBatchCore::from_journal(self, block_budget)
    }

    pub fn can_shutdown(&self) -> bool {
        !self.writer.load(Ordering::Acquire) && !self.is_poisoned()
    }

    pub fn owns_block_range(&self, start: PBlockId, end: PBlockId) -> bool {
        start < end
            && self
                .context
                .lock()
                .journal_blocks
                .range(start..end)
                .next()
                .is_some()
    }

    pub fn credits_fit(&self, credits: usize) -> Result<bool> {
        if credits == 0 || self.is_poisoned() {
            return Err(Ext4Error::new(if credits == 0 {
                ErrCode::EINVAL
            } else {
                ErrCode::EROFS
            }));
        }
        let context = self.context.lock();
        required_log_blocks(credits, context.superblock.features)
            .and_then(|needed| ring_len(&context.superblock).map(|available| needed <= available))
    }

    pub fn start(&self, credits: usize) -> Result<Transaction<'_>> {
        if credits == 0 || self.is_poisoned() {
            return Err(Ext4Error::new(if credits == 0 {
                ErrCode::EINVAL
            } else {
                ErrCode::EROFS
            }));
        }
        if self
            .writer
            .compare_exchange(false, true, Ordering::Acquire, Ordering::Relaxed)
            .is_err()
        {
            return Err(Ext4Error::new(ErrCode::EAGAIN));
        }

        // Reserve against a strict upper bound before any mutation is staged.
        let reservation = {
            let context = self.context.lock();
            required_log_blocks(credits, context.superblock.features).and_then(|needed| {
                ring_len(&context.superblock).map(|available| needed <= available)
            })
        };
        let fits = match reservation {
            Ok(fits) => fits,
            Err(error) => {
                self.writer.store(false, Ordering::Release);
                return Err(error);
            }
        };
        if !fits {
            self.writer.store(false, Ordering::Release);
            return Err(Ext4Error::new(ErrCode::E2BIG));
        }
        Ok(Transaction::new(
            TransactionCoreRef::Journal(self),
            credits,
            false,
        ))
    }

    fn poison(&self) {
        self.poison.store(POISONED, Ordering::Release);
    }
}

#[derive(Clone, Copy)]
pub(super) enum TransactionCoreRef<'a> {
    Journal(&'a JournalTransactionCore),
    Direct(&'a DirectTransactionCore),
    Batch(&'a JournalBatchCore),
}

pub struct Transaction<'a> {
    core: TransactionCoreRef<'a>,
    credits: usize,
    staged: BTreeMap<PBlockId, StagedBlock>,
    retired: Vec<RetiredRange>,
    preserve_originals: bool,
    // A new inode has at most one external xattr block. In direct mode its
    // allocation and contents must be durable before the inode can point to it.
    new_xattr_homes: Option<[PBlockId; 3]>,
    owns_writer: bool,
    orphan_index: Option<Arc<AtomicBool>>,
}

impl Transaction<'_> {
    pub(super) fn new(
        core: TransactionCoreRef<'_>,
        credits: usize,
        preserve_originals: bool,
    ) -> Transaction<'_> {
        Transaction {
            core,
            credits,
            staged: BTreeMap::new(),
            retired: Vec::new(),
            preserve_originals,
            owns_writer: true,
            new_xattr_homes: None,
            orphan_index: None,
        }
    }
    /// The caller owns the exclusive metadata gate until this transaction is
    /// consumed. Index changes are provisional until logical publication.
    pub(super) fn track_orphan_index(&mut self, valid: Arc<AtomicBool>) {
        if let Some(previous) = &self.orphan_index {
            debug_assert!(Arc::ptr_eq(previous, &valid));
        } else {
            self.orphan_index = Some(valid);
        }
    }

    /// Replace the final image for `home`.  Re-staging the same home block does
    /// not consume another credit and subsequent reads observe the replacement.
    pub fn stage(&mut self, home: PBlockId, image: Box<[u8; BLOCK_SIZE]>) -> Result<()> {
        if let TransactionCoreRef::Batch(core) = self.core {
            core.validate_home(home)?;
        }
        if !self.staged.contains_key(&home) && self.staged.len() == self.credits {
            return Err(Ext4Error::new(ErrCode::E2BIG));
        }
        self.staged.insert(
            home,
            StagedBlock {
                home,
                original: None,
                image,
            },
        );
        Ok(())
    }

    pub(super) fn stage_new_xattr_block(
        &mut self,
        allocation: super::alloc::RangeAllocation,
        image: Box<[u8; BLOCK_SIZE]>,
    ) -> Result<()> {
        let home = allocation.first;
        self.stage(home, image)?;
        if matches!(self.core, TransactionCoreRef::Direct(_)) {
            let [bitmap, descriptor, _] = allocation.allocation_homes;
            if self.new_xattr_homes.is_some()
                || bitmap == home
                || descriptor == home
                || bitmap == descriptor
                || !self.staged.contains_key(&bitmap)
                || !self.staged.contains_key(&descriptor)
            {
                return Err(Ext4Error::new(ErrCode::EIO));
            }
            self.new_xattr_homes = Some([bitmap, descriptor, home]);
        }
        Ok(())
    }

    /// Remaining operation budget for new metadata homes or retired ranges.
    ///
    /// Batched operations use this only to stop at a restartable boundary
    /// before beginning their next logical mutation. Re-staging an existing
    /// home remains free and the transaction is still the final authority.
    pub(super) fn remaining_credits(&self) -> usize {
        self.credits
            .saturating_sub(self.staged.len().max(self.retired.len()))
    }

    /// Return the transaction-private final image of `home` for mutation.
    ///
    /// The first access snapshots the device block and consumes one credit;
    /// later accesses return the same image, providing read-your-writes and
    /// naturally merging updates to shared metadata blocks.
    pub(super) fn read_for_update<'a, S: MetadataBlockSource + ?Sized>(
        &'a mut self,
        source: &S,
        home: PBlockId,
    ) -> Result<&'a mut [u8; BLOCK_SIZE]> {
        if !self.staged.contains_key(&home) {
            if self.staged.len() == self.credits {
                return Err(Ext4Error::new(ErrCode::E2BIG));
            }
            let block = self.read_base(source, home)?;
            let original = self.preserve_originals.then(|| block.data.clone());
            self.staged.insert(
                home,
                StagedBlock {
                    home,
                    original,
                    image: block.data,
                },
            );
        }
        Ok(self
            .staged
            .get_mut(&home)
            .expect("staged block was just inserted")
            .image
            .as_mut())
    }

    pub(super) fn read<'a, S: MetadataBlockSource + ?Sized>(
        &'a self,
        source: &S,
        home: PBlockId,
    ) -> Result<BlockView<'a>> {
        if let Some(block) = self.staged.get(&home) {
            Ok(BlockView::Staged(block.bytes()))
        } else {
            Ok(BlockView::Device(self.read_base(source, home)?))
        }
    }

    fn read_base<S: MetadataBlockSource + ?Sized>(
        &self,
        source: &S,
        home: PBlockId,
    ) -> Result<Block> {
        match self.core {
            TransactionCoreRef::Batch(core) => core.read_metadata(source, home),
            _ => source.read_committed_metadata(home),
        }
    }

    pub fn is_batch(&self) -> bool {
        matches!(self.core, TransactionCoreRef::Batch(_))
    }

    /// Record retirement before clearing allocation metadata. Synchronous
    /// backends already exclude reuse until their checkpoint completes.
    pub fn retire_blocks(&mut self, start: PBlockId, count: u64) -> Result<()> {
        let range = RetiredRange::blocks(start, count)?;
        if self.is_batch() {
            retire(&mut self.retired, self.credits, range)?;
        }
        Ok(())
    }

    pub fn retire_inode(&mut self, id: InodeId) -> Result<()> {
        if self.is_batch() {
            retire(&mut self.retired, self.credits, RetiredRange::inode(id))?;
        }
        Ok(())
    }

    pub fn block_range_reusable(&self, start: PBlockId, count: u64) -> Result<bool> {
        let range = RetiredRange::blocks(start, count)?;
        Ok(reusable(&self.retired, range)
            && match self.core {
                TransactionCoreRef::Batch(core) => core.resource_reusable(range),
                _ => true,
            })
    }

    pub fn inode_reusable(&self, id: InodeId) -> bool {
        let range = RetiredRange::inode(id);
        reusable(&self.retired, range)
            && match self.core {
                TransactionCoreRef::Batch(core) => core.resource_reusable(range),
                _ => true,
            }
    }

    /// On a quarantined candidate return the first possible restart address.
    /// Allocators skip whole freed extents instead of probing each block while
    /// holding their accounting lock. None means the candidate is reusable.
    pub fn block_reuse_restart(&self, start: PBlockId, count: u64) -> Result<Option<PBlockId>> {
        let range = RetiredRange::blocks(start, count)?;
        Ok(reuse_restart(&self.retired, range).max(match self.core {
            TransactionCoreRef::Batch(core) => core.resource_reuse_restart(range),
            _ => None,
        }))
    }

    /// True means a published retirement can progress after this operation
    /// drops its token. Private-only frees cannot be checkpointed separately
    /// from an atomic operation and must not create an endless EAGAIN retry.
    pub fn request_retirement_progress(&self) -> bool {
        match self.core {
            TransactionCoreRef::Batch(core) => core.request_retirement_progress(),
            _ => false,
        }
    }

    /// Accept an operation into the live metadata view. This is deliberately
    /// distinct from `commit`: successful publication is not durability, and
    /// subsequent disk failures must never trigger reservation rollback.
    pub(super) fn publish(mut self, publisher: &dyn CachePublisher) -> Result<u64> {
        let TransactionCoreRef::Batch(core) = self.core else {
            return Err(Ext4Error::new(ErrCode::EINVAL));
        };
        let result = core.publish(&mut self.staged, &mut self.retired, publisher);
        if result.is_ok() {
            self.orphan_index = None;
        }
        self.release_writer();
        result
    }

    pub fn abort(mut self) {
        self.release_writer();
    }

    /// Detach an explicitly identified private tree/inode image when splitting
    /// a Direct COW operation into ownership, node-image and root phases. Never
    /// use on journal transactions: their images form one indivisible commit.
    pub(super) fn take_direct_image(
        &mut self,
        home: PBlockId,
    ) -> Result<Option<Box<[u8; BLOCK_SIZE]>>> {
        if !matches!(self.core, TransactionCoreRef::Direct(_)) {
            return Err(Ext4Error::new(ErrCode::EINVAL));
        }
        Ok(self.staged.remove(&home).map(|block| block.image))
    }

    pub(super) fn commit(
        mut self,
        device: &dyn BlockDevice,
        publisher: &dyn CachePublisher,
    ) -> core::result::Result<(), CommitError> {
        if self.staged.is_empty() {
            self.release_writer();
            return Ok(());
        }
        match self.core {
            TransactionCoreRef::Journal(_) => self.commit_journal(device, publisher),
            TransactionCoreRef::Direct(_) => self.commit_direct(device, publisher),
            TransactionCoreRef::Batch(_) => self.fail(
                Ext4Error::new(ErrCode::EINVAL),
                CommitFailure::BeforeCommit,
                false,
            ),
        }
    }

    /// Commit a nojournal range allocation in semantic order.
    ///
    /// Allocation homes are written before the inode-table home which makes
    /// the extent reachable.  A failure before the inode write rolls back the
    /// completed allocation homes from their transaction-private snapshots.
    /// Once the inode write is attempted its on-disk state is uncertain, so
    /// the direct backend is poisoned instead of releasing possibly-owned
    /// blocks for reuse.
    pub(super) fn commit_direct_range(
        mut self,
        device: &dyn BlockDevice,
        publisher: &dyn CachePublisher,
        allocation_homes: &[PBlockId],
        inode_home: PBlockId,
    ) -> core::result::Result<(), CommitError> {
        let TransactionCoreRef::Direct(core) = self.core else {
            return self.fail(
                Ext4Error::new(ErrCode::EINVAL),
                CommitFailure::BeforeCommit,
                false,
            );
        };
        if !device.supports_reliable_flush()
            || inode_home >= core.target_blocks
            || allocation_homes.is_empty()
            || allocation_homes.contains(&inode_home)
            || self.staged.len() != allocation_homes.len() + 1
            || !self.staged.contains_key(&inode_home)
            || allocation_homes.iter().any(|home| {
                *home >= core.target_blocks
                    || !self.staged.contains_key(home)
                    || self.staged[home].original.is_none()
            })
            || self.staged[&inode_home].original.is_none()
        {
            return self.fail(
                Ext4Error::new(ErrCode::EINVAL),
                CommitFailure::BeforeCommit,
                false,
            );
        }

        for (completed, home) in allocation_homes.iter().enumerate() {
            let staged = &self.staged[home];
            if let Err(error) = write_bytes(device, *home, staged.bytes()) {
                // The failed write may have reached the device partially.
                // Rewrite its old image as well as every earlier home before
                // declaring the operation safely aborted.
                let rollback = self.rollback_direct_range(device, &allocation_homes[..=completed]);
                return match rollback {
                    Ok(()) => self.fail(error, CommitFailure::BeforeCommit, false),
                    Err(rollback_error) => {
                        self.fail(rollback_error, CommitFailure::CheckpointFailed, true)
                    }
                };
            }
        }

        // The inode must never become durable before the allocation metadata
        // that owns its blocks. Without this boundary a volatile device cache
        // may persist the inode first and expose its blocks as free after a
        // crash. A failed flush is still before publication, so restore every
        // allocation home while the exclusive transaction owner is held.
        if let Err(error) = device.flush() {
            let rollback = self.rollback_direct_range(device, allocation_homes);
            return match rollback {
                Ok(()) => self.fail(error, CommitFailure::BeforeCommit, false),
                Err(rollback_error) => {
                    self.fail(rollback_error, CommitFailure::CheckpointFailed, true)
                }
            };
        }

        let inode = &self.staged[&inode_home];
        if let Err(error) = write_bytes(device, inode_home, inode.bytes()) {
            return self.fail(error, CommitFailure::CommitUncertain, true);
        }
        self.publish_direct(publisher);
        Ok(())
    }

    fn rollback_direct_range(
        &self,
        device: &dyn BlockDevice,
        completed_homes: &[PBlockId],
    ) -> Result<()> {
        for home in completed_homes.iter().rev() {
            let original = self.staged[home]
                .original
                .as_ref()
                .ok_or_else(|| Ext4Error::new(ErrCode::EIO))?;
            write_bytes(device, *home, original)?;
        }
        if !completed_homes.is_empty() && device.supports_reliable_flush() {
            device.flush()?;
        }
        Ok(())
    }

    /// Ordered Direct phase: publish no cache image until every home and the
    /// device flush have succeeded. An attempted write makes failure uncertain;
    /// callers must retain all potentially referenced allocations after error.
    pub(super) fn commit_direct_flush_before_publish(
        mut self,
        device: &dyn BlockDevice,
        publisher: &dyn CachePublisher,
    ) -> core::result::Result<(), CommitError> {
        let TransactionCoreRef::Direct(core) = self.core else {
            return self.fail(
                Ext4Error::new(ErrCode::EINVAL),
                CommitFailure::BeforeCommit,
                false,
            );
        };
        if self.staged.is_empty() {
            self.release_writer();
            return Ok(());
        }
        if !device.supports_reliable_flush() {
            return self.fail(
                Ext4Error::new(ErrCode::ENOTSUP),
                CommitFailure::BeforeCommit,
                false,
            );
        }
        if self
            .staged
            .values()
            .any(|block| block.home >= core.target_blocks)
        {
            return self.fail(
                Ext4Error::new(ErrCode::EINVAL),
                CommitFailure::BeforeCommit,
                false,
            );
        }
        let images = self
            .staged
            .values()
            .map(|block| (block.home, block.bytes()));
        if let Err(error) = write_private_blocks(device, images) {
            return self.fail(error, CommitFailure::CommitUncertain, true);
        }
        if let Err(error) = device.flush() {
            return self.fail(error, CommitFailure::CommitUncertain, true);
        }
        self.publish_direct(publisher);
        Ok(())
    }

    fn publish_direct(&mut self, publisher: &dyn CachePublisher) {
        publisher.publish_home_current(&self.staged, &self.retired);
        self.orphan_index = None;
        self.release_writer();
    }

    fn commit_direct(
        mut self,
        device: &dyn BlockDevice,
        publisher: &dyn CachePublisher,
    ) -> core::result::Result<(), CommitError> {
        let TransactionCoreRef::Direct(core) = self.core else {
            unreachable!()
        };
        if self
            .staged
            .values()
            .any(|block| block.home >= core.target_blocks)
        {
            return self.fail(
                Ext4Error::new(ErrCode::EINVAL),
                CommitFailure::BeforeCommit,
                false,
            );
        }
        if let Some([bitmap, descriptor, home]) = self.new_xattr_homes {
            if !device.supports_reliable_flush() {
                return self.fail(
                    Ext4Error::new(ErrCode::ENOTSUP),
                    CommitFailure::BeforeCommit,
                    false,
                );
            }
            // Persist the allocation (and any earlier release of this home)
            // before overwriting it. The final superblock may already point
            // at a new O_TMPFILE orphan and stays with the namespace.
            let prepare = (|| {
                for id in [bitmap, descriptor] {
                    write_bytes(device, id, self.staged[&id].bytes())?;
                }
                device.flush()?;
                write_bytes(device, home, self.staged[&home].bytes())?;
                device.flush()
            })();
            if let Err(error) = prepare {
                return self.fail(error, CommitFailure::CheckpointFailed, true);
            }
        }
        // BTreeMap iteration supplies a stable physical-block order without a
        // second allocation. It is deterministic, not crash atomic.
        for staged in self.staged.values() {
            if self
                .new_xattr_homes
                .is_some_and(|homes| homes.contains(&staged.home))
            {
                continue;
            }
            if let Err(error) = write_bytes(device, staged.home, staged.bytes()) {
                return self.fail(error, CommitFailure::CheckpointFailed, true);
            }
        }
        self.publish_direct(publisher);
        Ok(())
    }

    fn commit_journal(
        mut self,
        device: &dyn BlockDevice,
        publisher: &dyn CachePublisher,
    ) -> core::result::Result<(), CommitError> {
        let TransactionCoreRef::Journal(core) = self.core else {
            unreachable!()
        };
        let mut images = Vec::new();
        images
            .try_reserve_exact(self.staged.len())
            .map_err(|_| CommitError {
                error: Ext4Error::new(ErrCode::ENOMEM),
                failure: CommitFailure::BeforeCommit,
                poisoned: false,
            })?;
        images.extend(self.staged.values());
        let result = core.commit_images(device, &images, || {
            publisher.publish_home_current(&self.staged, &self.retired)
        });
        if result.is_ok() {
            self.orphan_index = None;
        }
        self.release_writer();
        result
    }

    fn fail<T>(
        &mut self,
        error: Ext4Error,
        failure: CommitFailure,
        poison: bool,
    ) -> core::result::Result<T, CommitError> {
        if poison {
            match self.core {
                TransactionCoreRef::Journal(core) => core.poison(),
                TransactionCoreRef::Direct(core) => core.poison(),
                TransactionCoreRef::Batch(core) => core.fail_stop(),
            }
        }
        self.release_writer();
        Err(CommitError {
            error,
            failure,
            poisoned: poison,
        })
    }

    fn release_writer(&mut self) {
        if self.owns_writer {
            self.owns_writer = false;
            match self.core {
                TransactionCoreRef::Journal(core) => core.writer.store(false, Ordering::Release),
                TransactionCoreRef::Direct(core) => core.writer.store(false, Ordering::Release),
                TransactionCoreRef::Batch(core) => core.release_operation(),
            }
        }
    }
}

impl JournalTransactionCore {
    pub(super) fn validate_home(&self, home: PBlockId) -> Result<()> {
        let context = self.context.lock();
        if home >= context.target_blocks || context.journal_blocks.contains(&home) {
            return Err(Ext4Error::new(ErrCode::EINVAL));
        }
        Ok(())
    }

    /// Borrow immutable frozen images without copying their 4 KiB payloads.
    /// The batch owner is the only caller and owns the disk writer until return.
    pub(super) fn commit_batch_images(
        &self,
        device: &dyn BlockDevice,
        images: &[&StagedBlock],
    ) -> core::result::Result<(), CommitError> {
        if self.is_poisoned() {
            return self.commit_error(
                Ext4Error::new(ErrCode::EROFS),
                CommitFailure::BeforeCommit,
                true,
            );
        }
        if self
            .writer
            .compare_exchange(false, true, Ordering::Acquire, Ordering::Relaxed)
            .is_err()
        {
            return self.commit_error(
                Ext4Error::new(ErrCode::EAGAIN),
                CommitFailure::BeforeCommit,
                false,
            );
        }
        // Live caches were published at acceptance. Checkpoint must never
        // republish these older images over the next Running batch.
        let result = self.commit_images(device, images, || {});
        self.writer.store(false, Ordering::Release);
        result
    }

    fn commit_error<T>(
        &self,
        error: Ext4Error,
        failure: CommitFailure,
        poison: bool,
    ) -> core::result::Result<T, CommitError> {
        if poison {
            self.poison();
        }
        Err(CommitError {
            error,
            failure,
            poisoned: poison,
        })
    }

    fn commit_images(
        &self,
        device: &dyn BlockDevice,
        images: &[&StagedBlock],
        publish: impl FnOnce(),
    ) -> core::result::Result<(), CommitError> {
        let core = self;
        if !device.supports_reliable_flush() {
            return core.commit_error(
                Ext4Error::new(ErrCode::ENOTSUP),
                CommitFailure::BeforeCommit,
                false,
            );
        }

        // Allocate before locking, then copy directly into the heap image.
        // Taking the array by value would retain a 1 KiB stack temporary.
        let mut sb_image = try_filled_bytes::<1024>(0).map_err(|error| CommitError {
            error,
            failure: CommitFailure::BeforeCommit,
            poisoned: false,
        })?;
        let (sb, mapping, journal_blocks, target_blocks, head) = {
            let context = core.context.lock();
            sb_image.copy_from_slice(&context.superblock_image[..]);
            (
                context.superblock,
                Arc::clone(&context.logical_blocks),
                Arc::clone(&context.journal_blocks),
                context.target_blocks,
                context.head,
            )
        };
        let needed =
            required_log_blocks(images.len(), sb.features).map_err(|error| CommitError {
                error,
                failure: CommitFailure::BeforeCommit,
                poisoned: false,
            })?;
        if needed
            > ring_len(&sb).map_err(|error| CommitError {
                error,
                failure: CommitFailure::BeforeCommit,
                poisoned: false,
            })?
        {
            return core.commit_error(
                Ext4Error::new(ErrCode::E2BIG),
                CommitFailure::BeforeCommit,
                false,
            );
        }

        let sequence = sb.sequence;
        let positions = ring_positions(&sb, head, needed).map_err(|error| CommitError {
            error,
            failure: CommitFailure::BeforeCommit,
            poisoned: false,
        })?;
        if images
            .iter()
            .copied()
            .any(|block| block.home >= target_blocks || journal_blocks.contains(&block.home))
        {
            return core.commit_error(
                Ext4Error::new(ErrCode::EINVAL),
                CommitFailure::BeforeCommit,
                false,
            );
        }
        // Prepare journal-owned buffers and finish format validation before
        // the first write. Once the active tail reaches disk, every device
        // error (including a resource failure in its backend) poisons the mount.
        let encoded = encode_log_images(&sb, sequence, images).map_err(|error| CommitError {
            error,
            failure: CommitFailure::BeforeCommit,
            poisoned: false,
        })?;
        let commit = encode_commit(&sb, sequence).map_err(|error| CommitError {
            error,
            failure: CommitFailure::BeforeCommit,
            poisoned: false,
        })?;
        let mut active_sb_image = try_copy_bytes(&sb_image).map_err(|error| CommitError {
            error,
            failure: CommitFailure::BeforeCommit,
            poisoned: false,
        })?;
        update_superblock(&mut active_sb_image, sequence, head, &sb).map_err(|error| {
            CommitError {
                error,
                failure: CommitFailure::BeforeCommit,
                poisoned: false,
            }
        })?;
        let next_sequence = sequence.wrapping_add(1);
        let mut clean_sb_image = sb_image;
        update_superblock(&mut clean_sb_image, next_sequence, 0, &sb).map_err(|error| {
            CommitError {
                error,
                failure: CommitFailure::BeforeCommit,
                poisoned: false,
            }
        })?;
        // Preserve bytes outside the 1024-byte superblock once, before the
        // first write. Neither active nor clean tail updates may allocate a
        // block by calling read_block after the journal becomes active.
        let mut active_sb_block =
            try_filled_bytes::<BLOCK_SIZE>(0).map_err(|error| CommitError {
                error,
                failure: CommitFailure::BeforeCommit,
                poisoned: false,
            })?;
        device
            .read_blocks(mapping[0], &mut active_sb_block[..])
            .map_err(|error| CommitError {
                error,
                failure: CommitFailure::BeforeCommit,
                poisoned: false,
            })?;
        let mut clean_sb_block = try_copy_bytes(&active_sb_block).map_err(|error| CommitError {
            error,
            failure: CommitFailure::BeforeCommit,
            poisoned: false,
        })?;
        active_sb_block[..1024].copy_from_slice(&active_sb_image[..]);
        clean_sb_block[..1024].copy_from_slice(&clean_sb_image[..]);
        let active_sb_block = Block::new(mapping[0], active_sb_block);
        let clean_sb_block = Block::new(mapping[0], clean_sb_block);
        let commit_logical = *positions.last().unwrap();
        let commit_block = Block::new(mapping[commit_logical as usize], commit);

        // Allocate optional scratch last so it never competes with the
        // buffers needed to complete both superblock updates.
        let (mut write_scratch, scratch_blocks) =
            write_scratch_for(encoded.len().max(images.len()));

        // Publish an active tail before log payload.  Recovery may safely scan
        // an empty/uncommitted transaction after a crash at this point.
        if let Err(error) = device
            .write_block(&active_sb_block)
            .and_then(|_| device.flush())
        {
            return core.commit_error(error, CommitFailure::BeforeCommit, true);
        }

        debug_assert_eq!(encoded.len() + 1, positions.len());
        // A logical ring wrap is a recovery boundary for run construction even
        // when its physical mapping happens to be contiguous. Within each
        // logical segment, coalesce only physically contiguous journal blocks.
        let mut segment_start = 0;
        for segment_end in 1..=encoded.len() {
            let segment_complete = segment_end == encoded.len()
                || positions[segment_end - 1].checked_add(1) != Some(positions[segment_end]);
            if !segment_complete {
                continue;
            }
            let blocks = positions[segment_start..segment_end]
                .iter()
                .zip(encoded[segment_start..segment_end].iter())
                .map(|(logical, bytes)| (mapping[*logical as usize], bytes.bytes()));
            if let Err(error) =
                write_contiguous_blocks(device, blocks, &mut write_scratch, scratch_blocks)
            {
                return core.commit_error(error, CommitFailure::BeforeCommit, true);
            }
            segment_start = segment_end;
        }
        if let Err(error) = device.flush() {
            return core.commit_error(error, CommitFailure::BeforeCommit, true);
        }

        if let Err(error) = device.write_block(&commit_block) {
            return core.commit_error(error, CommitFailure::CommitUncertain, true);
        }
        if let Err(error) = device.flush() {
            return core.commit_error(error, CommitFailure::CommitUncertain, true);
        }

        let home_blocks = images
            .iter()
            .copied()
            .map(|staged| (staged.home, staged.bytes()));
        if let Err(error) =
            write_contiguous_blocks(device, home_blocks, &mut write_scratch, scratch_blocks)
        {
            return core.commit_error(error, CommitFailure::CheckpointFailed, true);
        }
        if let Err(error) = device.flush() {
            return core.commit_error(error, CommitFailure::CheckpointFailed, true);
        }
        publish();

        if let Err(error) = device
            .write_block(&clean_sb_block)
            .and_then(|_| device.flush())
        {
            return core.commit_error(error, CommitFailure::TailUpdateFailed, true);
        }
        {
            let mut context = core.context.lock();
            context.superblock.sequence = next_sequence;
            context.superblock.start = 0;
            context.head = ring_next(&sb, commit_logical);
            context.superblock_image = clean_sb_image;
        }
        Ok(())
    }
}

impl Drop for Transaction<'_> {
    fn drop(&mut self) {
        if let Some(valid) = self.orphan_index.take() {
            valid.store(false, Ordering::Release);
        }
        self.release_writer();
    }
}

pub enum BlockView<'a> {
    Staged(&'a [u8; BLOCK_SIZE]),
    Device(Block),
}

impl core::ops::Deref for BlockView<'_> {
    type Target = [u8; BLOCK_SIZE];
    fn deref(&self) -> &Self::Target {
        match self {
            Self::Staged(bytes) => bytes,
            Self::Device(block) => &block.data,
        }
    }
}

fn ring_len(sb: &Superblock) -> Result<usize> {
    sb.max_len
        .checked_sub(sb.first)
        .map(|n| n as usize)
        .ok_or_else(|| Ext4Error::new(ErrCode::EIO))
}

fn tags_per_descriptor(features: Features) -> Result<usize> {
    let tail = if features.checksum == ChecksumMode::V3 {
        BLOCK_TAIL_BYTES
    } else {
        0
    };
    let overhead = HEADER_BYTES + 16 + tail;
    let available = BLOCK_SIZE
        .checked_sub(overhead)
        .ok_or_else(|| Ext4Error::new(ErrCode::EIO))?;
    let tags = available / features.tag_bytes();
    if tags == 0 {
        Err(Ext4Error::new(ErrCode::EIO))
    } else {
        Ok(tags)
    }
}

fn required_log_blocks(blocks: usize, features: Features) -> Result<usize> {
    let descriptors = blocks
        .checked_add(tags_per_descriptor(features)? - 1)
        .ok_or_else(|| Ext4Error::new(ErrCode::E2BIG))?
        / tags_per_descriptor(features)?;
    blocks
        .checked_add(descriptors)
        .and_then(|n| n.checked_add(1))
        .ok_or_else(|| Ext4Error::new(ErrCode::E2BIG))
}

fn ring_next(sb: &Superblock, current: u32) -> u32 {
    if current + 1 == sb.max_len {
        sb.first
    } else {
        current + 1
    }
}

fn ring_positions(sb: &Superblock, head: u32, count: usize) -> Result<Vec<u32>> {
    if count > ring_len(sb)? || head < sb.first || head >= sb.max_len {
        return Err(Ext4Error::new(ErrCode::E2BIG));
    }
    let mut result = Vec::new();
    result
        .try_reserve_exact(count)
        .map_err(|_| Ext4Error::new(ErrCode::ENOMEM))?;
    let mut current = head;
    for _ in 0..count {
        result.push(current);
        current = ring_next(sb, current);
    }
    Ok(result)
}

/// Only control records and escaped payloads need a private copy. Frozen
/// ordinary payloads stay immutable and are borrowed until checkpoint ends.
enum EncodedBlock<'a> {
    Borrowed(&'a [u8; BLOCK_SIZE]),
    Owned(Box<[u8; BLOCK_SIZE]>),
}

impl EncodedBlock<'_> {
    fn bytes(&self) -> &[u8; BLOCK_SIZE] {
        match self {
            Self::Borrowed(bytes) => bytes,
            Self::Owned(bytes) => bytes,
        }
    }
}

fn encode_log_images<'a>(
    sb: &Superblock,
    sequence: u32,
    all: &[&'a StagedBlock],
) -> Result<Vec<EncodedBlock<'a>>> {
    let seed = checksum_seed(&sb.uuid);
    let per_descriptor = tags_per_descriptor(sb.features)?;
    let mut output = Vec::new();
    output
        .try_reserve_exact(required_log_blocks(all.len(), sb.features)? - 1)
        .map_err(|_| Ext4Error::new(ErrCode::ENOMEM))?;
    for group in all.chunks(per_descriptor) {
        let mut descriptor = try_filled_bytes::<BLOCK_SIZE>(0)?;
        Header {
            block_type: BlockType::Descriptor,
            sequence,
        }
        .encode_into(&mut descriptor[..])?;
        let mut journal_data = Vec::new();
        journal_data
            .try_reserve_exact(group.len())
            .map_err(|_| Ext4Error::new(ErrCode::ENOMEM))?;
        let mut offset = HEADER_BYTES;
        for (index, staged) in group.iter().enumerate() {
            let mut image = EncodedBlock::Borrowed(staged.bytes());
            let mut flags = if index != 0 { FLAG_SAME_UUID } else { 0 };
            if u32::from_be_bytes(
                image.bytes()[..4]
                    .try_into()
                    .map_err(|_| Ext4Error::new(ErrCode::EIO))?,
            ) == MAGIC
            {
                let mut escaped = try_copy_bytes(staged.bytes())?;
                escaped[..4].fill(0);
                image = EncodedBlock::Owned(escaped);
                flags |= FLAG_ESCAPE;
            }
            if index + 1 == group.len() {
                flags |= FLAG_LAST_TAG;
            }
            descriptor[offset..offset + 4].copy_from_slice(&(staged.home as u32).to_be_bytes());
            match sb.features.checksum {
                ChecksumMode::V3 => {
                    if !sb.features.has_64bit && staged.home > u32::MAX as u64 {
                        return Err(Ext4Error::new(ErrCode::ENOTSUP));
                    }
                    descriptor[offset + 4..offset + 8].copy_from_slice(&flags.to_be_bytes());
                    descriptor[offset + 8..offset + 12]
                        .copy_from_slice(&((staged.home >> 32) as u32).to_be_bytes());
                    descriptor[offset + 12..offset + 16].copy_from_slice(
                        &tag_checksum(seed, sequence, &image.bytes()[..]).to_be_bytes(),
                    );
                }
                ChecksumMode::None => {
                    if staged.home > u32::MAX as u64 {
                        return Err(Ext4Error::new(ErrCode::ENOTSUP));
                    }
                    descriptor[offset + 6..offset + 8]
                        .copy_from_slice(&(flags as u16).to_be_bytes());
                }
            }
            offset += sb.features.tag_bytes();
            if index == 0 {
                descriptor[offset..offset + 16].copy_from_slice(&sb.uuid);
                offset += 16;
            }
            journal_data.push(image);
        }
        if sb.features.checksum == ChecksumMode::V3 {
            let checksum = block_checksum(seed, &descriptor[..])?;
            descriptor[BLOCK_SIZE - 4..].copy_from_slice(&checksum.to_be_bytes());
        }
        output.push(EncodedBlock::Owned(descriptor));
        output.extend(journal_data);
    }
    Ok(output)
}

fn encode_commit(sb: &Superblock, sequence: u32) -> Result<Box<[u8; BLOCK_SIZE]>> {
    let mut block = try_filled_bytes::<BLOCK_SIZE>(0)?;
    Header {
        block_type: BlockType::Commit,
        sequence,
    }
    .encode_into(&mut block[..])?;
    if sb.features.checksum == ChecksumMode::V3 {
        let checksum = commit_checksum(checksum_seed(&sb.uuid), &block[..])?;
        block[16..20].copy_from_slice(&checksum.to_be_bytes());
    }
    Ok(block)
}

fn update_superblock(
    image: &mut [u8; 1024],
    sequence: u32,
    start: u32,
    sb: &Superblock,
) -> Result<()> {
    image[24..28].copy_from_slice(&sequence.to_be_bytes());
    image[28..32].copy_from_slice(&start.to_be_bytes());
    if sb.features.checksum == ChecksumMode::V3 {
        image[252..256].fill(0);
        let checksum = crate::jbd2::superblock_checksum(image)?;
        image[252..256].copy_from_slice(&checksum.to_be_bytes());
    }
    Ok(())
}

fn write_bytes(device: &dyn BlockDevice, id: PBlockId, bytes: &[u8; BLOCK_SIZE]) -> Result<()> {
    let image = try_copy_bytes(bytes)?;
    device.write_block(&Block::new(id, image))
}

/// Write private block images in submission order, combining adjacent homes
/// within the same persistence phase when a bounded scratch buffer is available.
pub(super) fn write_private_blocks<'a>(
    device: &dyn BlockDevice,
    blocks: impl Iterator<Item = (PBlockId, &'a [u8; BLOCK_SIZE])> + Clone,
) -> Result<()> {
    let mut next_home = None;
    let mut run = 0;
    let mut longest = 1;
    for (home, _) in blocks.clone() {
        run = if next_home == Some(home) { run + 1 } else { 1 };
        longest = longest.max(run);
        if longest == MAX_COALESCED_WRITE_BLOCKS {
            break;
        }
        next_home = home.checked_add(1);
    }
    let (mut scratch, limit) = write_scratch_for(longest);
    write_contiguous_blocks(device, blocks, &mut scratch, limit)
}

/// Coalescing is optional. A fragmented allocator may still have enough
/// individual pages to finish an already accepted transaction.
fn write_scratch_for(blocks: usize) -> (Vec<u8>, usize) {
    let limit = blocks.clamp(1, MAX_COALESCED_WRITE_BLOCKS);
    let mut scratch = Vec::new();
    if limit > 1 && scratch.try_reserve_exact(limit * BLOCK_SIZE).is_ok() {
        (scratch, limit)
    } else {
        (scratch, 1)
    }
}

fn write_contiguous_blocks<'a>(
    device: &dyn BlockDevice,
    blocks: impl IntoIterator<Item = (PBlockId, &'a [u8; BLOCK_SIZE])>,
    scratch: &mut Vec<u8>,
    max_blocks: usize,
) -> Result<()> {
    debug_assert!((1..=MAX_COALESCED_WRITE_BLOCKS).contains(&max_blocks));
    debug_assert!(max_blocks == 1 || scratch.capacity() >= max_blocks * BLOCK_SIZE);
    let mut blocks = blocks.into_iter().peekable();
    while let Some((first, image)) = blocks.next() {
        let mut last = first;
        if max_blocks == 1
            || blocks
                .peek()
                .is_none_or(|(next, _)| last.checked_add(1) != Some(*next))
        {
            device.write_blocks(first, image)?;
            continue;
        }
        scratch.clear();
        scratch.extend_from_slice(image);
        while scratch.len() < max_blocks * BLOCK_SIZE {
            let Some((physical, image)) =
                blocks.next_if(|(next, _)| last.checked_add(1) == Some(*next))
            else {
                break;
            };
            scratch.extend_from_slice(image);
            last = physical;
        }
        device.write_blocks(first, scratch)?;
    }
    Ok(())
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;
    use core::sync::atomic::{AtomicUsize, Ordering};

    const TEST_MAX_FAST_METADATA_IMAGES: usize = 16;
    const TEST_LARGE_JOURNAL_BLOCKS: u32 = 64;

    struct MemoryDevice {
        volatile: spin::Mutex<BTreeMap<PBlockId, Box<[u8; BLOCK_SIZE]>>>,
        stable: spin::Mutex<BTreeMap<PBlockId, Box<[u8; BLOCK_SIZE]>>>,
        operation: AtomicUsize,
        fail_at: AtomicUsize,
        fail_at_second: AtomicUsize,
        write_order: spin::Mutex<Vec<PBlockId>>,
        bulk_writes: spin::Mutex<Vec<(PBlockId, usize)>>,
        bulk_calls: AtomicUsize,
        partial_bulk_call: AtomicUsize,
        partial_bulk_prefix: AtomicUsize,
        reads: AtomicUsize,
        writes: AtomicUsize,
        flushes: AtomicUsize,
    }

    impl MemoryDevice {
        fn new() -> Self {
            Self {
                volatile: spin::Mutex::new(BTreeMap::new()),
                stable: spin::Mutex::new(BTreeMap::new()),
                operation: AtomicUsize::new(0),
                fail_at: AtomicUsize::new(usize::MAX),
                fail_at_second: AtomicUsize::new(usize::MAX),
                write_order: spin::Mutex::new(Vec::new()),
                bulk_writes: spin::Mutex::new(Vec::new()),
                bulk_calls: AtomicUsize::new(0),
                partial_bulk_call: AtomicUsize::new(usize::MAX),
                partial_bulk_prefix: AtomicUsize::new(usize::MAX),
                reads: AtomicUsize::new(0),
                writes: AtomicUsize::new(0),
                flushes: AtomicUsize::new(0),
            }
        }

        fn step(&self) -> Result<()> {
            let operation = self.operation.fetch_add(1, Ordering::SeqCst);
            if operation == self.fail_at.load(Ordering::SeqCst)
                || operation == self.fail_at_second.load(Ordering::SeqCst)
            {
                Err(Ext4Error::new(ErrCode::EIO))
            } else {
                Ok(())
            }
        }

        /// Simulate power loss: only the last completed flush epoch survives.
        fn crash(&self) {
            *self.volatile.lock() = self.stable.lock().clone();
        }

        fn stable_block(&self, id: PBlockId) -> Option<Box<[u8; BLOCK_SIZE]>> {
            self.stable.lock().get(&id).cloned()
        }
    }

    impl BlockDevice for MemoryDevice {
        fn read_block(&self, block_id: PBlockId) -> Result<Block> {
            self.reads.fetch_add(1, Ordering::SeqCst);
            Ok(Block::new(
                block_id,
                self.volatile
                    .lock()
                    .get(&block_id)
                    .cloned()
                    .unwrap_or_else(|| Box::new([0; BLOCK_SIZE])),
            ))
        }

        fn write_block(&self, block: &Block) -> Result<()> {
            self.writes.fetch_add(1, Ordering::SeqCst);
            self.step()?;
            self.write_order.lock().push(block.id);
            self.volatile.lock().insert(block.id, block.data.clone());
            Ok(())
        }

        fn write_blocks(&self, start: PBlockId, data: &[u8]) -> Result<()> {
            if data.is_empty() || !data.len().is_multiple_of(BLOCK_SIZE) {
                return Err(Ext4Error::new(ErrCode::EINVAL));
            }
            let blocks = data.len() / BLOCK_SIZE;
            let call = self.bulk_calls.fetch_add(1, Ordering::SeqCst);
            self.bulk_writes.lock().push((start, blocks));
            let partial = call == self.partial_bulk_call.load(Ordering::SeqCst);
            let prefix = self.partial_bulk_prefix.load(Ordering::SeqCst);

            for (index, bytes) in data.chunks_exact(BLOCK_SIZE).enumerate() {
                if partial && index == prefix {
                    return Err(Ext4Error::new(ErrCode::EIO));
                }
                let id = start
                    .checked_add(index as PBlockId)
                    .ok_or_else(|| Ext4Error::new(ErrCode::EFBIG))?;
                let mut image = Box::new([0; BLOCK_SIZE]);
                image.copy_from_slice(bytes);
                self.write_block(&Block::new(id, image))?;
                if partial {
                    // A failed multi-block request does not promise that its
                    // completed prefix remained only in volatile cache.
                    // Persist the prefix to model the conservative recovery
                    // case required from a real block device after EIO.
                    let stable_image = self.volatile.lock()[&id].clone();
                    self.stable.lock().insert(id, stable_image);
                }
            }
            if partial && prefix >= blocks {
                return Err(Ext4Error::new(ErrCode::EIO));
            }
            Ok(())
        }

        fn flush(&self) -> Result<()> {
            self.flushes.fetch_add(1, Ordering::SeqCst);
            self.step()?;
            *self.stable.lock() = self.volatile.lock().clone();
            Ok(())
        }

        fn supports_reliable_flush(&self) -> bool {
            true
        }
    }

    struct Publisher(AtomicUsize);
    impl CachePublisher for Publisher {
        fn publish(&self, blocks: &BTreeMap<PBlockId, StagedBlock>) {
            self.0.fetch_add(blocks.len(), Ordering::SeqCst);
        }
    }

    #[test]
    fn ordered_direct_phase_is_durable_before_publication() {
        struct DurablePublisher<'a>(&'a MemoryDevice, AtomicUsize);
        impl CachePublisher for DurablePublisher<'_> {
            fn publish(&self, blocks: &BTreeMap<PBlockId, StagedBlock>) {
                for (home, staged) in blocks {
                    assert_eq!(self.0.stable_block(*home).unwrap().as_ref(), staged.bytes());
                }
                self.1.fetch_add(1, Ordering::SeqCst);
            }
        }
        let device = MemoryDevice::new();
        let publisher = DurablePublisher(&device, AtomicUsize::new(0));
        let core = DirectTransactionCore::new(128).unwrap();
        let mut transaction = core.start(2).unwrap();
        let valid = Arc::new(AtomicBool::new(true));
        transaction.track_orphan_index(valid.clone());
        transaction.stage(5, Box::new([5; BLOCK_SIZE])).unwrap();
        transaction.stage(2, Box::new([2; BLOCK_SIZE])).unwrap();
        transaction
            .commit_direct_flush_before_publish(&device, &publisher)
            .unwrap();
        assert!(valid.load(Ordering::Acquire));
        assert_eq!(publisher.1.load(Ordering::SeqCst), 1);
        assert_eq!(device.flushes.load(Ordering::SeqCst), 1);
        assert!(core.start(1).is_ok());
    }

    #[test]
    fn ordered_direct_phase_partial_contiguous_write_never_publishes() {
        let device = MemoryDevice::new();
        device.partial_bulk_call.store(0, Ordering::SeqCst);
        device.partial_bulk_prefix.store(1, Ordering::SeqCst);
        let publisher = Publisher(AtomicUsize::new(0));
        let core = DirectTransactionCore::new(128).unwrap();
        let mut transaction = core.start(3).unwrap();
        let valid = Arc::new(AtomicBool::new(true));
        transaction.track_orphan_index(valid.clone());
        for home in [2, 3, 8] {
            transaction
                .stage(home, Box::new([home as u8; BLOCK_SIZE]))
                .unwrap();
        }
        let error = transaction
            .commit_direct_flush_before_publish(&device, &publisher)
            .unwrap_err();
        assert!(!valid.load(Ordering::Acquire));
        assert_eq!(error.failure, CommitFailure::CommitUncertain);
        assert!(error.poisoned);
        assert_eq!(&*device.bulk_writes.lock(), &[(2, 2)]);
        assert_eq!(device.stable_block(2).unwrap()[0], 2);
        assert!(device.stable_block(3).is_none());
        assert_eq!(device.flushes.load(Ordering::SeqCst), 0);
        assert_eq!(publisher.0.load(Ordering::SeqCst), 0);
        assert_eq!(core.start(1).err().unwrap().code(), ErrCode::EROFS);
    }

    #[test]
    fn ordered_direct_phase_write_or_flush_error_never_publishes() {
        for failed_operation in 0..=2 {
            let device = MemoryDevice::new();
            device.fail_at.store(failed_operation, Ordering::SeqCst);
            let publisher = Publisher(AtomicUsize::new(0));
            let core = DirectTransactionCore::new(128).unwrap();
            let mut transaction = core.start(2).unwrap();
            let valid = Arc::new(AtomicBool::new(true));
            transaction.track_orphan_index(valid.clone());
            transaction.stage(2, Box::new([2; BLOCK_SIZE])).unwrap();
            transaction.stage(5, Box::new([5; BLOCK_SIZE])).unwrap();
            let error = transaction
                .commit_direct_flush_before_publish(&device, &publisher)
                .unwrap_err();
            assert!(!valid.load(Ordering::Acquire));
            assert_eq!(error.failure, CommitFailure::CommitUncertain);
            assert!(error.poisoned);
            assert_eq!(publisher.0.load(Ordering::SeqCst), 0);
            assert!(core.is_poisoned());
            assert_eq!(core.start(1).err().unwrap().code(), ErrCode::EROFS);
        }
    }

    #[test]
    fn orphan_index_is_invalidated_by_abort_drop_and_commit_failure() {
        for action in 0..3 {
            let valid = Arc::new(AtomicBool::new(true));
            let device = MemoryDevice::new();
            let publisher = Publisher(AtomicUsize::new(0));
            let core = DirectTransactionCore::new(128).unwrap();
            let mut operation = core.start(1).unwrap();
            operation.track_orphan_index(valid.clone());
            operation.stage(2, Box::new([2; BLOCK_SIZE])).unwrap();
            match action {
                0 => operation.abort(),
                1 => drop(operation),
                _ => {
                    device.fail_at.store(0, Ordering::SeqCst);
                    assert!(operation.commit(&device, &publisher).is_err());
                }
            }
            assert!(!valid.load(Ordering::Acquire));
        }
    }

    #[test]
    fn orphan_index_survives_successful_logical_publication() {
        let device = MemoryDevice::new();
        let publisher = Publisher(AtomicUsize::new(0));
        let direct = DirectTransactionCore::new(128).unwrap();
        let valid = Arc::new(AtomicBool::new(true));
        let mut operation = direct.start(1).unwrap();
        operation.track_orphan_index(valid.clone());
        operation.stage(2, Box::new([2; BLOCK_SIZE])).unwrap();
        operation.commit(&device, &publisher).unwrap();
        assert!(valid.load(Ordering::Acquire));

        let journal = JournalTransactionCore::new(context_with_ring(64, 1)).unwrap();
        let mut operation = staged_journal_transaction(&journal, 1);
        operation.track_orphan_index(valid.clone());
        operation.commit(&device, &publisher).unwrap();
        assert!(valid.load(Ordering::Acquire));

        let batch = JournalBatchCore::new(context_with_ring(64, 1), 32).unwrap();
        let mut operation = batch.start(1).unwrap();
        operation.track_orphan_index(valid.clone());
        operation.stage(2, Box::new([3; BLOCK_SIZE])).unwrap();
        operation.publish(&publisher).unwrap();
        assert!(valid.load(Ordering::Acquire));
        // A newer operation's abort invalidates the current logical index;
        // checkpointing the older accepted batch must not revive it.
        let mut aborted = batch.start(1).unwrap();
        aborted.track_orphan_index(valid.clone());
        aborted.abort();
        batch.request_seal();
        batch.commit_pending(&device).unwrap();
        assert!(!valid.load(Ordering::Acquire));
    }

    #[test]
    fn orphan_index_is_invalidated_at_every_journal_failure_boundary() {
        for failure in 0..14 {
            let device = MemoryDevice::new();
            device.fail_at.store(failure, Ordering::SeqCst);
            let publisher = Publisher(AtomicUsize::new(0));
            let journal = JournalTransactionCore::new(context_with_ring(64, 1)).unwrap();
            let valid = Arc::new(AtomicBool::new(true));
            let mut operation = staged_journal_transaction(&journal, 1);
            operation.track_orphan_index(valid.clone());
            let result = operation.commit(&device, &publisher);
            assert_eq!(valid.load(Ordering::Acquire), result.is_ok());
        }
    }

    #[test]
    fn direct_commit_writes_home_blocks_in_order_then_publishes() {
        let device = MemoryDevice::new();
        let publisher = Publisher(AtomicUsize::new(0));
        let core = DirectTransactionCore::new(128).unwrap();
        let mut transaction = core.start(3).unwrap();
        transaction.stage(9, Box::new([9; BLOCK_SIZE])).unwrap();
        transaction.stage(2, Box::new([2; BLOCK_SIZE])).unwrap();
        transaction.stage(5, Box::new([5; BLOCK_SIZE])).unwrap();

        transaction.commit(&device, &publisher).unwrap();

        assert_eq!(&*device.write_order.lock(), &[2, 5, 9]);
        assert_eq!(publisher.0.load(Ordering::SeqCst), 3);
        assert!(!core.is_poisoned());
        assert!(core.can_shutdown());
    }

    #[test]
    fn direct_write_failure_never_publishes_and_poisons_backend() {
        let device = MemoryDevice::new();
        device.fail_at.store(1, Ordering::SeqCst);
        let publisher = Publisher(AtomicUsize::new(0));
        let core = DirectTransactionCore::new(128).unwrap();
        let mut transaction = core.start(2).unwrap();
        transaction.stage(2, Box::new([2; BLOCK_SIZE])).unwrap();
        transaction.stage(5, Box::new([5; BLOCK_SIZE])).unwrap();

        let error = transaction.commit(&device, &publisher).unwrap_err();

        assert_eq!(error.failure, CommitFailure::CheckpointFailed);
        assert_eq!(publisher.0.load(Ordering::SeqCst), 0);
        assert!(core.is_poisoned());
        assert_eq!(core.start(1).err().unwrap().code(), ErrCode::EROFS);
    }

    #[test]
    fn direct_validation_failure_releases_writer_without_poison() {
        let device = MemoryDevice::new();
        let publisher = Publisher(AtomicUsize::new(0));
        let core = DirectTransactionCore::new(8).unwrap();
        let mut transaction = core.start(1).unwrap();
        transaction.stage(8, Box::new([1; BLOCK_SIZE])).unwrap();

        let error = transaction.commit(&device, &publisher).unwrap_err();

        assert_eq!(error.failure, CommitFailure::BeforeCommit);
        assert!(!core.is_poisoned());
        assert!(core.start(1).is_ok());
    }

    #[test]
    fn direct_backend_allows_only_one_transaction_owner() {
        let core = DirectTransactionCore::new(8).unwrap();
        let transaction = core.start(1).unwrap();
        assert_eq!(core.start(1).err().unwrap().code(), ErrCode::EAGAIN);
        transaction.abort();
        assert!(core.start(1).is_ok());
    }

    #[test]
    fn ordinary_transactions_do_not_retain_rollback_images() {
        let device = MemoryDevice::new();
        let core = DirectTransactionCore::new(8).unwrap();
        let mut transaction = core.start(1).unwrap();

        transaction.read_for_update(&device, 1).unwrap()[0] = 1;

        assert!(transaction.staged[&1].original.is_none());
        transaction.abort();
    }

    #[test]
    fn direct_range_transactions_retain_rollback_images() {
        let device = MemoryDevice::new();
        let core = DirectTransactionCore::new(8).unwrap();
        let mut transaction = core.start_direct_range(1).unwrap();

        transaction.read_for_update(&device, 1).unwrap()[0] = 1;

        assert!(transaction.staged[&1].original.is_some());
        transaction.abort();
    }

    fn staged_direct_range<'a>(
        core: &'a DirectTransactionCore,
        device: &MemoryDevice,
    ) -> Transaction<'a> {
        let mut transaction = core.start_direct_range(4).unwrap();
        for (home, value) in [(9, 9), (2, 2), (5, 5), (7, 7)] {
            transaction
                .read_for_update(device, home)
                .unwrap()
                .fill(value);
        }
        transaction
    }

    #[test]
    fn direct_range_uses_allocation_order_and_inode_last() {
        let device = MemoryDevice::new();
        let publisher = Publisher(AtomicUsize::new(0));
        let core = DirectTransactionCore::new(128).unwrap();
        let transaction = staged_direct_range(&core, &device);

        transaction
            .commit_direct_range(&device, &publisher, &[9, 2, 5], 7)
            .unwrap();

        assert_eq!(&*device.write_order.lock(), &[9, 2, 5, 7]);
        assert_eq!(device.flushes.load(Ordering::SeqCst), 1);
        assert_eq!(device.stable_block(9).unwrap().as_slice(), &[9; BLOCK_SIZE]);
        assert!(device.stable_block(7).is_none());
        assert_eq!(publisher.0.load(Ordering::SeqCst), 4);
        assert!(!core.is_poisoned());
    }

    #[test]
    fn direct_range_restores_failed_allocation_home_before_continuing() {
        let device = MemoryDevice::new();
        device.fail_at.store(1, Ordering::SeqCst);
        let publisher = Publisher(AtomicUsize::new(0));
        let core = DirectTransactionCore::new(128).unwrap();
        let transaction = staged_direct_range(&core, &device);

        let error = transaction
            .commit_direct_range(&device, &publisher, &[9, 2, 5], 7)
            .unwrap_err();

        assert_eq!(error.failure, CommitFailure::BeforeCommit);
        assert_eq!(publisher.0.load(Ordering::SeqCst), 0);
        assert_eq!(&*device.write_order.lock(), &[9, 2, 9]);
        assert_eq!(device.volatile.lock()[&9].as_slice(), &[0; BLOCK_SIZE]);
        assert_eq!(device.volatile.lock()[&2].as_slice(), &[0; BLOCK_SIZE]);
        assert!(!core.is_poisoned());
    }

    #[test]
    fn direct_range_restores_each_failed_allocation_home() {
        for failed_home in 0..3 {
            let device = MemoryDevice::new();
            device.fail_at.store(failed_home, Ordering::SeqCst);
            let publisher = Publisher(AtomicUsize::new(0));
            let core = DirectTransactionCore::new(128).unwrap();
            let transaction = staged_direct_range(&core, &device);

            let error = transaction
                .commit_direct_range(&device, &publisher, &[9, 2, 5], 7)
                .unwrap_err();

            assert_eq!(error.failure, CommitFailure::BeforeCommit);
            assert_eq!(publisher.0.load(Ordering::SeqCst), 0);
            for home in [9, 2, 5] {
                let image = device
                    .volatile
                    .lock()
                    .get(&home)
                    .cloned()
                    .unwrap_or_else(|| Box::new([0; BLOCK_SIZE]));
                assert_eq!(image.as_slice(), &[0; BLOCK_SIZE]);
            }
            assert!(!core.is_poisoned());
        }
    }

    #[test]
    fn direct_range_rollback_write_failure_poisons_backend() {
        let device = MemoryDevice::new();
        device.fail_at.store(1, Ordering::SeqCst);
        device.fail_at_second.store(2, Ordering::SeqCst);
        let publisher = Publisher(AtomicUsize::new(0));
        let core = DirectTransactionCore::new(128).unwrap();
        let transaction = staged_direct_range(&core, &device);

        let error = transaction
            .commit_direct_range(&device, &publisher, &[9, 2, 5], 7)
            .unwrap_err();

        assert_eq!(error.failure, CommitFailure::CheckpointFailed);
        assert_eq!(publisher.0.load(Ordering::SeqCst), 0);
        assert!(core.is_poisoned());
    }

    #[test]
    fn direct_range_rollback_flush_failure_poisons_backend() {
        let device = MemoryDevice::new();
        device.fail_at.store(1, Ordering::SeqCst);
        device.fail_at_second.store(4, Ordering::SeqCst);
        let publisher = Publisher(AtomicUsize::new(0));
        let core = DirectTransactionCore::new(128).unwrap();
        let transaction = staged_direct_range(&core, &device);

        let error = transaction
            .commit_direct_range(&device, &publisher, &[9, 2, 5], 7)
            .unwrap_err();

        assert_eq!(error.failure, CommitFailure::CheckpointFailed);
        assert_eq!(publisher.0.load(Ordering::SeqCst), 0);
        assert!(core.is_poisoned());
    }

    #[test]
    fn direct_range_inode_write_failure_is_uncertain_and_poisons() {
        let device = MemoryDevice::new();
        device.fail_at.store(4, Ordering::SeqCst);
        let publisher = Publisher(AtomicUsize::new(0));
        let core = DirectTransactionCore::new(128).unwrap();
        let transaction = staged_direct_range(&core, &device);

        let error = transaction
            .commit_direct_range(&device, &publisher, &[9, 2, 5], 7)
            .unwrap_err();

        assert_eq!(error.failure, CommitFailure::CommitUncertain);
        assert_eq!(publisher.0.load(Ordering::SeqCst), 0);
        assert!(core.is_poisoned());
    }

    #[test]
    fn direct_range_allocation_flush_failure_restores_all_homes() {
        let device = MemoryDevice::new();
        device.fail_at.store(3, Ordering::SeqCst);
        let publisher = Publisher(AtomicUsize::new(0));
        let core = DirectTransactionCore::new(128).unwrap();
        let transaction = staged_direct_range(&core, &device);

        let error = transaction
            .commit_direct_range(&device, &publisher, &[9, 2, 5], 7)
            .unwrap_err();

        assert_eq!(error.failure, CommitFailure::BeforeCommit);
        assert_eq!(publisher.0.load(Ordering::SeqCst), 0);
        for home in [9, 2, 5] {
            assert_eq!(
                device.stable_block(home).unwrap().as_slice(),
                &[0; BLOCK_SIZE]
            );
        }
        assert!(device.stable_block(7).is_none());
        assert!(!core.is_poisoned());
    }

    #[test]
    fn direct_range_allocation_flush_rollback_failure_poisons_backend() {
        let device = MemoryDevice::new();
        device.fail_at.store(3, Ordering::SeqCst);
        device.fail_at_second.store(4, Ordering::SeqCst);
        let publisher = Publisher(AtomicUsize::new(0));
        let core = DirectTransactionCore::new(128).unwrap();
        let transaction = staged_direct_range(&core, &device);

        let error = transaction
            .commit_direct_range(&device, &publisher, &[9, 2, 5], 7)
            .unwrap_err();

        assert_eq!(error.failure, CommitFailure::CheckpointFailed);
        assert_eq!(publisher.0.load(Ordering::SeqCst), 0);
        assert!(core.is_poisoned());
    }

    #[test]
    fn direct_range_rejects_out_of_range_inode_without_io() {
        let device = MemoryDevice::new();
        let publisher = Publisher(AtomicUsize::new(0));
        let core = DirectTransactionCore::new(8).unwrap();
        let mut transaction = core.start_direct_range(4).unwrap();
        for home in [1, 2, 3, 8] {
            transaction.read_for_update(&device, home).unwrap()[0] = 1;
        }

        let error = transaction
            .commit_direct_range(&device, &publisher, &[1, 2, 3], 8)
            .unwrap_err();

        assert_eq!(error.failure, CommitFailure::BeforeCommit);
        assert_eq!(device.writes.load(Ordering::SeqCst), 0);
        assert!(!core.is_poisoned());
    }

    #[test]
    fn read_for_update_merges_shared_block_and_charges_one_credit() {
        let device = MemoryDevice::new();
        let core = JournalTransactionCore::new(context()).unwrap();
        let mut transaction = core.start(1).unwrap();

        transaction.read_for_update(&device, 42).unwrap()[10] = 1;
        transaction.read_for_update(&device, 42).unwrap()[11] = 2;
        assert_eq!(transaction.read(&device, 42).unwrap()[10..12], [1, 2]);
        assert_eq!(
            transaction.read_for_update(&device, 43).unwrap_err().code(),
            ErrCode::E2BIG
        );
    }

    pub(crate) fn context() -> JournalContext {
        context_with_ring(8, 7)
    }

    #[test]
    fn batch_coalesces_operations_without_claiming_durability() {
        let core = JournalBatchCore::new(context_with_ring(64, 1), 32).unwrap();
        let device = MemoryDevice::new();
        let publisher = Publisher(AtomicUsize::new(0));
        for value in 1..=20 {
            let mut operation = core.start(1).unwrap();
            assert_eq!(operation.read_for_update(&device, 2).unwrap()[0], value - 1);
            operation.read_for_update(&device, 2).unwrap()[0] = value;
            assert_eq!(operation.publish(&publisher).unwrap(), value as u64);
        }
        assert_eq!(core.progress().running_blocks, 1);
        assert_eq!(core.progress().durable, 0);
        assert_eq!(device.flushes.load(Ordering::SeqCst), 0);
        core.request_seal();
        assert_eq!(core.commit_pending(&device).unwrap(), Some(20));
        assert_eq!(device.flushes.load(Ordering::SeqCst), 5);
        assert_eq!(device.stable_block(2).unwrap()[0], 20);
        assert_eq!(core.progress().durable, 20);
        assert_eq!(publisher.0.load(Ordering::SeqCst), 20);
    }

    /// Runs an operation exactly inside a device read/flush. This deterministic
    /// interleaving exercises unlocked I/O without timing-dependent threads.
    struct InterleavedDevice {
        inner: MemoryDevice,
        read_hook: spin::Mutex<Option<Box<dyn FnOnce() + Send>>>,
        flush_hook: spin::Mutex<Option<Box<dyn FnOnce() + Send>>>,
        flush_hook_at: AtomicUsize,
    }

    impl InterleavedDevice {
        fn new() -> Self {
            Self {
                inner: MemoryDevice::new(),
                read_hook: spin::Mutex::new(None),
                flush_hook: spin::Mutex::new(None),
                flush_hook_at: AtomicUsize::new(0),
            }
        }
    }

    impl BlockDevice for InterleavedDevice {
        fn read_block(&self, home: PBlockId) -> Result<Block> {
            let snapshot = self.inner.read_block(home)?;
            let hook = if home == 2 {
                self.read_hook.lock().take()
            } else {
                None
            };
            if let Some(hook) = hook {
                hook();
            }
            Ok(snapshot)
        }
        fn write_block(&self, block: &Block) -> Result<()> {
            self.inner.write_block(block)
        }
        fn flush(&self) -> Result<()> {
            let hook = if self.inner.flushes.load(Ordering::SeqCst)
                == self.flush_hook_at.load(Ordering::SeqCst)
            {
                self.flush_hook.lock().take()
            } else {
                None
            };
            if let Some(hook) = hook {
                hook();
            }
            self.inner.flush()
        }
        fn supports_reliable_flush(&self) -> bool {
            true
        }
    }

    #[test]
    fn batch_old_checkpoint_preserves_new_running_image_and_live_cache() {
        let core = Arc::new(JournalBatchCore::new(context(), 4).unwrap());
        let device = Arc::new(InterleavedDevice::new());
        let publisher = Arc::new(Publisher(AtomicUsize::new(0)));
        let mut operation = core.start(1).unwrap();
        operation.stage(2, Box::new([1; BLOCK_SIZE])).unwrap();
        operation.publish(publisher.as_ref()).unwrap();
        let next_core = Arc::clone(&core);
        let next_device = Arc::clone(&device);
        let next_publisher = Arc::clone(&publisher);
        *device.flush_hook.lock() = Some(Box::new(move || {
            assert_eq!(next_core.progress().frozen_blocks, 1);
            let mut operation = next_core.start(1).unwrap();
            assert_eq!(
                operation.read_for_update(next_device.as_ref(), 2).unwrap()[0],
                1
            );
            operation.read_for_update(next_device.as_ref(), 2).unwrap()[0] = 2;
            operation.publish(next_publisher.as_ref()).unwrap();
            assert_eq!(
                next_core.commit_pending(next_device.as_ref()).unwrap(),
                None
            );
        }));
        core.request_seal();
        assert_eq!(core.commit_pending(device.as_ref()).unwrap(), Some(1));
        assert_eq!(device.inner.stable_block(2).unwrap()[0], 1);
        assert_eq!(core.read_metadata(device.as_ref(), 2).unwrap().data[0], 2);
        assert_eq!(core.progress().accepted, 2);
        assert_eq!(core.progress().durable, 1);
        assert_eq!(publisher.0.load(Ordering::SeqCst), 2);
        core.request_seal();
        assert_eq!(core.commit_pending(device.as_ref()).unwrap(), Some(2));
        assert_eq!(device.inner.stable_block(2).unwrap()[0], 2);
        assert_eq!(publisher.0.load(Ordering::SeqCst), 2);
    }

    #[test]
    fn batch_cold_read_retries_when_publication_was_already_checkpointed() {
        let core = Arc::new(JournalBatchCore::new(context(), 4).unwrap());
        let device = Arc::new(InterleavedDevice::new());
        let next_core = Arc::clone(&core);
        let next_device = Arc::clone(&device);
        *device.read_hook.lock() = Some(Box::new(move || {
            let mut operation = next_core.start(1).unwrap();
            operation.stage(2, Box::new([7; BLOCK_SIZE])).unwrap();
            operation.publish(&Publisher(AtomicUsize::new(0))).unwrap();
            next_core.request_seal();
            next_core.commit_pending(next_device.as_ref()).unwrap();
        }));
        assert_eq!(core.read_metadata(device.as_ref(), 2).unwrap().data[0], 7);
        assert_eq!(core.progress().running_blocks, 0);
        assert_eq!(core.progress().frozen_blocks, 0);
    }

    #[test]
    fn batch_wakes_disk_for_deadlines_and_runnable_seals() {
        #[derive(Default)]
        struct Wakes {
            disk: AtomicUsize,
            retries: AtomicUsize,
        }

        impl crate::MetadataMutationWaker for Wakes {
            fn wake_all(&self) {
                self.disk.fetch_add(1, Ordering::Relaxed);
                self.wake_retries();
            }

            fn wake_retries(&self) {
                self.retries.fetch_add(1, Ordering::Relaxed);
            }
        }

        let core = JournalBatchCore::new(context(), 3).unwrap();
        let wakes = Arc::new(Wakes::default());
        core.install_waker(wakes.clone());
        let publish = || {
            let mut operation = core.start(1).unwrap();
            operation.stage(2, Box::new([1; BLOCK_SIZE])).unwrap();
            operation.publish(&Publisher(AtomicUsize::new(0))).unwrap();
        };
        let disk = || wakes.disk.load(Ordering::Relaxed);
        publish();
        assert_eq!(disk(), 1);
        let retries = wakes.retries.load(Ordering::Relaxed);
        publish();
        assert_eq!(disk(), 1);
        assert!(wakes.retries.load(Ordering::Relaxed) > retries);
        publish();
        assert!(core.progress().seal_requested);
        assert!(disk() > 1);
        let device = MemoryDevice::new();
        assert_eq!(core.commit_pending(&device).unwrap(), Some(3));
        let after_commit = disk();
        publish();
        assert_eq!(disk(), after_commit + 1);

        let operation = core.start(1).unwrap();
        core.request_seal();
        assert_eq!(core.commit_pending(&device).unwrap(), None);
        let waiting = disk();
        operation.abort();
        assert!(disk() > waiting);
        assert_eq!(core.commit_pending(&device).unwrap(), Some(4));
    }

    #[test]
    fn batch_capacity_and_seal_respect_private_operation_boundary() {
        let core = JournalBatchCore::new(context(), 2).unwrap();
        let device = MemoryDevice::new();
        let publisher = Publisher(AtomicUsize::new(0));
        assert_eq!(core.start(3).err().unwrap().code(), ErrCode::E2BIG);
        let mut operation = core.start(1).unwrap();
        operation.stage(2, Box::new([1; BLOCK_SIZE])).unwrap();
        core.request_seal();
        assert_eq!(core.commit_pending(&device).unwrap(), None);
        operation.publish(&publisher).unwrap();
        assert_eq!(core.start(1).err().unwrap().code(), ErrCode::EAGAIN);
        assert_eq!(core.commit_pending(&device).unwrap(), Some(1));
        let operation = core.start(1).unwrap();
        core.request_seal();
        operation.abort();
        assert_eq!(core.commit_pending(&device).unwrap(), None);
        assert!(core.start(1).is_ok());
    }

    #[test]
    fn batch_same_home_operations_have_bounded_completion_admission() {
        let core = JournalBatchCore::new(context(), 2).unwrap();
        let device = MemoryDevice::new();
        let publisher = Publisher(AtomicUsize::new(0));
        core.start(1).unwrap().publish(&publisher).unwrap();
        assert_eq!(core.progress().running_operations, 0);
        for value in 1..=2 {
            let mut operation = core.start(1).unwrap();
            operation.stage(2, Box::new([value; BLOCK_SIZE])).unwrap();
            operation.publish(&publisher).unwrap();
        }
        assert_eq!(core.progress().running_blocks, 1);
        assert_eq!(core.progress().running_operations, 2);
        assert!(core.progress().seal_requested);
        assert_eq!(core.start(1).err().unwrap().code(), ErrCode::EAGAIN);
        assert_eq!(core.commit_pending(&device).unwrap(), Some(2));
        assert_eq!(core.progress().running_operations, 0);
        assert!(core.start(1).is_ok());
    }

    #[test]
    fn batch_retirements_survive_frozen_checkpoint_until_clean_tail() {
        let core = Arc::new(JournalBatchCore::new(context(), 4).unwrap());
        let device = Arc::new(InterleavedDevice::new());
        let publisher = Arc::new(Publisher(AtomicUsize::new(0)));
        // The last barrier is after homes were checkpointed. Reuse must still
        // be blocked until this clean-tail flush has completed successfully.
        device.flush_hook_at.store(4, Ordering::SeqCst);
        let mut operation = core.start(2).unwrap();
        operation.stage(2, Box::new([1; BLOCK_SIZE])).unwrap();
        operation.retire_blocks(20, 10).unwrap();
        operation.retire_inode(7).unwrap();
        assert!(!operation.block_range_reusable(29, 1).unwrap());
        assert!(!operation.inode_reusable(7));
        operation.publish(publisher.as_ref()).unwrap();
        assert!(!core.block_range_reusable(20, 1).unwrap());
        let next_core = Arc::clone(&core);
        let next_publisher = Arc::clone(&publisher);
        *device.flush_hook.lock() = Some(Box::new(move || {
            assert!(!next_core.block_range_reusable(20, 10).unwrap());
            assert!(!next_core.inode_reusable(7));
            let mut operation = next_core.start(2).unwrap();
            assert!(!operation.block_range_reusable(20, 1).unwrap());
            operation.stage(3, Box::new([2; BLOCK_SIZE])).unwrap();
            operation.retire_blocks(30, 10).unwrap();
            operation.retire_inode(8).unwrap();
            operation.publish(next_publisher.as_ref()).unwrap();
        }));
        core.request_seal();
        core.commit_pending(device.as_ref()).unwrap();
        assert!(core.block_range_reusable(20, 10).unwrap());
        assert!(core.inode_reusable(7));
        assert!(!core.block_range_reusable(30, 10).unwrap());
        assert!(!core.inode_reusable(8));
        core.request_seal();
        core.commit_pending(device.as_ref()).unwrap();
        assert!(core.block_range_reusable(20, 20).unwrap());
        assert!(core.inode_reusable(8));
    }

    #[test]
    fn batch_retirement_capacity_failure_stays_private_and_ranges_coalesce() {
        let core = JournalBatchCore::new(context(), 2).unwrap();
        let mut operation = core.start(1).unwrap();
        operation.retire_blocks(20, 10).unwrap();
        operation.retire_blocks(30, 10).unwrap();
        assert!(!operation.block_range_reusable(39, 1).unwrap());
        assert!(operation.block_range_reusable(40, 1).unwrap());
        assert_eq!(
            operation.retire_inode(7).unwrap_err().code(),
            ErrCode::E2BIG
        );
        assert_eq!(core.progress().accepted, 0);
        assert!(core.block_range_reusable(20, 20).unwrap());
        operation.abort();
        assert!(core.block_range_reusable(20, 20).unwrap());
    }

    #[test]
    fn batch_reclaim_budget_stops_before_fragmented_retirements_exhaust_it() {
        let core = JournalBatchCore::new(context_with_ring(64, 1), 32).unwrap();
        let mut operation = core.start(32).unwrap();
        operation.stage(2, Box::new([1; BLOCK_SIZE])).unwrap();
        for index in 0..18 {
            assert!(operation.remaining_credits() >= 15);
            operation.retire_blocks(200 + index * 2, 1).unwrap();
        }
        // All releases share one bitmap home. Counting only metadata images
        // would still report 31 credits and overrun retirement capacity.
        assert_eq!(operation.staged.len(), 1);
        assert_eq!(operation.remaining_credits(), 14);
    }

    #[test]
    fn batch_every_disk_failure_is_post_publication_fail_stop() {
        let baseline = MemoryDevice::new();
        let core = JournalBatchCore::new(context(), 4).unwrap();
        let publisher = Publisher(AtomicUsize::new(0));
        let mut operation = core.start(1).unwrap();
        operation.stage(2, Box::new([1; BLOCK_SIZE])).unwrap();
        operation.publish(&publisher).unwrap();
        core.request_seal();
        core.commit_pending(&baseline).unwrap();
        for fail_at in 0..baseline.operation.load(Ordering::SeqCst) {
            let device = MemoryDevice::new();
            device.fail_at.store(fail_at, Ordering::SeqCst);
            let core = JournalBatchCore::new(context(), 4).unwrap();
            let mut operation = core.start(1).unwrap();
            operation.stage(2, Box::new([1; BLOCK_SIZE])).unwrap();
            operation.retire_blocks(20, 10).unwrap();
            operation.publish(&publisher).unwrap();
            core.request_seal();
            let error = core.commit_pending(&device).unwrap_err();
            assert!(error.poisoned);
            assert!(!error.error.is_journal_abort());
            assert!(core.progress().failed);
            assert_eq!(core.progress().accepted, 1);
            assert_eq!(core.progress().durable, 0);
            assert!(!core.block_range_reusable(20, 10).unwrap());
            assert_eq!(core.read_metadata(&device, 2).unwrap().data[0], 1);
            let rejection = core.start(1).err().unwrap();
            assert_eq!(rejection.code(), ErrCode::EROFS);
            assert!(rejection.is_journal_abort());
            assert!(core.credits_fit(1).unwrap_err().is_journal_abort());
        }

        let closed = JournalBatchCore::new(context(), 4).unwrap();
        closed.close();
        assert!(!closed.start(1).err().unwrap().is_journal_abort());
        let stopped = JournalBatchCore::new(context(), 4).unwrap();
        stopped.fail_stop();
        assert!(!stopped.start(1).err().unwrap().is_journal_abort());
    }

    /// A device spy with no heap allocation, including after the first write.
    /// Real allocation injection must not measure the MemoryDevice's maps.
    struct AllocationDevice {
        writes: AtomicUsize,
        flushes: AtomicUsize,
        reject_after_write: bool,
        fail_read: bool,
        corrupt_superblock_tail: AtomicBool,
    }

    impl AllocationDevice {
        fn new(reject_after_write: bool) -> Self {
            Self {
                writes: AtomicUsize::new(0),
                flushes: AtomicUsize::new(0),
                reject_after_write,
                fail_read: false,
                corrupt_superblock_tail: AtomicBool::new(false),
            }
        }
    }

    impl BlockDevice for AllocationDevice {
        fn read_block(&self, id: PBlockId) -> Result<Block> {
            let data =
                Box::try_new([0; BLOCK_SIZE]).map_err(|_| Ext4Error::new(ErrCode::ENOMEM))?;
            Ok(Block::new(id, data))
        }

        fn read_blocks(&self, _start: PBlockId, data: &mut [u8]) -> Result<()> {
            if self.fail_read {
                return Err(Ext4Error::new(ErrCode::EIO));
            }
            data.fill(0xa5);
            Ok(())
        }

        fn write_block(&self, block: &Block) -> Result<()> {
            self.write_blocks(block.id, &block.data[..])
        }

        fn write_blocks(&self, start: PBlockId, data: &[u8]) -> Result<()> {
            self.writes.fetch_add(1, Ordering::SeqCst);
            if start == 100 && data[1024..].iter().any(|byte| *byte != 0xa5) {
                self.corrupt_superblock_tail.store(true, Ordering::SeqCst);
            }
            if self.reject_after_write {
                crate::test_allocator::reject_following_allocations();
            }
            Ok(())
        }

        fn flush(&self) -> Result<()> {
            self.flushes.fetch_add(1, Ordering::SeqCst);
            Ok(())
        }

        fn supports_reliable_flush(&self) -> bool {
            true
        }
    }

    fn allocation_test_transaction(core: &JournalTransactionCore) -> Transaction<'_> {
        let mut transaction = core.start(2).unwrap();
        transaction.stage(2, Box::new([7; BLOCK_SIZE])).unwrap();
        let mut escaped = Box::new([3; BLOCK_SIZE]);
        escaped[..4].copy_from_slice(&MAGIC.to_be_bytes());
        transaction.stage(5, escaped).unwrap();
        transaction
    }

    #[test]
    fn journal_every_preparation_allocation_failure_is_recoverable() {
        let publisher = Publisher(AtomicUsize::new(0));
        let device = AllocationDevice::new(false);
        let core = JournalTransactionCore::new(context()).unwrap();
        let transaction = allocation_test_transaction(&core);
        let scope = crate::test_allocator::FailureScope::new(usize::MAX);
        let result = transaction.commit(&device, &publisher);
        let allocations = scope.attempts();
        drop(scope);
        result.unwrap();
        assert!(allocations > 1);
        let coalesced_writes = device.writes.load(Ordering::SeqCst);

        for fail_at in 0..allocations {
            let device = AllocationDevice::new(false);
            let core = JournalTransactionCore::new(context()).unwrap();
            let transaction = allocation_test_transaction(&core);
            let scope = crate::test_allocator::FailureScope::new(fail_at);
            let result = transaction.commit(&device, &publisher);
            let attempts = scope.attempts();
            drop(scope);
            // The last allocation only joins adjacent writes. Losing it
            // must preserve the transaction and all persistence barriers.
            if fail_at == allocations - 1 {
                result.unwrap();
                assert_eq!(attempts, allocations);
                assert!(device.writes.load(Ordering::SeqCst) > coalesced_writes);
                assert_eq!(device.flushes.load(Ordering::SeqCst), 5);
                assert!(!device.corrupt_superblock_tail.load(Ordering::SeqCst));
                assert!(!core.is_poisoned());
                continue;
            }
            let error = result.unwrap_err();
            assert_eq!(error.error.code(), ErrCode::ENOMEM, "allocation {fail_at}");
            assert_eq!(error.failure, CommitFailure::BeforeCommit);
            assert!(!error.poisoned);
            assert!(!core.is_poisoned());
            assert_eq!(device.writes.load(Ordering::SeqCst), 0);
            assert_eq!(device.flushes.load(Ordering::SeqCst), 0);
            allocation_test_transaction(&core)
                .commit(&device, &publisher)
                .unwrap();
        }
    }

    #[test]
    fn journal_uses_only_prepared_buffers_after_first_write() {
        let device = AllocationDevice::new(true);
        let publisher = Publisher(AtomicUsize::new(0));
        let core = JournalTransactionCore::new(context()).unwrap();
        let transaction = allocation_test_transaction(&core);
        let scope = crate::test_allocator::FailureScope::new(usize::MAX);
        let result = transaction.commit(&device, &publisher);
        drop(scope);
        result.unwrap();
        assert_eq!(device.flushes.load(Ordering::SeqCst), 5);
        assert!(!device.corrupt_superblock_tail.load(Ordering::SeqCst));
    }

    #[test]
    fn journal_superblock_preparation_read_failure_does_not_poison() {
        let mut device = AllocationDevice::new(false);
        device.fail_read = true;
        let publisher = Publisher(AtomicUsize::new(0));
        let core = JournalTransactionCore::new(context()).unwrap();
        let error = allocation_test_transaction(&core)
            .commit(&device, &publisher)
            .unwrap_err();
        assert_eq!(error.error.code(), ErrCode::EIO);
        assert_eq!(error.failure, CommitFailure::BeforeCommit);
        assert!(!error.poisoned);
        assert_eq!(device.writes.load(Ordering::SeqCst), 0);
        assert_eq!(device.flushes.load(Ordering::SeqCst), 0);
        device.fail_read = false;
        allocation_test_transaction(&core)
            .commit(&device, &publisher)
            .unwrap();
    }

    #[test]
    fn journal_payload_borrows_frozen_images_except_escape() {
        let core = JournalTransactionCore::new(context()).unwrap();
        let transaction = allocation_test_transaction(&core);
        let images = transaction.staged.values().collect::<Vec<_>>();
        let sb = core.context.lock().superblock;
        let encoded = encode_log_images(&sb, sb.sequence, &images).unwrap();
        assert!(matches!(encoded[1], EncodedBlock::Borrowed(_)));
        assert!(core::ptr::eq(encoded[1].bytes(), images[0].bytes()));
        assert!(matches!(encoded[2], EncodedBlock::Owned(_)));
        assert_eq!(&encoded[2].bytes()[..4], &[0; 4]);
        assert_eq!(&images[1].bytes()[..4], &MAGIC.to_be_bytes());
    }

    #[test]
    fn journal_multiple_descriptors_keep_payloads_borrowed_and_escape_private() {
        let context = context_with_ring(1024, 1);
        let per_descriptor = tags_per_descriptor(context.superblock.features).unwrap();
        let mut blocks = Vec::new();
        for index in 0..per_descriptor + 1 {
            let mut image = Box::new([index as u8; BLOCK_SIZE]);
            if index == per_descriptor {
                image[..4].copy_from_slice(&MAGIC.to_be_bytes());
            }
            blocks.push(StagedBlock {
                home: 2000 + index as PBlockId,
                original: None,
                image,
            });
        }
        let references = blocks.iter().collect::<Vec<_>>();
        let encoded = encode_log_images(&context.superblock, 7, &references).unwrap();
        assert_eq!(encoded.len(), blocks.len() + 2);
        assert!(matches!(encoded[0], EncodedBlock::Owned(_)));
        assert!(matches!(
            encoded[per_descriptor + 1],
            EncodedBlock::Owned(_)
        ));
        for index in 0..per_descriptor {
            assert!(matches!(encoded[index + 1], EncodedBlock::Borrowed(_)));
            assert!(core::ptr::eq(
                encoded[index + 1].bytes(),
                blocks[index].bytes()
            ));
        }
        let descriptor = encoded[per_descriptor + 1].bytes();
        let flags = u32::from_be_bytes(
            descriptor[HEADER_BYTES + 4..HEADER_BYTES + 8]
                .try_into()
                .unwrap(),
        );
        assert_eq!(flags, FLAG_ESCAPE | FLAG_LAST_TAG);
        let escaped = encoded.last().unwrap().bytes();
        assert_eq!(&escaped[..4], &[0; 4]);
        assert_eq!(&blocks.last().unwrap().bytes()[..4], &MAGIC.to_be_bytes());
        let checksum = u32::from_be_bytes(
            descriptor[HEADER_BYTES + 12..HEADER_BYTES + 16]
                .try_into()
                .unwrap(),
        );
        assert_eq!(
            checksum,
            tag_checksum(checksum_seed(&context.superblock.uuid), 7, escaped)
        );
    }

    #[test]
    fn batch_allocation_failure_preserves_accepted_overlay_and_fails_stop() {
        let publisher = Publisher(AtomicUsize::new(0));
        for fail_at in 0..32 {
            let device = AllocationDevice::new(false);
            let core = JournalBatchCore::new(context(), 4).unwrap();
            let mut operation = core.start(1).unwrap();
            operation.stage(2, Box::new([9; BLOCK_SIZE])).unwrap();
            operation.retire_blocks(20, 10).unwrap();
            operation.publish(&publisher).unwrap();
            core.request_seal();
            let scope = crate::test_allocator::FailureScope::new(fail_at);
            let result = core.commit_pending(&device);
            drop(scope);
            match result {
                Err(error) => {
                    assert_eq!(error.error.code(), ErrCode::ENOMEM);
                    assert_eq!(error.failure, CommitFailure::BeforeCommit);
                    assert!(error.poisoned);
                    assert!(core.progress().failed);
                    assert_eq!(core.progress().accepted, 1);
                    assert_eq!(core.progress().durable, 0);
                    assert_eq!(device.writes.load(Ordering::SeqCst), 0);
                    assert_eq!(device.flushes.load(Ordering::SeqCst), 0);
                    assert_eq!(core.read_metadata(&device, 2).unwrap().data[0], 9);
                    assert!(!core.block_range_reusable(20, 10).unwrap());
                    assert_eq!(core.start(1).err().unwrap().code(), ErrCode::EROFS);
                }
                Ok(_) => {
                    assert_eq!(core.progress().durable, 1);
                    return;
                }
            }
        }
        panic!("allocation failure sweep did not reach a successful commit");
    }

    fn context_with_ring(max_len: u32, head: u32) -> JournalContext {
        let features = Features::validate(
            0,
            crate::jbd2::FEATURE_INCOMPAT_CSUM_V3 | crate::jbd2::FEATURE_INCOMPAT_64BIT,
            0,
        )
        .unwrap();
        let mut image = Box::new([0; 1024]);
        Header {
            block_type: BlockType::SuperblockV2,
            sequence: 7,
        }
        .encode_into(&mut image[..])
        .unwrap();
        image[12..16].copy_from_slice(&(BLOCK_SIZE as u32).to_be_bytes());
        image[16..20].copy_from_slice(&max_len.to_be_bytes());
        image[20..24].copy_from_slice(&1u32.to_be_bytes());
        image[24..28].copy_from_slice(&head.to_be_bytes());
        image[40..44].copy_from_slice(
            &(crate::jbd2::FEATURE_INCOMPAT_CSUM_V3 | crate::jbd2::FEATURE_INCOMPAT_64BIT)
                .to_be_bytes(),
        );
        image[48..64].copy_from_slice(b"0123456789abcdef");
        image[80] = CRC32C_CHKSUM;
        update_superblock(
            &mut image,
            head,
            0,
            &Superblock {
                block_size: BLOCK_SIZE as u32,
                max_len,
                first: 1,
                sequence: 7,
                start: 0,
                errno: 0,
                features,
                uuid: *b"0123456789abcdef",
                checksum_type: CRC32C_CHKSUM,
            },
        )
        .unwrap();
        JournalContext {
            superblock: Superblock::parse(&image[..], BLOCK_SIZE as u32).unwrap(),
            logical_blocks: Vec::from_iter(100..100 + max_len as u64).into(),
            journal_blocks: Arc::new(BTreeSet::from_iter(100..100 + max_len as u64)),
            target_blocks: 1000,
            head,
            superblock_image: image,
        }
    }

    fn context_with_fragmented_log() -> JournalContext {
        let mut context = context_with_ring(TEST_LARGE_JOURNAL_BLOCKS, 1);
        let mut mapping = context.logical_blocks.to_vec();
        for (logical, physical) in mapping.iter_mut().enumerate().skip(1) {
            *physical = 200 + logical as PBlockId * 2;
        }
        context.journal_blocks = Arc::new(mapping.iter().copied().collect());
        context.logical_blocks = mapping.into();
        context
    }

    fn assert_counted_commit_shape(
        homes: usize,
        expected_reads: usize,
        expected_writes: usize,
        expected_bulk_writes: &[(PBlockId, usize)],
    ) {
        let device = MemoryDevice::new();
        let publisher = Publisher(AtomicUsize::new(0));
        let core = JournalTransactionCore::new(context_with_ring(
            TEST_LARGE_JOURNAL_BLOCKS,
            TEST_LARGE_JOURNAL_BLOCKS - 1,
        ))
        .unwrap();
        let mut transaction = core.start(homes).unwrap();
        for home in 42..42 + homes as u64 {
            transaction.read_for_update(&device, home).unwrap()[0] = home as u8;
        }

        transaction.commit(&device, &publisher).unwrap();

        assert_eq!(device.reads.load(Ordering::SeqCst), expected_reads);
        assert_eq!(device.writes.load(Ordering::SeqCst), expected_writes);
        assert_eq!(device.flushes.load(Ordering::SeqCst), 5);
        assert_eq!(&*device.bulk_writes.lock(), expected_bulk_writes);
        assert_eq!(publisher.0.load(Ordering::SeqCst), homes);
        assert!(!core.is_poisoned());
    }

    #[test]
    fn journal_commit_four_homes_has_expected_fixed_io_shape() {
        // The complete superblock is read once during preparation, not again
        // after checkpoint while the journal is active.
        assert_counted_commit_shape(4, 5, 12, &[(163, 1), (101, 4), (42, 4)]);
    }

    #[test]
    fn journal_commit_max_fast_metadata_images_has_expected_fixed_io_shape() {
        assert_counted_commit_shape(
            TEST_MAX_FAST_METADATA_IMAGES,
            17,
            36,
            &[(163, 1), (101, 16), (42, 16)],
        );
    }

    #[test]
    fn journal_commit_splits_physically_fragmented_log_runs() {
        let device = MemoryDevice::new();
        let publisher = Publisher(AtomicUsize::new(0));
        let core = JournalTransactionCore::new(context_with_fragmented_log()).unwrap();

        staged_journal_transaction(&core, 4)
            .commit(&device, &publisher)
            .unwrap();

        assert_eq!(
            &*device.bulk_writes.lock(),
            &[(202, 1), (204, 1), (206, 1), (208, 1), (210, 1), (42, 4)]
        );
        assert_eq!(device.flushes.load(Ordering::SeqCst), 5);
        assert_eq!(publisher.0.load(Ordering::SeqCst), 4);
    }

    #[test]
    fn journal_core_rejects_out_of_range_mapping_at_construction() {
        let mut context = context_with_ring(TEST_LARGE_JOURNAL_BLOCKS, 1);
        let mut mapping = context.logical_blocks.to_vec();
        mapping[2] = context.target_blocks;
        context.journal_blocks = Arc::new(mapping.iter().copied().collect());
        context.logical_blocks = mapping.into();

        let error = JournalTransactionCore::new(context).err().unwrap();
        assert_eq!(error.code(), ErrCode::EIO);
    }

    fn staged_journal_transaction<'a>(
        core: &'a JournalTransactionCore,
        homes: usize,
    ) -> Transaction<'a> {
        let mut transaction = core.start(homes).unwrap();
        for home in 42..42 + homes as PBlockId {
            transaction
                .stage(home, Box::new([home as u8; BLOCK_SIZE]))
                .unwrap();
        }
        transaction
    }

    #[test]
    fn journal_bulk_log_partial_failure_never_publishes() {
        for prefix in [0, 1, 2, 4] {
            let device = MemoryDevice::new();
            device.partial_bulk_call.store(0, Ordering::SeqCst);
            device.partial_bulk_prefix.store(prefix, Ordering::SeqCst);
            let core = JournalTransactionCore::new(context_with_ring(TEST_LARGE_JOURNAL_BLOCKS, 1))
                .unwrap();
            let publisher = Publisher(AtomicUsize::new(0));

            let error = staged_journal_transaction(&core, 4)
                .commit(&device, &publisher)
                .unwrap_err();

            assert_eq!(error.failure, CommitFailure::BeforeCommit);
            assert!(core.is_poisoned());
            assert_eq!(publisher.0.load(Ordering::SeqCst), 0);
            assert_eq!(device.stable_block(101).is_some(), prefix != 0);
            assert!(device.stable_block(42).is_none());
            device.crash();
            assert!(device.stable_block(42).is_none());
        }
    }

    #[test]
    fn journal_bulk_home_partial_failure_keeps_committed_log_for_recovery() {
        for prefix in [0, 1, 2, 3, 4] {
            let device = MemoryDevice::new();
            device.partial_bulk_call.store(1, Ordering::SeqCst);
            device.partial_bulk_prefix.store(prefix, Ordering::SeqCst);
            let core = JournalTransactionCore::new(context_with_ring(TEST_LARGE_JOURNAL_BLOCKS, 1))
                .unwrap();
            let publisher = Publisher(AtomicUsize::new(0));

            let error = staged_journal_transaction(&core, 4)
                .commit(&device, &publisher)
                .unwrap_err();

            assert_eq!(error.failure, CommitFailure::CheckpointFailed);
            assert!(core.is_poisoned());
            assert_eq!(publisher.0.load(Ordering::SeqCst), 0);
            for index in 0..4 {
                assert_eq!(
                    device.stable_block(42 + index as PBlockId).is_some(),
                    index < prefix
                );
            }
            // The commit block is stable before checkpoint starts, so mount
            // recovery has the authoritative complete transaction even when
            // an arbitrary home-block prefix reached stable media.
            assert!(device.stable_block(106).is_some());
            device.crash();
            assert!(device.stable_block(106).is_some());
        }
    }

    #[test]
    fn encodes_escape_and_wraps_ring_without_losing_home_image() {
        let device = MemoryDevice::new();
        let core = JournalTransactionCore::new(context()).unwrap();
        let publisher = Publisher(AtomicUsize::new(0));
        let mut transaction = core.start(1).unwrap();
        let mut image = Box::new([0x5a; BLOCK_SIZE]);
        image[..4].copy_from_slice(&MAGIC.to_be_bytes());
        transaction.stage(42, image).unwrap();
        transaction.commit(&device, &publisher).unwrap();

        // head=7: descriptor at 7, escaped data wraps to 1, commit at 2.
        assert_eq!(&device.stable_block(101).unwrap()[..4], &[0, 0, 0, 0]);
        assert_eq!(&device.stable_block(42).unwrap()[..4], &MAGIC.to_be_bytes());
        assert_eq!(publisher.0.load(Ordering::SeqCst), 1);
        assert!(!core.is_poisoned());
    }

    #[test]
    fn commit_flush_failure_never_publishes_or_checkpoints() {
        let device = MemoryDevice::new();
        // active sb write+flush, descriptor+data writes+flush, commit write,
        // then fail the commit-point flush (zero-based operation 6).
        device.fail_at.store(6, Ordering::SeqCst);
        let core = JournalTransactionCore::new(context()).unwrap();
        let publisher = Publisher(AtomicUsize::new(0));
        let mut transaction = core.start(1).unwrap();
        transaction.stage(42, Box::new([0x33; BLOCK_SIZE])).unwrap();
        let error = transaction.commit(&device, &publisher).unwrap_err();
        assert_eq!(error.failure, CommitFailure::CommitUncertain);
        assert!(core.is_poisoned());
        assert_eq!(publisher.0.load(Ordering::SeqCst), 0);
        device.crash();
        assert!(device.stable_block(42).is_none());
    }

    #[test]
    fn staging_is_deduplicated_and_reads_its_latest_write() {
        let device = MemoryDevice::new();
        let core = JournalTransactionCore::new(context()).unwrap();
        let mut transaction = core.start(1).unwrap();
        transaction.stage(42, Box::new([1; BLOCK_SIZE])).unwrap();
        transaction.stage(42, Box::new([2; BLOCK_SIZE])).unwrap();
        assert_eq!(transaction.read(&device, 42).unwrap()[0], 2);
        transaction.abort();
        assert!(core.start(1).is_ok());
    }
}
