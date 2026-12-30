use crate::constants::*;
use crate::ext4_defs::*;
use crate::format_error;
use crate::prelude::*;
use crate::return_error;
use core::{
    marker::PhantomData,
    num::NonZeroU64,
    sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering},
};
use dragonos_rbtree::{PreparedNode, RBTree};

mod alloc;
mod dir;
mod extent;
mod fallocate;
pub use extent::{ReadPlan, ReadSegment};
pub use fallocate::{
    ExistingBlockImageOutcome, InodeTimeUpdate, NojournalInlineReservation, PreallocationProgress,
};
mod high_level;
mod metadata_cache;
use metadata_cache::{MetadataBlockCache, PublicationPoint};
mod metadata_gate;
#[cfg(test)]
use metadata_gate::METADATA_GATE_DIRECT_MAX;
use metadata_gate::{MetadataMutationGate, MetadataMutationGuard};
pub use metadata_gate::{MetadataMutationWaker, MetadataWriterRetry, MetadataWriterWait};
mod journal;
mod journal_batch;
pub use journal_batch::BatchProgress;
mod journal_recovery;
mod journal_transaction;
mod link;
mod low_level;
mod orphan;
mod truncate;
pub use truncate::StartedSizeChange;
mod rw;
mod short_lock;
use short_lock::ShortSpinLock;
mod xattr;
mod xattr_reclaim;

#[cfg(any(test, feature = "test-api"))]
pub use low_level::DelallocAppendBlockWriteback;
pub use low_level::{
    DelallocAppendBlockPublication, DelallocAppendBlockReservation,
    DelallocAppendBlockSubmitOutcome, DelallocAppendMapperAuthority, DelallocExtentNodePool,
};
pub use low_level::{InodeCreation, InodeOwner, SetAttr};

const METADATA_CACHE_BLOCKS: usize = 1024;

/// Simple fixed-size inode cache.
/// When full, the entire cache is cleared (simple but effective for common workloads).
struct InodeCache {
    entries: BTreeMap<InodeId, InodeRef>,
    max_size: usize,
}

impl InodeCache {
    fn new(max_size: usize) -> Self {
        Self {
            entries: BTreeMap::new(),
            max_size,
        }
    }

    fn get(&self, id: InodeId) -> Option<&InodeRef> {
        self.entries.get(&id)
    }

    fn insert(&mut self, inode_ref: InodeRef) {
        if self.entries.len() >= self.max_size {
            // Simple eviction: clear all when full
            self.entries.clear();
        }
        self.entries.insert(inode_ref.id, inode_ref);
    }

    #[cfg(test)]
    fn invalidate(&mut self, id: InodeId) {
        self.entries.remove(&id);
    }

    /// Update cached entry in-place if it exists. Used after write-back.
    fn update(&mut self, inode_ref: &InodeRef) {
        if self.entries.contains_key(&inode_ref.id) {
            self.entries.insert(inode_ref.id, inode_ref.clone());
        }
    }
}

/// Opaque identity for one delayed-allocation space claim.
///
/// Identities contain a mount generation and an allocation sequence.  Neither
/// component is recycled: a stale writeback token must never be able to
/// consume a later claim, including a claim on another mounted filesystem.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) struct DelallocReservationId {
    mount_generation: u64,
    serial: u64,
}

/// Opaque lease for space reserved by a delayed-allocation write before it has
/// a physical extent.
///
/// The VFS may retain and move this lease with a pending-map entry, but cannot
/// inspect its identity, budget, or allocation class.  It must be explicitly
/// consumed by an `Ext4` lifecycle operation: dropping a live lease is a
/// protocol violation because it would permanently hide capacity from both
/// eager and delayed allocation.
#[must_use = "a delayed-allocation lease must be explicitly released or finalised"]
#[derive(PartialEq, Eq)]
pub struct DelallocLease {
    id: DelallocReservationId,
    data_blocks: u64,
    metadata_blocks: u64,
    active: bool,
    /// A generic ledger lease is sufficient for accounting tests, but it
    /// must never be accepted by the bounded append mapper. The mapper
    /// instead requires this immutable append certificate
    /// to couple a front-end reservation to one inode generation and one
    /// logical block.  Keeping it inside the opaque lease avoids exporting a
    /// forgeable allocation class to VFS callers.
    append_block_certificate: Option<DelallocAppendBlockCertificate>,
}

/// Provenance captured while admitting one production delayed-allocation
/// block.  It is intentionally private to the ext4 crate: the VFS may own the
/// lease but cannot alter the inode/range identity which the mapper verifies
/// before touching allocation metadata.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct DelallocAppendBlockCertificate {
    inode_id: InodeId,
    inode_generation: u32,
    offset: usize,
    /// The ext4 inode EOF observed while the reservation was admitted. This
    /// is the local on-disk EOF used to reject stale append geometry; it is
    /// deliberately not the VFS/PageCache visible EOF. A truncate/resize must
    /// invalidate the certificate rather than allowing a stale delayed
    /// writeback to recreate the old tail.
    expected_durable_eof_before: u64,
}

impl core::fmt::Debug for DelallocLease {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        // Identity and budget are deliberately not observable outside this
        // crate: callers may hold the capability but must not manufacture an
        // allocation class or sort leases by an exposed serial.
        f.write_str("DelallocLease(..)")
    }
}

impl DelallocLease {
    fn deactivate(&mut self) {
        self.active = false;
    }

    /// Validate the opaque capability against its issuing filesystem before a
    /// fail-stop path can terminalise it.  This remains crate-private: VFS
    /// must not inspect or sort reservation identities.
    #[cfg_attr(not(feature = "test-api"), allow(dead_code))]
    pub(super) fn belongs_to_mount(&self, mount_generation: u64) -> bool {
        self.id.mount_generation == mount_generation
    }

    #[cfg_attr(not(feature = "test-api"), allow(dead_code))]
    fn bind_append_block_certificate(
        &mut self,
        inode_id: InodeId,
        inode_generation: u32,
        offset: usize,
        expected_durable_eof_before: u64,
    ) -> Result<()> {
        if !self.active || self.append_block_certificate.is_some() {
            return_error!(
                ErrCode::EINVAL,
                "Delayed-allocation lease cannot be rebound"
            );
        }
        self.append_block_certificate = Some(DelallocAppendBlockCertificate {
            inode_id,
            inode_generation,
            offset,
            expected_durable_eof_before,
        });
        Ok(())
    }

    #[cfg_attr(not(feature = "test-api"), allow(dead_code))]
    fn append_block_certificate(&self) -> Option<DelallocAppendBlockCertificate> {
        self.append_block_certificate
    }
}

impl Drop for DelallocLease {
    fn drop(&mut self) {
        assert!(
            !self.active,
            "Delayed-allocation lease was dropped without release or finalisation"
        );
    }
}

/// Durable state returned after a delayed-allocation reservation has been
/// materialised into an extent, but before its data and extending EOF are
/// committed.
///
/// This is deliberately an opaque, linear receipt.  The successful mapping
/// transaction has already consumed the lease and left a linked orphan on
/// disk, so dropping it would lose the only owner that can either submit the
/// exact full-block payload and remove that orphan or fail the mount.  A
/// future PageCache token stores this receipt while a mapped page is retried;
/// it must not turn a mapped-but-unsubmitted range back into a fresh
/// reservation.
#[must_use = "a mapped delayed-allocation receipt must be completed or fail-stopped"]
#[cfg_attr(not(feature = "test-api"), allow(dead_code))]
pub struct DelallocMappedWriteback {
    mount_generation: u64,
    inode_id: InodeId,
    inode_generation: u32,
    offset: usize,
    end: u64,
    active: bool,
    /// A raw host-test receipt must not be smuggled into a writeback worker.
    /// The production replacement is a distinct `Send` VFS token which also
    /// owns the inode lifecycle lease and drain registration.
    _not_send: PhantomData<*mut ()>,
}

impl core::fmt::Debug for DelallocMappedWriteback {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.write_str("DelallocMappedWriteback(..)")
    }
}

impl DelallocMappedWriteback {
    #[cfg_attr(not(feature = "test-api"), allow(dead_code))]
    fn deactivate(&mut self) {
        self.active = false;
    }
}

impl Drop for DelallocMappedWriteback {
    fn drop(&mut self) {
        assert!(
            !self.active,
            "Mapped delayed-allocation writeback receipt was dropped without completion"
        );
    }
}

// Internal ledger helpers retain the term reservation, while the public API
// makes the capability boundary explicit.
pub(crate) type DelallocReservation = DelallocLease;

/// Selects whether an allocation spends ordinary free space or a particular
/// delayed-allocation claim.  This stays crate-private until phase 3b binds it
/// to a complete PageCache/ext4 writeback token.
#[cfg_attr(not(test), allow(dead_code))]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum AllocationClass {
    Unreserved,
    Delalloc(DelallocReservationId),
}

/// Claim category to debit when materialising a delayed mapping.  Data and
/// extent-tree metadata may not borrow from each other.
#[cfg_attr(not(test), allow(dead_code))]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum DelallocReservationUse {
    Data,
    Metadata,
}

#[cfg_attr(not(test), allow(dead_code))]
impl DelallocReservation {
    pub(crate) const fn data_blocks(&self) -> u64 {
        self.data_blocks
    }

    pub(crate) const fn metadata_blocks(&self) -> u64 {
        self.metadata_blocks
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct DelallocClaim {
    /// Inode provenance shared with the lease and indexed for stat.
    inode_owner: Option<(InodeId, u32)>,
    /// Logical slot of a nojournal inline claim. Journal claims leave it unset.
    inline_block: Option<LBlockId>,
    data_blocks: u64,
    metadata_blocks: u64,
    // Number of one-shot debit records which have changed this claim but have
    // not yet reached their commit-or-rollback decision.  Keeping this next
    // to the claim makes whole-reservation release and finalisation O(1) per
    // lease while holding the global allocation lock.
    inflight_consumptions: u64,
}

/// The ledger-side record backing an outstanding one-shot consumption token.
/// It remains in `AllocationState` until the mapper explicitly commits or
/// rolls back the token, making a forgotten error-path rollback observable at
/// reservation finalisation instead of silently releasing the wrong budget.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct DelallocConsumptionRecord {
    reservation: DelallocReservationId,
    use_kind: DelallocReservationUse,
    blocks: u64,
}

/// All counters that decide whether a physical-block allocation may proceed.
///
/// `alloc_lock` protects this state together with ext4 block/inode bitmaps and
/// free-block counters.  Keeping the ledger in that same critical section is
/// essential: a separate reservation mutex would leave a window in which a
/// direct allocator could spend space already promised to delayed writeback.
#[derive(Debug)]
#[cfg_attr(not(test), allow(dead_code))]
pub(super) struct AllocationState {
    mount_generation: u64,
    next_delalloc_reservation_serial: u64,
    next_delalloc_consumption_serial: u64,
    reserved_data_blocks: u64,
    reserved_metadata_blocks: u64,
    delalloc_claims: RBTree<DelallocReservationId, DelallocClaim>,
    delalloc_consumptions: RBTree<u64, DelallocConsumptionRecord>,
    /// 按 (inode, generation) 索引的延迟分配 claim 数据块。
    ///
    /// `stat_file_attr()` 每次都要知道某 inode 尚未落盘的保留块数。此前它对
    /// `delalloc_claims` 做全表扫描，容器解包/批量写时 claim 数量上升会让每次
    /// stat 变成 O(claims)，整体表现为数分钟级的容器启动延迟。
    /// 这里与 `delalloc_claims` 同步维护一份索引，查询退化为区间求和。
    inode_delalloc_data: RBTree<(InodeId, u32, DelallocReservationId), u64>,
}

static NEXT_DELALLOC_MOUNT_GENERATION: AtomicU64 = AtomicU64::new(1);

impl AllocationState {
    fn mount_id(&self) -> NonZeroU64 {
        NonZeroU64::new(self.mount_generation).expect("mount generations start at one")
    }

    pub(super) fn new() -> Result<Self> {
        let mount_generation = NEXT_DELALLOC_MOUNT_GENERATION
            .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |current| {
                current.checked_add(1)
            })
            .map_err(|_| {
                format_error!(
                    ErrCode::ERANGE,
                    "Delayed-allocation mount generations are exhausted"
                )
            })?;
        Ok(Self {
            // Zero is never issued, so arithmetic overflow cannot silently
            // wrap a stale handle into a valid new claim.
            mount_generation,
            next_delalloc_reservation_serial: 1,
            next_delalloc_consumption_serial: 1,
            reserved_data_blocks: 0,
            reserved_metadata_blocks: 0,
            delalloc_claims: RBTree::new(),
            delalloc_consumptions: RBTree::new(),
            inode_delalloc_data: RBTree::new(),
        })
    }

    /// 设置 claim 的 inode 归属，并同步按 inode 的 stat 索引。
    ///
    /// `owner` 为 `None` 时清除归属并移除索引项。`inode_owner` 是索引的
    /// 唯一来源，任何修改都必须经过本方法，否则 `inode_reserved_data_blocks`
    /// 会漏算。
    pub(super) fn set_claim_inode_owner(
        &mut self,
        id: DelallocReservationId,
        owner: Option<(InodeId, u32)>,
    ) -> Result<()> {
        let claim = self
            .delalloc_claims
            .get_mut(&id)
            .ok_or_else(|| Ext4Error::new(ErrCode::EINVAL))?;
        let previous = claim.inode_owner;
        if previous == owner {
            return Ok(());
        }
        let entry = owner
            .map(|(inode, generation)| {
                PreparedNode::try_new((inode, generation, id), claim.data_blocks)
                    .map_err(|_| Ext4Error::new(ErrCode::ENOMEM))
            })
            .transpose()?;
        if let Some((inode, generation)) = previous {
            self.inode_delalloc_data.remove(&(inode, generation, id));
        }
        if let Some(entry) = entry {
            self.inode_delalloc_data.insert_prepared(entry);
        }
        claim.inode_owner = owner;
        Ok(())
    }

    /// claim 被移除时清理索引。
    fn forget_claim_owner(&mut self, id: DelallocReservationId, claim: &DelallocClaim) {
        if let Some((inode, generation)) = claim.inode_owner {
            self.inode_delalloc_data.remove(&(inode, generation, id));
        }
    }
}

/// The Ext4 filesystem implementation.
pub struct Ext4 {
    block_device: Arc<dyn BlockDevice>,
    /// Bounded raw metadata acceleration. Journal overlays remain the
    /// authoritative accepted view; this cache is always discardable.
    metadata_cache: MetadataBlockCache,
    orphan_index: spin::Mutex<orphan::LegacyOrphanIndex>,
    orphan_index_valid: Arc<AtomicBool>,
    /// Cached superblock to avoid repeated disk reads.
    /// The superblock is loaded once at mount time and updated
    /// in memory whenever it is written to disk.
    // Keep the 1 KiB image out of Ext4 values moved through mount/recovery.
    cached_super_block: Box<ShortSpinLock<SuperBlock>>,
    /// Cached block group descriptors. Loaded at mount time.
    /// Index is block group id.
    cached_block_groups: Vec<ShortSpinLock<BlockGroupDesc>>,
    /// Sorted, merged half-open ranges occupied by primary ext4 metadata.
    system_metadata_ranges: Vec<(PBlockId, PBlockId)>,
    /// LRU-ish inode cache. Avoids repeated disk reads for frequently accessed inodes.
    inode_cache: ShortSpinLock<InodeCache>,
    /// Global allocation lock and delayed-allocation budget. Protects
    /// block/inode bitmap operations, free-block counters, and outstanding
    /// delayed-allocation claims from concurrent modification.
    ///
    /// Keeping the claim ledger here prevents a direct allocation from
    /// overselling blocks already promised to a successful buffered write.
    alloc_lock: spin::Mutex<AllocationState>,
    /// Immutable copy of the ledger identity. Checking a capability must
    /// not wait for a bitmap read under the allocation lock.
    mount_id: NonZeroU64,
    /// Serializes directory-entry/link-count transactions.  Inode data and
    /// writeback remain sharded; namespace operations are comparatively cold
    /// and need a single ordering domain until journal transactions exist.
    namespace_lock: spin::Mutex<()>,
    /// Separates legacy direct metadata writers from journal transactions.
    ///
    /// Direct writers hold a shared guard for their complete top-level
    /// operation. A journal transaction holds the exclusive guard from its
    /// first home-block snapshot until commit/cache publication. Taking this
    /// lock only at `write_block` would be too late: a transaction could have
    /// already captured an image which a direct writer subsequently changes.
    metadata_mutation_barrier: MetadataMutationGate,
    /// First unrecoverable metadata error.  Once set, mutation must fail-stop.
    poisoned: spin::Mutex<Option<ErrCode>>,
    /// The normal bounded append mapper has one non-replayable authority per
    /// writable mount generation.
    delalloc_mapper_authority_issued: AtomicBool,
    /// Explicit metadata mutation lifecycle. Read-only probing cannot acquire
    /// either transaction backend and therefore cannot mutate or recover media.
    metadata_mode: MetadataMutationMode,
    /// Flush policy selected at mount. Journal mode currently requires this.
    write_barrier: bool,
    /// Capability sampled before the direct mount becomes visible. Fault
    /// admission must not reenter the device to query it while holding MM locks.
    direct_mount_reliable_flush: bool,
    /// A Direct mount may restore VALID_FS only if it was set before mount.
    direct_restore_clean: bool,
    /// Serializes inode metadata and extent-tree mutations per inode shard.
    ///
    /// another_ext4 stores inodes as value snapshots in a small cache. Without
    /// this lock, two writers can clone the same cached inode, mutate disjoint
    /// fields, then write stale extent roots or sizes back over each other. Use
    /// sharding so unrelated apt download files do not serialize on one global
    /// filesystem-wide spin lock.
    inode_mutation_locks: Vec<spin::Mutex<()>>,
    prepare_stats: PrepareStats,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct PrepareStatsSnapshot {
    pub enabled: bool,
    pub generation: usize,
    pub calls: usize,
    pub requested_blocks: usize,
    pub mapped_blocks: usize,
    pub missing_blocks: usize,
    pub failures: usize,
    pub elapsed_cycles: usize,
    pub bitmap_io: usize,
    pub gdt_io: usize,
    pub superblock_io: usize,
    pub inode_io: usize,
    pub extent_io: usize,
    pub zero_io: usize,
}

struct PrepareStats {
    generation: usize,
    calls: AtomicUsize,
    requested_blocks: AtomicUsize,
    mapped_blocks: AtomicUsize,
    missing_blocks: AtomicUsize,
    failures: AtomicUsize,
    elapsed_cycles: AtomicUsize,
    bitmap_io: AtomicUsize,
    gdt_io: AtomicUsize,
    superblock_io: AtomicUsize,
    inode_io: AtomicUsize,
    extent_io: AtomicUsize,
    zero_io: AtomicUsize,
}

impl PrepareStats {
    fn new() -> Self {
        Self {
            generation: NEXT_PREPARE_STATS_GENERATION.fetch_add(1, Ordering::Relaxed),
            calls: AtomicUsize::new(0),
            requested_blocks: AtomicUsize::new(0),
            mapped_blocks: AtomicUsize::new(0),
            missing_blocks: AtomicUsize::new(0),
            failures: AtomicUsize::new(0),
            elapsed_cycles: AtomicUsize::new(0),
            bitmap_io: AtomicUsize::new(0),
            gdt_io: AtomicUsize::new(0),
            superblock_io: AtomicUsize::new(0),
            inode_io: AtomicUsize::new(0),
            extent_io: AtomicUsize::new(0),
            zero_io: AtomicUsize::new(0),
        }
    }

    fn record_call(&self) {
        if P6_2_STATS_ENABLED {
            self.calls.fetch_add(1, Ordering::Relaxed);
        }
    }

    fn record_requested(&self, blocks: usize) {
        if P6_2_STATS_ENABLED {
            self.requested_blocks.fetch_add(blocks, Ordering::Relaxed);
        }
    }

    fn record_mapped(&self) {
        if P6_2_STATS_ENABLED {
            self.mapped_blocks.fetch_add(1, Ordering::Relaxed);
        }
    }

    fn record_missing(&self) {
        if P6_2_STATS_ENABLED {
            self.missing_blocks.fetch_add(1, Ordering::Relaxed);
        }
    }

    fn record_missing_blocks(&self, blocks: usize) {
        if P6_2_STATS_ENABLED {
            self.missing_blocks.fetch_add(blocks, Ordering::Relaxed);
        }
    }

    fn record_failure(&self) {
        if P6_2_STATS_ENABLED {
            self.failures.fetch_add(1, Ordering::Relaxed);
        }
    }

    fn record_elapsed_cycles(&self, cycles: usize) {
        if P6_2_STATS_ENABLED {
            self.elapsed_cycles.fetch_add(cycles, Ordering::Relaxed);
        }
    }

    fn record_bitmap_io(&self) {
        if P6_2_STATS_ENABLED {
            self.bitmap_io.fetch_add(1, Ordering::Relaxed);
        }
    }

    fn record_gdt_io(&self) {
        if P6_2_STATS_ENABLED {
            self.gdt_io.fetch_add(1, Ordering::Relaxed);
        }
    }

    fn record_superblock_io(&self) {
        if P6_2_STATS_ENABLED {
            self.superblock_io.fetch_add(1, Ordering::Relaxed);
        }
    }

    fn record_inode_io(&self) {
        if P6_2_STATS_ENABLED {
            self.inode_io.fetch_add(1, Ordering::Relaxed);
        }
    }

    fn record_extent_io(&self) {
        if P6_2_STATS_ENABLED {
            self.extent_io.fetch_add(1, Ordering::Relaxed);
        }
    }

    fn record_zero_io(&self) {
        if P6_2_STATS_ENABLED {
            self.zero_io.fetch_add(1, Ordering::Relaxed);
        }
    }

    fn snapshot(&self) -> PrepareStatsSnapshot {
        PrepareStatsSnapshot {
            enabled: P6_2_STATS_ENABLED,
            generation: self.generation,
            calls: self.calls.load(Ordering::Relaxed),
            requested_blocks: self.requested_blocks.load(Ordering::Relaxed),
            mapped_blocks: self.mapped_blocks.load(Ordering::Relaxed),
            missing_blocks: self.missing_blocks.load(Ordering::Relaxed),
            failures: self.failures.load(Ordering::Relaxed),
            elapsed_cycles: self.elapsed_cycles.load(Ordering::Relaxed),
            bitmap_io: self.bitmap_io.load(Ordering::Relaxed),
            gdt_io: self.gdt_io.load(Ordering::Relaxed),
            superblock_io: self.superblock_io.load(Ordering::Relaxed),
            inode_io: self.inode_io.load(Ordering::Relaxed),
            extent_io: self.extent_io.load(Ordering::Relaxed),
            zero_io: self.zero_io.load(Ordering::Relaxed),
        }
    }
}

pub(super) enum MetadataMutationMode {
    ReadOnly,
    Journal(journal_transaction::JournalTransactionCore),
    Batched(journal_batch::JournalBatchCore),
    Direct(journal_transaction::DirectTransactionCore),
}

const P6_2_STATS_ENABLED: bool = option_env!("DRAGONOS_P6_2_STATS").is_some();
static NEXT_PREPARE_STATS_GENERATION: AtomicUsize = AtomicUsize::new(1);

/// Maximum number of inodes to cache in memory.
const INODE_CACHE_SIZE: usize = 512;
pub(super) const INODE_MUTATION_LOCK_SHARDS: usize = 64;

impl Ext4 {
    pub fn prepare_stats_snapshot(&self) -> PrepareStatsSnapshot {
        self.prepare_stats.snapshot()
    }

    pub const fn prepare_stats_enabled(&self) -> bool {
        P6_2_STATS_ENABLED
    }

    pub fn record_prepare_elapsed_cycles(&self, cycles: usize) {
        self.prepare_stats.record_elapsed_cycles(cycles);
    }

    fn is_power_of(mut value: u32, base: u32) -> bool {
        while value > base && value.is_multiple_of(base) {
            value /= base;
        }
        value == base
    }

    fn block_group_has_super(sb: &SuperBlock, group: BlockGroupId) -> bool {
        if group == 0 {
            return true;
        }
        if sb.has_compatible_feature(SuperBlock::FEATURE_COMPAT_SPARSE_SUPER2) {
            return sb.backup_block_groups().contains(&group);
        }
        if group <= 1
            || !sb.has_read_only_compatible_feature(SuperBlock::FEATURE_RO_COMPAT_SPARSE_SUPER)
        {
            return true;
        }
        group & 1 != 0
            && (Self::is_power_of(group, 3)
                || Self::is_power_of(group, 5)
                || Self::is_power_of(group, 7))
    }

    fn merge_metadata_ranges(mut ranges: Vec<(PBlockId, PBlockId)>) -> Vec<(PBlockId, PBlockId)> {
        ranges.sort_unstable();
        let mut merged: Vec<(PBlockId, PBlockId)> = Vec::new();
        for (start, end) in ranges {
            if let Some(last) = merged.last_mut() {
                if start <= last.1 {
                    last.1 = core::cmp::max(last.1, end);
                    continue;
                }
            }
            merged.push((start, end));
        }
        merged
    }

    fn build_system_metadata_ranges(
        sb: &SuperBlock,
        groups: &[ShortSpinLock<BlockGroupDesc>],
    ) -> Result<Vec<(PBlockId, PBlockId)>> {
        let desc_per_block = BLOCK_SIZE as u64 / sb.desc_size() as u64;
        let gdt_blocks = (sb.block_group_count() as u64).div_ceil(desc_per_block);
        let inode_table_blocks = (sb.inodes_per_group() as u64)
            .checked_mul(sb.inode_size() as u64)
            .and_then(|bytes| bytes.checked_add(BLOCK_SIZE as u64 - 1))
            .map(|bytes| bytes / BLOCK_SIZE as u64)
            .ok_or_else(|| Ext4Error::new(ErrCode::EIO))?;
        let mut ranges = Vec::new();
        ranges
            .try_reserve_exact(groups.len().saturating_mul(4))
            .map_err(|_| Ext4Error::new(ErrCode::ENOMEM))?;
        for (bgid, group) in groups.iter().enumerate() {
            let bgid = bgid as BlockGroupId;
            if Self::block_group_has_super(sb, bgid) {
                let start =
                    sb.first_data_block() as u64 + bgid as u64 * sb.blocks_per_group() as u64;
                let end = start
                    .checked_add(1)
                    .and_then(|value| value.checked_add(gdt_blocks))
                    .and_then(|value| value.checked_add(sb.reserved_gdt_blocks() as u64))
                    .ok_or_else(|| Ext4Error::new(ErrCode::EIO))?;
                let group_end = start
                    .checked_add(sb.blocks_per_group() as u64)
                    .map(|value| core::cmp::min(value, sb.block_count()))
                    .ok_or_else(|| Ext4Error::new(ErrCode::EIO))?;
                if end > group_end {
                    return Err(Ext4Error::new(ErrCode::EIO));
                }
                ranges.push((start, end));
            }
            let desc = *group.lock();
            for start in [desc.block_bitmap_block(), desc.inode_bitmap_block()] {
                ranges.push((
                    start,
                    start
                        .checked_add(1)
                        .ok_or_else(|| Ext4Error::new(ErrCode::EIO))?,
                ));
            }
            let table = desc.inode_table_first_block();
            ranges.push((
                table,
                table
                    .checked_add(inode_table_blocks)
                    .ok_or_else(|| Ext4Error::new(ErrCode::EIO))?,
            ));
        }
        Ok(Self::merge_metadata_ranges(ranges))
    }

    fn validate_super_block(sb: &SuperBlock) -> Result<()> {
        const SUPPORTED_INCOMPAT: u32 =
            0x0002 | 0x0004 | 0x0040 | 0x0080 | 0x0200 | SuperBlock::FEATURE_INCOMPAT_CSUM_SEED;
        const SUPPORTED_RO_COMPAT: u32 = 0x0001
            | 0x0002
            | 0x0004
            | 0x0008
            | 0x0020
            | 0x0040
            | 0x0400
            | SuperBlock::FEATURE_RO_COMPAT_ORPHAN_PRESENT;

        let metadata_csum =
            sb.has_read_only_compatible_feature(SuperBlock::FEATURE_RO_COMPAT_METADATA_CSUM);
        let blocks = sb.block_count();
        let blocks_per_group = sb.blocks_per_group() as u64;
        let inodes_per_group = sb.inodes_per_group() as u64;
        if !sb.check_magic()
            || (metadata_csum && (!sb.has_supported_checksum_type() || !sb.verify_checksum()))
            || sb.block_size() != BLOCK_SIZE as u64
            || sb.first_data_block() != 0
            || !matches!(sb.inode_size(), LEGACY_INODE_SIZE | SB_GOOD_INODE_SIZE)
            || sb.desc_size() != SB_GOOD_DESC_SIZE
            || sb.incompatible_features() & !SUPPORTED_INCOMPAT != 0
            || sb.read_only_compatible_features() & !SUPPORTED_RO_COMPAT != 0
            || blocks_per_group == 0
            || inodes_per_group == 0
            || sb.clusters_per_group() == 0
            || sb.clusters_per_group() as usize > BLOCK_SIZE * 8
            || sb.inodes_per_group() as usize > BLOCK_SIZE * 8
            || sb.reserved_gdt_blocks() as usize > BLOCK_SIZE / 4
            || sb.clusters_per_group() != sb.blocks_per_group()
            || blocks <= sb.first_data_block() as u64
            || sb.inode_count() == 0
            || sb.first_inode() > sb.inode_count()
            || sb.free_blocks_count() > blocks
            || sb.free_inodes_count() > sb.inode_count()
            || sb.reserved_blocks_count() > blocks
        {
            return_error!(
                ErrCode::EIO,
                "Invalid ext4 superblock geometry, feature set, or checksum"
            );
        }

        let groups = (blocks - sb.first_data_block() as u64).div_ceil(blocks_per_group);
        let inode_capacity = groups
            .checked_mul(inodes_per_group)
            .ok_or_else(|| Ext4Error::new(ErrCode::EIO))?;
        let prior_capacity = groups
            .saturating_sub(1)
            .checked_mul(inodes_per_group)
            .ok_or_else(|| Ext4Error::new(ErrCode::EIO))?;
        if groups == 0
            || groups > u32::MAX as u64
            || sb.inode_count() as u64 > inode_capacity
            || sb.inode_count() as u64 <= prior_capacity
        {
            return_error!(ErrCode::EIO, "Invalid ext4 group-count or inode geometry");
        }
        Ok(())
    }

    fn read_validated_block_groups(
        device: &dyn BlockDevice,
        sb: &SuperBlock,
        allow_legacy: bool,
    ) -> Result<Vec<ShortSpinLock<BlockGroupDesc>>> {
        Self::validate_super_block(sb)?;
        if !allow_legacy && sb.inode_size() != SB_GOOD_INODE_SIZE {
            return_error!(ErrCode::EIO, "Unsupported inode size for writable metadata");
        }
        let bg_count = sb.block_group_count();
        let desc_per_block = BLOCK_SIZE as u32 / sb.desc_size() as u32;
        let metadata_csum =
            sb.has_read_only_compatible_feature(SuperBlock::FEATURE_RO_COMPAT_METADATA_CSUM);
        let inode_table_blocks = (sb.inodes_per_group() as u64)
            .checked_mul(sb.inode_size() as u64)
            .and_then(|bytes| bytes.checked_add(BLOCK_SIZE as u64 - 1))
            .map(|bytes| bytes / BLOCK_SIZE as u64)
            .ok_or_else(|| Ext4Error::new(ErrCode::EIO))?;
        let mut groups = Vec::new();
        groups
            .try_reserve_exact(bg_count as usize)
            .map_err(|_| Ext4Error::new(ErrCode::ENOMEM))?;
        for bgid in 0..bg_count {
            let block_id = sb
                .first_data_block()
                .checked_add(bgid / desc_per_block)
                .and_then(|id| id.checked_add(1))
                .ok_or_else(|| Ext4Error::new(ErrCode::EIO))?;
            if block_id as u64 >= sb.block_count() {
                return Err(Ext4Error::new(ErrCode::EIO));
            }
            let offset = (bgid % desc_per_block) * sb.desc_size() as u32;
            let block = device.read_block(block_id as PBlockId)?;
            let desc = block.read_offset_as::<BlockGroupDesc>(offset as usize);
            Self::validate_block_group(sb, bgid, &desc, metadata_csum, inode_table_blocks)?;
            groups.push(ShortSpinLock::new(desc));
        }
        Ok(groups)
    }

    fn validate_block_group(
        sb: &SuperBlock,
        bgid: BlockGroupId,
        desc: &BlockGroupDesc,
        metadata_csum: bool,
        inode_table_blocks: u64,
    ) -> Result<()> {
        let group = BlockGroupRef::new(bgid, *desc);
        let block_bitmap = desc.block_bitmap_block();
        let inode_bitmap = desc.inode_bitmap_block();
        let inode_table = desc.inode_table_first_block();
        if (metadata_csum && !group.verify_checksum(sb.metadata_checksum_seed()))
            || block_bitmap == 0
            || block_bitmap >= sb.block_count()
            || inode_bitmap == 0
            || inode_bitmap >= sb.block_count()
            || inode_table == 0
            || inode_table >= sb.block_count()
            || inode_table
                .checked_add(inode_table_blocks)
                .is_none_or(|end| end > sb.block_count())
        {
            return_error!(ErrCode::EIO, "Invalid ext4 block-group descriptor");
        }
        Ok(())
    }

    /// Opens and loads an Ext4 from the `block_device`.
    pub fn load(block_device: Arc<dyn BlockDevice>) -> Result<Self> {
        Self::load_inner(block_device, false)
    }

    fn load_inner(block_device: Arc<dyn BlockDevice>, allow_legacy: bool) -> Result<Self> {
        // Load the superblock
        // TODO: if the main superblock is corrupted, should we load the backup?
        let block = block_device.read_block(0)?;
        let sb = block.read_offset_as::<SuperBlock>(BASE_OFFSET);
        // Recognizing the filesystem is distinct from validating already
        // recognized metadata. Keep actual device read errors unchanged.
        if !sb.check_magic() {
            return_error!(ErrCode::EINVAL, "Can't find ext4 filesystem");
        }
        let cached_super_block =
            Box::try_new(ShortSpinLock::new(sb)).map_err(|_| Ext4Error::new(ErrCode::ENOMEM))?;
        log::debug!("Load Ext4 Superblock: {:?}", sb);
        let cached_block_groups =
            Self::read_validated_block_groups(block_device.as_ref(), &sb, allow_legacy)?;
        let system_metadata_ranges = Self::build_system_metadata_ranges(&sb, &cached_block_groups)?;

        // Create Ext4 instance
        let mut inode_mutation_locks = Vec::with_capacity(INODE_MUTATION_LOCK_SHARDS);
        for _ in 0..INODE_MUTATION_LOCK_SHARDS {
            inode_mutation_locks.push(spin::Mutex::new(()));
        }
        let allocation = AllocationState::new()?;
        Ok(Self {
            block_device,
            metadata_cache: MetadataBlockCache::new(0),
            orphan_index: spin::Mutex::new(orphan::LegacyOrphanIndex::default()),
            orphan_index_valid: Arc::new(AtomicBool::new(false)),
            cached_super_block,
            cached_block_groups,
            system_metadata_ranges,
            inode_cache: ShortSpinLock::new(InodeCache::new(INODE_CACHE_SIZE)),
            mount_id: allocation.mount_id(),
            alloc_lock: spin::Mutex::new(allocation),
            namespace_lock: spin::Mutex::new(()),
            metadata_mutation_barrier: MetadataMutationGate::new(),
            poisoned: spin::Mutex::new(None),
            delalloc_mapper_authority_issued: AtomicBool::new(false),
            metadata_mode: MetadataMutationMode::ReadOnly,
            write_barrier: true,
            direct_mount_reliable_flush: false,
            direct_restore_clean: false,
            inode_mutation_locks,
            prepare_stats: PrepareStats::new(),
        })
    }

    /// Load, recover and activate a filesystem for metadata mutation.
    pub fn load_writable(block_device: Arc<dyn BlockDevice>) -> Result<Self> {
        Self::load_writable_with_options(block_device, true)
    }

    pub fn load_read_only_checked(block_device: Arc<dyn BlockDevice>) -> Result<Self> {
        let fs = Self::load_inner(block_device, true)?;
        let sb = fs.read_super_block_cached();
        if sb.last_orphan() != 0
            || sb.has_read_only_compatible_feature(SuperBlock::FEATURE_RO_COMPAT_ORPHAN_PRESENT)
            || sb.has_incompatible_feature(SuperBlock::FEATURE_INCOMPAT_RECOVER)
        {
            return_error!(
                ErrCode::EROFS,
                "Filesystem requires recovery before read-only mount"
            );
        }
        Ok(fs)
    }

    pub fn load_writable_with_options(
        block_device: Arc<dyn BlockDevice>,
        write_barrier: bool,
    ) -> Result<Self> {
        let mut fs = Self::load(block_device)?;
        fs.write_barrier = write_barrier;
        fs.writable_orphan_preflight()?;
        let has_journal = fs
            .read_super_block_cached()
            .has_compatible_feature(SuperBlock::FEATURE_COMPAT_HAS_JOURNAL);
        if has_journal {
            if !write_barrier {
                return_error!(
                    ErrCode::ENOTSUP,
                    "barrier=0 is unsupported with the journal"
                );
            }
            fs.initialize_journal()?;
        } else {
            fs.initialize_direct()?;
            fs.mark_direct_mount_dirty()?;
            fs.cleanup_legacy_orphan_chain()?;
        }
        Ok(fs)
    }

    /// Initializes the root directory.
    pub fn init(&mut self) -> Result<()> {
        self.ensure_mutable()?;
        // Create root directory
        self.create_root_inode().map(|_| ())
    }

    /// Returns the current on-disk superblock.
    pub fn super_block(&self) -> Result<SuperBlock> {
        Ok(self.read_super_block_cached())
    }

    /// A coherent statfs snapshot for direct mounts, with still-promised
    /// space subtracted. Journal mounts keep their existing reporting.
    pub fn super_block_for_stat(&self) -> Result<(SuperBlock, u64)> {
        if !matches!(self.metadata_mode, MetadataMutationMode::Direct(_)) {
            let sb = self.read_super_block_cached();
            let free = sb.free_blocks_count();
            return Ok((sb, free));
        }
        let _view = self.metadata_mutation_barrier.try_read_view()?;
        let allocation = self.alloc_lock.lock();
        let sb = self.read_super_block_cached();
        let reserved = allocation.total_reserved_blocks()?;
        let free = sb.free_blocks_count().saturating_sub(reserved);
        Ok((sb, free))
    }

    #[inline]
    fn inode_mutation_lock_index(&self, inode_id: InodeId) -> usize {
        inode_id as usize % self.inode_mutation_locks.len()
    }

    pub(super) fn ensure_mutable(&self) -> Result<()> {
        if matches!(self.metadata_mode, MetadataMutationMode::ReadOnly) {
            return_error!(ErrCode::EROFS, "Filesystem was opened read-only");
        }
        let poison = *self.poisoned.lock();
        if let Some(code) = poison {
            if let MetadataMutationMode::Batched(core) = &self.metadata_mode {
                if let Some(error) = core.rejection(code).filter(Ext4Error::is_journal_abort) {
                    return Err(error);
                }
            }
            return_error!(code, "Filesystem is fail-stopped after a metadata error");
        }
        Ok(())
    }

    /// Prevent every subsequent metadata mutation after an upper-layer
    /// lifecycle invariant becomes indeterminate.
    pub fn fail_stop_mutations(&self) {
        self.poison(ErrCode::EIO);
    }

    /// Install the scheduler-specific wake bridge before publishing this
    /// filesystem to concurrent callers. Exactly one bridge may be installed
    /// for a mounted lower filesystem.
    pub fn install_metadata_mutation_waker(
        &self,
        waker: Arc<dyn MetadataMutationWaker>,
    ) -> Result<()> {
        self.metadata_mutation_barrier.install_waker(waker)
    }

    /// Install batch progress separately: a read-view release changes gate
    /// progress but supplies no journal work. Install before publication.
    pub fn install_batch_progress_waker(&self, waker: Arc<dyn MetadataMutationWaker>) {
        if let MetadataMutationMode::Batched(core) = &self.metadata_mode {
            core.install_waker(waker);
        }
    }

    /// Snapshot the metadata gate progress generation before attempting an
    /// operation which may return gate-contention `EAGAIN`.
    #[inline]
    pub fn metadata_mutation_generation(&self) -> u64 {
        let gate = self.metadata_mutation_barrier.generation();
        // Both monotone progress domains participate in the equality token:
        // a completed checkpoint can unblock capacity without releasing a gate.
        match &self.metadata_mode {
            MetadataMutationMode::Batched(core) => gate.wrapping_add(core.progress().generation),
            _ => gate,
        }
    }

    /// Prepare a scheduler wait only after EAGAIN and after the caller has
    /// dropped its previous writer intent. Sampling here excludes releases
    /// caused by the failed attempt itself. The following owner recheck is
    /// essential: an owner which already departed must result in Retry,
    /// rather than waiting for a notification which will never arrive.
    pub fn prepare_metadata_writer_retry(&self) -> Result<MetadataWriterRetry<'_>> {
        if let Some(error) = self.metadata_mutation_rejection() {
            return Err(error);
        }
        let observed = self.metadata_mutation_generation();
        let intent = self.metadata_mutation_barrier.writer_wait()?;
        let journal_blocked = match &self.metadata_mode {
            MetadataMutationMode::Batched(core) => core.retry_is_blocked(),
            MetadataMutationMode::Journal(core) => core.retry_is_blocked(),
            MetadataMutationMode::Direct(core) => core.retry_is_blocked(),
            MetadataMutationMode::ReadOnly => return Err(Ext4Error::new(ErrCode::EROFS)),
        };
        if self.metadata_mutation_barrier.has_owner() || journal_blocked {
            Ok(MetadataWriterRetry::Wait { observed, intent })
        } else {
            Ok(MetadataWriterRetry::Retry)
        }
    }

    /// Whether all future metadata mutations are terminally rejected.
    pub fn metadata_mutations_terminal(&self) -> bool {
        self.poisoned.lock().is_some()
            || matches!(&self.metadata_mode, MetadataMutationMode::Batched(core) if core.is_poisoned())
    }

    /// The caller observed a terminal mutation state without starting I/O.
    pub fn metadata_mutation_rejection(&self) -> Option<Ext4Error> {
        let poisoned = self.poisoned.lock().is_some();
        if let MetadataMutationMode::Batched(core) = &self.metadata_mode {
            if let Some(error) = core.rejection(ErrCode::EIO) {
                return Some(error);
            }
        }
        poisoned.then(|| Ext4Error::new(ErrCode::EIO))
    }

    /// Host-only synchronization point immediately before fail-stop tries to
    /// acquire the poison mutex. It is intentionally absent from normal and
    /// `test-api` builds; the low-level race test uses it only to establish a
    /// deterministic ordering against a clean ledger mutation already holding
    /// that mutex.
    #[cfg(test)]
    pub(super) fn test_fail_stop_mutations_before_poison_lock(&self, before_lock: impl FnOnce()) {
        before_lock();
        self.fail_stop_mutations();
    }

    fn ranges_overlap(
        start: PBlockId,
        end: PBlockId,
        reserved_start: PBlockId,
        reserved_end: PBlockId,
    ) -> bool {
        start < reserved_end && reserved_start < end
    }

    /// Whether `block` lies in a region reserved for ext4 system metadata
    /// (superblock/GDT, block/inode bitmaps, inode tables). File data and
    /// directory payload blocks are outside these ranges.
    pub(super) fn is_system_metadata_block(&self, block: PBlockId) -> bool {
        let candidate = self
            .system_metadata_ranges
            .partition_point(|(_, reserved_end)| *reserved_end <= block);
        self.system_metadata_ranges
            .get(candidate)
            .is_some_and(|(reserved_start, reserved_end)| {
                *reserved_start <= block && block < *reserved_end
            })
    }

    /// Validate that a physical range is ordinary file-owned storage rather
    /// than ext4 system metadata or the internal journal. All ranges are
    /// half-open and every end is checked before comparison.
    pub(super) fn validate_data_blocks(&self, start: PBlockId, count: u64) -> Result<()> {
        let sb = self.read_super_block_cached();
        let end = start
            .checked_add(count)
            .ok_or_else(|| Ext4Error::new(ErrCode::EIO))?;
        if count == 0 || start < sb.first_data_block() as u64 || end > sb.block_count() {
            return_error!(ErrCode::EIO, "Invalid data block range {}..{}", start, end);
        }

        let candidate = self
            .system_metadata_ranges
            .partition_point(|(_, reserved_end)| *reserved_end <= start);
        if self.system_metadata_ranges.get(candidate).is_some_and(
            |(reserved_start, reserved_end)| {
                Self::ranges_overlap(start, end, *reserved_start, *reserved_end)
            },
        ) {
            return_error!(ErrCode::EIO, "Data range overlaps ext4 system metadata");
        }
        if self.journal_owns_block_range(start, end) {
            return_error!(ErrCode::EIO, "Data range overlaps the internal journal");
        }
        Ok(())
    }

    pub(super) fn poison(&self, code: ErrCode) {
        let mut poisoned = self.poisoned.lock();
        let first = poisoned.is_none();
        if first {
            *poisoned = Some(code);
        }
        drop(poisoned);
        if first {
            if let MetadataMutationMode::Batched(core) = &self.metadata_mode {
                core.fail_stop();
            }
            // A fail-stop can occur without a live gate owner. Publish it as
            // progress so upper waiters do not sleep forever awaiting Drop.
            self.metadata_mutation_barrier.notify_progress();
        }
    }

    pub(super) fn lock_inode_mutations(
        &self,
        inode_ids: &[InodeId],
    ) -> Vec<spin::MutexGuard<'_, ()>> {
        let mut indices: Vec<usize> = inode_ids
            .iter()
            .map(|inode_id| self.inode_mutation_lock_index(*inode_id))
            .collect();
        indices.sort_unstable();
        indices.dedup();
        indices
            .into_iter()
            .map(|index| self.inode_mutation_locks[index].lock())
            .collect()
    }

    /// Keep a multi-block public read in one logical metadata view. Compatible
    /// readers can overlap; publication is excluded, checkpoint I/O is not.
    pub(super) fn lock_metadata_read_view(&self) -> Result<Option<MetadataMutationGuard<'_>>> {
        if matches!(self.metadata_mode, MetadataMutationMode::Batched(_)) {
            self.metadata_mutation_barrier.try_read_view().map(Some)
        } else {
            Ok(None)
        }
    }

    /// Enter a complete legacy/direct metadata mutation operation.
    #[inline]
    pub(super) fn lock_direct_metadata_mutation(&self) -> Result<MetadataMutationGuard<'_>> {
        self.metadata_mutation_barrier.try_direct()
    }

    /// Enter a complete transaction-private snapshot/commit operation.
    ///
    /// Callers must not already hold a direct-mutation guard. Top-level
    /// operations which can choose a transactional path acquire this guard
    /// directly; contention is reported as `EAGAIN` rather than waited on.
    #[inline]
    pub(super) fn lock_transactional_metadata_mutation(&self) -> Result<MetadataMutationGuard<'_>> {
        self.metadata_mutation_barrier.try_transactional()
    }
}

#[cfg(test)]
mod validation_tests {
    use super::*;

    struct ValidationDevice {
        blocks: BTreeMap<PBlockId, Block>,
        writes: core::sync::atomic::AtomicUsize,
    }

    impl BlockDevice for ValidationDevice {
        fn read_block(&self, block_id: PBlockId) -> Result<Block> {
            self.blocks
                .get(&block_id)
                .cloned()
                .ok_or_else(|| Ext4Error::new(ErrCode::EIO))
        }

        fn write_block(&self, _block: &Block) -> Result<()> {
            self.writes.fetch_add(1, Ordering::Relaxed);
            Err(Ext4Error::new(ErrCode::EIO))
        }

        fn flush(&self) -> Result<()> {
            Ok(())
        }

        fn supports_reliable_flush(&self) -> bool {
            true
        }
    }

    fn validation_device(mut sb: SuperBlock) -> Arc<ValidationDevice> {
        sb.set_checksum();
        let mut desc = BlockGroupDesc::validation_fixture();
        let mut group = BlockGroupRef::new(0, desc);
        group.set_checksum(sb.metadata_checksum_seed());
        desc = group.desc;

        let mut block0 = Block::new(0, Box::new([0; BLOCK_SIZE]));
        block0.write_offset_as(BASE_OFFSET, &sb);
        let mut block1 = Block::new(1, Box::new([0; BLOCK_SIZE]));
        block1.write_offset_as(0, &desc);
        Arc::new(ValidationDevice {
            blocks: BTreeMap::from([(0, block0), (1, block1)]),
            writes: core::sync::atomic::AtomicUsize::new(0),
        })
    }

    fn system_zone_test_fs() -> Ext4 {
        Ext4::load(validation_device(SuperBlock::validation_fixture())).unwrap()
    }

    #[test]
    fn superblock_cache_allocation_failure_precedes_recovery_writes() {
        let device = validation_device(SuperBlock::validation_fixture());
        let backing: Arc<dyn BlockDevice> = device.clone();
        // The first allocation clones the initial disk block. Reject the
        // following cache allocation before geometry loading or recovery.
        let scope = crate::test_allocator::FailureScope::new(1);
        let result = Ext4::load_writable(backing);
        drop(scope);
        assert_eq!(
            result.err().expect("cache allocation must fail").code(),
            ErrCode::ENOMEM
        );
        assert_eq!(device.writes.load(Ordering::Relaxed), 0);
    }

    #[test]
    fn unrecognized_superblock_is_invalid_mount_argument() {
        let mut device = validation_device(SuperBlock::validation_fixture());
        Arc::get_mut(&mut device)
            .unwrap()
            .blocks
            .get_mut(&0)
            .unwrap()
            .write_offset(BASE_OFFSET + 56, &[0, 0]);
        let error = Ext4::load(device).err().expect("invalid magic must fail");
        assert_eq!(error.code(), ErrCode::EINVAL);
    }

    #[test]
    fn superblock_read_error_keeps_device_errno() {
        let device = Arc::new(ValidationDevice {
            blocks: BTreeMap::new(),
            writes: core::sync::atomic::AtomicUsize::new(0),
        });
        let error = Ext4::load(device).err().expect("device read must fail");
        assert_eq!(error.code(), ErrCode::EIO);
    }

    #[test]
    fn replayed_superblock_checksum_damage_is_rejected() {
        let mut sb = SuperBlock::validation_fixture();
        assert!(Ext4::validate_super_block(&sb).is_ok());
        sb.set_free_inodes_count(1);
        assert!(Ext4::validate_super_block(&sb).is_err());
    }

    #[test]
    fn reserved_gdt_blocks_obey_linux_geometry_limit() {
        let mut sb = SuperBlock::validation_fixture();
        sb.set_reserved_gdt_blocks((BLOCK_SIZE / 4) as u16);
        sb.set_checksum();
        assert!(Ext4::validate_super_block(&sb).is_ok());

        sb.set_reserved_gdt_blocks((BLOCK_SIZE / 4 + 1) as u16);
        sb.set_checksum();
        assert!(Ext4::validate_super_block(&sb).is_err());
    }

    #[test]
    fn orphan_present_is_recognized_by_superblock_validation() {
        let mut sb = SuperBlock::validation_fixture();
        sb.set_read_only_compatible_feature(SuperBlock::FEATURE_RO_COMPAT_ORPHAN_PRESENT, true);
        sb.set_checksum();

        assert!(Ext4::validate_super_block(&sb).is_ok());
    }

    #[test]
    fn read_only_load_rejects_pending_orphan_file_recovery() {
        let mut pending = SuperBlock::validation_fixture();
        pending
            .set_read_only_compatible_feature(SuperBlock::FEATURE_RO_COMPAT_ORPHAN_PRESENT, true);
        assert_eq!(
            Ext4::load_read_only_checked(validation_device(pending))
                .err()
                .unwrap()
                .code(),
            ErrCode::EROFS
        );

        let mut clean = SuperBlock::validation_fixture();
        clean.set_compatible_feature(SuperBlock::FEATURE_COMPAT_ORPHAN_FILE, true);
        assert!(Ext4::load_read_only_checked(validation_device(clean)).is_ok());
    }

    #[test]
    fn backup_super_groups_follow_linux_sparse_rules() {
        let mut sb = SuperBlock::validation_fixture();
        sb.set_read_only_compatible_feature(SuperBlock::FEATURE_RO_COMPAT_SPARSE_SUPER, true);
        for group in [0, 1, 3, 5, 7, 9, 25, 49] {
            assert!(Ext4::block_group_has_super(&sb, group));
        }
        for group in [2, 4, 11, 15, 21] {
            assert!(!Ext4::block_group_has_super(&sb, group));
        }

        sb.set_compatible_feature(SuperBlock::FEATURE_COMPAT_SPARSE_SUPER2, true);
        sb.set_backup_block_groups([4, 12]);
        assert!(Ext4::block_group_has_super(&sb, 0));
        assert!(Ext4::block_group_has_super(&sb, 4));
        assert!(Ext4::block_group_has_super(&sb, 12));
        assert!(!Ext4::block_group_has_super(&sb, 1));
        assert!(!Ext4::block_group_has_super(&sb, 3));
    }

    #[test]
    fn replayed_group_descriptor_damage_and_bad_addresses_are_rejected() {
        let sb = SuperBlock::validation_fixture();
        let mut desc = BlockGroupDesc::validation_fixture();
        let mut group = BlockGroupRef::new(0, desc);
        group.set_checksum(sb.metadata_checksum_seed());
        desc = group.desc;
        assert!(Ext4::validate_block_group(&sb, 0, &desc, true, 16).is_ok());

        desc.set_free_inodes_count(1);
        assert!(Ext4::validate_block_group(&sb, 0, &desc, true, 16).is_err());

        let mut bad_address = BlockGroupDesc::validation_fixture();
        let mut bytes = bad_address.to_bytes().to_vec();
        bytes[0..4].copy_from_slice(&(sb.block_count() as u32).to_le_bytes());
        bad_address = BlockGroupDesc::from_bytes(&bytes);
        let mut group = BlockGroupRef::new(0, bad_address);
        group.set_checksum(sb.metadata_checksum_seed());
        assert!(Ext4::validate_block_group(&sb, 0, &group.desc, true, 16).is_err());
    }

    #[test]
    fn malicious_extent_or_xattr_cannot_claim_system_metadata() {
        let fs = system_zone_test_fs();
        assert!(fs.validate_data_blocks(0, 1).is_err());
        assert!(fs.validate_data_blocks(1, 1).is_err());
        assert!(fs.validate_data_blocks(2, 1).is_err());
        assert!(fs.validate_data_blocks(3, 1).is_err());
        assert!(fs.validate_data_blocks(4, 16).is_err());
        assert!(fs.validate_data_blocks(20, 1).is_ok());
    }

    #[test]
    fn system_metadata_ranges_merge_adjacency_and_preserve_boundaries() {
        let merged = Ext4::merge_metadata_ranges(vec![(8, 10), (1, 3), (3, 5), (9, 12)]);
        assert_eq!(merged, vec![(1, 5), (8, 12)]);
        assert!(!Ext4::ranges_overlap(5, 8, 1, 5));
        assert!(!Ext4::ranges_overlap(5, 8, 8, 12));
        assert!(Ext4::ranges_overlap(4, 9, 1, 5));
    }
}
