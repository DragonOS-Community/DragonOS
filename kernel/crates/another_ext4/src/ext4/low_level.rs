//! Low-level operations of Ext4 filesystem.
//!
//! These interfaces are designed and arranged coresponding to FUSE low-level ops.
//! Ref: https://libfuse.github.io/doxygen/structfuse__lowlevel__ops.html

#[cfg(any(test, feature = "test-api"))]
use super::orphan::LegacyOrphanMembership;
use super::orphan::{final_unlink_orphan_action, FinalUnlinkOrphanAction};
use super::DelallocLease;
#[cfg(any(test, feature = "test-api"))]
use super::DelallocMappedWriteback;
use super::Ext4;
use crate::constants::*;
use crate::ext4_defs::*;
use crate::format_error;
use crate::prelude::*;
use crate::return_error;
use core::cmp::min;

const DIRECT_RANGE_MIN_BLOCKS: usize = 4;
pub(super) const DIRECT_RANGE_MAX_BLOCKS: usize = 256;
const DIRECT_RANGE_ZERO_CHUNK_BLOCKS: usize = 8;

// The VFS keeps the live access, modification and change times on its
// inode. A snapshot for that caller only needs the on-disk creation time.
trait AttrTime: Sized {
    fn read(inode: &Inode) -> [Self; 3];
}

impl AttrTime for InodeTime {
    fn read(inode: &Inode) -> [Self; 3] {
        [inode.atime(), inode.mtime(), inode.ctime()]
    }
}

impl AttrTime for () {
    fn read(_: &Inode) -> [Self; 3] {
        [(); 3]
    }
}

enum TransactionalRangePrepare {
    Handled,
    Unsupported,
}

/// Outcome of the test-only mapped-tail data phase.
///
/// A block-device write can be retried with the same receipt: the extent and
/// linked orphan remain the authority for that receipt. Validation failures
/// instead prove that the raw primitive has lost its unique owner.
#[cfg(any(test, feature = "test-api"))]
enum DelallocMappedDataFailure {
    Retryable(Ext4Error),
    Fatal(Ext4Error),
}

struct TransactionalRangePlan {
    start_lblock: LBlockId,
    count: u32,
    preferred_first: Option<PBlockId>,
    requires_merge: bool,
    requires_root_split: bool,
    requires_leaf_split: bool,
    leaf_home: Option<PBlockId>,
}

/// One complete delayed-allocation writeback operation on a single ext4
/// block. Unlike the host-only mapped-tail receipt, this request has no
/// externally visible intermediate state: the mapper writes
/// initialized data before committing the allocation, extent and durable EOF
/// in one journal transaction.
///
/// `payload` is exactly one filesystem block beginning at `offset`.
/// `durable_eof` may stop inside that block when PageCache's stable snapshot
/// is partial, but it may never pass the mapped block.  The VFS computes it
/// from its committable-EOF ledger rather than from visible `i_size` alone.
#[cfg_attr(not(feature = "test-api"), allow(dead_code))]
pub struct DelallocAppendBlockWriteback<'a> {
    pub offset: usize,
    pub payload: &'a [u8],
    pub durable_eof: u64,
    pub mtime: Option<InodeTime>,
    pub ctime: Option<InodeTime>,
}

/// Data and inode metadata which a production append capability publishes.
///
/// The inode and logical offset deliberately remain absent: they are fixed by
/// the opaque reservation's admission certificate and cannot be rebound by a
/// caller at submission time.
pub struct DelallocAppendBlockPublication<'a> {
    pub payload: &'a [u8],
    pub durable_eof: u64,
    pub mtime: Option<InodeTime>,
    pub ctime: Option<InodeTime>,
}

#[derive(Clone, Copy)]
struct DelallocAppendSubmitPolicy {
    strict_aligned: bool,
    journal_credits_bound: Option<usize>,
    terminal_on_contract_error: bool,
}

/// Opaque, single-use capability for the first production delayed-allocation
/// mapper shape.
///
/// This is deliberately not a generic [`DelallocLease`]: its private inner
/// lease was admitted under the target inode's direct-metadata exclusion and
/// is bound to one inode generation, one logical block and the on-disk EOF
/// observed at admission.  Host recovery callers can neither construct it
/// from an arbitrary lease nor choose a different inode/offset at submit
/// time.
///
/// The VFS still has to couple this capability to its lifecycle lease,
/// queue-head claim, PageCache dirty-generation ticket and truncate drain
/// before it makes a page dirty.  This type closes the lower-layer raw
/// `inode + request + lease` escape hatch; it does not pretend that the VFS
/// proof already exists.
#[must_use = "an append delayed-allocation reservation must be released or finalised"]
pub struct DelallocAppendBlockReservation {
    lease: DelallocLease,
    pool_checkpoint: Option<DelallocPoolCheckpoint>,
    journal_credits_bound: usize,
}

struct DelallocPoolCheckpoint {
    before: super::extent::ExtentRightSpineProjection,
    after: super::extent::ExtentRightSpineProjection,
    added_metadata_leases: usize,
}

impl core::fmt::Debug for DelallocAppendBlockReservation {
    fn fmt(&self, formatter: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        formatter.write_str("DelallocAppendBlockReservation(..)")
    }
}

#[must_use = "an extent-node pool must be released or terminalised"]
pub struct DelallocExtentNodePool {
    inode_id: InodeId,
    inode_generation: u32,
    projection: super::extent::ExtentRightSpineProjection,
    leases: Vec<DelallocLease>,
}

impl core::fmt::Debug for DelallocExtentNodePool {
    fn fmt(&self, formatter: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        formatter.write_str("DelallocExtentNodePool(..)")
    }
}

impl DelallocAppendBlockReservation {
    fn new(lease: DelallocLease) -> Self {
        Self {
            lease,
            pool_checkpoint: None,
            journal_credits_bound: DELALLOC_APPEND_MAX_JOURNAL_CREDITS,
        }
    }

    /// This stays private to the ext4 crate.  The host recovery API below is
    /// the only compatibility caller that may unwrap the old raw test
    /// carrier.  The future VFS token will adopt this shape only together
    /// with its lifecycle, queue, EOF and drain proof.
    #[cfg(any(test, feature = "test-api"))]
    fn into_host_test_lease(self) -> DelallocLease {
        self.lease
    }
}

// Extent validation accepts depths 0..=5. Appending through a completely full
// right spine can allocate one node at every existing level plus a promoted
// root, hence at most six new extent-tree blocks in one submission.
const DELALLOC_APPEND_MAX_NEW_EXTENT_NODES: usize = 6;
const DELALLOC_APPEND_MAX_BATCH_BLOCKS: usize = 64;
// Home-image bound for one append:
//   10 = inode/path plus the data allocation bitmap/GDT/superblock envelope;
//   4 per new node = node image plus its allocation bitmap/GDT/superblock.
// Allocation groups are chosen only after the transaction starts, so admission
// cannot know an exact home set. This checked single-submit upper bound is the
// proof carried by the private reservation.
const DELALLOC_APPEND_MAX_JOURNAL_CREDITS: usize = 10 + 4 * DELALLOC_APPEND_MAX_NEW_EXTENT_NODES;

fn delalloc_append_journal_credits(metadata_blocks: usize) -> Result<usize> {
    10usize
        .checked_add(
            metadata_blocks
                .checked_mul(4)
                .ok_or_else(|| Ext4Error::new(ErrCode::E2BIG))?,
        )
        .ok_or_else(|| Ext4Error::new(ErrCode::E2BIG))
}

fn delalloc_append_batch_journal_credits(blocks: usize) -> Result<usize> {
    if !(1..=DELALLOC_APPEND_MAX_BATCH_BLOCKS).contains(&blocks) {
        return Err(Ext4Error::new(ErrCode::E2BIG));
    }
    // Count unique metadata homes for one inode's consecutive right-end
    // appends, not a complete worst-case tree split for every data block:
    //   2 * blocks: data allocation bitmap and GDT, even across block groups;
    //   5: the initial external right spine (maximum supported depth);
    //   3 * 6: new extent nodes, each with its allocation bitmap and GDT;
    //   2: the shared inode and superblock.
    // At most one leaf split and its upward cascade can occur: every NEW
    // external node has 340 slots, so <=64 appends cannot fill it again.
    // An inline promotion copies at most four old entries (4+64 < 340).
    // This remains safe for old nodes with smaller eh_max and fragmented
    // allocations. It must not be reused for arbitrary inserts or a larger
    // batch without revisiting that proof. Single-block lease bounds stay
    // unchanged; transaction admission still checks the actual image limit.
    blocks
        .checked_mul(2)
        .and_then(|credits| credits.checked_add(5 + 3 * DELALLOC_APPEND_MAX_NEW_EXTENT_NODES + 2))
        .ok_or_else(|| Ext4Error::new(ErrCode::E2BIG))
}

fn validate_delalloc_journal_credit_bound(actual: usize, bound: Option<usize>) -> Result<usize> {
    match bound {
        Some(bound) if actual <= bound => Ok(bound),
        // A private production certificate is admitted only after proving
        // this bound.  Exceeding it is a deterministic capability-contract
        // violation, not an I/O EIO that may be retried.
        Some(_) => Err(Ext4Error::new(ErrCode::E2BIG)),
        None => Ok(actual),
    }
}

fn is_delalloc_contract_error(code: ErrCode) -> bool {
    matches!(
        code,
        ErrCode::EINVAL
            | ErrCode::ENOTSUP
            | ErrCode::EFBIG
            | ErrCode::ERANGE
            | ErrCode::E2BIG
            | ErrCode::ENOSPC
            | ErrCode::EROFS
    )
}

/// Mount-scoped authority for the bounded production append mapper.
///
/// Callers cannot construct, clone, or inspect this value.  Every production
/// reserve/submit/release terminal validates it against the issuing `Ext4`
/// instance, so a typed reservation cannot be rebound through a foreign
/// superblock.  The DragonOS VFS keeps one authority in the canonical
/// filesystem object and combines it with its inode/PageCache lifecycle proof.
#[must_use = "the mapper authority must remain owned by its filesystem"]
pub struct DelallocAppendMapperAuthority {
    mount_generation: u64,
}

impl core::fmt::Debug for DelallocAppendMapperAuthority {
    fn fmt(&self, formatter: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        formatter.write_str("DelallocAppendMapperAuthority(..)")
    }
}

/// Publication-aware result of the bounded append mapper.
///
/// `RetryableNotPublished` is deliberately not a user-visible retry hint: it
/// proves that the exact lease remains active and the caller must restore its
/// queue claim before PageCache redirties the batch. `Terminal` means the
/// mapper either crossed a commit attempt or observed an already fail-stopped
/// mount and terminalised the lease. Recovery, rather than the caller, owns
/// any tail in both cases.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DelallocAppendBlockSubmitOutcome {
    Completed,
    /// Mapping is live and leases are consumed; completion awaits this batch.
    Published(u64),
    RetryableNotPublished(ErrCode),
    Terminal(ErrCode),
    /// The lease was retired because an earlier journal commit failed.
    JournalAborted,
}

/// Attributes that can be set on an inode via `setattr`.
#[derive(Clone, Copy, Default)]
pub struct SetAttr {
    /// File mode and permissions
    pub mode: Option<InodeMode>,
    /// 32-bit user id
    pub uid: Option<u32>,
    /// 32-bit group id
    pub gid: Option<u32>,
    /// 64-bit file size
    pub size: Option<u64>,
    /// Inode access time
    pub atime: Option<InodeTime>,
    /// Inode modify time
    pub mtime: Option<InodeTime>,
    /// Inode change time
    pub ctime: Option<InodeTime>,
    /// Inode create time
    pub crtime: Option<InodeTime>,
}

impl SetAttr {
    pub(super) fn required_time_extension(&self, inode: &Inode) -> Option<u16> {
        inode.required_time_extension(self.atime, self.mtime, self.ctime, self.crtime)
    }
}

#[derive(Clone, Copy)]
pub struct InodeOwner {
    pub uid: u32,
    pub gid: u32,
}

/// Initial attributes published with the new inode's directory entry or orphan record.
#[derive(Clone, Copy)]
pub struct InodeCreation<'a> {
    pub mode: InodeMode,
    pub owner: InodeOwner,
    pub access_acl: Option<&'a [u8]>,
    pub default_acl: Option<&'a [u8]>,
}

impl InodeCreation<'_> {
    pub fn new(mode: InodeMode, owner: InodeOwner) -> Self {
        Self {
            mode,
            owner,
            access_acl: None,
            default_acl: None,
        }
    }

    fn acl_credits(self) -> usize {
        // External value block plus allocation bitmap, group descriptor and superblock.
        if self.access_acl.is_some() || self.default_acl.is_some() {
            4
        } else {
            0
        }
    }
}

impl SetAttr {
    /// Create a new SetAttr struct with all fields set to None.
    pub fn new() -> Self {
        Self::default()
    }
}

impl Ext4 {
    /// Build the bounded one-block append plan. This deliberately keeps
    /// the first mapper small enough that a successful reservation cannot
    /// turn into a writeback-time metadata `ENOSPC`:
    /// root/leaf growth receives one explicit metadata credit, while shapes
    /// that require a physically adjacent run are deferred to the later range
    /// mapper instead of being guessed from aggregate free space.
    #[cfg_attr(not(feature = "test-api"), allow(dead_code))]
    fn delalloc_append_block_plan(
        &self,
        inode: &InodeRef,
        offset: usize,
    ) -> Result<(TransactionalRangePlan, u64)> {
        if !offset.is_multiple_of(BLOCK_SIZE) {
            return Err(Ext4Error::new(ErrCode::EINVAL));
        }
        // This bounded primitive can bridge exactly the one partial block at
        // the current EOF.  Supporting a larger preallocated/sparse gap would
        // require one durable zero proof per intervening block, which belongs
        // to the later range token rather than an aggregate single-block
        // reservation.
        let next_lblock = inode
            .inode
            .size()
            .checked_add(BLOCK_SIZE as u64 - 1)
            .ok_or_else(|| Ext4Error::new(ErrCode::EFBIG))?
            / BLOCK_SIZE as u64;
        let append_offset = next_lblock
            .checked_mul(BLOCK_SIZE as u64)
            .ok_or_else(|| Ext4Error::new(ErrCode::EFBIG))?;
        if u64::try_from(offset).map_err(|_| Ext4Error::new(ErrCode::EFBIG))? != append_offset {
            return Err(Ext4Error::new(ErrCode::ENOTSUP));
        }
        let start_lblock =
            u32::try_from(offset / BLOCK_SIZE).map_err(|_| Ext4Error::new(ErrCode::EFBIG))?;
        let shape = self
            .direct_append_shape(inode, start_lblock, 1)?
            .ok_or_else(|| Ext4Error::new(ErrCode::ENOTSUP))?;
        if shape.requires_merge {
            // A full unsupported leaf can only accept an append when the
            // physical block directly follows its tail. A logical reservation
            // does not pin that run, so accepting it would manufacture a late
            // writeback ENOSPC after userspace observed a successful write.
            return Err(Ext4Error::new(ErrCode::ENOTSUP));
        }
        let metadata_blocks = u64::from(shape.requires_root_split)
            .checked_add(u64::from(shape.requires_leaf_split))
            .ok_or_else(|| Ext4Error::new(ErrCode::ERANGE))?;
        Ok((
            TransactionalRangePlan {
                start_lblock,
                count: 1,
                preferred_first: shape.preferred_first,
                requires_merge: false,
                requires_root_split: shape.requires_root_split,
                requires_leaf_split: shape.requires_leaf_split,
                leaf_home: shape.leaf_home,
            },
            metadata_blocks,
        ))
    }

    /// Admission projection for a follower whose predecessors are still only
    /// represented by the inode queue. Stage 3c-1 admits followers only while
    /// every projected non-merging extent fits in the current right-most
    /// leaf; right-spine growth is added by the next implementation phase.
    fn delalloc_projected_append_block_plan(
        &self,
        inode: &InodeRef,
        offset: usize,
        expected_durable_eof_before: u64,
    ) -> Result<(TransactionalRangePlan, u64)> {
        if expected_durable_eof_before == inode.inode.size() {
            return self.delalloc_append_block_plan(inode, offset);
        }
        let append_offset = expected_durable_eof_before
            .checked_add(BLOCK_SIZE as u64 - 1)
            .ok_or_else(|| Ext4Error::new(ErrCode::EFBIG))?
            / BLOCK_SIZE as u64
            * BLOCK_SIZE as u64;
        if expected_durable_eof_before < inode.inode.size()
            || u64::try_from(offset).map_err(|_| Ext4Error::new(ErrCode::EFBIG))? != append_offset
        {
            return Err(Ext4Error::new(ErrCode::EINVAL));
        }
        let start_lblock =
            u32::try_from(offset / BLOCK_SIZE).map_err(|_| Ext4Error::new(ErrCode::EFBIG))?;
        let (on_disk_next_lblock, free_entries) = self.extent_rightmost_append_capacity(inode)?;
        let projected_predecessors = start_lblock
            .checked_sub(on_disk_next_lblock)
            .ok_or_else(|| Ext4Error::new(ErrCode::EINVAL))?
            as usize;
        if projected_predecessors >= free_entries {
            return Err(Ext4Error::new(ErrCode::ENOTSUP));
        }
        Ok((
            TransactionalRangePlan {
                start_lblock,
                count: 1,
                preferred_first: None,
                requires_merge: false,
                requires_root_split: false,
                requires_leaf_split: false,
                leaf_home: None,
            },
            0,
        ))
    }

    /// Make the old partial EOF block safe to expose before an append grows
    /// the file into the next filesystem block.  A truncate may leave the
    /// physical block allocated with bytes beyond `i_size`; Linux similarly
    /// zeroes that partial block before extending the file.  The bounded
    /// A sparse write may either allocate the currently-unmapped block which
    /// contains EOF or a later right-edge block.  If the EOF block is already
    /// mapped, only a later block is eligible and its old tail must be zeroed.
    #[cfg_attr(not(feature = "test-api"), allow(dead_code))]
    fn zero_delalloc_append_eof_tail(
        &self,
        inode: &InodeRef,
        old_eof: u64,
        offset: usize,
    ) -> Result<()> {
        if self.write_delalloc_append_eof_tail(inode, old_eof, offset)? {
            self.block_device.flush()?;
        }
        Ok(())
    }

    /// Write the old partial-EOF tail without creating its own durability
    /// boundary. Batched delayed writeback includes this data write in the
    /// single flush which precedes mapping publication.
    fn write_delalloc_append_eof_tail(
        &self,
        inode: &InodeRef,
        old_eof: u64,
        offset: usize,
    ) -> Result<bool> {
        let tail_offset = usize::try_from(old_eof % BLOCK_SIZE as u64)
            .map_err(|_| Ext4Error::new(ErrCode::ERANGE))?;
        if old_eof == 0 || tail_offset == 0 {
            return Ok(false);
        }
        let target_lblock =
            u32::try_from(offset / BLOCK_SIZE).map_err(|_| Ext4Error::new(ErrCode::EFBIG))?;
        let eof_lblock = u32::try_from(old_eof / BLOCK_SIZE as u64)
            .map_err(|_| Ext4Error::new(ErrCode::EFBIG))?;
        if target_lblock < eof_lblock {
            return Err(Ext4Error::new(ErrCode::EINVAL));
        }
        let pblock = match self.extent_query(inode, eof_lblock) {
            Ok(pblock) => pblock,
            Err(error) if error.code() == ErrCode::ENOENT => return Ok(false),
            Err(error) => return Err(error),
        };
        if target_lblock == eof_lblock {
            return Err(Ext4Error::new(ErrCode::EINVAL));
        }
        let mut block = self.block_device.read_block(pblock)?;
        block.data[tail_offset..].fill(0);
        self.block_device.write_block(&block)?;
        Ok(true)
    }

    /// Reserve the first production mapper shape as an opaque capability.
    ///
    /// The returned capability captures the canonical inode/range provenance
    /// while the direct-metadata domain and this inode's mutation shard are
    /// both held.  Its private lease cannot subsequently be rebound to a
    /// different append request.  A future VFS token must still add its
    /// lifecycle, queue-head, EOF-ticket and truncate-drain proof before it
    /// makes a dirty page visible.
    fn reserve_delalloc_append_block_capability_inner(
        &self,
        id: InodeId,
        offset: usize,
        expected_durable_eof_before: Option<u64>,
    ) -> Result<DelallocAppendBlockReservation> {
        self.ensure_mutable()?;
        if !self.uses_journal() {
            return Err(Ext4Error::new(ErrCode::ENOTSUP));
        }
        let _metadata_guard = self.lock_direct_metadata_mutation()?;
        let _mutation_guard = self.inode_mutation_locks[self.inode_mutation_lock_index(id)].lock();
        let inode = self.read_inode(id)?;
        if !inode.inode.is_file() || !inode.inode.uses_extents() {
            return Err(Ext4Error::new(ErrCode::EINVAL));
        }
        let expected_durable_eof_before =
            expected_durable_eof_before.unwrap_or_else(|| inode.inode.size());
        let (_plan, metadata_blocks) =
            self.delalloc_projected_append_block_plan(&inode, offset, expected_durable_eof_before)?;
        let mut lease =
            self.reserve_delalloc_lease_in_direct_mutation_domain(1, metadata_blocks)?;
        if let Err(error) = self.bind_delalloc_append_certificate(
            &mut lease,
            id,
            inode.inode.generation(),
            offset,
            expected_durable_eof_before,
        ) {
            self.rollback_projected_delalloc_leases_in_direct_domain(&mut [&mut lease])?;
            return Err(error);
        }
        Ok(DelallocAppendBlockReservation::new(lease))
    }

    /// Issue the normal-build mount authority for the bounded append mapper.
    pub fn delalloc_append_mapper_authority(&self) -> Result<DelallocAppendMapperAuthority> {
        self.ensure_mutable()?;
        if !self.uses_journal() {
            return Err(Ext4Error::new(ErrCode::ENOTSUP));
        }
        self.delalloc_mapper_authority_issued
            .compare_exchange(
                false,
                true,
                core::sync::atomic::Ordering::AcqRel,
                core::sync::atomic::Ordering::Acquire,
            )
            .map_err(|_| Ext4Error::new(ErrCode::EEXIST))?;
        Ok(DelallocAppendMapperAuthority {
            mount_generation: self.delalloc_mount_generation(),
        })
    }

    fn validate_delalloc_append_mapper_authority(
        &self,
        authority: &DelallocAppendMapperAuthority,
    ) -> Result<()> {
        self.ensure_mutable()?;
        if !self.uses_journal() || authority.mount_generation != self.delalloc_mount_generation() {
            return Err(Ext4Error::new(ErrCode::EINVAL));
        }
        Ok(())
    }

    pub fn create_delalloc_extent_node_pool_authorized(
        &self,
        authority: &DelallocAppendMapperAuthority,
        id: InodeId,
    ) -> Result<DelallocExtentNodePool> {
        self.validate_delalloc_append_mapper_authority(authority)?;
        let _metadata_guard = self.lock_direct_metadata_mutation()?;
        let _mutation_guard = self.inode_mutation_locks[self.inode_mutation_lock_index(id)].lock();
        let inode = self.read_inode(id)?;
        if !inode.inode.is_file() || !inode.inode.uses_extents() {
            return Err(Ext4Error::new(ErrCode::EINVAL));
        }
        Ok(DelallocExtentNodePool {
            inode_id: id,
            inode_generation: inode.inode.generation(),
            projection: self.extent_right_spine_projection(&inode)?,
            leases: Vec::new(),
        })
    }

    pub fn release_delalloc_extent_node_pool_authorized(
        &self,
        authority: &DelallocAppendMapperAuthority,
        pool: &mut DelallocExtentNodePool,
    ) -> Result<()> {
        self.validate_delalloc_append_mapper_authority(authority)?;
        let mut leases: Vec<&mut DelallocLease> = pool.leases.iter_mut().collect();
        self.release_delalloc_lease_batch(&mut leases)?;
        pool.leases.clear();
        Ok(())
    }

    pub fn terminalize_delalloc_extent_node_pool_authorized_after_fail_stop(
        &self,
        authority: &DelallocAppendMapperAuthority,
        pool: &mut DelallocExtentNodePool,
    ) -> Result<()> {
        if authority.mount_generation != self.delalloc_mount_generation()
            || pool
                .leases
                .iter()
                .any(|lease| !lease.belongs_to_mount(self.delalloc_mount_generation()))
        {
            return Err(Ext4Error::new(ErrCode::EINVAL));
        }
        self.poison(ErrCode::EIO);
        for lease in &mut pool.leases {
            if lease.active {
                lease.deactivate();
            }
        }
        pool.leases.clear();
        Ok(())
    }

    /// Reserve one aligned append block for the production VFS bridge.
    pub fn reserve_delalloc_append_block_authorized(
        &self,
        authority: &DelallocAppendMapperAuthority,
        id: InodeId,
        offset: usize,
    ) -> Result<DelallocAppendBlockReservation> {
        self.validate_delalloc_append_mapper_authority(authority)?;
        self.reserve_delalloc_append_block_capability_inner(id, offset, None)
    }

    /// Reserve a follower against the inode queue's exact durable-EOF
    /// predecessor. The certificate remains opaque and submit validates the
    /// actual on-disk EOF after all older entries complete.
    pub fn reserve_delalloc_append_block_projected_authorized(
        &self,
        authority: &DelallocAppendMapperAuthority,
        id: InodeId,
        offset: usize,
        expected_durable_eof_before: u64,
        pool: &mut DelallocExtentNodePool,
    ) -> Result<DelallocAppendBlockReservation> {
        self.validate_delalloc_append_mapper_authority(authority)?;
        if pool.inode_id != id {
            return Err(Ext4Error::new(ErrCode::EINVAL));
        }
        if !self.transaction_credits_fit(DELALLOC_APPEND_MAX_JOURNAL_CREDITS)? {
            // This journal geometry cannot ever materialize the admitted
            // right-spine shape. Reject before reserving blocks or publishing
            // a Dirty page; writeback must never discover deterministic
            // E2BIG and spin it as EAGAIN.
            return Err(Ext4Error::new(ErrCode::ENOTSUP));
        }

        // Shape validation, all ledger claims, and any local rollback share a
        // single direct-metadata ownership window.  Re-entering the public
        // reservation/release APIs here would race a transactional owner and
        // could turn ordinary EAGAIN into a leaked partial capability set.
        let _metadata_guard = self.lock_direct_metadata_mutation()?;
        let (inode_generation, expected_lblock, mut projection) = {
            let _mutation_guard =
                self.inode_mutation_locks[self.inode_mutation_lock_index(id)].lock();
            let inode = self.read_inode(id)?;
            if inode.inode.generation() != pool.inode_generation {
                return Err(Ext4Error::new(ErrCode::EINVAL));
            }
            let expected_lblock =
                u32::try_from(offset / BLOCK_SIZE).map_err(|_| Ext4Error::new(ErrCode::EFBIG))?;
            let minimum_lblock = u32::try_from(expected_durable_eof_before / BLOCK_SIZE as u64)
                .map_err(|_| Ext4Error::new(ErrCode::EFBIG))?;
            if !offset.is_multiple_of(BLOCK_SIZE)
                || expected_lblock < minimum_lblock
                || pool.projection.next_lblock > expected_lblock
            {
                return Err(Ext4Error::new(ErrCode::EINVAL));
            }
            (
                inode.inode.generation(),
                expected_lblock,
                pool.projection.try_clone()?,
            )
        };
        let new_nodes = usize::try_from(projection.append_nonmerge_at(expected_lblock, 1)?)
            .map_err(|_| Ext4Error::new(ErrCode::EFBIG))?;
        let after = projection.try_clone()?;
        pool.leases
            .try_reserve(new_nodes)
            .map_err(|_| Ext4Error::new(ErrCode::ENOMEM))?;
        let mut new_metadata = Vec::new();
        new_metadata
            .try_reserve_exact(new_nodes)
            .map_err(|_| Ext4Error::new(ErrCode::ENOMEM))?;
        let mut rollback_leases = Vec::new();
        if new_nodes != 0 {
            rollback_leases
                .try_reserve_exact(new_nodes + 1)
                .map_err(|_| Ext4Error::new(ErrCode::ENOMEM))?;
        }

        let mut data_lease = self.reserve_delalloc_lease_in_direct_mutation_domain(1, 0)?;
        if let Err(error) = self.bind_delalloc_append_certificate(
            &mut data_lease,
            id,
            inode_generation,
            offset,
            expected_durable_eof_before,
        ) {
            return match self
                .rollback_projected_delalloc_leases_in_direct_domain(&mut [&mut data_lease])
            {
                Ok(()) => Err(error),
                Err(cleanup_error) => Err(cleanup_error),
            };
        }
        for _ in 0..new_nodes {
            match self.reserve_delalloc_lease_in_direct_mutation_domain(0, 1) {
                Ok(lease) => new_metadata.push(lease),
                Err(error) => {
                    rollback_leases.extend(new_metadata.iter_mut());
                    rollback_leases.push(&mut data_lease);
                    self.rollback_projected_delalloc_leases_in_direct_domain(&mut rollback_leases)?;
                    return Err(error);
                }
            }
        }
        let checkpoint = DelallocPoolCheckpoint {
            before: core::mem::replace(&mut pool.projection, projection),
            after,
            added_metadata_leases: new_metadata.len(),
        };
        pool.leases.extend(new_metadata);
        Ok(DelallocAppendBlockReservation {
            lease: data_lease,
            pool_checkpoint: Some(checkpoint),
            journal_credits_bound: DELALLOC_APPEND_MAX_JOURNAL_CREDITS,
        })
    }

    /// Roll back capabilities created by projected admission while the caller
    /// still owns the direct metadata domain.  A concurrent fail-stop is not
    /// excluded by that domain; once observed, consume every local capability
    /// through the terminal path rather than letting an active lease drop.
    fn rollback_projected_delalloc_leases_in_direct_domain(
        &self,
        leases: &mut [&mut DelallocLease],
    ) -> Result<()> {
        if self
            .release_delalloc_lease_batch_in_direct_mutation_domain(leases)
            .is_ok()
        {
            return Ok(());
        }

        if !self.metadata_mutations_terminal() {
            self.poison(ErrCode::EIO);
        }
        for lease in leases.iter_mut() {
            if lease.active {
                self.abandon_delalloc_lease_after_fail_stop(lease)?;
            }
        }
        Err(Ext4Error::new(ErrCode::EIO))
    }

    #[cfg(any(test, feature = "test-api"))]
    pub fn reserve_delalloc_append_block_capability(
        &self,
        id: InodeId,
        offset: usize,
    ) -> Result<DelallocAppendBlockReservation> {
        self.reserve_delalloc_append_block_capability_inner(id, offset, None)
    }

    /// Host-recovery compatibility wrapper for the pre-capability reserve
    /// API.  It intentionally remains unavailable to normal DragonOS builds:
    /// the raw lease does not carry the VFS proof required for production
    /// PageCache writeback.
    #[cfg(any(test, feature = "test-api"))]
    pub fn reserve_delalloc_append_block(
        &self,
        id: InodeId,
        offset: usize,
    ) -> Result<DelallocLease> {
        self.reserve_delalloc_append_block_capability_inner(id, offset, None)
            .map(DelallocAppendBlockReservation::into_host_test_lease)
    }

    fn abort_delalloc_append_block_transaction_many(
        &self,
        transaction: super::journal_transaction::Transaction<'_>,
        data: super::alloc::DelallocConsumption,
        metadata: Vec<super::alloc::DelallocConsumption>,
    ) -> Result<()> {
        transaction.abort();
        let mut failure = None;
        for consumption in metadata.into_iter().rev() {
            if let Err(error) = self.rollback_delalloc_allocation(consumption) {
                failure.get_or_insert(error);
            }
        }
        if let Err(error) = self.rollback_delalloc_allocation(data) {
            failure.get_or_insert(error);
        }
        failure.map_or(Ok(()), Err)
    }

    fn finish_unpublished_delalloc_error<T>(
        &self,
        cleanup: Result<()>,
        lease: &mut DelallocLease,
        original: Ext4Error,
    ) -> Result<T> {
        if cleanup.is_ok() {
            return Err(original);
        }
        self.poison(ErrCode::EIO);
        lease.deactivate();
        Err(Ext4Error::new(ErrCode::EIO))
    }

    fn rollback_delalloc_consumptions_many(
        &self,
        data: super::alloc::DelallocConsumption,
        metadata: Vec<super::alloc::DelallocConsumption>,
    ) -> Result<()> {
        let mut failure = None;
        for consumption in metadata.into_iter().rev() {
            if let Err(error) = self.rollback_delalloc_allocation(consumption) {
                failure.get_or_insert(error);
            }
        }
        if let Err(error) = self.rollback_delalloc_allocation(data) {
            failure.get_or_insert(error);
        }
        failure.map_or(Ok(()), Err)
    }

    fn rollback_delalloc_consumption_vectors(
        &self,
        data: Vec<super::alloc::DelallocConsumption>,
        metadata: Vec<super::alloc::DelallocConsumption>,
    ) -> Result<()> {
        let mut failure = None;
        for consumption in metadata.into_iter().rev().chain(data.into_iter().rev()) {
            if let Err(error) = self.rollback_delalloc_allocation(consumption) {
                failure.get_or_insert(error);
            }
        }
        failure.map_or(Ok(()), Err)
    }

    fn finalize_delalloc_append_consumptions(
        &self,
        lease: &mut DelallocLease,
        data: &mut super::alloc::DelallocConsumption,
        metadata: &mut Vec<super::alloc::DelallocConsumption>,
        pool: Option<&mut DelallocExtentNodePool>,
        pool_indices: Vec<usize>,
    ) -> Result<()> {
        let Some(pool) = pool else {
            if metadata.len() > 1 || !pool_indices.is_empty() {
                return Err(Ext4Error::new(ErrCode::EIO));
            }
            return self.finalize_delalloc_append_block(lease, data, metadata.first_mut());
        };

        if pool_indices.len() != metadata.len() {
            return Err(Ext4Error::new(ErrCode::EIO));
        }
        self.finalize_delalloc_append_block_with_pool(lease, data, None)?;
        for (index, consumption) in pool_indices.iter().copied().zip(metadata.drain(..)) {
            self.commit_delalloc_allocation(consumption, &mut pool.leases[index])?;
        }
        for index in pool_indices.into_iter().rev() {
            drop(pool.leases.swap_remove(index));
        }
        Ok(())
    }

    /// Materialise, initialize and submit one previously reserved append
    /// block, then publish the extent and the caller-proven durable EOF in one
    /// journal transaction.
    ///
    /// Data I/O is flushed before the journal commit.  Therefore a crash
    /// before a commit record leaves an unreachable (and reusable) block,
    /// while a replayed commit can only reveal initialized payload.  A commit
    /// outcome after the publication point fail-stops the mount and finalises
    /// the lease; an ordinary data I/O failure aborts the transaction and
    /// leaves the lease live so PageCache may re-dirty and retry it.
    #[cfg_attr(not(feature = "test-api"), allow(dead_code))]
    fn submit_delalloc_append_block_inner(
        &self,
        id: InodeId,
        request: DelallocAppendBlockWriteback<'_>,
        lease: &mut DelallocLease,
        pool: Option<&mut DelallocExtentNodePool>,
        strict_aligned: bool,
        journal_credits_bound: Option<usize>,
    ) -> Result<Option<u64>> {
        let mut pool = pool;
        self.ensure_mutable()?;
        if !self.uses_journal()
            || !request.offset.is_multiple_of(BLOCK_SIZE)
            || request.payload.is_empty()
            || request.payload.len() > BLOCK_SIZE
            || !lease.active
        {
            return Err(Ext4Error::new(ErrCode::EINVAL));
        }
        let block_end = request
            .offset
            .checked_add(BLOCK_SIZE)
            .ok_or_else(|| Ext4Error::new(ErrCode::EFBIG))?;
        let block_end_u64 = u64::try_from(block_end).map_err(|_| Ext4Error::new(ErrCode::EFBIG))?;
        if request.durable_eof <= request.offset as u64
            || request.durable_eof > block_end_u64
            || (strict_aligned && request.durable_eof != block_end_u64)
        {
            return Err(Ext4Error::new(if strict_aligned {
                ErrCode::EINVAL
            } else {
                ErrCode::EAGAIN
            }));
        }
        let visible_len = usize::try_from(request.durable_eof - request.offset as u64)
            .map_err(|_| Ext4Error::new(ErrCode::ERANGE))?;
        if request.payload.len() != visible_len {
            return Err(Ext4Error::new(ErrCode::EINVAL));
        }

        let certificate = lease
            .append_block_certificate()
            .ok_or_else(|| Ext4Error::new(ErrCode::EINVAL))?;
        if certificate.inode_id != id
            || certificate.offset != request.offset
            || lease.data_blocks != 1
        {
            return Err(Ext4Error::new(if strict_aligned {
                ErrCode::EINVAL
            } else {
                ErrCode::EAGAIN
            }));
        }

        // Allocate the private payload before consuming any admitted lease.
        // An allocation failure leaves the caller's reservation retryable.
        let mut initialized = try_filled_bytes::<BLOCK_SIZE>(0)?;
        initialized[..visible_len].copy_from_slice(request.payload);

        let _metadata_guard = self.lock_transactional_metadata_mutation()?;
        let _mutation_guard = self.inode_mutation_locks[self.inode_mutation_lock_index(id)].lock();
        let mut inode = self.read_inode(id)?;
        let on_disk_eof = inode.inode.size();
        if !inode.inode.is_file()
            || !inode.inode.uses_extents()
            || inode.inode.generation() != certificate.inode_generation
            || on_disk_eof != certificate.expected_durable_eof_before
            || (strict_aligned
                && (on_disk_eof != request.offset as u64 || on_disk_eof % BLOCK_SIZE as u64 != 0))
        {
            return Err(Ext4Error::new(ErrCode::EINVAL));
        }
        let start_lblock = u32::try_from(request.offset / BLOCK_SIZE)
            .map_err(|_| Ext4Error::new(ErrCode::EFBIG))?;
        let extent_plan = self.right_spine_append_plan(&inode, start_lblock)?;
        let projected_metadata_blocks = extent_plan.new_nodes();
        if pool.as_ref().is_some_and(|pool| {
            pool.inode_id != id || pool.inode_generation != inode.inode.generation()
        }) || (projected_metadata_blocks != 0
            && match pool.as_ref() {
                Some(pool) => {
                    pool.leases.iter().filter(|lease| lease.active).count()
                        < projected_metadata_blocks
                }
                None => lease.metadata_blocks < projected_metadata_blocks as u64,
            })
        {
            // The VFS must drain conflicting eager/mapped work before it
            // reuses a certificate.  Do not reinterpret a reservation with a
            // larger metadata need as a retryable ENOSPC.
            return Err(Ext4Error::new(ErrCode::EINVAL));
        }

        let actual_credits = delalloc_append_journal_credits(projected_metadata_blocks)?;
        let credits =
            validate_delalloc_journal_credit_bound(actual_credits, journal_credits_bound)?;
        if let Some(required) =
            inode
                .inode
                .required_time_extension(None, request.mtime, request.ctime, None)
        {
            self.expand_time_xattrs_locked(&mut inode, required, None)?;
        }
        let mut transaction = self.transaction_start(credits)?;
        let (allocation, mut data_consumption) = match self.transaction_alloc_delalloc_range(
            &mut transaction,
            id,
            extent_plan.preferred_first,
            false,
            1,
            lease,
        ) {
            Ok(allocation) => allocation,
            Err(error) => {
                transaction.abort();
                return Err(error);
            }
        };
        // Admission reserves the non-merge right-spine upper bound. The data
        // allocator can now prove whether the actual physical block extends
        // the current tail; a merge consumes no metadata-node lease even when
        // the leaf is full, leaving that conservative pool capacity for a
        // later non-contiguous follower.
        let metadata_blocks = if extent_plan.can_merge(allocation.first, 1) {
            0
        } else {
            projected_metadata_blocks
        };
        let mut metadata_consumptions = Vec::new();
        let mut metadata_pool_indices = Vec::new();
        let mut metadata_homes = Vec::new();
        if metadata_blocks != 0 {
            let selected: Vec<Option<usize>> = if let Some(pool) = pool.as_deref() {
                pool.leases
                    .iter()
                    .enumerate()
                    .filter_map(|(index, lease)| lease.active.then_some(Some(index)))
                    .take(metadata_blocks)
                    .collect()
            } else {
                if metadata_blocks != 1 || lease.metadata_blocks < 1 {
                    return Err(Ext4Error::new(ErrCode::EINVAL));
                }
                vec![None]
            };
            for pool_index in selected {
                let metadata_lease = match pool_index {
                    Some(index) => {
                        &mut pool
                            .as_deref_mut()
                            .ok_or_else(|| Ext4Error::new(ErrCode::EINVAL))?
                            .leases[index]
                    }
                    None => &mut *lease,
                };
                let (metadata_allocation, consumption) = match self
                    .transaction_alloc_delalloc_metadata_block(
                        &mut transaction,
                        id,
                        Some(allocation.first),
                        metadata_lease,
                    ) {
                    Ok(allocation) => allocation,
                    Err(error) => {
                        let cleanup = self.abort_delalloc_append_block_transaction_many(
                            transaction,
                            data_consumption,
                            metadata_consumptions,
                        );
                        return self.finish_unpublished_delalloc_error(cleanup, lease, error);
                    }
                };
                if let Some(index) = pool_index {
                    metadata_pool_indices.push(index);
                }
                metadata_homes.push(metadata_allocation.first);
                metadata_consumptions.push(consumption);
            }
            if metadata_homes.len() != metadata_blocks {
                let cleanup = self.abort_delalloc_append_block_transaction_many(
                    transaction,
                    data_consumption,
                    metadata_consumptions,
                );
                return self.finish_unpublished_delalloc_error(
                    cleanup,
                    lease,
                    Ext4Error::new(ErrCode::EIO),
                );
            }
        }

        if !strict_aligned {
            let tail_result = if transaction.is_batch() {
                self.write_delalloc_append_eof_tail(&inode, on_disk_eof, request.offset)
                    .map(|_| ())
            } else {
                self.zero_delalloc_append_eof_tail(&inode, on_disk_eof, request.offset)
            };
            if let Err(error) = tail_result {
                let cleanup = self.abort_delalloc_append_block_transaction_many(
                    transaction,
                    data_consumption,
                    metadata_consumptions,
                );
                return self.finish_unpublished_delalloc_error(cleanup, lease, error);
            }
        }
        // `initialized` is already a complete zero-padded block. Persist it
        // exactly once; a separate pre-zero write doubles I/O without adding
        // a recovery guarantee because the extent is still unpublished.
        if let Err(error) = self
            .block_device
            .write_blocks(allocation.first, &initialized[..])
        {
            let cleanup = self.abort_delalloc_append_block_transaction_many(
                transaction,
                data_consumption,
                metadata_consumptions,
            );
            return self.finish_unpublished_delalloc_error(cleanup, lease, error);
        }
        if let Err(error) = if transaction.is_batch() {
            Ok(())
        } else {
            self.block_device.flush()
        } {
            let cleanup = self.abort_delalloc_append_block_transaction_many(
                transaction,
                data_consumption,
                metadata_consumptions,
            );
            return self.finish_unpublished_delalloc_error(cleanup, lease, error);
        }

        if let Err(error) = self.stage_journaled_right_spine_append(
            &mut transaction,
            &mut inode,
            &extent_plan,
            &metadata_homes,
            allocation.first,
            1,
        ) {
            let cleanup = self.abort_delalloc_append_block_transaction_many(
                transaction,
                data_consumption,
                metadata_consumptions,
            );
            return self.finish_unpublished_delalloc_error(cleanup, lease, error);
        }
        inode.inode.set_size(request.durable_eof);
        if let Some(mtime) = request.mtime {
            inode.inode.set_mtime(mtime);
        }
        if let Some(ctime) = request.ctime {
            inode.inode.set_ctime(ctime);
        }
        if let Err(error) = self.transaction_stage_inode_with_csum(&mut transaction, &mut inode) {
            let cleanup = self.abort_delalloc_append_block_transaction_many(
                transaction,
                data_consumption,
                metadata_consumptions,
            );
            return self.finish_unpublished_delalloc_error(cleanup, lease, error);
        }

        if transaction.is_batch() {
            let result = (|| {
                let mut leases = Vec::new();
                let mut debits = Vec::new();
                leases
                    .try_reserve_exact(1 + metadata_pool_indices.len())
                    .map_err(|_| Ext4Error::new(ErrCode::ENOMEM))?;
                debits
                    .try_reserve_exact(1 + metadata_consumptions.len())
                    .map_err(|_| Ext4Error::new(ErrCode::ENOMEM))?;
                leases.push(&mut *lease);
                if let Some(pool) = pool.as_deref_mut() {
                    for (index, lease) in pool.leases.iter_mut().enumerate() {
                        if metadata_pool_indices.contains(&index) {
                            leases.push(lease);
                        }
                    }
                }
                debits.push(&mut data_consumption);
                debits.extend(metadata_consumptions.iter_mut());
                self.publish_delalloc_operation(transaction, &mut leases, &mut debits)
            })();
            return match result {
                Ok(sequence) => {
                    if let Some(pool) = pool.as_deref_mut() {
                        for index in metadata_pool_indices.into_iter().rev() {
                            drop(pool.leases.swap_remove(index));
                        }
                    }
                    Ok(Some(sequence))
                }
                Err(error) => {
                    let cleanup = self.rollback_delalloc_consumptions_many(
                        data_consumption,
                        metadata_consumptions,
                    );
                    self.finish_unpublished_delalloc_error(cleanup, lease, error)
                }
            };
        }

        match transaction.commit(self.block_device.as_ref(), self) {
            Ok(()) => {
                let mut data_consumption = data_consumption;
                if self
                    .finalize_delalloc_append_consumptions(
                        lease,
                        &mut data_consumption,
                        &mut metadata_consumptions,
                        pool.as_deref_mut(),
                        metadata_pool_indices,
                    )
                    .is_err()
                {
                    self.poison(ErrCode::EIO);
                    return Err(Ext4Error::new(ErrCode::EIO));
                }
                Ok(None)
            }
            Err(error) => {
                if error.failure == super::journal_transaction::CommitFailure::BeforeCommit {
                    if self
                        .rollback_delalloc_consumptions_many(
                            data_consumption,
                            metadata_consumptions,
                        )
                        .is_err()
                    {
                        self.poison(ErrCode::EIO);
                        lease.deactivate();
                        return Err(Ext4Error::new(ErrCode::EIO));
                    }
                    if error.poisoned {
                        // No commit record exists, but journal I/O has made
                        // the core unusable. The consumption is back in this
                        // exact lease; terminalise it without restoring
                        // capacity to a mount which can no longer allocate.
                        self.poison(ErrCode::EIO);
                        lease.deactivate();
                        return Err(Ext4Error::new(ErrCode::EIO));
                    }
                    // Pre-commit validation/capacity failure left the journal
                    // core usable. Preserve the same active lease serial so
                    // PageCache can redirty and retry this exact queue entry.
                    return Err(error.error);
                } else {
                    let mut data_consumption = data_consumption;
                    if self
                        .finalize_delalloc_append_consumptions(
                            lease,
                            &mut data_consumption,
                            &mut metadata_consumptions,
                            pool,
                            metadata_pool_indices,
                        )
                        .is_err()
                    {
                        self.poison(ErrCode::EIO);
                        return Err(Ext4Error::new(ErrCode::EIO));
                    }
                }
                self.poison(ErrCode::EIO);
                Err(error.error)
            }
        }
    }

    /// Submit an opaque append capability and report whether its ownership
    /// remains retryable or has crossed the terminal journal boundary.
    ///
    /// Neither the caller nor this API can substitute a different inode or
    /// logical offset: both are read from the private admission certificate.
    /// `durable_eof` remains a VFS-proven input, because only the VFS owns the
    /// committable-EOF ledger.  Callers must advance that ledger only for
    /// [`DelallocAppendBlockSubmitOutcome::Completed`].
    fn submit_delalloc_append_block_capability_inner(
        &self,
        reservation: &mut DelallocAppendBlockReservation,
        publication: DelallocAppendBlockPublication<'_>,
        pool: Option<&mut DelallocExtentNodePool>,
        strict_aligned: bool,
        terminal_on_contract_error: bool,
    ) -> DelallocAppendBlockSubmitOutcome {
        let Some(certificate) = reservation.lease.append_block_certificate() else {
            // A typed reservation without its immutable certificate proves
            // internal capability corruption.  Do not panic in writeback: if
            // this mount owns the token, fail-stop it and consume the only
            // remaining owner.  A foreign token must remain untouched.
            if terminal_on_contract_error
                && reservation
                    .lease
                    .belongs_to_mount(self.delalloc_mount_generation())
            {
                self.poison(ErrCode::EIO);
                if reservation.lease.active {
                    reservation.lease.deactivate();
                }
                return DelallocAppendBlockSubmitOutcome::Terminal(ErrCode::EIO);
            }
            return DelallocAppendBlockSubmitOutcome::RetryableNotPublished(ErrCode::EINVAL);
        };
        let request = DelallocAppendBlockWriteback {
            offset: certificate.offset,
            payload: publication.payload,
            durable_eof: publication.durable_eof,
            mtime: publication.mtime,
            ctime: publication.ctime,
        };
        let journal_credits_bound = reservation.journal_credits_bound;
        let outcome = self.submit_delalloc_append_block_with_lease(
            certificate.inode_id,
            request,
            &mut reservation.lease,
            pool,
            DelallocAppendSubmitPolicy {
                strict_aligned,
                journal_credits_bound: Some(journal_credits_bound),
                terminal_on_contract_error,
            },
        );
        if !matches!(
            outcome,
            DelallocAppendBlockSubmitOutcome::RetryableNotPublished(_)
        ) {
            reservation.pool_checkpoint = None;
        }
        outcome
    }

    /// Return the largest batch whose worst-case fragmented metadata footprint
    /// fits the mounted journal. The bound is established before PageCache
    /// freezes a descriptor; lower submission never shortens a claimed batch.
    pub fn max_delalloc_append_batch_blocks_authorized(
        &self,
        authority: &DelallocAppendMapperAuthority,
    ) -> Result<usize> {
        self.validate_delalloc_append_mapper_authority(authority)?;
        for blocks in (1..=DELALLOC_APPEND_MAX_BATCH_BLOCKS).rev() {
            let credits = delalloc_append_batch_journal_credits(blocks)?;
            if self.transaction_credits_fit(credits)? {
                return Ok(blocks);
            }
        }
        Err(Ext4Error::new(ErrCode::E2BIG))
    }

    /// Materialise a FIFO append batch from independent per-block
    /// capabilities. Physical continuity is only an optimisation: every
    /// block is allocated from its own admitted lease and consecutive
    /// allocations are appended through the transaction-private extent view.
    fn submit_delalloc_append_batch_inner(
        &self,
        reservations: &mut [&mut DelallocAppendBlockReservation],
        publications: &[DelallocAppendBlockPublication<'_>],
        pool: &mut DelallocExtentNodePool,
    ) -> Result<Option<u64>> {
        self.ensure_mutable()?;
        if !self.uses_journal()
            || reservations.is_empty()
            || reservations.len() != publications.len()
            || reservations.len() > DELALLOC_APPEND_MAX_BATCH_BLOCKS
        {
            return Err(Ext4Error::new(ErrCode::EINVAL));
        }

        let mut certificates = Vec::new();
        let mut initialized_blocks = Vec::new();
        certificates
            .try_reserve_exact(reservations.len())
            .map_err(|_| Ext4Error::new(ErrCode::ENOMEM))?;
        let initialized_len = reservations
            .len()
            .checked_mul(BLOCK_SIZE)
            .ok_or_else(|| Ext4Error::new(ErrCode::E2BIG))?;
        initialized_blocks
            .try_reserve_exact(initialized_len)
            .map_err(|_| Ext4Error::new(ErrCode::ENOMEM))?;
        initialized_blocks.resize(initialized_len, 0);
        for (index, (reservation, publication)) in
            reservations.iter().zip(publications.iter()).enumerate()
        {
            let certificate = reservation
                .lease
                .append_block_certificate()
                .ok_or_else(|| Ext4Error::new(ErrCode::EINVAL))?;
            if !reservation.lease.active
                || reservation.lease.data_blocks != 1
                || publication.payload.is_empty()
                || publication.payload.len() > BLOCK_SIZE
                || publication.durable_eof <= certificate.offset as u64
                || publication.durable_eof
                    > certificate
                        .offset
                        .checked_add(BLOCK_SIZE)
                        .ok_or_else(|| Ext4Error::new(ErrCode::EFBIG))? as u64
                || publication.payload.len() as u64
                    != publication.durable_eof - certificate.offset as u64
            {
                return Err(Ext4Error::new(ErrCode::EINVAL));
            }
            if let Some(previous) = certificates.last() {
                let previous: &super::DelallocAppendBlockCertificate = previous;
                if certificate.inode_id != previous.inode_id
                    || certificate.inode_generation != previous.inode_generation
                    || certificate.offset
                        != previous
                            .offset
                            .checked_add(BLOCK_SIZE)
                            .ok_or_else(|| Ext4Error::new(ErrCode::EFBIG))?
                    || certificate.expected_durable_eof_before
                        != publications[index - 1].durable_eof
                {
                    return Err(Ext4Error::new(ErrCode::EINVAL));
                }
            }
            let block_start = index * BLOCK_SIZE;
            initialized_blocks[block_start..block_start + publication.payload.len()]
                .copy_from_slice(publication.payload);
            certificates.push(certificate);
        }
        let first_certificate = certificates[0];
        if pool.inode_id != first_certificate.inode_id
            || pool.inode_generation != first_certificate.inode_generation
        {
            return Err(Ext4Error::new(ErrCode::EINVAL));
        }

        let credits = delalloc_append_batch_journal_credits(reservations.len())?;
        if !self.transaction_credits_fit(credits)? {
            return Err(Ext4Error::new(ErrCode::E2BIG));
        }

        let _metadata_guard = self.lock_transactional_metadata_mutation()?;
        let _mutation_guard = self.inode_mutation_locks
            [self.inode_mutation_lock_index(first_certificate.inode_id)]
        .lock();
        let mut inode = self.read_inode(first_certificate.inode_id)?;
        if !inode.inode.is_file()
            || !inode.inode.uses_extents()
            || inode.inode.generation() != first_certificate.inode_generation
            || inode.inode.size() != first_certificate.expected_durable_eof_before
        {
            return Err(Ext4Error::new(ErrCode::EINVAL));
        }
        let on_disk_eof = inode.inode.size();
        let last_publication = publications
            .last()
            .ok_or_else(|| Ext4Error::new(ErrCode::EINVAL))?;
        if let Some(required) = inode.inode.required_time_extension(
            None,
            last_publication.mtime,
            last_publication.ctime,
            None,
        ) {
            self.expand_time_xattrs_locked(&mut inode, required, None)?;
        }
        let mut transaction = self.transaction_start(credits)?;
        let mut data_consumptions = Vec::new();
        let mut metadata_consumptions = Vec::new();
        let mut metadata_pool_indices = Vec::new();
        let mut data_allocations = Vec::new();
        data_consumptions
            .try_reserve_exact(reservations.len())
            .map_err(|_| Ext4Error::new(ErrCode::ENOMEM))?;
        metadata_consumptions
            .try_reserve_exact(pool.leases.len())
            .map_err(|_| Ext4Error::new(ErrCode::ENOMEM))?;
        metadata_pool_indices
            .try_reserve_exact(pool.leases.len())
            .map_err(|_| Ext4Error::new(ErrCode::ENOMEM))?;
        data_allocations
            .try_reserve_exact(reservations.len())
            .map_err(|_| Ext4Error::new(ErrCode::ENOMEM))?;

        let staged = (|| -> Result<()> {
            // Query the durable tree before staging an append that may replace the
            // inline root with transaction-private external nodes.  The tail write
            // is beyond durable EOF, so it is safe if the transaction later aborts;
            // on success it is covered by the batch's single data flush below.
            self.write_delalloc_append_eof_tail(&inode, on_disk_eof, first_certificate.offset)?;

            for (certificate, reservation) in certificates.iter().zip(reservations.iter_mut()) {
                let start_lblock = u32::try_from(certificate.offset / BLOCK_SIZE)
                    .map_err(|_| Ext4Error::new(ErrCode::EFBIG))?;
                let extent_plan =
                    self.transaction_right_spine_append_plan(&transaction, &inode, start_lblock)?;
                let (allocation, data_consumption) = self.transaction_alloc_delalloc_range(
                    &mut transaction,
                    certificate.inode_id,
                    extent_plan.preferred_first,
                    false,
                    1,
                    &reservation.lease,
                )?;
                data_consumptions.push(data_consumption);
                let metadata_blocks = if extent_plan.can_merge(allocation.first, 1) {
                    0
                } else {
                    extent_plan.new_nodes()
                };
                let mut metadata_homes = Vec::new();
                metadata_homes
                    .try_reserve_exact(metadata_blocks)
                    .map_err(|_| Ext4Error::new(ErrCode::ENOMEM))?;
                for _ in 0..metadata_blocks {
                    let pool_index = pool
                        .leases
                        .iter()
                        .enumerate()
                        .find_map(|(index, lease)| {
                            (lease.active
                                && lease.metadata_blocks != 0
                                && !metadata_pool_indices.contains(&index))
                            .then_some(index)
                        })
                        .ok_or_else(|| Ext4Error::new(ErrCode::EINVAL))?;
                    let (metadata_allocation, consumption) = self
                        .transaction_alloc_delalloc_metadata_block(
                            &mut transaction,
                            certificate.inode_id,
                            Some(allocation.first),
                            &pool.leases[pool_index],
                        )?;
                    metadata_pool_indices.push(pool_index);
                    metadata_homes.push(metadata_allocation.first);
                    metadata_consumptions.push(consumption);
                }
                self.stage_journaled_right_spine_append(
                    &mut transaction,
                    &mut inode,
                    &extent_plan,
                    &metadata_homes,
                    allocation.first,
                    1,
                )?;
                data_allocations.push(allocation);
            }

            let mut run_start = 0usize;
            while run_start < data_allocations.len() {
                let mut run_end = run_start + 1;
                while run_end < data_allocations.len()
                    && data_allocations[run_end].first
                        == data_allocations[run_end - 1]
                            .first
                            .checked_add(1)
                            .ok_or_else(|| Ext4Error::new(ErrCode::EFBIG))?
                {
                    run_end += 1;
                }
                self.block_device.write_blocks(
                    data_allocations[run_start].first,
                    &initialized_blocks[run_start * BLOCK_SIZE..run_end * BLOCK_SIZE],
                )?;
                run_start = run_end;
            }
            if !transaction.is_batch() {
                self.block_device.flush()?;
            }

            inode.inode.set_size(last_publication.durable_eof);
            if let Some(mtime) = last_publication.mtime {
                inode.inode.set_mtime(mtime);
            }
            if let Some(ctime) = last_publication.ctime {
                inode.inode.set_ctime(ctime);
            }
            self.transaction_stage_inode_with_csum(&mut transaction, &mut inode)
        })();

        if let Err(error) = staged {
            transaction.abort();
            let cleanup = self
                .rollback_delalloc_consumption_vectors(data_consumptions, metadata_consumptions);
            if cleanup.is_err() {
                self.poison(ErrCode::EIO);
                for reservation in reservations.iter_mut() {
                    reservation.lease.deactivate();
                }
                return Err(Ext4Error::new(ErrCode::EIO));
            }
            return Err(error);
        }

        if transaction.is_batch() {
            let result = (|| {
                let mut leases = Vec::new();
                let mut debits = Vec::new();
                leases
                    .try_reserve_exact(reservations.len() + metadata_pool_indices.len())
                    .map_err(|_| Ext4Error::new(ErrCode::ENOMEM))?;
                debits
                    .try_reserve_exact(data_consumptions.len() + metadata_consumptions.len())
                    .map_err(|_| Ext4Error::new(ErrCode::ENOMEM))?;
                leases.extend(
                    reservations
                        .iter_mut()
                        .map(|reservation| &mut reservation.lease),
                );
                for (index, lease) in pool.leases.iter_mut().enumerate() {
                    if metadata_pool_indices.contains(&index) {
                        leases.push(lease);
                    }
                }
                debits.extend(data_consumptions.iter_mut());
                debits.extend(metadata_consumptions.iter_mut());
                self.publish_delalloc_operation(transaction, &mut leases, &mut debits)
            })();
            return match result {
                Ok(sequence) => {
                    for index in metadata_pool_indices.into_iter().rev() {
                        drop(pool.leases.swap_remove(index));
                    }
                    Ok(Some(sequence))
                }
                Err(error) => {
                    if self
                        .rollback_delalloc_consumption_vectors(
                            data_consumptions,
                            metadata_consumptions,
                        )
                        .is_err()
                    {
                        self.poison(ErrCode::EIO);
                        for reservation in reservations.iter_mut() {
                            reservation.lease.deactivate();
                        }
                        return Err(Ext4Error::new(ErrCode::EIO));
                    }
                    Err(error)
                }
            };
        }

        match transaction.commit(self.block_device.as_ref(), self) {
            Ok(()) => {
                let mut failure = None;
                for (reservation, consumption) in
                    reservations.iter_mut().zip(data_consumptions.iter_mut())
                {
                    if let Err(error) = self.finalize_delalloc_append_block_with_pool(
                        &mut reservation.lease,
                        consumption,
                        None,
                    ) {
                        failure.get_or_insert(error);
                    }
                }
                for (pool_index, consumption) in metadata_pool_indices
                    .iter()
                    .copied()
                    .zip(metadata_consumptions.drain(..))
                {
                    if let Err(error) =
                        self.commit_delalloc_allocation(consumption, &mut pool.leases[pool_index])
                    {
                        failure.get_or_insert(error);
                    }
                }
                for index in metadata_pool_indices.into_iter().rev() {
                    if index < pool.leases.len() && !pool.leases[index].active {
                        drop(pool.leases.swap_remove(index));
                    }
                }
                if let Some(error) = failure {
                    self.poison(ErrCode::EIO);
                    return Err(error);
                }
                Ok(None)
            }
            Err(error)
                if !error.poisoned
                    && error.failure == super::journal_transaction::CommitFailure::BeforeCommit =>
            {
                let cleanup = self.rollback_delalloc_consumption_vectors(
                    data_consumptions,
                    metadata_consumptions,
                );
                if cleanup.is_err() {
                    self.poison(ErrCode::EIO);
                    for reservation in reservations.iter_mut() {
                        reservation.lease.deactivate();
                    }
                    return Err(Ext4Error::new(ErrCode::EIO));
                }
                Err(error.error)
            }
            Err(error) => {
                self.poison(ErrCode::EIO);
                for reservation in reservations.iter_mut() {
                    reservation.lease.deactivate();
                }
                for consumption in data_consumptions.iter_mut() {
                    consumption.resolve();
                }
                for consumption in metadata_consumptions.iter_mut() {
                    consumption.resolve();
                }
                Err(error.error)
            }
        }
    }

    pub fn submit_delalloc_append_batch_authorized_with_pool(
        &self,
        authority: &DelallocAppendMapperAuthority,
        reservations: &mut [&mut DelallocAppendBlockReservation],
        publications: &[DelallocAppendBlockPublication<'_>],
        pool: &mut DelallocExtentNodePool,
    ) -> DelallocAppendBlockSubmitOutcome {
        if let Err(error) = self.validate_delalloc_append_mapper_authority(authority) {
            let mount_generation = self.delalloc_mount_generation();
            if authority.mount_generation == mount_generation
                && reservations
                    .iter()
                    .all(|reservation| reservation.lease.belongs_to_mount(mount_generation))
            {
                self.poison(ErrCode::EIO);
                for reservation in reservations.iter_mut() {
                    reservation.lease.deactivate();
                }
                return if error.is_journal_abort() {
                    DelallocAppendBlockSubmitOutcome::JournalAborted
                } else {
                    DelallocAppendBlockSubmitOutcome::Terminal(error.code())
                };
            }
            return DelallocAppendBlockSubmitOutcome::RetryableNotPublished(error.code());
        }
        let mount_generation = self.delalloc_mount_generation();
        if reservations
            .iter()
            .any(|reservation| !reservation.lease.belongs_to_mount(mount_generation))
        {
            return DelallocAppendBlockSubmitOutcome::RetryableNotPublished(ErrCode::EINVAL);
        }
        let outcome = self.submit_delalloc_append_batch_inner(reservations, publications, pool);
        let result = match outcome {
            Ok(None) => DelallocAppendBlockSubmitOutcome::Completed,
            Ok(Some(sequence)) => DelallocAppendBlockSubmitOutcome::Published(sequence),
            Err(error)
                if reservations
                    .iter()
                    .any(|reservation| !reservation.lease.active)
                    || error.is_journal_abort()
                    || self.poisoned.lock().is_some() =>
            {
                for reservation in reservations.iter_mut() {
                    if reservation.lease.active {
                        reservation.lease.deactivate();
                    }
                }
                if error.is_journal_abort() {
                    DelallocAppendBlockSubmitOutcome::JournalAborted
                } else {
                    DelallocAppendBlockSubmitOutcome::Terminal(error.code())
                }
            }
            Err(error) if is_delalloc_contract_error(error.code()) => {
                self.poison(ErrCode::EIO);
                for reservation in reservations.iter_mut() {
                    reservation.lease.deactivate();
                }
                DelallocAppendBlockSubmitOutcome::Terminal(ErrCode::EIO)
            }
            Err(error) => DelallocAppendBlockSubmitOutcome::RetryableNotPublished(error.code()),
        };
        if !matches!(
            result,
            DelallocAppendBlockSubmitOutcome::RetryableNotPublished(_)
        ) {
            for reservation in reservations.iter_mut() {
                reservation.pool_checkpoint = None;
            }
        }
        result
    }

    /// Submit a production reservation through its issuing mount authority.
    pub fn submit_delalloc_append_block_authorized(
        &self,
        authority: &DelallocAppendMapperAuthority,
        reservation: &mut DelallocAppendBlockReservation,
        payload: &[u8],
        durable_eof: u64,
        mtime: Option<InodeTime>,
    ) -> DelallocAppendBlockSubmitOutcome {
        self.submit_delalloc_append_block_authorized_with_times(
            authority,
            reservation,
            payload,
            durable_eof,
            mtime,
            None,
        )
    }

    /// Production variant which atomically publishes both Linux write
    /// timestamps with the durable EOF.
    pub fn submit_delalloc_append_block_authorized_with_times(
        &self,
        authority: &DelallocAppendMapperAuthority,
        reservation: &mut DelallocAppendBlockReservation,
        payload: &[u8],
        durable_eof: u64,
        mtime: Option<InodeTime>,
        ctime: Option<InodeTime>,
    ) -> DelallocAppendBlockSubmitOutcome {
        self.submit_delalloc_append_block_authorized_with_pool(
            authority,
            reservation,
            DelallocAppendBlockPublication {
                payload,
                durable_eof,
                mtime,
                ctime,
            },
            None,
        )
    }

    pub fn submit_delalloc_append_block_authorized_with_pool(
        &self,
        authority: &DelallocAppendMapperAuthority,
        reservation: &mut DelallocAppendBlockReservation,
        publication: DelallocAppendBlockPublication<'_>,
        pool: Option<&mut DelallocExtentNodePool>,
    ) -> DelallocAppendBlockSubmitOutcome {
        // Accepted publication consumed this capability even if its later
        // disk commit failed. Authority rejection must not relabel that
        // terminal ownership as a retryable, unpublished operation.
        if !reservation.lease.active {
            return DelallocAppendBlockSubmitOutcome::Terminal(ErrCode::EINVAL);
        }
        if let Err(error) = self.validate_delalloc_append_mapper_authority(authority) {
            // A capability issued by this exact mount must not remain live
            // when validation fails only because another writer has already
            // fail-stopped the mount.  The VFS token may now be destroyed, so
            // consume its ownership without restoring poisoned ledger
            // capacity.  A foreign authority is intentionally left alone.
            if authority.mount_generation == self.delalloc_mount_generation()
                && reservation
                    .lease
                    .belongs_to_mount(self.delalloc_mount_generation())
                && reservation.lease.active
            {
                self.poison(ErrCode::EIO);
                if self
                    .terminalize_delalloc_append_block_authorized_after_fail_stop(
                        authority,
                        reservation,
                    )
                    .is_ok()
                {
                    return DelallocAppendBlockSubmitOutcome::Terminal(error.code());
                }
            }
            return DelallocAppendBlockSubmitOutcome::RetryableNotPublished(error.code());
        }
        self.submit_delalloc_append_block_capability_inner(
            reservation,
            publication,
            pool,
            false,
            true,
        )
    }

    #[cfg(any(test, feature = "test-api"))]
    pub fn submit_delalloc_append_block_capability(
        &self,
        reservation: &mut DelallocAppendBlockReservation,
        payload: &[u8],
        durable_eof: u64,
        mtime: Option<InodeTime>,
    ) -> DelallocAppendBlockSubmitOutcome {
        let payload = reservation
            .lease
            .append_block_certificate()
            .and_then(|certificate| {
                durable_eof
                    .checked_sub(certificate.offset as u64)
                    .and_then(|len| usize::try_from(len).ok())
            })
            .filter(|visible| *visible <= payload.len() && payload.len() == BLOCK_SIZE)
            .map_or(payload, |visible| &payload[..visible]);
        self.submit_delalloc_append_block_capability_inner(
            reservation,
            DelallocAppendBlockPublication {
                payload,
                durable_eof,
                mtime,
                ctime: None,
            },
            None,
            false,
            false,
        )
    }

    /// Release one unmaterialised append capability.  A successful release
    /// consumes exactly the opaque lease it contains; callers cannot release
    /// a different generic reservation by mistake.  Once the mapper has
    /// entered a journal publication attempt this operation is intentionally
    /// rejected by the underlying ledger/lease state.
    fn release_delalloc_append_block_capability_inner(
        &self,
        reservation: &mut DelallocAppendBlockReservation,
    ) -> Result<()> {
        if reservation.pool_checkpoint.is_some() {
            return Err(Ext4Error::new(ErrCode::EINVAL));
        }
        self.release_delalloc_lease_batch(&mut [&mut reservation.lease])
    }

    /// Cancel the newest projected admission before its PageCache dirty
    /// transition is published.  The data lease, pool capacity delta and
    /// right-spine frontier are one atomic lower-layer state transition; the
    /// VFS neither inspects nor reconstructs extent-tree accounting.
    pub fn cancel_projected_delalloc_append_block_authorized(
        &self,
        authority: &DelallocAppendMapperAuthority,
        reservation: &mut DelallocAppendBlockReservation,
        pool: &mut DelallocExtentNodePool,
    ) -> Result<()> {
        self.validate_delalloc_append_mapper_authority(authority)?;
        self.cancel_projected_delalloc_append_block_inner(reservation, pool)
    }

    fn cancel_projected_delalloc_append_block_inner(
        &self,
        reservation: &mut DelallocAppendBlockReservation,
        pool: &mut DelallocExtentNodePool,
    ) -> Result<()> {
        let checkpoint = reservation
            .pool_checkpoint
            .as_ref()
            .ok_or_else(|| Ext4Error::new(ErrCode::EINVAL))?;
        if pool.inode_id
            != reservation
                .lease
                .append_block_certificate()
                .ok_or_else(|| Ext4Error::new(ErrCode::EINVAL))?
                .inode_id
            || pool.projection != checkpoint.after
        {
            return Err(Ext4Error::new(ErrCode::EINVAL));
        }

        let mut selected: Vec<usize> = pool
            .leases
            .iter()
            .enumerate()
            .rev()
            .filter_map(|(index, lease)| lease.active.then_some(index))
            .take(checkpoint.added_metadata_leases)
            .collect();
        if selected.len() != checkpoint.added_metadata_leases {
            return Err(Ext4Error::new(ErrCode::EIO));
        }
        selected.sort_unstable();
        let mut leases: Vec<&mut DelallocLease> = Vec::with_capacity(selected.len() + 1);
        leases.push(&mut reservation.lease);
        let mut remaining = pool.leases.as_mut_slice();
        let mut base = 0usize;
        for index in selected.iter().copied() {
            let relative = index
                .checked_sub(base)
                .ok_or_else(|| Ext4Error::new(ErrCode::EIO))?;
            let (_, tail) = remaining.split_at_mut(relative);
            let (lease, rest) = tail
                .split_first_mut()
                .ok_or_else(|| Ext4Error::new(ErrCode::EIO))?;
            leases.push(lease);
            remaining = rest;
            base = index
                .checked_add(1)
                .ok_or_else(|| Ext4Error::new(ErrCode::EIO))?;
        }
        self.release_delalloc_lease_batch(&mut leases)?;
        drop(leases);

        for index in selected.into_iter().rev() {
            drop(pool.leases.swap_remove(index));
        }
        let checkpoint = reservation
            .pool_checkpoint
            .take()
            .ok_or_else(|| Ext4Error::new(ErrCode::EIO))?;
        pool.projection = checkpoint.before;
        Ok(())
    }

    #[cfg(test)]
    fn test_cancel_projected_delalloc_append_block(
        &self,
        reservation: &mut DelallocAppendBlockReservation,
        pool: &mut DelallocExtentNodePool,
    ) -> Result<()> {
        self.cancel_projected_delalloc_append_block_inner(reservation, pool)
    }

    pub fn release_delalloc_append_block_authorized(
        &self,
        authority: &DelallocAppendMapperAuthority,
        reservation: &mut DelallocAppendBlockReservation,
    ) -> Result<()> {
        self.validate_delalloc_append_mapper_authority(authority)?;
        self.release_delalloc_append_block_capability_inner(reservation)
    }

    #[cfg(any(test, feature = "test-api"))]
    pub fn release_delalloc_append_block_capability(
        &self,
        reservation: &mut DelallocAppendBlockReservation,
    ) -> Result<()> {
        self.release_delalloc_append_block_capability_inner(reservation)
    }

    /// Terminalise an append capability only after this mount has fail-stopped.
    /// This mirrors the generic lease operation while preserving the typed
    /// ownership boundary for the VFS token finaliser.
    fn abandon_delalloc_append_block_capability_after_fail_stop_inner(
        &self,
        reservation: &mut DelallocAppendBlockReservation,
    ) -> Result<()> {
        self.abandon_delalloc_lease_after_fail_stop(&mut reservation.lease)
    }

    pub fn abandon_delalloc_append_block_authorized_after_fail_stop(
        &self,
        authority: &DelallocAppendMapperAuthority,
        reservation: &mut DelallocAppendBlockReservation,
    ) -> Result<()> {
        if authority.mount_generation != self.delalloc_mount_generation()
            || !reservation
                .lease
                .belongs_to_mount(self.delalloc_mount_generation())
        {
            return Err(Ext4Error::new(ErrCode::EINVAL));
        }
        self.abandon_delalloc_append_block_capability_after_fail_stop_inner(reservation)
    }

    /// Destroy a capability proven to belong to this mount after fail-stop.
    /// A foreign reservation is rejected without mutation, so `Terminal`
    /// never lies about ownership.
    pub fn terminalize_delalloc_append_block_authorized_after_fail_stop(
        &self,
        authority: &DelallocAppendMapperAuthority,
        reservation: &mut DelallocAppendBlockReservation,
    ) -> Result<()> {
        if authority.mount_generation != self.delalloc_mount_generation()
            || !reservation
                .lease
                .belongs_to_mount(self.delalloc_mount_generation())
        {
            return Err(Ext4Error::new(ErrCode::EINVAL));
        }
        self.poison(ErrCode::EIO);
        if reservation.lease.active {
            reservation.lease.deactivate();
        }
        Ok(())
    }

    #[cfg(any(test, feature = "test-api"))]
    pub fn abandon_delalloc_append_block_capability_after_fail_stop(
        &self,
        reservation: &mut DelallocAppendBlockReservation,
    ) -> Result<()> {
        self.abandon_delalloc_append_block_capability_after_fail_stop_inner(reservation)
    }

    /// Shared outcome classifier for the typed capability and the host-only
    /// raw compatibility facade.  Keeping the classifier in one place avoids
    /// a divergent retry/terminal decision at the production boundary.
    fn submit_delalloc_append_block_with_lease(
        &self,
        id: InodeId,
        request: DelallocAppendBlockWriteback<'_>,
        lease: &mut DelallocLease,
        pool: Option<&mut DelallocExtentNodePool>,
        policy: DelallocAppendSubmitPolicy,
    ) -> DelallocAppendBlockSubmitOutcome {
        let DelallocAppendSubmitPolicy {
            strict_aligned,
            journal_credits_bound,
            terminal_on_contract_error,
        } = policy;
        // Preserve the linear outcome contract before inspecting provenance:
        // a terminal lease can never be reported as retryable, even when a
        // caller incorrectly presents it to a foreign mount.
        if !lease.active {
            return DelallocAppendBlockSubmitOutcome::Terminal(ErrCode::EINVAL);
        }
        // Validate provenance before `ensure_mutable()`: a poisoned foreign
        // filesystem must never terminalise a live capability owned by the
        // lease's source mount. The source owner can still explicitly release
        // or abandon it according to its own lifecycle.
        if !lease.belongs_to_mount(self.delalloc_mount_generation()) {
            return DelallocAppendBlockSubmitOutcome::RetryableNotPublished(ErrCode::EINVAL);
        }
        match self.submit_delalloc_append_block_inner(
            id,
            request,
            lease,
            pool,
            strict_aligned,
            journal_credits_bound,
        ) {
            Ok(None) => DelallocAppendBlockSubmitOutcome::Completed,
            Ok(Some(sequence)) => DelallocAppendBlockSubmitOutcome::Published(sequence),
            // The mapper can terminalise a lease itself after a commit
            // failure. Re-check after the call as well as before it so that
            // path never falls through to the pre-existing-fail-stop
            // abandonment branch.
            Err(error) if !lease.active => DelallocAppendBlockSubmitOutcome::Terminal(error.code()),
            // `ensure_mutable()` can reject this request because a different
            // writer already fail-stopped the mount. Returning that active
            // lease as retryable would make a future queue/token own a
            // capability which can no longer be released through the normal
            // mutable path. Terminalise it without restoring ledger capacity:
            // this mount must never allocate again, and recovery owns any
            // reserved state after remount.
            Err(error) if self.poisoned.lock().is_some() => {
                lease.deactivate();
                DelallocAppendBlockSubmitOutcome::Terminal(error.code())
            }
            // Production admission proves that its private journal-credit
            // bound fits before Dirty publication. Reaching E2BIG here is an
            // internal contract violation, never transient contention.
            Err(error)
                if terminal_on_contract_error && is_delalloc_contract_error(error.code()) =>
            {
                self.poison(ErrCode::EIO);
                lease.deactivate();
                DelallocAppendBlockSubmitOutcome::Terminal(ErrCode::EIO)
            }
            Err(error) if strict_aligned && is_delalloc_contract_error(error.code()) => {
                self.poison(ErrCode::EIO);
                lease.deactivate();
                DelallocAppendBlockSubmitOutcome::Terminal(ErrCode::EIO)
            }
            Err(error) if !strict_aligned && is_delalloc_contract_error(error.code()) => {
                // Host/test compatibility callers retain the old explicit
                // release contract. Production callers take the terminal
                // branch above for deterministic contract failures.
                DelallocAppendBlockSubmitOutcome::RetryableNotPublished(ErrCode::EAGAIN)
            }
            Err(error) => DelallocAppendBlockSubmitOutcome::RetryableNotPublished(error.code()),
        }
    }

    /// Host-recovery compatibility facade.  The typed test facade above
    /// fixes the inode and offset at reservation time; neither entry is a
    /// normal DragonOS VFS writeback API before the future token bridge exists.
    #[cfg(any(test, feature = "test-api"))]
    pub fn submit_delalloc_append_block(
        &self,
        id: InodeId,
        request: DelallocAppendBlockWriteback<'_>,
        lease: &mut DelallocLease,
    ) -> DelallocAppendBlockSubmitOutcome {
        let visible = request
            .durable_eof
            .checked_sub(request.offset as u64)
            .and_then(|len| usize::try_from(len).ok());
        let payload = visible
            .filter(|visible| {
                *visible <= request.payload.len() && request.payload.len() == BLOCK_SIZE
            })
            .map_or(request.payload, |visible| &request.payload[..visible]);
        let request = DelallocAppendBlockWriteback { payload, ..request };
        self.submit_delalloc_append_block_with_lease(
            id,
            request,
            lease,
            None,
            DelallocAppendSubmitPolicy {
                strict_aligned: false,
                journal_credits_bound: None,
                terminal_on_contract_error: false,
            },
        )
    }

    /// Host-recovery compatibility wrapper for the pre-contract probe API.
    /// Test callers which need publication-aware classification use the typed
    /// capability facade; this wrapper preserves the historical `Result` API.
    #[cfg(any(test, feature = "test-api"))]
    pub fn writeback_delalloc_append_block(
        &self,
        id: InodeId,
        request: DelallocAppendBlockWriteback<'_>,
        lease: &mut DelallocLease,
    ) -> Result<()> {
        if self.batch_progress().is_some() {
            // This legacy host-only Result API cannot convey accepted but
            // incomplete ownership. Batched tests use the typed outcome API.
            return Err(Ext4Error::new(ErrCode::ENOTSUP));
        }
        match self.submit_delalloc_append_block(id, request, lease) {
            DelallocAppendBlockSubmitOutcome::Completed => Ok(()),
            DelallocAppendBlockSubmitOutcome::Published(_) => {
                unreachable!("synchronous host facade")
            }
            DelallocAppendBlockSubmitOutcome::RetryableNotPublished(error)
            | DelallocAppendBlockSubmitOutcome::Terminal(error) => Err(Ext4Error::new(error)),
            DelallocAppendBlockSubmitOutcome::JournalAborted => {
                Err(Ext4Error::journal_aborted(ErrCode::EIO))
            }
        }
    }

    /// Build the deliberately narrow first delayed-allocation map shape.
    ///
    /// Aggregate reservation alone cannot promise an arbitrary contiguous
    /// range on a fragmented filesystem.  The first production mapper
    /// primitive therefore accepts exactly one filesystem block and refuses
    /// every tree split: after a successful reservation, searching all block
    /// groups is sufficient to find one data block, while no additional
    /// metadata allocation can fail after the foreground write succeeded.
    #[cfg_attr(not(feature = "test-api"), allow(dead_code))]
    fn delalloc_single_block_append_plan(
        &self,
        inode: &InodeRef,
        offset: usize,
    ) -> Result<TransactionalRangePlan> {
        if !offset.is_multiple_of(BLOCK_SIZE) || inode.inode.size() != offset as u64 {
            return Err(Ext4Error::new(ErrCode::EINVAL));
        }
        let start_lblock =
            u32::try_from(offset / BLOCK_SIZE).map_err(|_| Ext4Error::new(ErrCode::EFBIG))?;
        let shape = self
            .direct_append_shape(inode, start_lblock, 1)?
            .ok_or_else(|| Ext4Error::new(ErrCode::ENOTSUP))?;
        // The test primitive has no metadata reservation or VFS certificate
        // for an extent-tree split. A full leaf that can accept the append
        // only by physically merging also needs an exact adjacent block,
        // which an aggregate data reservation cannot promise. Reject all of
        // those shapes before consuming the lease.
        if shape.requires_merge || shape.requires_root_split || shape.requires_leaf_split {
            return Err(Ext4Error::new(ErrCode::ENOTSUP));
        }
        Ok(TransactionalRangePlan {
            start_lblock,
            count: 1,
            preferred_first: shape.preferred_first,
            // A non-adjacent physical block may form a new in-inode/leaf
            // extent without allocating metadata. Requiring adjacency here
            // would turn a valid aggregate reservation into late ENOSPC.
            requires_merge: false,
            requires_root_split: false,
            requires_leaf_split: false,
            leaf_home: shape.leaf_home,
        })
    }

    #[cfg_attr(not(feature = "test-api"), allow(dead_code))]
    fn abort_delalloc_mapping_transaction(
        &self,
        transaction: super::journal_transaction::Transaction<'_>,
        consumption: super::alloc::DelallocConsumption,
    ) -> Result<()> {
        transaction.abort();
        self.rollback_delalloc_allocation(consumption)
    }

    /// The host-only raw mapper leaves a linked tail between map and payload
    /// completion.  Its generic publishers must not publish an unrelated
    /// size or overwrite that payload.  This scan is deliberately absent
    /// from normal builds: production has no raw receipt and must eventually
    /// use the VFS queue/lifecycle/drain protocol, not add an orphan-chain
    /// walk to every ordinary write while a zero-link orphan is pending.
    #[cfg(any(test, feature = "test-api"))]
    fn reject_external_linked_tail_mutation(&self, inode: &InodeRef) -> Result<()> {
        if self.legacy_orphan_membership(inode)? == LegacyOrphanMembership::LinkedTail {
            return Err(Ext4Error::new(ErrCode::EAGAIN));
        }
        Ok(())
    }

    #[cfg(not(any(test, feature = "test-api")))]
    #[inline]
    fn reject_external_linked_tail_mutation(&self, _inode: &InodeRef) -> Result<()> {
        Ok(())
    }

    #[cfg(any(test, feature = "test-api"))]
    fn fail_mapped_delalloc_writeback<T>(
        &self,
        receipt: &mut DelallocMappedWriteback,
        error: Ext4Error,
    ) -> Result<T> {
        // A transaction-owner collision is the only retryable outcome after
        // the data block exists. The future PageCache token converts it to a
        // progress ticket while retaining this exact receipt. Any other
        // failure is either corruption or an unpublishable metadata state;
        // leaving a live receipt for a generic error path would make Drop
        // fail-stop without a recovery owner, so poison the mount and hand
        // the tail to orphan recovery instead.
        if error.code() == ErrCode::EAGAIN {
            return Err(error);
        }
        receipt.deactivate();
        self.poison(ErrCode::EIO);
        Err(error)
    }

    /// Materialise one previously reserved, full-block append for the host
    /// recovery harness.
    ///
    /// This deliberately is not a production mapper API. It proves the
    /// ledger -> bitmap -> zero -> linked-orphan -> extent publication
    /// boundary while the VFS token, queue claim, lifecycle lease and
    /// truncate drain are still being implemented. The normal write path
    /// cannot name either this method or its receipt.
    ///
    /// On success the returned receipt owns the mapped-but-not-yet-visible
    /// tail. Call [`Self::test_writeback_delalloc_mapped_block`] with the
    /// exact block payload to submit data, persist EOF and remove the linked
    /// orphan.
    /// If mapping publication is uncertain the filesystem is poisoned and the
    /// lease is finalised rather than being returned to free space.
    #[cfg(any(test, feature = "test-api"))]
    pub fn test_map_delalloc_reserved_block_append(
        &self,
        id: InodeId,
        offset: usize,
        lease: &mut DelallocLease,
    ) -> Result<DelallocMappedWriteback> {
        self.ensure_mutable()?;
        if !self.uses_journal() {
            return Err(Ext4Error::new(ErrCode::ENOTSUP));
        }
        if !lease.active || lease.data_blocks != 1 || lease.metadata_blocks != 0 {
            return Err(Ext4Error::new(ErrCode::EINVAL));
        }
        let end = offset
            .checked_add(BLOCK_SIZE)
            .ok_or_else(|| Ext4Error::new(ErrCode::EFBIG))?;
        let end = u64::try_from(end).map_err(|_| Ext4Error::new(ErrCode::EFBIG))?;

        let _metadata_guard = self.lock_transactional_metadata_mutation()?;
        let _mutation_guard = self.inode_mutation_locks[self.inode_mutation_lock_index(id)].lock();
        let mut inode = self.read_inode(id)?;
        if !inode.inode.is_file() || !inode.inode.uses_extents() {
            return Err(Ext4Error::new(ErrCode::EINVAL));
        }
        // A linked tail is an already published mapper receipt, not an
        // unsupported extent shape.  Report the queue-head dependency before
        // inspecting append geometry so a future PageCache backend can defer
        // without allocating or misclassifying the follower as a permanent
        // compatibility fallback.
        match self.legacy_orphan_membership(&inode)? {
            LegacyOrphanMembership::Absent => {}
            LegacyOrphanMembership::LinkedTail => return Err(Ext4Error::new(ErrCode::EAGAIN)),
            LegacyOrphanMembership::ZeroLink => return Err(Ext4Error::new(ErrCode::EIO)),
        }
        // Before the production orphan-role index exists, the recovery
        // primitive permits exactly one active orphan entry per mount. This
        // keeps its linear membership walk out of a fake multi-token hot
        // path and makes the missing production index explicit.
        if self.read_super_block_cached().last_orphan() != 0 {
            return Err(Ext4Error::new(ErrCode::EAGAIN));
        }
        let plan = self.delalloc_single_block_append_plan(&inode, offset)?;
        // All allocation which can fail independently of the transaction is
        // complete before a lease debit exists. In particular, ENOMEM here
        // must not leave a staged bitmap image or unresolved consumption.
        let mut zeros = Vec::new();
        zeros
            .try_reserve_exact(BLOCK_SIZE)
            .map_err(|_| Ext4Error::new(ErrCode::ENOMEM))?;
        zeros.resize(BLOCK_SIZE, 0);
        let credits = if plan.leaf_home.is_some() { 5 } else { 4 };
        let mut transaction = self.transaction_start(credits)?;
        let (allocation, consumption) = match self.transaction_alloc_delalloc_range(
            &mut transaction,
            id,
            plan.preferred_first,
            plan.requires_merge,
            plan.count,
            lease,
        ) {
            Ok(result) => result,
            Err(error) => {
                transaction.abort();
                return Err(error);
            }
        };

        if let Err(error) = self.initialize_allocated_range(allocation.first, 1, &zeros) {
            self.abort_delalloc_mapping_transaction(transaction, consumption)
                .expect("delalloc allocation rollback after zero failure");
            return Err(error);
        }

        let mut sb = match self.transaction_read_super_block(&transaction) {
            Ok(sb) => sb,
            Err(error) => {
                self.abort_delalloc_mapping_transaction(transaction, consumption)
                    .expect("delalloc allocation rollback after superblock read failure");
                return Err(error);
            }
        };
        let enrolled =
            match self.transaction_ensure_linked_tail_orphan(&mut transaction, &mut inode, &mut sb)
            {
                Ok(enrolled) => enrolled,
                Err(error) => {
                    self.abort_delalloc_mapping_transaction(transaction, consumption)
                        .expect("delalloc allocation rollback after orphan enrollment failure");
                    return Err(error);
                }
            };
        // A live linked tail belongs to an earlier mapped receipt. Allowing a
        // second raw mapper call would make one orphan removal incorrectly
        // cover multiple uncommitted tails. The future queue may defer on its
        // head, but this primitive must not silently merge those lifetimes.
        if !enrolled {
            self.abort_delalloc_mapping_transaction(transaction, consumption)
                .expect("delalloc allocation rollback after duplicate tail enrollment");
            return Err(Ext4Error::new(ErrCode::EAGAIN));
        }
        if let Err(error) = self.stage_journaled_append_extent(
            &mut transaction,
            &mut inode,
            super::extent::JournaledAppendExtent {
                leaf_home: plan.leaf_home,
                root_split_leaf_home: None,
                leaf_split_new_home: None,
                start_lblock: plan.start_lblock,
                start_pblock: allocation.first,
                count: 1,
                unwritten: false,
            },
        ) {
            self.abort_delalloc_mapping_transaction(transaction, consumption)
                .expect("delalloc allocation rollback after extent staging failure");
            return Err(error);
        }
        if let Err(error) = self.transaction_stage_inode_with_csum(&mut transaction, &mut inode) {
            self.abort_delalloc_mapping_transaction(transaction, consumption)
                .expect("delalloc allocation rollback after inode staging failure");
            return Err(error);
        }

        match transaction.commit(self.block_device.as_ref(), self) {
            Ok(()) => {
                self.commit_delalloc_allocation(consumption, lease)
                    .expect("published delayed mapping must finalise its exact lease");
                Ok(DelallocMappedWriteback {
                    mount_generation: self.delalloc_mount_generation(),
                    inode_id: id,
                    inode_generation: inode.inode.generation(),
                    offset,
                    end,
                    active: true,
                    _not_send: core::marker::PhantomData,
                })
            }
            Err(error) => {
                if error.failure == super::journal_transaction::CommitFailure::BeforeCommit {
                    // No commit record exists. Restore the debit and drop the
                    // whole claim while still in the transactional exclusion
                    // domain. If another fail-stop wins the ledger race, do
                    // not restore capacity: terminalise the active lease.
                    self.rollback_delalloc_allocation(consumption)
                        .expect("unpublished delayed mapping must roll back its debit");
                    if self
                        .release_delalloc_lease_after_transaction_abort(lease)
                        .is_err()
                    {
                        self.poison(ErrCode::EIO);
                        self.abandon_delalloc_lease_after_fail_stop(lease)
                            .expect("poisoned unpublished delayed mapping must abandon its lease");
                    }
                } else {
                    // The log may be replayed. Preserve the debit/bitmap
                    // ownership and let linked-orphan recovery clean the tail
                    // after remount; reuse on this poisoned mount is unsafe.
                    self.commit_delalloc_allocation(consumption, lease)
                        .expect("uncertain delayed mapping must finalise its exact lease");
                }
                self.poison(ErrCode::EIO);
                Err(error.error)
            }
        }
    }

    /// Submit the exact payload for a mapped delayed block, then make its EOF
    /// durable and remove the linked truncate orphan in one journal
    /// transaction.  A payload I/O failure leaves the receipt active for a
    /// future retry; a metadata publication failure poisons the mount and
    /// deactivates the receipt because recovery owns the remaining tail.
    #[cfg(any(test, feature = "test-api"))]
    pub fn test_writeback_delalloc_mapped_block(
        &self,
        receipt: &mut DelallocMappedWriteback,
        data: &[u8],
        mtime: Option<InodeTime>,
    ) -> Result<()> {
        if !receipt.active || data.len() != BLOCK_SIZE {
            return Err(Ext4Error::new(ErrCode::EINVAL));
        }
        if self.delalloc_mount_generation() != receipt.mount_generation {
            // Do not poison an unrelated mount or consume a receipt which
            // still belongs to its source filesystem.
            return Err(Ext4Error::new(ErrCode::EINVAL));
        }
        if let Err(error) = self.ensure_mutable() {
            // A matching mount is already fail-stopped.  The reservation is
            // intentionally not released, but this in-memory capability must
            // become terminal so teardown cannot turn a prior I/O error into
            // a Drop assertion.
            receipt.deactivate();
            return Err(error);
        }
        match self.write_delalloc_mapped_data(receipt, data) {
            Ok(()) => {}
            Err(DelallocMappedDataFailure::Retryable(error)) => return Err(error),
            Err(DelallocMappedDataFailure::Fatal(error)) => {
                return self.fail_mapped_delalloc_writeback(receipt, error)
            }
        }

        let _metadata_guard = self.lock_transactional_metadata_mutation()?;
        let _mutation_guard =
            self.inode_mutation_locks[self.inode_mutation_lock_index(receipt.inode_id)].lock();
        let mut inode = match self.read_inode(receipt.inode_id) {
            Ok(inode) => inode,
            Err(error) => return self.fail_mapped_delalloc_writeback(receipt, error),
        };
        let membership = match self.legacy_orphan_membership(&inode) {
            Ok(membership) => membership,
            Err(error) => return self.fail_mapped_delalloc_writeback(receipt, error),
        };
        if !inode.inode.is_file()
            || inode.inode.generation() != receipt.inode_generation
            || inode.inode.size() != receipt.offset as u64
            || membership != LegacyOrphanMembership::LinkedTail
        {
            return self.fail_mapped_delalloc_writeback(receipt, Ext4Error::new(ErrCode::EIO));
        }
        if let Some(required) = inode.inode.required_time_extension(None, mtime, None, None) {
            if let Err(error) = self.expand_time_xattrs_locked(&mut inode, required, None) {
                return self.fail_mapped_delalloc_writeback(receipt, error);
            }
        }
        inode.inode.set_size(receipt.end);
        if let Some(mtime) = mtime {
            inode.inode.set_mtime(mtime);
        }
        // A non-head member may require a predecessor inode-table image;
        // head and inode images are deduplicated by Transaction, so three
        // credits bound both forms without relying on test ordering.
        let mut transaction = match self.transaction_start(3) {
            Ok(transaction) => transaction,
            Err(error) => return self.fail_mapped_delalloc_writeback(receipt, error),
        };
        let mut sb = match self.transaction_read_super_block(&transaction) {
            Ok(sb) => sb,
            Err(error) => {
                transaction.abort();
                return self.fail_mapped_delalloc_writeback(receipt, error);
            }
        };
        if let Err(error) = self.transaction_orphan_del(&mut transaction, &inode, &mut sb) {
            transaction.abort();
            return self.fail_mapped_delalloc_writeback(receipt, error);
        }
        if let Err(error) = self.transaction_stage_inode_with_csum(&mut transaction, &mut inode) {
            transaction.abort();
            return self.fail_mapped_delalloc_writeback(receipt, error);
        }
        match transaction.commit(self.block_device.as_ref(), self) {
            Ok(()) => {
                receipt.deactivate();
                Ok(())
            }
            Err(error) => {
                // Size/orphan publication is now uncertain or the journal
                // core rejected a commit.  In either case this mount cannot
                // safely reuse the receipt; recovery will decide from the
                // durable log and orphan list on the next mount.
                receipt.deactivate();
                self.poison(ErrCode::EIO);
                Err(error.error)
            }
        }
    }

    /// Terminalise a test receipt only after its owning mount has already
    /// fail-stopped.  This does not remove the on-disk linked tail or make the
    /// filesystem writable again; recovery remains the owner of that state.
    #[cfg(any(test, feature = "test-api"))]
    pub fn test_abandon_mapped_delalloc_after_fail_stop(
        &self,
        receipt: &mut DelallocMappedWriteback,
    ) -> Result<()> {
        if !receipt.active
            || self.delalloc_mount_generation() != receipt.mount_generation
            || self.poisoned.lock().is_none()
        {
            return Err(Ext4Error::new(ErrCode::EINVAL));
        }
        receipt.deactivate();
        Ok(())
    }

    fn initialize_allocated_range(
        &self,
        first: PBlockId,
        count: usize,
        zeros: &[u8],
    ) -> Result<()> {
        let mut done = 0usize;
        while done < count {
            let blocks = min(DIRECT_RANGE_ZERO_CHUNK_BLOCKS, count - done);
            let pblock = first
                .checked_add(done as PBlockId)
                .ok_or_else(|| Ext4Error::new(ErrCode::EFBIG))?;
            self.block_device
                .write_blocks(pblock, &zeros[..blocks * BLOCK_SIZE])?;
            self.prepare_stats.record_zero_io();
            done += blocks;
        }
        self.block_device.flush()
    }

    fn transactional_range_plan(
        &self,
        inode: &InodeRef,
        offset: usize,
        len: usize,
    ) -> Result<Option<TransactionalRangePlan>> {
        if len == 0 {
            return Ok(None);
        }
        let end = offset
            .checked_add(len)
            .ok_or_else(|| Ext4Error::new(ErrCode::EFBIG))?;
        let mut start_lblock =
            u32::try_from(offset / BLOCK_SIZE).map_err(|_| Ext4Error::new(ErrCode::EFBIG))?;
        let end_lblock =
            u32::try_from((end - 1) / BLOCK_SIZE).map_err(|_| Ext4Error::new(ErrCode::EFBIG))?;
        let original_count = end_lblock
            .checked_sub(start_lblock)
            .and_then(|blocks| blocks.checked_add(1))
            .ok_or_else(|| Ext4Error::new(ErrCode::EFBIG))?;
        if start_lblock.checked_add(original_count).is_none()
            || (original_count as usize) > DIRECT_RANGE_MAX_BLOCKS
        {
            return Ok(None);
        }

        // Sequential userspace writes need not be block aligned.  A 64 KiB
        // circular buffer commonly starts the next write in the final block
        // of the preceding write.  Trim that already-mapped prefix so the
        // remaining append can still use one range transaction instead of
        // falling back to one allocation transaction per 4 KiB block.
        while start_lblock <= end_lblock {
            match self.allocated_extent_at_or_after(inode, start_lblock, None)? {
                Some(extent) if extent.start_lblock() <= start_lblock => start_lblock += 1,
                _ => break,
            }
        }
        if start_lblock > end_lblock {
            return Ok(None);
        }
        let count = end_lblock - start_lblock + 1;
        if (count as usize) < DIRECT_RANGE_MIN_BLOCKS {
            return Ok(None);
        }

        let persistent_blocks = inode
            .inode
            .size()
            .checked_add(BLOCK_SIZE as u64 - 1)
            .map(|size| size / BLOCK_SIZE as u64)
            .ok_or_else(|| Ext4Error::new(ErrCode::EFBIG))?;
        if (start_lblock as u64) < persistent_blocks {
            return Ok(None);
        }
        let Some(shape) = self.direct_append_shape_with_state(inode, start_lblock, count, true)?
        else {
            return Ok(None);
        };
        Ok(Some(TransactionalRangePlan {
            start_lblock,
            count,
            preferred_first: shape.preferred_first,
            requires_merge: shape.requires_merge,
            requires_root_split: shape.requires_root_split,
            requires_leaf_split: shape.requires_leaf_split,
            leaf_home: shape.leaf_home,
        }))
    }

    fn try_prepare_transactional_range(
        &self,
        inode: &mut InodeRef,
        offset: usize,
        len: usize,
    ) -> Result<TransactionalRangePrepare> {
        if len == 0 {
            return Ok(TransactionalRangePrepare::Handled);
        }
        let Some(plan) = self.transactional_range_plan(inode, offset, len)? else {
            return Ok(TransactionalRangePrepare::Unsupported);
        };

        let zero_bytes = DIRECT_RANGE_ZERO_CHUNK_BLOCKS * BLOCK_SIZE;
        let mut zeros = Vec::new();
        if zeros.try_reserve_exact(zero_bytes).is_err() {
            return Ok(TransactionalRangePrepare::Unsupported);
        }
        zeros.resize(zero_bytes, 0);

        let journaled = self.uses_journal();
        let credits = if journaled && plan.requires_leaf_split {
            // Two allocation groups can contribute two bitmap/descriptor
            // pairs plus one superblock; the new leaf and inode root add two
            // more metadata images.  Keep one spare credit so this path never
            // silently falls back to the legacy direct leaf split.
            9
        } else if journaled && plan.requires_root_split {
            // Data and the new extent leaf can land in different groups:
            // bitmap + descriptor for each group, one shared superblock, the
            // leaf image and the inode home require at most seven images.
            // Reserve one extra slot so a conservative transaction never
            // falls back to the non-journaled extent split path.
            8
        } else if journaled && plan.leaf_home.is_some() {
            5
        } else {
            4
        };
        let mut transaction = if journaled {
            self.transaction_start(credits)?
        } else {
            self.transaction_start_direct_range(credits)?
        };
        let allocation = match self.transaction_alloc_range(
            &mut transaction,
            inode.id,
            plan.preferred_first,
            plan.requires_merge,
            plan.count,
        ) {
            Ok(allocation) => allocation,
            Err(error) if error.code() == ErrCode::ENOSPC => {
                transaction.abort();
                return Ok(TransactionalRangePrepare::Unsupported);
            }
            Err(error) => return Err(error),
        };

        let root_split_leaf_home = if plan.requires_root_split {
            match self.transaction_alloc_range(
                &mut transaction,
                inode.id,
                Some(allocation.first),
                false,
                1,
            ) {
                Ok(allocation) => Some(allocation.first),
                Err(error) if error.code() == ErrCode::ENOSPC => {
                    transaction.abort();
                    return Ok(TransactionalRangePrepare::Unsupported);
                }
                Err(error) => return Err(error),
            }
        } else {
            None
        };
        let leaf_split_new_home = if plan.requires_leaf_split {
            match self.transaction_alloc_range(
                &mut transaction,
                inode.id,
                Some(allocation.first),
                false,
                1,
            ) {
                Ok(allocation) => Some(allocation.first),
                Err(error) if error.code() == ErrCode::ENOSPC => {
                    transaction.abort();
                    return Ok(TransactionalRangePrepare::Unsupported);
                }
                Err(error) => return Err(error),
            }
        } else {
            None
        };

        self.prepare_stats.record_call();
        self.prepare_stats.record_requested(plan.count as usize);
        self.prepare_stats
            .record_missing_blocks(plan.count as usize);
        let initialized = self.initialize_allocated_range(
            allocation.first,
            plan.count as usize,
            zeros.as_slice(),
        );
        if let Err(error) = initialized {
            self.prepare_stats.record_failure();
            transaction.abort();
            if error.code() == ErrCode::ENOMEM {
                return Ok(TransactionalRangePrepare::Unsupported);
            }
            return Err(error);
        }

        let stage_result = if journaled {
            self.stage_journaled_append_extent(
                &mut transaction,
                inode,
                super::extent::JournaledAppendExtent {
                    leaf_home: plan.leaf_home,
                    root_split_leaf_home,
                    leaf_split_new_home,
                    start_lblock: plan.start_lblock,
                    start_pblock: allocation.first,
                    count: plan.count,
                    unwritten: true,
                },
            )
        } else {
            self.stage_direct_append_extent_with_state(
                inode,
                plan.start_lblock,
                allocation.first,
                plan.count,
                true,
            )
        };
        if let Err(error) = stage_result {
            self.prepare_stats.record_failure();
            transaction.abort();
            return Err(error);
        }
        let (inode_home, _) = self.inode_disk_pos(inode.id)?;
        if let Err(error) = self.transaction_stage_inode_with_csum(&mut transaction, inode) {
            self.prepare_stats.record_failure();
            transaction.abort();
            return Err(error);
        }
        self.prepare_stats.record_inode_io();
        let commit_result = if journaled {
            self.commit_metadata_operation(transaction).map(|_| ())
        } else {
            transaction.commit_direct_range(
                self.block_device.as_ref(),
                self,
                &allocation.allocation_homes,
                inode_home,
            )
        };
        if let Err(error) = commit_result {
            self.prepare_stats.record_failure();
            // Both backends classify failures relative to their publication
            // point.  A failed journal commit also poisons its private core;
            // publish the same fail-stop state through the Ext4 facade.
            if journaled || error.failure != super::journal_transaction::CommitFailure::BeforeCommit
            {
                self.poison(ErrCode::EIO);
            }
            return Err(error.error);
        }
        self.prepare_stats.record_bitmap_io();
        self.prepare_stats.record_gdt_io();
        self.prepare_stats.record_superblock_io();
        self.prepare_stats.record_inode_io();
        Ok(TransactionalRangePrepare::Handled)
    }

    fn read_extent_or_hole(
        &self,
        file: &InodeRef,
        iblock: LBlockId,
        block_offset: usize,
        buf: &mut [u8],
    ) -> Result<()> {
        match self.extent_query(file, iblock) {
            Ok(fblock) => {
                let block = self.block_device.read_block(fblock)?;
                buf.copy_from_slice(block.read_offset(block_offset, buf.len()));
            }
            Err(err) if err.code() == ErrCode::ENOENT => {
                buf.fill(0);
            }
            Err(err) => return Err(err),
        }
        Ok(())
    }

    /// Get file attributes.
    ///
    /// # Params
    ///
    /// * `id` - inode id
    ///
    /// # Return
    ///
    /// A file attribute struct.
    ///
    /// # Error
    ///
    /// `EINVAL` if the inode-table entry is physically free.
    pub fn getattr(&self, id: InodeId) -> Result<FileAttr> {
        let _view = self.lock_metadata_read_view()?;
        let (attr, _) = self.read_attr_snapshot(id)?;
        Ok(attr)
    }

    /// Read validated on-disk flags without changing the shared FileAttr ABI.
    /// Callers deciding a fixed mapping policy do this before publishing an inode.
    pub fn inode_flags(&self, id: InodeId) -> Result<u32> {
        let _view = self.lock_metadata_read_view()?;
        let inode = self.read_inode(id)?;
        if inode.inode.mode().bits() == 0 {
            return Err(Ext4Error::new(ErrCode::EINVAL));
        }
        Ok(inode.inode.flags())
    }

    /// Read only an already resident inode image. A miss must not reach the
    /// block device: openat2(RESOLVE_CACHED) can retry without that flag.
    pub fn getattr_cached(&self, id: InodeId) -> Result<Option<FileAttr>> {
        let _view = self.lock_metadata_read_view()?;
        self.inode_cache
            .lock()
            .get(id)
            .map(Self::attr_snapshot)
            .transpose()
            .map(|snapshot| snapshot.map(|(attr, _)| attr))
    }

    /// Linux ext4_file_getattr includes still-unmaterialised data reservations
    /// in stat, without changing the on-disk i_blocks or exposing metadata
    /// reservations. Publication and its exact lease debit share this view.
    pub fn getattr_for_stat(&self, id: InodeId) -> Result<FileAttr> {
        self.getattr_view(id, true)
    }

    /// Attributes for operations that do not report delayed allocation
    /// sectors. A contended Direct read may use a published inode slot.
    pub fn getattr_for_operation(&self, id: InodeId) -> Result<FileAttr> {
        self.getattr_view(id, false)
    }

    /// Read attributes for a VFS inode that supplies its own atime, mtime
    /// and ctime. Preserve the same reservation and contention semantics.
    pub fn getattr_for_vfs(&self, id: InodeId, for_stat: bool) -> Result<FileAttr<()>> {
        self.getattr_view(id, for_stat)
    }

    fn getattr_view<T: AttrTime>(&self, id: InodeId, for_stat: bool) -> Result<FileAttr<T>> {
        if for_stat || !matches!(self.metadata_mode, super::MetadataMutationMode::Direct(_)) {
            let _view = self.metadata_mutation_barrier.try_read_view()?;
            let (mut attr, generation) = self.read_attr_snapshot(id)?;
            Self::add_reserved_blocks(&mut attr, generation, &self.alloc_lock.lock())?;
            return Ok(attr);
        }
        match self.metadata_mutation_barrier.try_read_view() {
            Ok(_view) => self.read_attr_snapshot(id).map(|(attr, _)| attr),
            Err(error) if error.code() == ErrCode::EAGAIN => {
                if let Some(error) = self.metadata_mutation_rejection() {
                    return Err(error);
                }
                let (home, offset) = self.inode_disk_pos(id)?;
                let image = self
                    .metadata_cache
                    .copy_published_range::<{ size_of::<Inode>() }>(home, offset)
                    .ok_or(error)?;
                // SAFETY: this is a complete slot for the disk Inode, which
                // contains only integer fields and arrays. The copy need not
                // be aligned to Inode.
                let inode = unsafe { image.as_ptr().cast::<Inode>().read_unaligned() };
                Self::attr_snapshot_at(id, &inode).map(|(attr, _)| attr)
            }
            Err(error) => Err(error),
        }
    }

    /// Cache-only attributes for inode operations. The allocation lock and
    /// delayed allocation sector count are only needed for exact stat.
    pub fn getattr_for_operation_cached(&self, id: InodeId) -> Result<Option<FileAttr>> {
        let _view = self.metadata_mutation_barrier.try_read_view()?;
        self.try_cached_attr_snapshot(id)
            .map(|snapshot| snapshot.map(|(attr, _)| attr))
    }

    /// Cache-only precise stat. Keep the read view through reservation lookup.
    pub fn getattr_for_stat_cached(&self, id: InodeId) -> Result<Option<FileAttr>> {
        let _view = self.metadata_mutation_barrier.try_read_view()?;
        let Some((mut attr, generation)) = self.try_cached_attr_snapshot(id)? else {
            return Ok(None);
        };
        let allocation = self
            .alloc_lock
            .try_lock()
            .ok_or_else(|| Ext4Error::new(ErrCode::EAGAIN))?;
        Self::add_reserved_blocks(&mut attr, generation, &allocation)?;
        Ok(Some(attr))
    }

    // The caller holds the metadata read view. Misses never fill the cache.
    fn try_cached_attr_snapshot(&self, id: InodeId) -> Result<Option<(FileAttr, u32)>> {
        let cache = self
            .inode_cache
            .try_lock()
            .ok_or_else(|| Ext4Error::new(ErrCode::EAGAIN))?;
        cache.get(id).map(Self::attr_snapshot).transpose()
    }

    fn read_attr_snapshot<T: AttrTime>(&self, id: InodeId) -> Result<(FileAttr<T>, u32)> {
        if let Some(snapshot) = self.inode_cache.lock().get(id).map(Self::attr_snapshot) {
            return snapshot;
        }
        Self::attr_snapshot(&self.load_and_cache_inode(id)?)
    }

    // Extract owned fields before releasing the cache lock. The caller's
    // metadata view spans this snapshot and any subsequent reservation lookup.
    fn attr_snapshot<T: AttrTime>(inode: &InodeRef) -> Result<(FileAttr<T>, u32)> {
        Self::attr_snapshot_at(inode.id, &inode.inode)
    }

    fn attr_snapshot_at<T: AttrTime>(id: InodeId, inode: &Inode) -> Result<(FileAttr<T>, u32)> {
        if inode.mode().bits() == 0 {
            return Err(Ext4Error::new(ErrCode::EINVAL));
        }
        Ok((Self::file_attr_at(id, inode), inode.generation()))
    }

    fn add_reserved_blocks<T>(
        attr: &mut FileAttr<T>,
        generation: u32,
        allocation: &super::AllocationState,
    ) -> Result<()> {
        let data_blocks = allocation.inode_reserved_data_blocks(attr.ino, generation)?;
        attr.blocks = data_blocks
            .checked_mul((BLOCK_SIZE / INODE_BLOCK_SIZE) as u64)
            .and_then(|sectors| attr.blocks.checked_add(sectors))
            .ok_or_else(|| Ext4Error::new(ErrCode::ERANGE))?;
        Ok(())
    }

    fn file_attr(inode: &InodeRef) -> FileAttr {
        Self::file_attr_at(inode.id, &inode.inode)
    }

    fn file_attr_at<T: AttrTime>(id: InodeId, inode: &Inode) -> FileAttr<T> {
        let [atime, mtime, ctime] = T::read(inode);
        let ftype = inode.file_type();
        let rdev = if matches!(ftype, FileType::CharacterDev | FileType::BlockDev) {
            inode.device()
        } else {
            (0, 0)
        };

        FileAttr {
            ino: id,
            size: inode.size(),
            blocks: inode.block_count(),
            atime,
            mtime,
            ctime,
            crtime: inode.crtime(),
            ftype,
            perm: inode.perm(),
            links: inode.link_count(),
            uid: inode.uid(),
            gid: inode.gid(),
            rdev,
        }
    }

    /// Set file attributes.
    ///
    /// # Params
    ///
    /// * `id` - inode id
    /// * `attr` - attributes to set (wrapped in SetAttr struct)
    ///
    /// # Error
    ///
    /// `EINVAL` if the inode is invalid (mode == 0).
    pub fn setattr(&self, id: InodeId, attr: SetAttr) -> Result<()> {
        self.ensure_mutable()?;
        if attr.size.is_some() {
            let _metadata = self.lock_transactional_metadata_mutation()?;
            let _mutation = self.inode_mutation_locks[self.inode_mutation_lock_index(id)].lock();
            let inode = self.read_inode_uncached(id)?;
            self.reject_external_linked_tail_mutation(&inode)?;
            let mut receipt = self.begin_size_change_locked(id, inode.inode.size(), &attr)?;
            return self.finish_size_change_locked(&mut receipt, None);
        }
        let _metadata_guard = self.lock_transactional_metadata_mutation()?;
        let _mutation_guard = self.inode_mutation_locks[self.inode_mutation_lock_index(id)].lock();
        let mut inode = self.read_inode(id)?;
        if inode.inode.mode().bits() == 0 {
            return_error!(ErrCode::EINVAL, "Invalid inode {}", id);
        }
        if let Some(required) = attr.required_time_extension(&inode.inode) {
            if self.expand_time_xattrs_locked(&mut inode, required, Some(&attr))? {
                return Ok(());
            }
        }
        Self::apply_setattr_fields(&mut inode, &attr);
        let mut transaction = self.transaction_start(1)?;
        self.transaction_stage_inode_with_csum(&mut transaction, &mut inode)?;
        self.commit_metadata_operation(transaction)
            .map(|_| ())
            .map_err(|error| error.error)?;
        Ok(())
    }

    fn ensure_blocks_for_write_range_locked(
        &self,
        inode: &mut InodeRef,
        offset: usize,
        len: usize,
        allow_short: bool,
    ) -> Result<usize> {
        if len == 0 {
            return Ok(0);
        }
        self.prepare_stats.record_call();
        let mut prepared_end = offset;
        let result = (|| {
            let end = offset.checked_add(len).ok_or(format_error!(
                ErrCode::EFBIG,
                "write range overflow: offset={} len={}",
                offset,
                len
            ))?;
            let start_iblock = LBlockId::try_from(offset / BLOCK_SIZE)
                .map_err(|_| Ext4Error::new(ErrCode::EFBIG))?;
            let end_iblock = LBlockId::try_from((end - 1) / BLOCK_SIZE)
                .map_err(|_| Ext4Error::new(ErrCode::EFBIG))?;
            if end_iblock == MAX_BLOCKS {
                return Err(Ext4Error::new(ErrCode::EFBIG));
            }
            let requested_blocks = (end_iblock - start_iblock + 1) as usize;
            self.prepare_stats.record_requested(requested_blocks);
            let mut iblock = start_iblock;
            while iblock <= end_iblock {
                if self
                    .allocated_extent_at_or_after(inode, iblock, None)?
                    .is_some_and(|extent| extent.start_lblock() <= iblock)
                {
                    self.prepare_stats.record_mapped();
                    iblock += 1;
                    prepared_end = (iblock as usize * BLOCK_SIZE).min(end);
                    continue;
                }
                self.prepare_stats.record_missing();
                if self.uses_journal() {
                    let mut transaction =
                        self.transaction_start(self.range_transaction_credits(inode, false)?)?;
                    self.transaction_extent_query_or_create(&mut transaction, inode, iblock)?;
                    self.finish_range_transaction(transaction)?;
                    iblock += 1;
                } else {
                    // Limit the batch to this hole using the same direct
                    // preallocation and publication path as fallocate.
                    let batch_start = iblock as usize * BLOCK_SIZE;
                    let progress = self.direct_preallocate_range_batch_locked(
                        inode,
                        batch_start,
                        end - batch_start,
                    )?;
                    let next = progress.next_offset.div_ceil(BLOCK_SIZE) as LBlockId;
                    self.prepare_stats
                        .record_missing_blocks((next - iblock - 1) as usize);
                    iblock = next;
                }
                prepared_end = (iblock as usize * BLOCK_SIZE).min(end);
            }
            Ok(len)
        })();
        if result.is_err() {
            self.prepare_stats.record_failure();
        }
        match result {
            Err(error)
                if allow_short && prepared_end > offset && error.code() == ErrCode::ENOSPC =>
            {
                // A failed commit can stop further mutation. Only publish a
                // writable prefix after an ordinary allocation failure.
                self.ensure_mutable()?;
                Ok(prepared_end - offset)
            }
            other => other,
        }
    }

    /// Ensure extents exist for the bytes that will actually be written.
    pub fn allocate_blocks_for_write_range(
        &self,
        id: InodeId,
        offset: usize,
        len: usize,
    ) -> Result<()> {
        self.ensure_mutable()?;
        let _metadata_guard = self.lock_transactional_metadata_mutation()?;
        let _mutation_guard = self.inode_mutation_locks[self.inode_mutation_lock_index(id)].lock();
        let mut inode = self.read_inode(id)?;
        if inode.inode.mode().bits() == 0 {
            return_error!(ErrCode::EINVAL, "Invalid inode {}", id);
        }
        self.reject_external_linked_tail_mutation(&inode)?;
        self.ensure_blocks_for_write_range_locked(&mut inode, offset, len, false)
            .map(|_| ())
    }

    /// Prepare a buffered write by allocating only the written range.
    ///
    /// The caller owns the in-memory visible size used by page-cache writeback
    /// and should call `commit_inode_size()` at fsync/truncate-style sync
    /// boundaries.
    pub fn prepare_buffered_write(
        &self,
        id: InodeId,
        offset: usize,
        len: usize,
        _size: u64,
        _mtime: Option<u32>,
    ) -> Result<()> {
        self.prepare_buffered_range(id, offset, len, false)
            .map(|_| ())
    }

    /// Prepare as much of a buffered data write as space permits.
    pub fn prepare_buffered_write_prefix(
        &self,
        id: InodeId,
        offset: usize,
        len: usize,
    ) -> Result<usize> {
        self.prepare_buffered_range(id, offset, len, true)
    }

    /// Check a buffered overwrite without allocating or changing the on-disk EOF.
    /// The caller excludes mapping changes until the PageCache copy is complete.
    pub fn can_buffer_initialized_overwrite(
        &self,
        id: InodeId,
        offset: usize,
        len: usize,
    ) -> Result<bool> {
        self.ensure_mutable()?;
        if !self.supports_direct_range_stage() {
            return Ok(false);
        }
        let end = offset
            .checked_add(len)
            .ok_or_else(|| Ext4Error::new(ErrCode::EFBIG))?;
        let _metadata_guard = self.lock_direct_metadata_mutation()?;
        let _mutation_guard = self.inode_mutation_locks[self.inode_mutation_lock_index(id)].lock();
        let inode = self.read_inode(id)?;
        if inode.inode.mode().bits() == 0 {
            return Err(Ext4Error::new(ErrCode::EINVAL));
        }
        self.reject_external_linked_tail_mutation(&inode)?;
        Ok(end as u64 <= inode.inode.size()
            && self.write_range_is_allocated(&inode, offset, len, true)?)
    }

    fn prepare_buffered_range(
        &self,
        id: InodeId,
        offset: usize,
        len: usize,
        allow_short: bool,
    ) -> Result<usize> {
        self.ensure_mutable()?;
        if self.uses_journal() {
            let _metadata_guard = self.lock_transactional_metadata_mutation()?;
            let _mutation_guard =
                self.inode_mutation_locks[self.inode_mutation_lock_index(id)].lock();
            let mut inode = self.read_inode(id)?;
            if inode.inode.mode().bits() == 0 {
                return Err(Ext4Error::new(ErrCode::EINVAL));
            }
            self.reject_external_linked_tail_mutation(&inode)?;
            if matches!(
                self.try_prepare_transactional_range(&mut inode, offset, len)?,
                TransactionalRangePrepare::Handled
            ) {
                return Ok(len);
            }
            return self.ensure_blocks_for_write_range_locked(&mut inode, offset, len, allow_short);
        }
        if self.supports_direct_range_stage() {
            // Already mapped writes only need a compatible guard.
            {
                let _metadata_guard = self.lock_direct_metadata_mutation()?;
                let _mutation_guard =
                    self.inode_mutation_locks[self.inode_mutation_lock_index(id)].lock();
                let inode = self.read_inode(id)?;
                if inode.inode.mode().bits() == 0 {
                    return_error!(ErrCode::EINVAL, "Invalid inode {}", id);
                }
                self.reject_external_linked_tail_mutation(&inode)?;
                if self.write_range_is_allocated(&inode, offset, len, false)? {
                    return Ok(len);
                }
            }
            // The allocation check validated a nonempty range. Trimming a
            // mapped prefix can only reduce its logical block count.
            let last_block = (offset + len - 1) / BLOCK_SIZE;
            if last_block - offset / BLOCK_SIZE + 1 >= DIRECT_RANGE_MIN_BLOCKS {
                let _metadata_guard = self.lock_transactional_metadata_mutation()?;
                let _mutation_guard =
                    self.inode_mutation_locks[self.inode_mutation_lock_index(id)].lock();
                let mut inode = self.read_inode(id)?;
                if inode.inode.mode().bits() == 0 {
                    return_error!(ErrCode::EINVAL, "Invalid inode {}", id);
                }
                self.reject_external_linked_tail_mutation(&inode)?;
                if matches!(
                    self.try_prepare_transactional_range(&mut inode, offset, len)?,
                    TransactionalRangePrepare::Handled
                ) {
                    return Ok(len);
                }
            }
        }
        let _metadata_guard = self.lock_transactional_metadata_mutation()?;
        let _mutation_guard = self.inode_mutation_locks[self.inode_mutation_lock_index(id)].lock();
        let mut inode = self.read_inode(id)?;
        if inode.inode.mode().bits() == 0 {
            return_error!(ErrCode::EINVAL, "Invalid inode {}", id);
        }
        self.reject_external_linked_tail_mutation(&inode)?;
        self.ensure_blocks_for_write_range_locked(&mut inode, offset, len, allow_short)
    }

    /// Commit cached writeback metadata without allocating data blocks.
    ///
    /// The cached-size path is growth-only: truncate uses `setattr()` under
    /// the VFS truncate exclusion. Treating this value as a lower bound keeps
    /// an older frozen fsync from shrinking an EOF already advanced by a
    /// concurrent delayed mapper.
    pub fn commit_inode_metadata(
        &self,
        id: InodeId,
        size: Option<u64>,
        atime: Option<InodeTime>,
        mtime: Option<InodeTime>,
        ctime: Option<InodeTime>,
    ) -> Result<()> {
        self.ensure_mutable()?;
        let _metadata_guard = self.lock_transactional_metadata_mutation()?;
        let _mutation_guard = self.inode_mutation_locks[self.inode_mutation_lock_index(id)].lock();
        let mut inode = self.read_inode(id)?;
        if inode.inode.mode().bits() == 0 {
            return_error!(ErrCode::EINVAL, "Invalid inode {}", id);
        }
        if size.is_some() {
            self.reject_external_linked_tail_mutation(&inode)?;
        }
        if let Some(required) = inode
            .inode
            .required_time_extension(atime, mtime, ctime, None)
        {
            let attr = SetAttr {
                size: size.filter(|&size| size > inode.inode.size()),
                atime,
                mtime,
                ctime,
                ..Default::default()
            };
            if self.expand_time_xattrs_locked(&mut inode, required, Some(&attr))? {
                return Ok(());
            }
        }
        if let Some(size) = size {
            if size > inode.inode.size() {
                inode.inode.set_size(size);
            }
        }
        if let Some(atime) = atime {
            inode.inode.set_atime(atime);
        }
        if let Some(mtime) = mtime {
            inode.inode.set_mtime(mtime);
        }
        if let Some(ctime) = ctime {
            inode.inode.set_ctime(ctime);
        }
        let mut transaction = self.transaction_start(1)?;
        self.transaction_stage_inode_with_csum(&mut transaction, &mut inode)?;
        self.commit_metadata_operation(transaction)
            .map(|_| ())
            .map_err(|error| error.error)?;
        Ok(())
    }

    /// Commit the file size (`i_size`) and optionally `mtime` to disk,
    /// **without** allocating data blocks.
    ///
    /// Call this after successful page-cache write to finalise the new file size.
    pub fn commit_inode_size(
        &self,
        id: InodeId,
        size: u64,
        mtime: Option<InodeTime>,
    ) -> Result<()> {
        self.commit_inode_metadata(id, Some(size), None, mtime, None)
    }

    /// Create a file. This function will not check the existence of
    /// the file, call `lookup` to check beforehand.
    ///
    /// # Params
    ///
    /// * `parent` - parent directory inode id
    /// * `name` - file name
    /// * `mode` - file type and mode with which to create the new file
    /// * `flags` - open flags
    ///
    /// # Return
    ///
    /// `Ok(inode)` - Inode id of the new file
    ///
    /// # Error
    ///
    /// * `ENOTDIR` - `parent` is not a directory
    /// * `ENOSPC` - No space left on device
    pub fn create(&self, parent: InodeId, name: &str, mode: InodeMode) -> Result<InodeId> {
        self.create_with_owner(parent, name, mode, InodeOwner { uid: 0, gid: 0 })
    }

    pub fn create_with_owner(
        &self,
        parent: InodeId,
        name: &str,
        mode: InodeMode,
        owner: InodeOwner,
    ) -> Result<InodeId> {
        Ok(self
            .create_with_owner_and_attr(parent, name, mode, owner)?
            .ino)
    }

    /// Create and link a file, returning the attributes from the authoritative
    /// in-memory inode used by the namespace transaction.
    pub fn create_with_owner_and_attr(
        &self,
        parent: InodeId,
        name: &str,
        mode: InodeMode,
        owner: InodeOwner,
    ) -> Result<FileAttr> {
        self.create_initialized(parent, name, InodeCreation::new(mode, owner))
    }

    pub fn create_initialized(
        &self,
        parent: InodeId,
        name: &str,
        init: InodeCreation<'_>,
    ) -> Result<FileAttr> {
        let mode = init.mode;
        let owner = init.owner;
        self.ensure_mutable()?;
        let _metadata_guard = self.lock_transactional_metadata_mutation()?;
        let _namespace_guard = self.namespace_lock.lock();
        let _mutation_guards = self.lock_inode_mutations(&[parent]);
        let mut parent = self.read_inode(parent)?;
        // Can only create a file in a directory
        if !parent.inode.is_dir() {
            return_error!(ErrCode::ENOTDIR, "Inode {} is not a directory", parent.id);
        }
        // Create child inode and link it to parent directory
        let credits = self.namespace_transaction_credits(
            &[&parent],
            if mode.file_type() == FileType::Directory {
                20
            } else {
                4
            },
        )?;
        let mut transaction = self.transaction_start(credits + init.acl_credits())?;
        let mut child =
            self.transaction_create_inode_with_owner(&mut transaction, mode, owner.uid, owner.gid)?;
        self.transaction_init_acls(&mut transaction, &mut child, init)?;
        self.transaction_link_inode(&mut transaction, &mut parent, &mut child, name, false)?;
        self.commit_namespace_transaction(transaction)?;
        Ok(Self::file_attr(&child))
    }

    /// Allocate an unlinked regular inode for O_TMPFILE. In journal mode the
    /// inode allocation and orphan-list insertion are one durable operation.
    pub fn tmpfile_with_owner_and_attr(
        &self,
        parent: InodeId,
        mode: InodeMode,
        owner: InodeOwner,
    ) -> Result<(FileAttr, InodeReclaimHandle)> {
        self.tmpfile_initialized(parent, InodeCreation::new(mode, owner))
    }

    pub fn tmpfile_initialized(
        &self,
        parent: InodeId,
        init: InodeCreation<'_>,
    ) -> Result<(FileAttr, InodeReclaimHandle)> {
        let mode = init.mode;
        let owner = init.owner;
        self.ensure_mutable()?;
        let _metadata_guard = self.lock_transactional_metadata_mutation()?;
        let _namespace_guard = self.namespace_lock.lock();
        let _mutation_guards = self.lock_inode_mutations(&[parent]);
        let parent_ref = self.read_inode(parent)?;
        if !parent_ref.inode.is_dir() {
            return_error!(ErrCode::ENOTDIR, "Inode {} is not a directory", parent);
        }
        if parent_ref.inode.link_count() == 0 {
            // ext4_new_inode rejects creation beneath an unlinked directory;
            // unlike tmpfs, O_TMPFILE still goes through that allocator.
            return_error!(ErrCode::EPERM, "Directory {} has no links", parent);
        }
        if mode.file_type() != FileType::RegularFile {
            return_error!(ErrCode::EINVAL, "O_TMPFILE requires a regular inode");
        }
        let mut transaction = self.transaction_start(8 + init.acl_credits())?;
        let mut child =
            self.transaction_create_inode_with_owner(&mut transaction, mode, owner.uid, owner.gid)?;
        self.transaction_init_acls(&mut transaction, &mut child, init)?;
        debug_assert_eq!(child.inode.link_count(), 0);
        // Keep the orphan record even without a journal: otherwise a crash
        // after a successful O_TMPFILE open but before the last close would
        // permanently leak an inode which has no directory entry. Direct
        // mode still cannot guarantee multi-home crash atomicity.
        let mut sb = self.transaction_read_super_block(&transaction)?;
        self.transaction_orphan_add_zero_link(&mut transaction, &mut child, &mut sb)?;
        self.commit_namespace_transaction(transaction)?;
        let attr = Self::file_attr(&child);
        let reclaim = self.reclaim_handle(&child);
        Ok((attr, reclaim))
    }

    /// Create a symbolic link whose target is initialized before its name is
    /// published in the parent directory.
    pub fn symlink_with_owner_and_attr(
        &self,
        parent: InodeId,
        name: &str,
        target: &str,
        owner: InodeOwner,
    ) -> Result<FileAttr> {
        self.ensure_mutable()?;
        if target.is_empty() {
            return_error!(ErrCode::ENOENT, "Symbolic link target is empty");
        }
        if target.len() >= PATH_MAX {
            return_error!(ErrCode::ENAMETOOLONG, "Symbolic link target is too long");
        }

        let _metadata_guard = self.lock_transactional_metadata_mutation()?;
        let _namespace_guard = self.namespace_lock.lock();
        let _mutation_guards = self.lock_inode_mutations(&[parent]);
        let mut parent = self.read_inode(parent)?;
        if !parent.inode.is_dir() {
            return_error!(ErrCode::ENOTDIR, "Inode {} is not a directory", parent.id);
        }

        let mode = InodeMode::SOFTLINK | InodeMode::ALL_RWX;
        // Four allocation/initialization homes plus a one-block long target
        // allocation (bitmap, GDT, SB). The new inode has an inline extent root.
        let credits = self.namespace_transaction_credits(&[&parent], 7)?;
        let mut transaction = self.transaction_start(credits)?;
        let mut child =
            self.transaction_create_inode_with_owner(&mut transaction, mode, owner.uid, owner.gid)?;
        if target.len() < child.inode.inline_block().len() {
            child.inode.set_fast_symlink(target.as_bytes())?;
        } else {
            let mut image = try_filled_bytes::<BLOCK_SIZE>(0)?;
            image[..target.len()].copy_from_slice(target.as_bytes());
            let allocation =
                self.transaction_alloc_metadata_block(&mut transaction, child.id, None)?;
            // Payload bypasses metadata staging. It is initialized before any
            // reader can reach it; journal's first flush orders it on this device.
            self.block_device
                .write_block(&Block::new(allocation, image))?;
            self.stage_direct_append_extent(&mut child, 0, allocation, 1)?;
            child.inode.set_size(target.len() as u64);
        }
        self.transaction_stage_inode_with_csum(&mut transaction, &mut child)?;
        self.transaction_link_inode(&mut transaction, &mut parent, &mut child, name, false)?;
        self.commit_namespace_transaction(transaction)?;
        Ok(Self::file_attr(&child))
    }

    /// Create a device node (character or block device).
    ///
    /// Unlike `create()`, this function:
    /// - Does NOT initialize the extent tree
    /// - Stores the device number in i_block[0..1] (Linux ext4 standard)
    ///
    /// # Params
    ///
    /// * `parent` - parent directory inode id
    /// * `name` - device node name
    /// * `mode` - file type (must include CHARDEV or BLOCKDEV) and permissions
    /// * `major` - major device number
    /// * `minor` - minor device number
    ///
    /// # Return
    ///
    /// `Ok(inode)` - Inode id of the new device node
    ///
    /// # Error
    ///
    /// * `ENOTDIR` - `parent` is not a directory
    /// * `ENOSPC` - No space left on device
    pub fn mknod(
        &self,
        parent: InodeId,
        name: &str,
        mode: InodeMode,
        major: u32,
        minor: u32,
    ) -> Result<InodeId> {
        self.mknod_with_owner(
            parent,
            name,
            mode,
            major,
            minor,
            InodeOwner { uid: 0, gid: 0 },
        )
    }

    pub fn mknod_with_owner(
        &self,
        parent: InodeId,
        name: &str,
        mode: InodeMode,
        major: u32,
        minor: u32,
        owner: InodeOwner,
    ) -> Result<InodeId> {
        Ok(self
            .mknod_with_owner_and_attr(parent, name, mode, major, minor, owner)?
            .ino)
    }

    /// Create and link a device node, returning the attributes from the
    /// authoritative in-memory inode used by the namespace transaction.
    pub fn mknod_with_owner_and_attr(
        &self,
        parent: InodeId,
        name: &str,
        mode: InodeMode,
        major: u32,
        minor: u32,
        owner: InodeOwner,
    ) -> Result<FileAttr> {
        self.mknod_initialized(parent, name, major, minor, InodeCreation::new(mode, owner))
    }

    pub fn mknod_initialized(
        &self,
        parent: InodeId,
        name: &str,
        major: u32,
        minor: u32,
        init: InodeCreation<'_>,
    ) -> Result<FileAttr> {
        let mode = init.mode;
        let owner = init.owner;
        self.ensure_mutable()?;
        let _metadata_guard = self.lock_transactional_metadata_mutation()?;
        let _namespace_guard = self.namespace_lock.lock();
        let _mutation_guards = self.lock_inode_mutations(&[parent]);
        let mut parent_ref = self.read_inode(parent)?;

        // Can only create in a directory
        if !parent_ref.inode.is_dir() {
            return_error!(
                ErrCode::ENOTDIR,
                "Inode {} is not a directory",
                parent_ref.id
            );
        }

        // Create device inode (uses create_device_inode which sets device number)
        let credits = self.namespace_transaction_credits(&[&parent_ref], 4)?;
        let mut transaction = self.transaction_start(credits + init.acl_credits())?;
        let mut child = self.transaction_create_device_inode(
            &mut transaction,
            mode,
            major,
            minor,
            owner.uid,
            owner.gid,
        )?;
        self.transaction_init_acls(&mut transaction, &mut child, init)?;
        self.transaction_link_inode(&mut transaction, &mut parent_ref, &mut child, name, false)?;
        self.commit_namespace_transaction(transaction)?;

        trace!("mknod {} ({}:{}) -> inode {}", name, major, minor, child.id);
        Ok(Self::file_attr(&child))
    }

    /// Read data from a file. This function will read exactly `buf.len()`
    /// bytes unless the end of the file is reached.
    ///
    /// # Params
    ///
    /// * `file` - the file handler, acquired by `open` or `create`
    /// * `offset` - offset to read from
    /// * `buf` - the buffer to store the data
    ///
    /// # Return
    ///
    /// `Ok(usize)` - the actual number of bytes read
    ///
    /// # Error
    ///
    /// * `EISDIR` - `file` is not a regular file
    pub fn read(&self, file: InodeId, offset: usize, buf: &mut [u8]) -> Result<usize> {
        let _view = self.lock_metadata_read_view()?;
        // Get the inode of the file
        let file = self.read_inode(file)?;
        if !file.inode.is_file() {
            return_error!(ErrCode::EISDIR, "Inode {} is not a file", file.id);
        }

        // Read no bytes
        if buf.is_empty() {
            return Ok(0);
        }
        let file_size = file.inode.size() as usize;
        if offset >= file_size {
            return Ok(0);
        }
        // Calc the actual size to read
        let read_size = min(buf.len(), file_size - offset);
        // Calc the start block of reading
        let start_iblock = (offset / BLOCK_SIZE) as LBlockId;
        // Calc the length that is not aligned to the block size
        let misaligned = offset % BLOCK_SIZE;

        let mut cursor = 0;
        let mut iblock = start_iblock;
        // Read first block
        if misaligned > 0 {
            let read_len = min(BLOCK_SIZE - misaligned, read_size);
            self.read_extent_or_hole(
                &file,
                start_iblock,
                misaligned,
                &mut buf[cursor..cursor + read_len],
            )?;
            cursor += read_len;
            iblock += 1;
        }
        // Continue with full block reads
        while cursor < read_size {
            let read_len = min(BLOCK_SIZE, read_size - cursor);
            self.read_extent_or_hole(&file, iblock, 0, &mut buf[cursor..cursor + read_len])?;
            cursor += read_len;
            iblock += 1;
        }

        Ok(cursor)
    }

    /// Read the target path of a symbolic link (i.e. readlink(2) semantics).
    ///
    /// - Returns the raw byte sequence of the link content (not required to end with '\0')
    /// - For fast symlink (length <= 60), content is stored in inode.i_block (here inode.block[60])
    /// - For non-fast symlink, content is stored in data blocks, reusing extent read path
    pub fn readlink(&self, inode_id: InodeId, offset: usize, buf: &mut [u8]) -> Result<usize> {
        let _view = self.lock_metadata_read_view()?;
        let inode_ref = self.read_inode(inode_id)?;
        if !inode_ref.inode.is_softlink() {
            return_error!(ErrCode::EINVAL, "Inode {} is not a symlink", inode_id);
        }
        if buf.is_empty() {
            return Ok(0);
        }

        let size = inode_ref.inode.size() as usize;
        if offset >= size {
            return Ok(0);
        }

        // A fast symlink can own an external xattr block but no data blocks.
        let inline = inode_ref.inode.inline_block();
        let ea_blocks = u64::from(inode_ref.inode.xattr_block() != 0);
        if size <= inline.len() && inode_ref.inode.fs_block_count() == ea_blocks {
            let n = core::cmp::min(buf.len(), size - offset);
            buf[..n].copy_from_slice(&inline[offset..offset + n]);
            return Ok(n);
        }

        // non-fast symlink: stored in data blocks, reuse extent-based read logic
        let read_size = min(buf.len(), size - offset);
        let start_iblock = (offset / BLOCK_SIZE) as LBlockId;
        let misaligned = offset % BLOCK_SIZE;

        let mut cursor = 0;
        let mut iblock = start_iblock;
        if misaligned > 0 {
            let read_len = min(BLOCK_SIZE - misaligned, read_size);
            self.read_extent_or_hole(
                &inode_ref,
                start_iblock,
                misaligned,
                &mut buf[cursor..cursor + read_len],
            )?;
            cursor += read_len;
            iblock += 1;
        }
        while cursor < read_size {
            let read_len = min(BLOCK_SIZE, read_size - cursor);
            self.read_extent_or_hole(&inode_ref, iblock, 0, &mut buf[cursor..cursor + read_len])?;
            cursor += read_len;
            iblock += 1;
        }

        Ok(cursor)
    }

    /// Write data to a file. This function will write exactly `data.len()` bytes.
    ///
    /// # Params
    ///
    /// * `file` - the file handler, acquired by `open` or `create`
    /// * `offset` - offset to write to
    /// * `data` - the data to write
    ///
    /// # Return
    ///
    /// `Ok(usize)` - the actual number of bytes written
    ///
    /// # Error
    ///
    /// * `EISDIR` - `file` is not a regular file
    /// * `ENOSPC` - no space left on device
    pub fn write(&self, file: InodeId, offset: usize, data: &[u8]) -> Result<usize> {
        let end = offset
            .checked_add(data.len())
            .ok_or_else(|| Ext4Error::new(ErrCode::EFBIG))?;
        self.write_closed(file, offset, data, Some(end as u64), true)
    }

    /// Write preallocated blocks inside durable EOF. Unwritten mappings may
    /// be converted after durable payload; inode SIZE is never changed.
    ///
    /// This is used by page cache writeback: blocks are already allocated by
    /// `prepare_buffered_write` in the foreground `write_at` path; the writeback
    /// thread only needs to push dirty page data to the corresponding
    /// physical blocks.
    ///
    /// Unlike `write()`, this function:
    /// - Does **not** allocate blocks (`inode_append_block`)
    /// - Does **not** update inode size or write inode back to disk
    /// - Returns `ENOENT` if a required logical block has no extent mapping
    ///
    /// This eliminates the race between foreground `setattr` block-allocation
    /// and background writeback, which can corrupt the extent tree when both
    /// operate on cloned `InodeRef` snapshots from the inode cache.
    fn write_mapped_overwrite_locked(
        &self,
        file: &InodeRef,
        offset: usize,
        data: &[u8],
    ) -> Result<usize> {
        let write_size = data.len();
        let mut chunks = Vec::new();
        chunks
            .try_reserve(data.len().div_ceil(BLOCK_SIZE).saturating_add(1))
            .map_err(|_| Ext4Error::new(ErrCode::ENOMEM))?;

        let mut cursor = 0;
        let mut iblock = (offset / BLOCK_SIZE) as LBlockId;
        while cursor < write_size {
            let block_offset = (offset + cursor) % BLOCK_SIZE;
            let write_len = min(BLOCK_SIZE - block_offset, write_size - cursor);
            match self.extent_query(file, iblock) {
                Ok(fblock) => {
                    chunks.push((fblock, block_offset, cursor, write_len));
                }
                Err(e) => {
                    debug!(
                            "write_data_only: extent_query FAILED ino={} iblock={} offset={} len={} fs_blkcnt={} size={} err={:?}",
                            file.id, iblock, offset, write_size,
                            file.inode.fs_block_count(), file.inode.size(), e
                        );
                    return Err(e);
                }
            }
            cursor += write_len;
            iblock += 1;
        }

        for (fblock, block_offset, cursor, write_len) in chunks {
            if block_offset == 0 && write_len == BLOCK_SIZE {
                // Page-cache writeback supplies complete, block-aligned pages.
                // Reading the old block before overwriting every byte doubles
                // virtio I/O and serves no correctness purpose.
                self.block_device
                    .write_blocks(fblock, &data[cursor..cursor + write_len])?;
            } else {
                let mut block = self.block_device.read_block(fblock)?;
                block.write_offset(block_offset, &data[cursor..cursor + write_len]);
                self.block_device.write_block(&block)?;
            }
        }

        Ok(write_size)
    }

    /// Write data to pre-allocated blocks without modifying inode metadata.
    pub fn write_data_only(&self, file: InodeId, offset: usize, data: &[u8]) -> Result<usize> {
        self.write_closed(file, offset, data, None, false)
    }

    /// Publish frozen eager-writeback bytes, not a later cached/page-rounded EOF.
    pub fn write_data_only_with_completed_end(
        &self,
        file: InodeId,
        offset: usize,
        data: &[u8],
        completed_end: u64,
    ) -> Result<usize> {
        let end = offset
            .checked_add(data.len())
            .ok_or_else(|| Ext4Error::new(ErrCode::EFBIG))?;
        if completed_end != end as u64 {
            return Err(Ext4Error::new(ErrCode::EINVAL));
        }
        self.write_closed(file, offset, data, Some(completed_end), false)
    }

    /// Physical coverage is deliberately different from read classification:
    /// unwritten blocks are allocated, but remain logical zero until I/O finishes.
    fn write_range_is_allocated(
        &self,
        inode: &InodeRef,
        offset: usize,
        len: usize,
        initialized: bool,
    ) -> Result<bool> {
        let end = offset
            .checked_add(len)
            .ok_or_else(|| Ext4Error::new(ErrCode::EFBIG))?;
        if len == 0 {
            return Ok(true);
        }
        if (end - 1) / BLOCK_SIZE >= MAX_BLOCKS as usize {
            return Err(Ext4Error::new(ErrCode::EFBIG));
        }
        let mut logical = (offset / BLOCK_SIZE) as LBlockId;
        let last = ((end - 1) / BLOCK_SIZE) as LBlockId;
        while logical <= last {
            let Some(extent) = self.allocated_extent_at_or_after(inode, logical, None)? else {
                return Ok(false);
            };
            if extent.start_lblock() > logical || (initialized && extent.is_unwritten()) {
                return Ok(false);
            }
            self.validate_data_blocks(extent.start_pblock(), u64::from(extent.block_count()))?;
            let next = extent
                .start_lblock()
                .checked_add(extent.block_count())
                .ok_or_else(|| Ext4Error::new(ErrCode::EIO))?;
            if next > last {
                return Ok(true);
            }
            logical = next;
        }
        Ok(true)
    }

    fn write_closed(
        &self,
        id: InodeId,
        offset: usize,
        data: &[u8],
        completed_end: Option<u64>,
        allocate: bool,
    ) -> Result<usize> {
        self.ensure_mutable()?;
        let end = offset
            .checked_add(data.len())
            .ok_or_else(|| Ext4Error::new(ErrCode::EFBIG))?;
        if data.is_empty() {
            return Ok(0);
        }
        if (end - 1) / BLOCK_SIZE >= MAX_BLOCKS as usize {
            return Err(Ext4Error::new(ErrCode::EFBIG));
        }
        // Keep parallel, bulk, already-initialized in-EOF overwrites. Never
        // upgrade this compatible guard: release it before exclusive recheck.
        {
            let _metadata = self.lock_direct_metadata_mutation()?;
            let _mutation = self.inode_mutation_locks[self.inode_mutation_lock_index(id)].lock();
            let inode = self.read_inode(id)?;
            if !inode.inode.is_file() {
                return Err(Ext4Error::new(ErrCode::EISDIR));
            }
            self.reject_external_linked_tail_mutation(&inode)?;
            if end as u64 <= inode.inode.size()
                && self.write_range_is_allocated(&inode, offset, data.len(), true)?
            {
                return self.write_mapped_overwrite_locked(&inode, offset, data);
            }
        }
        let _metadata = self.lock_transactional_metadata_mutation()?;
        let _mutation = self.inode_mutation_locks[self.inode_mutation_lock_index(id)].lock();
        let mut inode = self.read_inode_uncached(id)?;
        if !inode.inode.is_file() {
            return Err(Ext4Error::new(ErrCode::EISDIR));
        }
        self.reject_external_linked_tail_mutation(&inode)?;
        if completed_end.is_none() && end as u64 > inode.inode.size() {
            return Err(Ext4Error::new(ErrCode::EINVAL));
        }
        if !self.block_device.supports_reliable_flush() {
            return Err(Ext4Error::new(ErrCode::ENOTSUP));
        }
        let mut cursor = 0;
        while cursor < data.len() {
            let logical = ((offset + cursor) / BLOCK_SIZE) as LBlockId;
            let within = (offset + cursor) % BLOCK_SIZE;
            let mut count = min(BLOCK_SIZE - within, data.len() - cursor);
            let result = (|| {
                if allocate {
                    self.ensure_blocks_for_write_range_locked(
                        &mut inode,
                        offset + cursor,
                        count,
                        false,
                    )?;
                }
                let extent = self
                    .allocated_extent_at_or_after(&inode, logical, None)?
                    .filter(|extent| extent.start_lblock() <= logical)
                    .ok_or_else(|| Ext4Error::new(ErrCode::ENOENT))?;
                let home = extent
                    .start_pblock()
                    .checked_add(u64::from(logical - extent.start_lblock()))
                    .ok_or_else(|| Ext4Error::new(ErrCode::EIO))?;
                // Preallocated nojournal writeback can initialize complete blocks from
                // a leaf with a single ordered publication. Partial blocks retain
                // the zero-fill/read-modify-write path below.
                if !allocate && !self.uses_journal() && extent.is_unwritten() && within == 0 {
                    let extent_left = extent.block_count() - (logical - extent.start_lblock());
                    let available =
                        ((data.len() - cursor) / BLOCK_SIZE).min(DIRECT_RANGE_MAX_BLOCKS) as u32;
                    let blocks = available.min(extent_left);
                    let following = if logical == extent.start_lblock() && blocks < available {
                        self.following_unwritten_extents(&inode, &extent, available - blocks)?
                    } else {
                        Vec::new()
                    };
                    if blocks > 1 || !following.is_empty() {
                        self.validate_data_blocks(home, u64::from(blocks))?;
                        let mut written = blocks as usize * BLOCK_SIZE;
                        // The upper filesystem retries EAGAIN as metadata admission.
                        // Once data I/O starts, propagate a terminal error instead.
                        let publish = (|| {
                            self.block_device
                                .write_blocks(home, &data[cursor..cursor + written])?;
                            for next in following {
                                let start = cursor + written;
                                written += next.block_count() as usize * BLOCK_SIZE;
                                self.block_device.write_blocks(
                                    next.start_pblock(),
                                    &data[start..cursor + written],
                                )?;
                            }
                            self.block_device.flush()?;
                            self.direct_publish_written_range_locked(
                                &mut inode,
                                logical,
                                logical + (written / BLOCK_SIZE) as u32,
                                (offset + cursor + written) as u64,
                            )
                        })();
                        publish.map_err(|error| {
                            if error.code() == ErrCode::EAGAIN {
                                Ext4Error::new(ErrCode::EIO)
                            } else {
                                error
                            }
                        })?;
                        count = written;
                        return Ok(());
                    }
                }
                self.validate_data_blocks(home, 1)?;
                let actual_end = if completed_end.is_some() {
                    (offset + cursor + count) as u64
                } else {
                    min((offset + cursor + count) as u64, inode.inode.size())
                };
                let changes_metadata = extent.is_unwritten() || actual_end > inode.inode.size();
                // Budget finite credits before payload. Direct's private COW
                // claims may still fail after payload; never retry/undo that I/O.
                let credits = if changes_metadata && self.uses_journal() {
                    Some(self.range_transaction_credits(&inode, extent.is_unwritten())?)
                } else {
                    None
                };
                let mut transaction = credits
                    .map(|credits| self.transaction_start(credits))
                    .transpose()?;
                let mut block = if extent.is_unwritten() {
                    Block::new(home, try_filled_bytes::<BLOCK_SIZE>(0)?)
                } else {
                    self.block_device.read_block(home)?
                };
                block.write_offset(within, &data[cursor..cursor + count]);
                if let Some(transaction) = transaction.as_mut() {
                    // Prepare all fallible tree edits/claims in private images
                    // before I/O; retirement EAGAIN must not retry written data.
                    if extent.is_unwritten() {
                        let detached = self.transaction_splice_allocated_extent(
                            transaction,
                            &mut inode,
                            logical,
                            logical + 1,
                            true,
                        )?;
                        if !detached.is_empty() {
                            return Err(Ext4Error::new(ErrCode::EIO));
                        }
                    }
                    inode
                        .inode
                        .set_size(core::cmp::max(inode.inode.size(), actual_end));
                    self.transaction_stage_inode_with_csum(transaction, &mut inode)?;
                }
                self.block_device.write_block(&block)?;
                if changes_metadata {
                    self.block_device.flush()?;
                    if let Some(transaction) = transaction.take() {
                        self.finish_range_transaction(transaction)?;
                    } else {
                        self.direct_publish_written_range_locked(
                            &mut inode,
                            logical,
                            logical
                                .checked_add(1)
                                .ok_or_else(|| Ext4Error::new(ErrCode::EFBIG))?,
                            actual_end,
                        )?;
                    }
                }
                Ok(())
            })();
            if let Err(error) = result {
                return if cursor == 0 { Err(error) } else { Ok(cursor) };
            }
            cursor += count;
        }
        Ok(cursor)
    }

    /// Verify the mapped receipt while the direct metadata gate and inode
    /// shard exclude unlink/reclaim, then write its exact block payload. This
    /// prevents a stale receipt from reaching an inode number that was reused
    /// by a later allocation before the EOF/orphan transaction can reject it.
    #[cfg(any(test, feature = "test-api"))]
    fn write_delalloc_mapped_data(
        &self,
        receipt: &DelallocMappedWriteback,
        data: &[u8],
    ) -> core::result::Result<(), DelallocMappedDataFailure> {
        let _metadata_guard = match self.lock_direct_metadata_mutation() {
            Ok(guard) => guard,
            Err(error) if error.code() == ErrCode::EAGAIN => {
                return Err(DelallocMappedDataFailure::Retryable(error));
            }
            Err(error) => return Err(DelallocMappedDataFailure::Fatal(error)),
        };
        let _mutation_guard =
            self.inode_mutation_locks[self.inode_mutation_lock_index(receipt.inode_id)].lock();
        let inode = self
            .read_inode(receipt.inode_id)
            .map_err(DelallocMappedDataFailure::Fatal)?;
        if !inode.inode.is_file()
            || inode.inode.generation() != receipt.inode_generation
            || inode.inode.size() != receipt.offset as u64
        {
            return Err(DelallocMappedDataFailure::Fatal(Ext4Error::new(
                ErrCode::EIO,
            )));
        }
        match self.legacy_orphan_membership(&inode) {
            Ok(LegacyOrphanMembership::LinkedTail) => {}
            Ok(_) => {
                return Err(DelallocMappedDataFailure::Fatal(Ext4Error::new(
                    ErrCode::EIO,
                )));
            }
            Err(error) => return Err(DelallocMappedDataFailure::Fatal(error)),
        }
        let lblock = (receipt.offset / BLOCK_SIZE) as LBlockId;
        let pblock = self
            .extent_query(&inode, lblock)
            .map_err(DelallocMappedDataFailure::Fatal)?;
        self.block_device
            .write_blocks(pblock, data)
            .map_err(DelallocMappedDataFailure::Retryable)
    }

    /// Create a hard link. This function will not check name conflict,
    /// call `lookup` to check beforehand.
    ///
    /// # Params
    ///
    /// * `child` - the inode of the file to link
    /// * `parent` - the inode of the directory to link to
    ///
    /// # Error
    ///
    /// * `ENOTDIR` - `parent` is not a directory
    /// * `ENOSPC` - no space left on device
    pub fn link(&self, child: InodeId, parent: InodeId, name: &str) -> Result<()> {
        self.ensure_mutable()?;
        // Relinking a zero-link inode must compose namespace publication with
        // orphan removal in one journal transaction.  Use the exclusive
        // metadata domain for both zero and nonzero link-count cases.
        let _metadata_guard = self.lock_transactional_metadata_mutation()?;
        let _namespace_guard = self.namespace_lock.lock();
        let _mutation_guards = self.lock_inode_mutations(&[parent, child]);
        let mut parent = self.read_inode(parent)?;
        // Can only link to a directory
        if !parent.inode.is_dir() {
            return_error!(ErrCode::ENOTDIR, "Inode {} is not a directory", parent.id);
        }
        let mut child = self.read_inode(child)?;
        // Cannot link a directory
        if child.inode.is_dir() {
            return_error!(ErrCode::EISDIR, "Cannot link a directory");
        }
        let credits = self.namespace_transaction_credits(&[&parent], 3)?;
        let mut transaction = self.transaction_start(credits)?;
        self.transaction_link_inode(&mut transaction, &mut parent, &mut child, name, true)?;
        self.commit_namespace_transaction(transaction)?;
        Ok(())
    }

    /// Unlink a file.
    ///
    /// # Params
    ///
    /// * `parent` - the inode of the directory to unlink from
    /// * `name` - the name of the file to unlink
    ///
    /// # Error
    ///
    /// * `ENOTDIR` - `parent` is not a directory
    /// * `ENOENT` - `name` does not exist in `parent`
    /// * `EISDIR` - `parent/name` is a directory
    pub fn unlink(&self, parent: InodeId, name: &str) -> Result<Option<InodeReclaimHandle>> {
        self.ensure_mutable()?;
        let _metadata_guard = self.lock_transactional_metadata_mutation()?;
        let _namespace_guard = self.namespace_lock.lock();
        let mut parent_ref = self.read_inode(parent)?;
        // Can only unlink from a directory
        if !parent_ref.inode.is_dir() {
            return_error!(
                ErrCode::ENOTDIR,
                "Inode {} is not a directory",
                parent_ref.id
            );
        }
        // Cannot unlink directory
        let child_id = self.dir_find_entry(&parent_ref, name)?;
        let _mutation_guards = self.lock_inode_mutations(&[parent, child_id]);
        parent_ref = self.read_inode(parent)?;
        if self.dir_find_entry(&parent_ref, name)? != child_id {
            return_error!(ErrCode::ENOENT, "Namespace changed during unlink");
        }
        let mut child = self.read_inode(child_id)?;
        if child.inode.is_dir() {
            return_error!(ErrCode::EISDIR, "Cannot unlink a directory");
        }
        self.unlink_inode(&mut parent_ref, &mut child, name)
    }

    /// Helper: Read and validate parent directories for rename operations.
    ///
    /// Returns (parent_ref, Option<new_parent_ref>). If parent == new_parent,
    /// the second element is None to avoid double-locking the same inode.
    fn read_rename_dirs(
        &self,
        parent: InodeId,
        new_parent: InodeId,
    ) -> Result<(InodeRef, Option<InodeRef>)> {
        let parent_ref = self.read_inode(parent)?;
        if !parent_ref.inode.is_dir() {
            return_error!(
                ErrCode::ENOTDIR,
                "Inode {} is not a directory",
                parent_ref.id
            );
        }

        let new_parent_ref = if parent == new_parent {
            None
        } else {
            let np = self.read_inode(new_parent)?;
            if !np.inode.is_dir() {
                return_error!(ErrCode::ENOTDIR, "Inode {} is not a directory", np.id);
            }
            Some(np)
        };

        Ok((parent_ref, new_parent_ref))
    }

    /// Helper: Check if `target_dir` is a descendant of `dir_inode`.
    ///
    /// Used to prevent directory cycles in rename operations.
    /// Returns EINVAL if moving a directory into its own subdirectory.
    fn check_ancestor_cycle(&self, dir_inode: InodeId, target_dir: InodeId) -> Result<()> {
        let mut cur = target_dir;
        loop {
            if cur == dir_inode {
                return_error!(
                    ErrCode::EINVAL,
                    "Cannot move directory into its own subdirectory"
                );
            }
            if cur == EXT4_ROOT_INO {
                break;
            }
            let cur_inode = self.read_inode(cur)?;
            match self.dir_find_entry(&cur_inode, "..") {
                Ok(parent_id) if parent_id != cur => cur = parent_id,
                _ => break,
            }
        }
        Ok(())
    }

    /// Rename a directory entry, with POSIX-compliant atomic replace semantics.
    ///
    /// # POSIX Semantics
    /// - If `new_name` doesn't exist: simple rename
    /// - If `new_name` exists and is the same inode as source: no-op, return Ok
    /// - If `new_name` exists and is different inode: **atomically replace** it
    /// - Directory can only replace empty directory
    /// - Type compatibility: file<->file, dir<->dir (no cross-type replace)
    ///
    /// # Params
    ///
    /// * `parent` - the inode of the source directory
    /// * `name` - the name of the file to move
    /// * `new_parent` - the inode of the directory to move to
    /// * `new_name` - the new name of the file
    ///
    /// # Error
    ///
    /// * `ENOTDIR` - `parent` or `new_parent` is not a directory, or dir replacing non-dir
    /// * `ENOENT` - `name` does not exist in `parent`
    /// * `EISDIR` - non-dir replacing dir
    /// * `ENOTEMPTY` - target directory is not empty
    /// * `EINVAL` - would create a directory cycle (moving dir into its own subdirectory)
    /// * `ENOSPC` - no space left on device
    pub fn rename(
        &self,
        parent: InodeId,
        name: &str,
        new_parent: InodeId,
        new_name: &str,
    ) -> Result<Option<InodeReclaimHandle>> {
        self.ensure_mutable()?;
        // Rename can remove the final name of an overwritten target. Keep the
        // complete namespace transition in the exclusive domain so a follow-up
        // transactional orphan/reclaim implementation cannot inherit a stale
        // direct-writer snapshot window.
        let _metadata_guard = self.lock_transactional_metadata_mutation()?;
        let _namespace_guard = self.namespace_lock.lock();
        let mut reclaim = None;
        // 1. 验证父目录
        let (mut parent_ref, mut new_parent_ref) = self.read_rename_dirs(parent, new_parent)?;

        // 2. 查找源 inode
        let child_id = self.dir_find_entry(&parent_ref, name)?;
        let mut child = self.read_inode(child_id)?;
        let child_is_dir = child.inode.is_dir();

        // 3. 循环检测：防止把目录移到自己的子目录下
        if child_is_dir && parent != new_parent {
            self.check_ancestor_cycle(child_id, new_parent)?;
        }

        // 4. 检查目标是否存在
        let target_dir_ref = new_parent_ref.as_ref().unwrap_or(&parent_ref);
        let existing = match self.dir_find_entry(target_dir_ref, new_name) {
            Ok(inode) => Some(inode),
            Err(error) if error.code() == ErrCode::ENOENT => None,
            Err(error) => return Err(error),
        };
        let mut mutation_ids = vec![parent, new_parent, child_id];
        if let Some(existing_id) = existing {
            mutation_ids.push(existing_id);
        }
        let _mutation_guards = self.lock_inode_mutations(&mutation_ids);
        parent_ref = self.read_inode(parent)?;
        new_parent_ref = if parent == new_parent {
            None
        } else {
            Some(self.read_inode(new_parent)?)
        };
        child = self.read_inode(child_id)?;
        let child_file_type = child.inode.file_type();

        match existing {
            Some(existing_id) if existing_id == child_id => {
                // 情况 A：源和目标是同一个 inode（硬链接或同名）
                // POSIX 语义：无操作，返回成功
                return Ok(None);
            }
            Some(existing_id) => {
                // 情况 B：目标存在且是不同 inode → 原子替换
                let mut existing_inode = self.read_inode(existing_id)?;
                let existing_is_dir = existing_inode.inode.is_dir();

                // 4b-1. 类型兼容性检查
                match (child_is_dir, existing_is_dir) {
                    (true, false) => {
                        return_error!(
                            ErrCode::ENOTDIR,
                            "Cannot replace non-directory with directory"
                        );
                    }
                    (false, true) => {
                        return_error!(
                            ErrCode::EISDIR,
                            "Cannot replace directory with non-directory"
                        );
                    }
                    (true, true) => {
                        // 目录替换目录：目标必须为空
                        if !self.dir_is_empty(&existing_inode)? {
                            return_error!(ErrCode::ENOTEMPTY, "Target directory is not empty");
                        }
                    }
                    (false, false) => {
                        // 文件替换文件：OK
                    }
                }

                let existing_link_cnt = existing_inode.inode.link_count();
                // An empty replaced directory loses its only parent entry and
                // Linux clear_nlink()s it even when an old/corrupt on-disk
                // count is unexpectedly greater than two.  Regular files can
                // still have independent hard links.
                let final_target =
                    super::link::namespace_removal_is_final(existing_is_dir, existing_link_cnt);
                let orphan_action = if final_target && self.uses_journal() {
                    Some(final_unlink_orphan_action(
                        self.legacy_orphan_membership(&existing_inode)?,
                    )?)
                } else {
                    None
                };

                // Upper bound of distinct home blocks in the replace set:
                // destination dirent + source dirent + optional child "..";
                // overwritten inode + each logically changed parent inode;
                // and the superblock only for a final target.  The transaction
                // map deduplicates entries which share a directory or inode-
                // table block, so same-parent and same-block cases consume
                // fewer credits without weakening the reservation bound.
                let mut credits = 3; // two dirent blocks + overwritten inode
                if child_is_dir && parent != new_parent {
                    credits += 3; // child ".." + old parent + new parent
                }
                if existing_is_dir && !(child_is_dir && parent != new_parent) {
                    credits += 1; // target parent (new parent already counted above)
                }
                if final_target && self.uses_journal() {
                    credits += 1; // superblock orphan head
                }
                let mut transaction = self.transaction_start(credits)?;

                // Match Linux ext4_rename(): ext4_setent(new), delete(old),
                // ext4_rename_dir_finish(), parent counts, target nlink, and
                // ext4_orphan_add() all belong to this single handle.
                {
                    let target_dir = new_parent_ref.as_mut().unwrap_or(&mut parent_ref);
                    self.transaction_dir_replace_entry(
                        &mut transaction,
                        target_dir,
                        new_name,
                        child_id,
                        child_file_type,
                    )?;

                    if existing_is_dir {
                        target_dir
                            .inode
                            .set_link_count(target_dir.inode.link_count() - 1);
                        self.transaction_stage_inode_with_csum(&mut transaction, target_dir)?;
                    }
                }

                self.transaction_dir_remove_entry(&mut transaction, &parent_ref, name)?;

                if child_is_dir && parent != new_parent {
                    self.transaction_dir_replace_entry(
                        &mut transaction,
                        &child,
                        "..",
                        new_parent,
                        FileType::Directory,
                    )?;

                    parent_ref
                        .inode
                        .set_link_count(parent_ref.inode.link_count() - 1);
                    self.transaction_stage_inode_with_csum(&mut transaction, &mut parent_ref)?;

                    let new_parent_dir = new_parent_ref.as_mut().ok_or(format_error!(
                        ErrCode::EINVAL,
                        "rename: missing new parent reference for directory move"
                    ))?;
                    new_parent_dir
                        .inode
                        .set_link_count(new_parent_dir.inode.link_count() + 1);
                    self.transaction_stage_inode_with_csum(&mut transaction, new_parent_dir)?;
                }

                if final_target {
                    existing_inode.inode.set_link_count(0);
                    if self.uses_journal() {
                        let mut sb = self.read_super_block_cached();
                        let orphan_action =
                            orphan_action.ok_or_else(|| Ext4Error::new(ErrCode::EIO))?;
                        match orphan_action {
                            FinalUnlinkOrphanAction::AddZeroLink => {
                                self.transaction_orphan_add_zero_link(
                                    &mut transaction,
                                    &mut existing_inode,
                                    &mut sb,
                                )?;
                            }
                            FinalUnlinkOrphanAction::PreserveLinkedTail => {
                                self.transaction_stage_inode_with_csum(
                                    &mut transaction,
                                    &mut existing_inode,
                                )?;
                            }
                        }
                    } else {
                        existing_inode.inode.set_next_orphan(0);
                        self.transaction_stage_inode_with_csum(
                            &mut transaction,
                            &mut existing_inode,
                        )?;
                    }
                } else {
                    existing_inode.inode.set_link_count(existing_link_cnt - 1);
                    self.transaction_stage_inode_with_csum(&mut transaction, &mut existing_inode)?;
                }

                self.commit_namespace_transaction(transaction)?;
                if final_target {
                    reclaim = Some(self.reclaim_handle(&existing_inode));
                }
                // 文件的 link count 不变（只是换了名字/位置）
            }
            None => {
                // Publish destination insertion, source removal and parent
                // changes as one operation, including destination growth.
                let target_dir = new_parent_ref.as_ref().unwrap_or(&parent_ref);
                let credits = self.namespace_transaction_credits(&[target_dir], 4)?;
                let mut transaction = self.transaction_start(credits)?;
                let target_dir = new_parent_ref.as_mut().unwrap_or(&mut parent_ref);
                self.transaction_dir_add(&mut transaction, target_dir, &child, new_name)?;
                self.transaction_dir_remove_entry(&mut transaction, &parent_ref, name)?;
                if child_is_dir && parent != new_parent {
                    self.transaction_dir_replace_entry(
                        &mut transaction,
                        &child,
                        "..",
                        new_parent,
                        FileType::Directory,
                    )?;
                    parent_ref.inode.set_link_count(
                        parent_ref
                            .inode
                            .link_count()
                            .checked_sub(1)
                            .ok_or_else(|| Ext4Error::new(ErrCode::EIO))?,
                    );
                    self.transaction_stage_inode_with_csum(&mut transaction, &mut parent_ref)?;
                    let new_parent_dir = new_parent_ref
                        .as_mut()
                        .ok_or_else(|| Ext4Error::new(ErrCode::EIO))?;
                    new_parent_dir.inode.set_link_count(
                        new_parent_dir
                            .inode
                            .link_count()
                            .checked_add(1)
                            .ok_or_else(|| Ext4Error::new(ErrCode::EMLINK))?,
                    );
                    self.transaction_stage_inode_with_csum(&mut transaction, new_parent_dir)?;
                }
                self.commit_namespace_transaction(transaction)?;
                // 文件：无 ".."，nlink 不变（只换了名字/位置）
                // 目录同目录：".." 已指向正确的父，link count 不变
            }
        }

        Ok(reclaim)
    }

    /// Atomically exchange two directory entries (RENAME_EXCHANGE semantics).
    ///
    /// Both entries must exist. The operation swaps their inode references
    /// in place using `dir_replace_entry`, so directory entries never "disappear".
    ///
    /// # Params
    ///
    /// * `parent` - inode of the directory containing `name`
    /// * `name` - name of the first entry
    /// * `new_parent` - inode of the directory containing `new_name`
    /// * `new_name` - name of the second entry
    ///
    /// # Error
    ///
    /// * `ENOTDIR` - `parent` or `new_parent` is not a directory
    /// * `ENOENT` - `name` or `new_name` does not exist
    /// * `EINVAL` - would create a directory cycle
    pub fn rename_exchange(
        &self,
        parent: InodeId,
        name: &str,
        new_parent: InodeId,
        new_name: &str,
    ) -> Result<()> {
        self.ensure_mutable()?;
        let _metadata_guard = self.lock_transactional_metadata_mutation()?;
        let _namespace_guard = self.namespace_lock.lock();
        // 1. 验证父目录
        let (mut parent_ref, mut new_parent_ref) = self.read_rename_dirs(parent, new_parent)?;

        // 2. 查找两个 inode
        let old_id = self.dir_find_entry(&parent_ref, name)?;
        let target_dir_ref = new_parent_ref.as_ref().unwrap_or(&parent_ref);
        let new_id = self.dir_find_entry(target_dir_ref, new_name)?;
        let _mutation_guards = self.lock_inode_mutations(&[parent, new_parent, old_id, new_id]);
        parent_ref = self.read_inode(parent)?;
        new_parent_ref = if parent == new_parent {
            None
        } else {
            Some(self.read_inode(new_parent)?)
        };
        let old_inode = self.read_inode(old_id)?;
        let old_is_dir = old_inode.inode.is_dir();
        let old_type = old_inode.inode.file_type();
        let new_inode = self.read_inode(new_id)?;
        let new_is_dir = new_inode.inode.is_dir();
        let new_type = new_inode.inode.file_type();

        // 3. 同一 inode → 无操作
        if old_id == new_id {
            return Ok(());
        }

        // 4. 循环检测（仅跨目录时需要，exchange 需要检查双向）
        if parent != new_parent {
            if old_is_dir {
                self.check_ancestor_cycle(old_id, new_parent)?;
            }
            if new_is_dir {
                self.check_ancestor_cycle(new_id, parent)?;
            }
        }

        // Two dirents, two possible ".." blocks and two parent inode homes.
        let mut transaction = self.transaction_start(6)?;
        // 5. 原子交换：原地替换目录项的 inode 引用
        if parent == new_parent {
            self.transaction_dir_replace_entry(
                &mut transaction,
                &parent_ref,
                name,
                new_id,
                new_type,
            )?;
            self.transaction_dir_replace_entry(
                &mut transaction,
                &parent_ref,
                new_name,
                old_id,
                old_type,
            )?;
        } else {
            self.transaction_dir_replace_entry(
                &mut transaction,
                &parent_ref,
                name,
                new_id,
                new_type,
            )?;
            let new_parent_dir = new_parent_ref.as_ref().ok_or(format_error!(
                ErrCode::EINVAL,
                "rename_exchange: missing new parent reference for cross-dir exchange"
            ))?;
            self.transaction_dir_replace_entry(
                &mut transaction,
                new_parent_dir,
                new_name,
                old_id,
                old_type,
            )?;
        }

        // Update each moved directory's parent. Equal-type exchange has no
        // net nlink change, so do not transiently overflow either parent.
        if parent != new_parent {
            if old_is_dir {
                self.transaction_dir_replace_entry(
                    &mut transaction,
                    &old_inode,
                    "..",
                    new_parent,
                    FileType::Directory,
                )?;
            }
            if new_is_dir {
                self.transaction_dir_replace_entry(
                    &mut transaction,
                    &new_inode,
                    "..",
                    parent,
                    FileType::Directory,
                )?;
            }
            if old_is_dir != new_is_dir {
                let np = new_parent_ref
                    .as_mut()
                    .ok_or_else(|| Ext4Error::new(ErrCode::EIO))?;
                let (losing, gaining) = if old_is_dir {
                    (&mut parent_ref, np)
                } else {
                    (np, &mut parent_ref)
                };
                losing.inode.set_link_count(
                    losing
                        .inode
                        .link_count()
                        .checked_sub(1)
                        .ok_or_else(|| Ext4Error::new(ErrCode::EIO))?,
                );
                gaining.inode.set_link_count(
                    gaining
                        .inode
                        .link_count()
                        .checked_add(1)
                        .ok_or_else(|| Ext4Error::new(ErrCode::EMLINK))?,
                );
                self.transaction_stage_inode_with_csum(&mut transaction, losing)?;
                self.transaction_stage_inode_with_csum(&mut transaction, gaining)?;
            }
        }

        self.commit_namespace_transaction(transaction)?;
        Ok(())
    }

    /// Create a directory. This function will not check name conflict,
    /// call `lookup` to check beforehand.
    ///
    /// # Params
    ///
    /// * `parent` - the inode of the directory to create in
    /// * `name` - the name of the directory to create
    /// * `mode` - the mode of the directory to create, type field will be ignored
    ///
    /// # Return
    ///
    /// `Ok(child)` - the inode id of the created directory
    ///
    /// # Error
    ///
    /// * `ENOTDIR` - `parent` is not a directory
    /// * `ENOSPC` - no space left on device
    pub fn mkdir(&self, parent: InodeId, name: &str, mode: InodeMode) -> Result<InodeId> {
        self.mkdir_with_owner(parent, name, mode, InodeOwner { uid: 0, gid: 0 })
    }

    pub fn mkdir_with_owner(
        &self,
        parent: InodeId,
        name: &str,
        mode: InodeMode,
        owner: InodeOwner,
    ) -> Result<InodeId> {
        Ok(self
            .mkdir_with_owner_and_attr(parent, name, mode, owner)?
            .ino)
    }

    /// Create and link a directory, returning the attributes from the
    /// authoritative in-memory inode used by the namespace transaction.
    pub fn mkdir_with_owner_and_attr(
        &self,
        parent: InodeId,
        name: &str,
        mode: InodeMode,
        owner: InodeOwner,
    ) -> Result<FileAttr> {
        self.mkdir_initialized(parent, name, InodeCreation::new(mode, owner))
    }

    pub fn mkdir_initialized(
        &self,
        parent: InodeId,
        name: &str,
        init: InodeCreation<'_>,
    ) -> Result<FileAttr> {
        let mode = init.mode;
        let owner = init.owner;
        self.ensure_mutable()?;
        let _metadata_guard = self.lock_transactional_metadata_mutation()?;
        let _namespace_guard = self.namespace_lock.lock();
        let _mutation_guards = self.lock_inode_mutations(&[parent]);
        let mut parent = self.read_inode(parent)?;
        // Can only create a directory in a directory
        if !parent.inode.is_dir() {
            return_error!(ErrCode::ENOTDIR, "Inode {} is not a directory", parent.id);
        }
        // Create file/directory
        let mode = mode & InodeMode::PERM_MASK | InodeMode::DIRECTORY;
        let credits = self.namespace_transaction_credits(&[&parent], 20)?;
        let mut transaction = self.transaction_start(credits + init.acl_credits())?;
        let mut child =
            self.transaction_create_inode_with_owner(&mut transaction, mode, owner.uid, owner.gid)?;
        self.transaction_init_acls(&mut transaction, &mut child, init)?;
        let child_self = child.clone();
        self.transaction_dir_add(&mut transaction, &mut child, &child_self, ".")?;
        child.inode.set_link_count(1);
        self.transaction_link_inode(&mut transaction, &mut parent, &mut child, name, false)?;
        self.commit_namespace_transaction(transaction)?;
        Ok(Self::file_attr(&child))
    }

    /// Look up a directory entry by name.
    ///
    /// # Params
    ///
    /// * `parent` - the inode of the directory to look in
    /// * `name` - the name of the entry to look for
    ///
    /// # Return
    ///
    /// `Ok(child)`- the inode id to which the directory entry points.
    ///
    /// # Error
    ///
    /// * `ENOTDIR` - `parent` is not a directory
    /// * `ENOENT` - `name` does not exist in `parent`
    pub fn lookup(&self, parent: InodeId, name: &str) -> Result<InodeId> {
        self.lookup_optional(parent, name)?
            .ok_or_else(|| Self::missing_entry(parent, name))
    }

    /// Only a complete search can establish absence. A missing extent or
    /// device read may itself return ENOENT and must remain an error.
    pub fn lookup_optional(&self, parent: InodeId, name: &str) -> Result<Option<InodeId>> {
        let _view = self.lock_metadata_read_view()?;
        let parent = self.read_inode(parent)?;
        // Can only lookup in a directory
        if !parent.inode.is_dir() {
            return_error!(ErrCode::ENOTDIR, "Inode {} is not a directory", parent.id);
        }
        self.dir_lookup(&parent, name)
    }

    /// List all directory entries in a directory.
    ///
    /// # Params
    ///
    /// * `inode` - the inode of the directory to list
    ///
    /// # Return
    ///
    /// `Ok(entries)` - a vector of directory entries in the directory.
    ///
    /// # Error
    ///
    /// `ENOTDIR` - `inode` is not a directory
    pub fn listdir(&self, inode: InodeId) -> Result<Vec<DirEntry>> {
        let _view = self.lock_metadata_read_view()?;
        let inode_ref = if matches!(self.metadata_mode, super::MetadataMutationMode::Direct(_)) {
            // A direct writer can publish while this scan reads the inode-table
            // block. Do not refill the inode cache with that scan's snapshot.
            self.read_inode_uncached(inode)?
        } else {
            self.read_inode(inode)?
        };
        // Can only list a directory
        if inode_ref.inode.file_type() != FileType::Directory {
            return_error!(ErrCode::ENOTDIR, "Inode {} is not a directory", inode);
        }
        self.dir_list_entries(&inode_ref)
    }

    /// Remove an empty directory.
    ///
    /// # Params
    ///
    /// * `parent` - the parent directory where the directory is located
    /// * `name` - the name of the directory to remove
    ///
    /// # Error
    ///
    /// * `ENOTDIR` - `parent` or `child` is not a directory
    /// * `ENOENT` - `name` does not exist in `parent`
    /// * `ENOTEMPTY` - `child` is not empty
    pub fn rmdir(&self, parent: InodeId, name: &str) -> Result<Option<InodeReclaimHandle>> {
        self.ensure_mutable()?;
        let _metadata_guard = self.lock_transactional_metadata_mutation()?;
        let _namespace_guard = self.namespace_lock.lock();
        let mut parent_ref = self.read_inode(parent)?;
        // Can only remove a directory in a directory
        if !parent_ref.inode.is_dir() {
            return_error!(
                ErrCode::ENOTDIR,
                "Inode {} is not a directory",
                parent_ref.id
            );
        }
        let child_id = self.dir_find_entry(&parent_ref, name)?;
        let _mutation_guards = self.lock_inode_mutations(&[parent, child_id]);
        parent_ref = self.read_inode(parent)?;
        if self.dir_find_entry(&parent_ref, name)? != child_id {
            return_error!(ErrCode::ENOENT, "Namespace changed during rmdir");
        }
        let mut child = self.read_inode(child_id)?;
        // Child must be a directory
        if !child.inode.is_dir() {
            return_error!(ErrCode::ENOTDIR, "Inode {} is not a directory", child.id);
        }
        // Child must be empty
        if self.dir_list_entries(&child)?.len() > 2 {
            return_error!(ErrCode::ENOTEMPTY, "Directory {} is not empty", child.id);
        }
        // Remove directory entry
        self.unlink_inode(&mut parent_ref, &mut child, name)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ext4::{MetadataMutationMode, MetadataMutationWaker};
    use crate::FileType;
    use core::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

    struct CountingMetadataWaker {
        wakes: AtomicUsize,
    }

    #[test]
    fn append_batch_credits_count_shared_metadata_once() {
        for (blocks, expected) in [(1, 27), (7, 39), (8, 41), (64, 153)] {
            assert_eq!(
                delalloc_append_batch_journal_credits(blocks).unwrap(),
                expected
            );
        }
        for blocks in [0, 65, usize::MAX] {
            assert_eq!(
                delalloc_append_batch_journal_credits(blocks)
                    .unwrap_err()
                    .code(),
                ErrCode::E2BIG
            );
        }
        let mut previous = 0;
        for blocks in 1..=DELALLOC_APPEND_MAX_BATCH_BLOCKS {
            let credits = delalloc_append_batch_journal_credits(blocks).unwrap();
            assert!(credits > previous && credits <= 256);
            previous = credits;
        }
    }

    #[test]
    fn append_batch_cannot_fill_a_new_extent_node_twice() {
        let mut external = [0u8; BLOCK_SIZE];
        let mut node = ExtentNodeMut::from_bytes(&mut external);
        node.init(0, 0);
        let external_capacity = node.header().max_entries_count() as usize;
        let mut inline = [0u8; 60];
        let mut root = ExtentNodeMut::from_bytes(&mut inline);
        root.init(0, 0);
        let inline_capacity = root.header().max_entries_count() as usize;
        assert!(inline_capacity + DELALLOC_APPEND_MAX_BATCH_BLOCKS < external_capacity);
    }

    impl MetadataMutationWaker for CountingMetadataWaker {
        fn wake_all(&self) {
            self.wakes.fetch_add(1, Ordering::SeqCst);
        }
    }

    #[test]
    fn production_credit_bound_violation_is_a_terminal_contract_error() {
        assert_eq!(
            validate_delalloc_journal_credit_bound(11, Some(10))
                .unwrap_err()
                .code(),
            ErrCode::E2BIG
        );
        assert!(is_delalloc_contract_error(ErrCode::E2BIG));
        assert!(!is_delalloc_contract_error(ErrCode::EIO));
        assert_eq!(
            validate_delalloc_journal_credit_bound(10, Some(10)).unwrap(),
            10
        );
        assert_eq!(
            validate_delalloc_journal_credit_bound(11, None).unwrap(),
            11
        );
    }

    #[test]
    fn file_attr_is_derived_from_the_authoritative_in_memory_inode() {
        let mut inode = Box::new(Inode::default());
        inode.set_mode(InodeMode::CHARDEV | InodeMode::from_bits_retain(0o640));
        inode.set_uid(0x12345);
        inode.set_gid(0x23456);
        inode.set_size(0x1_0000_0020);
        inode.set_block_count(17);
        inode.set_atime(11.into());
        inode.set_mtime(12.into());
        inode.set_ctime(13.into());
        inode.set_crtime(14.into());
        inode.set_link_count(2);
        inode.set_device(259, 0x1_0002);
        let inode = InodeRef::new(42, inode);

        let attr = Ext4::file_attr(&inode);

        assert_eq!(attr.ino, 42);
        assert_eq!(attr.ftype, FileType::CharacterDev);
        assert_eq!(attr.perm.bits(), 0o640);
        assert_eq!(attr.uid, 0x12345);
        assert_eq!(attr.gid, 0x23456);
        assert_eq!(attr.size, 0x1_0000_0020);
        assert_eq!(attr.blocks, 17);
        assert_eq!(
            (attr.atime, attr.mtime, attr.ctime, attr.crtime),
            (11.into(), 12.into(), 13.into(), 14.into())
        );
        assert_eq!(attr.links, 2);
        assert_eq!(attr.rdev, (259, 0x1_0002));

        let fs = make_test_fs(16);
        fs.inode_cache.lock().insert(inode);
        for for_stat in [false, true] {
            let view = fs.getattr_for_vfs(42, for_stat).unwrap();
            assert_eq!(view.crtime, attr.crtime);
            assert_eq!(view.rdev, attr.rdev);
            assert_eq!(view.blocks, attr.blocks);
        }
    }

    #[test]
    fn inode_flags_preserve_dax_and_reject_free_inodes() {
        let fs = make_test_fs(16);
        let mut inode = Box::new(Inode::default());
        inode.set_mode(InodeMode::FILE | InodeMode::from_bits_retain(0o600));
        inode.set_flags(0x0208_0000);
        fs.inode_cache.lock().insert(InodeRef::new(42, inode));
        assert_eq!(fs.inode_flags(42).unwrap(), 0x0208_0000);
        fs.inode_cache
            .lock()
            .insert(InodeRef::new(43, Box::new(Inode::default())));
        assert!(matches!(fs.inode_flags(43), Err(error) if error.code() == ErrCode::EINVAL));
    }

    #[test]
    fn getattr_cached_never_falls_back_to_the_block_device() {
        let fs = make_test_fs(16);
        assert!(fs.getattr_cached(42).unwrap().is_none());

        let mut inode = Box::new(Inode::default());
        inode.set_mode(InodeMode::FILE | InodeMode::from_bits_retain(0o600));
        inode.set_uid(1234);
        fs.inode_cache.lock().insert(InodeRef::new(42, inode));
        let attr = fs.getattr_cached(42).unwrap().expect("cached inode");
        assert_eq!(attr.uid, 1234);
        assert_eq!(attr.perm.bits(), 0o600);

        fs.inode_cache.lock().invalidate(42);
        assert!(fs.getattr_cached(42).unwrap().is_none());
    }

    #[test]
    fn stat_cached_misses_and_contention_never_read_the_device() {
        struct CountingDevice {
            inner: StubBlockDevice,
            reads: AtomicUsize,
        }
        impl BlockDevice for CountingDevice {
            fn read_block(&self, id: PBlockId) -> Result<Block> {
                self.reads.fetch_add(1, Ordering::SeqCst);
                self.inner.read_block(id)
            }
            fn write_block(&self, block: &Block) -> Result<()> {
                self.inner.write_block(block)
            }
            fn flush(&self) -> Result<()> {
                self.inner.flush()
            }
            fn supports_reliable_flush(&self) -> bool {
                true
            }
        }
        let device = Arc::new(CountingDevice {
            inner: StubBlockDevice::with_block_count(16),
            reads: AtomicUsize::new(0),
        });
        let fs = make_test_fs_with_device(16, device.clone());
        device.reads.store(0, Ordering::SeqCst);
        assert!(fs.getattr_for_stat_cached(42).unwrap().is_none());
        assert!(fs.getattr_for_operation_cached(42).unwrap().is_none());
        let mut inode = Box::new(Inode::default());
        inode.set_mode(InodeMode::FILE | InodeMode::from_bits_retain(0o600));
        inode.set_size(8192);
        inode.set_block_count(17);
        fs.inode_cache.lock().insert(InodeRef::new(42, inode));
        assert_eq!(fs.getattr_for_stat_cached(42).unwrap().unwrap().blocks, 17);
        let allocation = fs.alloc_lock.lock();
        let attr = fs.getattr_for_operation_cached(42).unwrap().unwrap();
        assert_eq!(
            (attr.size, attr.blocks, attr.perm.bits()),
            (8192, 17, 0o600)
        );
        assert_eq!(
            fs.getattr_for_stat_cached(42).unwrap_err().code(),
            ErrCode::EAGAIN
        );
        drop(allocation);
        let cache = fs.inode_cache.lock();
        assert_eq!(
            fs.getattr_for_operation_cached(42).unwrap_err().code(),
            ErrCode::EAGAIN
        );
        assert_eq!(
            fs.getattr_for_stat_cached(42).unwrap_err().code(),
            ErrCode::EAGAIN
        );
        drop(cache);
        let mutation = fs.lock_transactional_metadata_mutation().unwrap();
        assert_eq!(
            fs.getattr_for_operation_cached(42).unwrap_err().code(),
            ErrCode::EAGAIN
        );
        assert_eq!(
            fs.getattr_for_stat_cached(42).unwrap_err().code(),
            ErrCode::EAGAIN
        );
        drop(mutation);
        assert_eq!(device.reads.load(Ordering::SeqCst), 0);
    }

    struct StubBlockDevice {
        sb_block: Block,
    }

    impl StubBlockDevice {
        fn with_block_count(block_count: u32) -> Self {
            let mut data = [0u8; BLOCK_SIZE];
            let off = BASE_OFFSET + core::mem::size_of::<u32>();
            data[off..off + 4].copy_from_slice(&block_count.to_le_bytes());
            Self {
                sb_block: Block::new(0, Box::new(data)),
            }
        }
    }

    impl BlockDevice for StubBlockDevice {
        fn read_block(&self, block_id: PBlockId) -> Result<Block> {
            if block_id == 0 {
                Ok(self.sb_block.clone())
            } else {
                Ok(Block::new(block_id, Box::new([0u8; BLOCK_SIZE])))
            }
        }

        fn write_block(&self, _block: &Block) -> Result<()> {
            Ok(())
        }

        fn flush(&self) -> Result<()> {
            Ok(())
        }
        fn supports_reliable_flush(&self) -> bool {
            true
        }
    }

    fn make_test_fs(block_count: u32) -> Ext4 {
        let block_device = Arc::new(StubBlockDevice::with_block_count(block_count));
        make_test_fs_with_device(block_count, block_device)
    }

    fn make_test_fs_with_device(block_count: u32, block_device: Arc<dyn BlockDevice>) -> Ext4 {
        let block = block_device.read_block(0).unwrap();
        let sb = block.read_offset_as::<SuperBlock>(BASE_OFFSET);
        let allocation = crate::ext4::AllocationState::new().unwrap();
        Ext4 {
            block_device,
            metadata_cache: crate::ext4::MetadataBlockCache::new(16),
            cached_super_block: Box::new(crate::ext4::ShortSpinLock::new(sb)),
            orphan_index: spin::Mutex::new(crate::ext4::orphan::LegacyOrphanIndex::default()),
            orphan_index_valid: Arc::new(core::sync::atomic::AtomicBool::new(false)),
            cached_block_groups: Vec::new(),
            system_metadata_ranges: Vec::new(),
            inode_cache: crate::ext4::ShortSpinLock::new(crate::ext4::InodeCache::new(16)),
            mount_id: allocation.mount_id(),
            alloc_lock: spin::Mutex::new(allocation),
            namespace_lock: spin::Mutex::new(()),
            metadata_mutation_barrier: crate::ext4::MetadataMutationGate::new(),
            poisoned: spin::Mutex::new(None),
            delalloc_mapper_authority_issued: core::sync::atomic::AtomicBool::new(false),
            metadata_mode: crate::ext4::MetadataMutationMode::Direct(
                crate::ext4::journal_transaction::DirectTransactionCore::new(block_count as u64)
                    .unwrap(),
            ),
            write_barrier: true,
            direct_mount_reliable_flush: false,
            direct_restore_clean: false,
            inode_mutation_locks: (0..crate::ext4::INODE_MUTATION_LOCK_SHARDS)
                .map(|_| spin::Mutex::new(()))
                .collect(),
            prepare_stats: crate::ext4::PrepareStats::new(),
        }
    }

    struct RangeInitDevice {
        sb_block: Block,
        writes: AtomicUsize,
        flushes: AtomicUsize,
        fail_write_at: AtomicUsize,
        fail_flush: AtomicBool,
    }

    impl RangeInitDevice {
        fn new(block_count: u32) -> Self {
            let stub = StubBlockDevice::with_block_count(block_count);
            Self {
                sb_block: stub.sb_block,
                writes: AtomicUsize::new(0),
                flushes: AtomicUsize::new(0),
                fail_write_at: AtomicUsize::new(usize::MAX),
                fail_flush: AtomicBool::new(false),
            }
        }
    }

    impl BlockDevice for RangeInitDevice {
        fn read_block(&self, block_id: PBlockId) -> Result<Block> {
            if block_id == 0 {
                Ok(self.sb_block.clone())
            } else {
                Ok(Block::new(block_id, Box::new([0; BLOCK_SIZE])))
            }
        }

        fn write_block(&self, block: &Block) -> Result<()> {
            self.write_blocks(block.id, &block.data[..])
        }

        fn write_blocks(&self, _start: PBlockId, _data: &[u8]) -> Result<()> {
            let write = self.writes.fetch_add(1, Ordering::SeqCst);
            if write == self.fail_write_at.load(Ordering::SeqCst) {
                Err(Ext4Error::new(ErrCode::ENOMEM))
            } else {
                Ok(())
            }
        }

        fn flush(&self) -> Result<()> {
            self.flushes.fetch_add(1, Ordering::SeqCst);
            if self.fail_flush.load(Ordering::SeqCst) {
                Err(Ext4Error::new(ErrCode::EIO))
            } else {
                Ok(())
            }
        }

        fn supports_reliable_flush(&self) -> bool {
            true
        }
    }

    #[test]
    fn allocated_range_zero_failure_stops_before_flush() {
        let device = Arc::new(RangeInitDevice::new(128));
        device.fail_write_at.store(1, Ordering::SeqCst);
        let fs = make_test_fs_with_device(128, device.clone());
        let zeros = [0; DIRECT_RANGE_ZERO_CHUNK_BLOCKS * BLOCK_SIZE];

        let error = fs
            .initialize_allocated_range(32, DIRECT_RANGE_ZERO_CHUNK_BLOCKS * 2, &zeros)
            .unwrap_err();

        assert_eq!(error.code(), ErrCode::ENOMEM);
        assert_eq!(device.writes.load(Ordering::SeqCst), 2);
        assert_eq!(device.flushes.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn allocated_range_flush_failure_is_reported_after_all_zero_chunks() {
        let device = Arc::new(RangeInitDevice::new(128));
        device.fail_flush.store(true, Ordering::SeqCst);
        let fs = make_test_fs_with_device(128, device.clone());
        let zeros = [0; DIRECT_RANGE_ZERO_CHUNK_BLOCKS * BLOCK_SIZE];

        let error = fs
            .initialize_allocated_range(32, DIRECT_RANGE_ZERO_CHUNK_BLOCKS * 2, &zeros)
            .unwrap_err();

        assert_eq!(error.code(), ErrCode::EIO);
        assert_eq!(device.writes.load(Ordering::SeqCst), 2);
        assert_eq!(device.flushes.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn transactional_range_plan_filters_legacy_writes_before_transaction_gate() {
        let fs = make_test_fs(1024);
        let mut inode = Inode::default();
        inode.extent_init();
        let mut inode = InodeRef::new(2, Box::new(inode));

        assert!(fs
            .transactional_range_plan(&inode, 0, (DIRECT_RANGE_MIN_BLOCKS - 1) * BLOCK_SIZE)
            .unwrap()
            .is_none());
        assert!(fs
            .transactional_range_plan(&inode, 0, (DIRECT_RANGE_MAX_BLOCKS + 1) * BLOCK_SIZE)
            .unwrap()
            .is_none());
        assert!(fs
            .transactional_range_plan(&inode, 0, DIRECT_RANGE_MIN_BLOCKS * BLOCK_SIZE)
            .unwrap()
            .is_some());

        inode
            .inode
            .set_size((DIRECT_RANGE_MIN_BLOCKS * BLOCK_SIZE) as u64);
        assert!(fs
            .transactional_range_plan(&inode, 0, DIRECT_RANGE_MIN_BLOCKS * BLOCK_SIZE)
            .unwrap()
            .is_none());
    }

    #[test]
    fn transactional_range_plan_trims_one_mapped_prefix_block() {
        let fs = make_test_fs(1024);
        let mut inode = Inode::default();
        inode.extent_init();
        let mut inode = InodeRef::new(2, Box::new(inode));
        fs.stage_direct_append_extent(&mut inode, 0, 100, 16)
            .unwrap();

        let plan = fs
            .transactional_range_plan(&inode, 15 * BLOCK_SIZE + 3360, 16 * BLOCK_SIZE)
            .unwrap()
            .expect("mapped prefix must not force per-block allocation");

        assert_eq!(plan.start_lblock, 16);
        assert_eq!(plan.count, 16);
        assert_eq!(plan.preferred_first, Some(116));
    }

    #[test]
    fn read_extent_or_hole_zero_fills_only_missing_extent() {
        let fs = make_test_fs(16);
        let mut inode = Inode::default();
        inode.extent_init();
        let inode = InodeRef::new(2, Box::new(inode));
        let mut buf = [0x5a; 16];

        fs.read_extent_or_hole(&inode, 0, 0, &mut buf).unwrap();

        assert_eq!(buf, [0; 16]);
    }

    #[test]
    fn writer_retry_filters_own_release_but_observes_live_owner_departure() {
        use crate::ext4::MetadataWriterRetry;
        let fs = make_test_fs(16);
        let attempt = fs.lock_transactional_metadata_mutation().unwrap();
        drop(attempt);
        assert!(matches!(
            fs.prepare_metadata_writer_retry().unwrap(),
            MetadataWriterRetry::Retry
        ));

        let owner = fs.lock_direct_metadata_mutation().unwrap();
        let MetadataWriterRetry::Wait { observed, intent } =
            fs.prepare_metadata_writer_retry().unwrap()
        else {
            panic!("live gate owner must supply a wait");
        };
        assert_eq!(fs.metadata_mutation_generation(), observed);
        assert!(fs.metadata_mutation_barrier.try_read_view().is_err());
        drop(owner);
        assert_ne!(fs.metadata_mutation_generation(), observed);
        drop(intent);
        assert!(fs.metadata_mutation_barrier.try_read_view().is_ok());
        assert!(matches!(
            fs.prepare_metadata_writer_retry().unwrap(),
            MetadataWriterRetry::Retry
        ));

        fs.fail_stop_mutations();
        assert!(
            matches!(fs.prepare_metadata_writer_retry(), Err(error) if error.code() == ErrCode::EIO)
        );
    }

    #[test]
    fn writer_retry_does_not_sleep_after_journal_owner_already_left() {
        use crate::ext4::MetadataWriterRetry;
        let fs = make_test_fs(16);
        let operation = fs.transaction_start(1).unwrap();
        let MetadataWriterRetry::Wait { observed, intent } =
            fs.prepare_metadata_writer_retry().unwrap()
        else {
            panic!("live direct transaction must supply a wait");
        };
        assert!(
            intent.is_none(),
            "capacity wait must not close reader admission"
        );
        drop(operation);
        // A normal direct transaction is nested in a metadata guard. Its
        // later guard release supplies the scheduler notification.
        drop(fs.lock_direct_metadata_mutation().unwrap());
        assert_ne!(fs.metadata_mutation_generation(), observed);
        assert!(matches!(
            fs.prepare_metadata_writer_retry().unwrap(),
            MetadataWriterRetry::Retry
        ));
    }

    #[test]
    fn metadata_mutation_barrier_separates_direct_and_transactional_writers() {
        let fs = make_test_fs(16);
        let waker = Arc::new(CountingMetadataWaker {
            wakes: AtomicUsize::new(0),
        });
        fs.install_metadata_mutation_waker(waker.clone()).unwrap();

        let direct = fs.lock_direct_metadata_mutation().unwrap();
        let second_direct = fs.lock_direct_metadata_mutation().unwrap();
        assert_eq!(
            fs.lock_transactional_metadata_mutation()
                .expect_err("exclusive gate must not wait for direct owners")
                .code(),
            ErrCode::EAGAIN
        );
        drop(second_direct);
        assert_eq!(fs.metadata_mutation_generation(), 0);
        assert_eq!(waker.wakes.load(Ordering::SeqCst), 0);
        drop(direct);
        assert_eq!(fs.metadata_mutation_generation(), 1);
        assert_eq!(waker.wakes.load(Ordering::SeqCst), 1);

        let transaction = fs.lock_transactional_metadata_mutation().unwrap();
        assert_eq!(
            fs.lock_direct_metadata_mutation()
                .expect_err("direct gate must not wait for exclusive owner")
                .code(),
            ErrCode::EAGAIN
        );
        assert_eq!(
            fs.lock_transactional_metadata_mutation()
                .expect_err("second exclusive owner must be rejected")
                .code(),
            ErrCode::EAGAIN
        );
        drop(transaction);
        assert_eq!(fs.metadata_mutation_generation(), 2);
        assert_eq!(waker.wakes.load(Ordering::SeqCst), 2);
        drop(fs.lock_transactional_metadata_mutation().unwrap());
        drop(fs.lock_direct_metadata_mutation().unwrap());
        assert_eq!(fs.metadata_mutation_generation(), 4);
        assert_eq!(waker.wakes.load(Ordering::SeqCst), 4);
    }

    #[test]
    fn metadata_mutation_barrier_rejects_direct_count_overflow() {
        let fs = make_test_fs(16);
        fs.metadata_mutation_barrier.state.store(
            crate::ext4::METADATA_GATE_DIRECT_MAX,
            core::sync::atomic::Ordering::Relaxed,
        );
        assert_eq!(
            fs.lock_direct_metadata_mutation()
                .expect_err("direct count must not enter the exclusive bit")
                .code(),
            ErrCode::EIO
        );
        fs.metadata_mutation_barrier
            .state
            .store(0, core::sync::atomic::Ordering::Relaxed);
    }

    #[test]
    fn metadata_mutation_generation_wrap_and_fail_stop_are_observable() {
        let fs = make_test_fs(16);
        let waker = Arc::new(CountingMetadataWaker {
            wakes: AtomicUsize::new(0),
        });
        fs.install_metadata_mutation_waker(waker.clone()).unwrap();
        fs.metadata_mutation_barrier
            .generation
            .store(u64::MAX, Ordering::Relaxed);

        drop(fs.lock_transactional_metadata_mutation().unwrap());
        assert_eq!(fs.metadata_mutation_generation(), 0);
        assert_eq!(waker.wakes.load(Ordering::SeqCst), 1);

        fs.fail_stop_mutations();
        assert!(fs.metadata_mutations_terminal());
        assert_eq!(fs.metadata_mutation_generation(), 1);
        assert_eq!(waker.wakes.load(Ordering::SeqCst), 2);
        fs.fail_stop_mutations();
        assert_eq!(fs.metadata_mutation_generation(), 1);
        assert_eq!(waker.wakes.load(Ordering::SeqCst), 2);
    }

    #[test]
    fn metadata_mutation_waker_is_install_once() {
        let fs = make_test_fs(16);
        let first = Arc::new(CountingMetadataWaker {
            wakes: AtomicUsize::new(0),
        });
        fs.install_metadata_mutation_waker(first.clone()).unwrap();
        assert_eq!(
            fs.install_metadata_mutation_waker(Arc::new(CountingMetadataWaker {
                wakes: AtomicUsize::new(0),
            }))
            .unwrap_err()
            .code(),
            ErrCode::EINVAL
        );
        // Re-installing even the same object is a caller lifecycle error.
        assert_eq!(
            fs.install_metadata_mutation_waker(first)
                .unwrap_err()
                .code(),
            ErrCode::EINVAL
        );
    }

    #[test]
    fn transaction_wrapper_fail_stops_raw_core_writer_collision() {
        let fs = make_test_fs(16);
        let MetadataMutationMode::Direct(core) = &fs.metadata_mode else {
            panic!("fixture must use the direct transaction core");
        };
        let owner = core.start(1).unwrap();

        let error = match fs.transaction_start(1) {
            Err(error) => error,
            Ok(_) => panic!("core-writer collision must fail-stop"),
        };
        assert_eq!(error.code(), ErrCode::EIO);
        assert!(fs.metadata_mutations_terminal());
        owner.abort();
    }

    #[test]
    fn direct_range_wrapper_fail_stops_raw_core_writer_collision() {
        let fs = make_test_fs(16);
        let MetadataMutationMode::Direct(core) = &fs.metadata_mode else {
            panic!("fixture must use the direct transaction core");
        };
        let owner = core.start(1).unwrap();

        let error = match fs.transaction_start_direct_range(1) {
            Err(error) => error,
            Ok(_) => panic!("direct-range core-writer collision must fail-stop"),
        };
        assert_eq!(error.code(), ErrCode::EIO);
        assert!(fs.metadata_mutations_terminal());
        owner.abort();
    }

    #[test]
    fn metadata_mutation_barrier_allows_concurrent_direct_owners() {
        let fs = make_test_fs(16);
        let start = std::sync::Barrier::new(3);
        let release = std::sync::Barrier::new(3);
        let (sender, receiver) = std::sync::mpsc::channel();

        std::thread::scope(|scope| {
            for _ in 0..2 {
                let sender = sender.clone();
                let start = &start;
                let release = &release;
                let fs = &fs;
                scope.spawn(move || {
                    start.wait();
                    let guard = fs.lock_direct_metadata_mutation();
                    sender.send(guard.is_ok()).unwrap();
                    release.wait();
                    drop(guard);
                });
            }
            start.wait();
            assert!(receiver.recv().unwrap());
            assert!(receiver.recv().unwrap());
            assert_eq!(
                fs.lock_transactional_metadata_mutation()
                    .expect_err("both direct guards must remain live")
                    .code(),
                ErrCode::EAGAIN
            );
            release.wait();
        });
        drop(fs.lock_transactional_metadata_mutation().unwrap());
    }

    #[test]
    fn clean_delalloc_ledger_mutation_completes_before_concurrent_fail_stop() {
        let fs = Arc::new(make_test_fs(16));
        let (entered_tx, entered_rx) = std::sync::mpsc::sync_channel(0);
        let (continue_tx, continue_rx) = std::sync::mpsc::sync_channel(0);

        let mut lease = std::thread::scope(|scope| {
            let writer_fs = fs.clone();
            let writer = scope.spawn(move || {
                writer_fs.test_reserve_clean_delalloc_lease_with_hook(|| {
                    // The helper has both `alloc_lock` and `poisoned` here.
                    // Hold that exact linearization point until fail-stop has
                    // been started on another thread.
                    entered_tx.send(()).unwrap();
                    continue_rx.recv().unwrap();
                })
            });

            entered_rx.recv().unwrap();
            let poison_fs = fs.clone();
            let poisoner = scope.spawn(move || poison_fs.fail_stop_mutations());
            continue_tx.send(()).unwrap();

            let lease = writer
                .join()
                .expect("ledger writer must not panic")
                .expect("pre-admitted ledger update must win the race");
            poisoner
                .join()
                .expect("fail-stop must not wait on alloc_lock");
            lease
        });

        // The winning reservation is ordered before poison, but abandonment
        // after poison must leave its capacity unavailable for this mount.
        fs.abandon_delalloc_lease_after_fail_stop(&mut lease)
            .expect("post-poison owner must abandon the pre-admitted lease");
        let allocation = fs.alloc_lock.lock();
        assert_eq!(allocation.reserved_data_blocks, 1);
        assert_eq!(allocation.delalloc_claims.len(), 1);
    }

    #[test]
    fn clean_delalloc_ledger_mutation_rejects_after_fail_stop_without_releasing_capacity() {
        let fs = make_test_fs(16);
        let mut lease = fs
            .test_reserve_clean_delalloc_lease_with_hook(|| {})
            .expect("test fixture must create one in-memory lease");

        fs.fail_stop_mutations();
        assert_eq!(
            fs.test_release_clean_delalloc_lease(&mut lease, || {})
                .expect_err("poison must win before a later ledger release")
                .code(),
            ErrCode::EIO
        );
        assert!(lease.active);
        fs.abandon_delalloc_lease_after_fail_stop(&mut lease)
            .expect("failed post-poison release must terminalise by abandonment");

        let allocation = fs.alloc_lock.lock();
        assert_eq!(allocation.reserved_data_blocks, 1);
        assert_eq!(allocation.delalloc_claims.len(), 1);
    }

    #[test]
    fn empty_delalloc_release_is_a_noop_under_transactional_metadata_owner() {
        let fs = make_test_fs(16);
        let _transaction = fs
            .lock_transactional_metadata_mutation()
            .expect("fixture must acquire the transactional metadata owner");
        let mut empty: [&mut DelallocLease; 0] = [];

        fs.release_delalloc_lease_batch(&mut empty)
            .expect("an empty release must not enter the metadata gate");
    }

    #[test]
    fn nonempty_delalloc_release_preserves_capability_across_gate_contention() {
        let fs = make_test_fs(16);
        let mut lease = fs
            .test_reserve_clean_delalloc_lease_with_hook(|| {})
            .expect("fixture must reserve one delayed-allocation lease");
        let transaction = fs
            .lock_transactional_metadata_mutation()
            .expect("fixture must acquire the transactional metadata owner");

        assert_eq!(
            fs.release_delalloc_lease_batch(&mut [&mut lease])
                .expect_err("a real release must report gate contention")
                .code(),
            ErrCode::EAGAIN
        );
        assert!(lease.active, "EAGAIN must preserve exact lease ownership");

        drop(transaction);
        fs.release_delalloc_lease_batch(&mut [&mut lease])
            .expect("the preserved lease must release after gate progress");
        assert!(!lease.active);
    }

    #[test]
    fn projected_cancel_preserves_checkpoint_across_gate_contention() {
        let fs = make_test_fs(16);
        let inode_id: InodeId = 2;
        let before = super::super::extent::ExtentRightSpineProjection::test_empty(0);
        let after = super::super::extent::ExtentRightSpineProjection::test_empty(1);
        let mut data_lease = fs
            .test_reserve_clean_delalloc_lease_counts(1, 0)
            .expect("fixture must reserve the data lease");
        data_lease
            .bind_append_block_certificate(inode_id, 1, 0, 0)
            .expect("fresh data lease must accept its append certificate");
        let metadata_lease = fs
            .test_reserve_clean_delalloc_lease_counts(0, 1)
            .expect("fixture must reserve the projected metadata lease");
        let mut reservation = DelallocAppendBlockReservation {
            lease: data_lease,
            pool_checkpoint: Some(DelallocPoolCheckpoint {
                before: before.clone(),
                after: after.clone(),
                added_metadata_leases: 1,
            }),
            journal_credits_bound: DELALLOC_APPEND_MAX_JOURNAL_CREDITS,
        };
        let mut pool = DelallocExtentNodePool {
            inode_id,
            inode_generation: 1,
            projection: after.clone(),
            leases: vec![metadata_lease],
        };
        let transaction = fs
            .lock_transactional_metadata_mutation()
            .expect("fixture must acquire the transactional metadata owner");

        assert_eq!(
            fs.test_cancel_projected_delalloc_append_block(&mut reservation, &mut pool)
                .expect_err("cancel must report gate contention")
                .code(),
            ErrCode::EAGAIN
        );
        assert!(reservation.lease.active);
        assert_eq!(pool.projection, after);
        assert_eq!(pool.leases.len(), 1);
        assert!(pool.leases[0].active);

        drop(transaction);
        fs.test_cancel_projected_delalloc_append_block(&mut reservation, &mut pool)
            .expect("the intact checkpoint must cancel after gate progress");
        assert!(!reservation.lease.active);
        assert!(reservation.pool_checkpoint.is_none());
        assert_eq!(pool.projection, before);
        assert!(pool.leases.is_empty());
    }

    #[test]
    fn projected_local_rollback_consumes_all_leases_in_healthy_domain() {
        let fs = make_test_fs(16);
        let mut data = fs
            .test_reserve_clean_delalloc_lease_counts(1, 0)
            .expect("fixture must reserve data");
        let mut metadata = fs
            .test_reserve_clean_delalloc_lease_counts(0, 1)
            .expect("fixture must reserve metadata");
        let _direct = fs
            .lock_direct_metadata_mutation()
            .expect("fixture must enter the direct domain");

        let allocation_failure = crate::test_allocator::FailureScope::new(0);
        let result =
            fs.rollback_projected_delalloc_leases_in_direct_domain(&mut [&mut data, &mut metadata]);
        let allocation_attempts = allocation_failure.attempts();
        drop(allocation_failure);
        result.expect("healthy in-domain rollback must release the whole local set");
        assert_eq!(allocation_attempts, 0);
        assert!(!data.active);
        assert!(!metadata.active);
    }

    #[test]
    fn projected_local_rollback_abandons_all_leases_after_concurrent_fail_stop() {
        let fs = make_test_fs(16);
        let mut data = fs
            .test_reserve_clean_delalloc_lease_counts(1, 0)
            .expect("fixture must reserve data");
        let mut metadata = fs
            .test_reserve_clean_delalloc_lease_counts(0, 1)
            .expect("fixture must reserve metadata");
        let _direct = fs
            .lock_direct_metadata_mutation()
            .expect("fixture must enter the direct domain");
        fs.fail_stop_mutations();

        assert_eq!(
            fs.rollback_projected_delalloc_leases_in_direct_domain(
                &mut [&mut data, &mut metadata,]
            )
            .expect_err("terminal rollback reports the fail-stop")
            .code(),
            ErrCode::EIO
        );
        assert!(!data.active);
        assert!(!metadata.active);
    }

    #[test]
    fn append_scratch_allocation_failure_preserves_reservation_for_retry() {
        use crate::ext4::journal_transaction::{JournalContext, JournalTransactionCore};

        let device = Arc::new(RangeInitDevice::new(64));
        let mut fs = make_test_fs_with_device(64, device.clone());
        let logical_blocks: Vec<PBlockId> = (32..48).collect();
        let context = JournalContext {
            superblock: crate::jbd2::Superblock {
                block_size: BLOCK_SIZE as u32,
                max_len: logical_blocks.len() as u32,
                first: 1,
                sequence: 1,
                start: 0,
                errno: 0,
                features: crate::jbd2::Features::validate(0, 0, 0).unwrap(),
                uuid: [0; 16],
                checksum_type: 0,
            },
            journal_blocks: Arc::new(logical_blocks.iter().copied().collect()),
            logical_blocks: logical_blocks.into(),
            target_blocks: 64,
            head: 1,
            superblock_image: Box::new([0; 1024]),
        };
        fs.metadata_mode =
            MetadataMutationMode::Journal(JournalTransactionCore::new(context).unwrap());
        let mut lease = fs.test_reserve_clean_delalloc_lease_counts(1, 0).unwrap();
        lease.bind_append_block_certificate(2, 1, 0, 0).unwrap();
        let mut reservation = DelallocAppendBlockReservation::new(lease);
        let identity = reservation.lease.id;
        let certificate = reservation.lease.append_block_certificate;
        let authority = DelallocAppendMapperAuthority {
            mount_generation: fs.delalloc_mount_generation(),
        };
        let payload = [0xa5; BLOCK_SIZE];
        // Stop after scratch preparation: no synthetic inode/journal I/O is
        // needed to prove this new failure leaves the exact capability live.
        let gate = fs.lock_transactional_metadata_mutation().unwrap();
        let scope = crate::test_allocator::FailureScope::new(0);
        let result = fs.submit_delalloc_append_block_authorized(
            &authority,
            &mut reservation,
            &payload,
            BLOCK_SIZE as u64,
            None,
        );
        let attempts = scope.attempts();
        drop(scope);
        assert_eq!(
            result,
            DelallocAppendBlockSubmitOutcome::RetryableNotPublished(ErrCode::ENOMEM)
        );
        assert_eq!(attempts, 1);
        assert!(reservation.lease.active);
        assert_eq!(reservation.lease.id, identity);
        assert_eq!(reservation.lease.append_block_certificate, certificate);
        assert_eq!(fs.alloc_lock.lock().reserved_data_blocks, 1);
        assert!(fs.poisoned.lock().is_none());
        // The same reservation now passes allocation and reaches the existing
        // retryable gate contention, rather than becoming consumed/terminal.
        assert_eq!(
            fs.submit_delalloc_append_block_authorized(
                &authority,
                &mut reservation,
                &payload,
                BLOCK_SIZE as u64,
                None,
            ),
            DelallocAppendBlockSubmitOutcome::RetryableNotPublished(ErrCode::EAGAIN)
        );
        assert!(reservation.lease.active);
        assert_eq!(reservation.lease.id, identity);
        assert_eq!(device.writes.load(Ordering::SeqCst), 0);
        assert_eq!(device.flushes.load(Ordering::SeqCst), 0);
        drop(gate);
        fs.test_release_clean_delalloc_lease(&mut reservation.lease, || {})
            .unwrap();
        assert!(!reservation.lease.active);
        assert_eq!(fs.alloc_lock.lock().reserved_data_blocks, 0);
    }

    #[test]
    fn foreign_mapper_authority_never_terminalises_another_mount_reservation() {
        let fs_a = make_test_fs(16);
        let fs_b = make_test_fs(16);
        let authority_a = DelallocAppendMapperAuthority {
            mount_generation: fs_a.delalloc_mount_generation(),
        };
        let lease_b = fs_b
            .test_reserve_clean_delalloc_lease_with_hook(|| {})
            .expect("fixture B must reserve one exact lease");
        let mut reservation_b = DelallocAppendBlockReservation::new(lease_b);

        let outcome = fs_a.submit_delalloc_append_block_authorized(
            &authority_a,
            &mut reservation_b,
            &[0u8; BLOCK_SIZE],
            BLOCK_SIZE as u64,
            None,
        );
        assert_eq!(
            outcome,
            DelallocAppendBlockSubmitOutcome::RetryableNotPublished(ErrCode::EINVAL)
        );
        assert!(reservation_b.lease.active);

        fs_a.fail_stop_mutations();
        assert_eq!(
            fs_a.terminalize_delalloc_append_block_authorized_after_fail_stop(
                &authority_a,
                &mut reservation_b,
            )
            .unwrap_err()
            .code(),
            ErrCode::EINVAL
        );
        assert!(reservation_b.lease.active);
        fs_b.test_release_clean_delalloc_lease(&mut reservation_b.lease, || {})
            .expect("source mount must retain normal release authority");
    }

    #[test]
    fn fail_stop_while_holding_direct_gate_and_allocator_does_not_deadlock_lease_release() {
        let fs = Arc::new(make_test_fs(16));
        let mut lease = fs
            .test_reserve_clean_delalloc_lease_with_hook(|| {})
            .expect("test fixture must create one in-memory lease");
        let (holder_ready_tx, holder_ready_rx) = std::sync::mpsc::sync_channel(0);
        let (poison_now_tx, poison_now_rx) = std::sync::mpsc::sync_channel(0);
        let (release_started_tx, release_started_rx) = std::sync::mpsc::sync_channel(0);

        let release_result = {
            let lease_ref = &mut lease;
            std::thread::scope(|scope| {
                let holder_fs = fs.clone();
                let holder = scope.spawn(move || {
                    let _direct = holder_fs
                        .lock_direct_metadata_mutation()
                        .expect("direct fixture gate must admit its first holder");
                    let _allocation = holder_fs.alloc_lock.lock();
                    holder_ready_tx.send(()).unwrap();
                    poison_now_rx.recv().unwrap();
                    // This is the historical ABBA trigger: fail-stop is invoked
                    // while the direct gate and allocator are both owned.
                    holder_fs.fail_stop_mutations();
                });

                holder_ready_rx.recv().unwrap();
                let release_fs = fs.clone();
                let releaser = scope.spawn(move || {
                    let _direct = release_fs
                        .lock_direct_metadata_mutation()
                        .expect("direct writers must remain mutually compatible");
                    release_started_tx.send(()).unwrap();
                    release_fs.test_release_clean_delalloc_lease(lease_ref, || {})
                });

                release_started_rx.recv().unwrap();
                poison_now_tx.send(()).unwrap();
                holder.join().expect("fail-stop must not self-deadlock");
                releaser
                    .join()
                    .expect("post-poison lease release must return")
            })
        };

        assert_eq!(
            release_result
                .expect_err("release after fail-stop must not restore capacity")
                .code(),
            ErrCode::EIO
        );
        assert!(lease.active);
        fs.abandon_delalloc_lease_after_fail_stop(&mut lease)
            .expect("post-poison release owner must abandon its live lease");
    }

    #[test]
    fn clean_delalloc_release_linearizes_before_a_waiting_fail_stop() {
        let fs = Arc::new(make_test_fs(16));
        let mut lease = fs
            .test_reserve_clean_delalloc_lease_with_hook(|| {})
            .expect("test fixture must create one in-memory lease");
        let (release_entered_tx, release_entered_rx) = std::sync::mpsc::sync_channel(0);
        let (release_continue_tx, release_continue_rx) = std::sync::mpsc::sync_channel(0);
        let (poison_requested_tx, poison_requested_rx) = std::sync::mpsc::sync_channel(0);

        std::thread::scope(|scope| {
            let release_fs = fs.clone();
            let lease_ref = &mut lease;
            let releaser = scope.spawn(move || {
                release_fs.test_release_clean_delalloc_lease(lease_ref, || {
                    release_entered_tx.send(()).unwrap();
                    release_continue_rx.recv().unwrap();
                })
            });

            release_entered_rx.recv().unwrap();
            let poison_fs = fs.clone();
            let poisoner = scope.spawn(move || {
                poison_fs.test_fail_stop_mutations_before_poison_lock(|| {
                    poison_requested_tx.send(()).unwrap();
                });
            });

            // The release hook still holds both `alloc_lock` and `poisoned`.
            // Therefore this signal proves the fail-stop thread is about to
            // contend on the latter lock, but cannot have won it yet.
            poison_requested_rx.recv().unwrap();
            release_continue_tx.send(()).unwrap();
            releaser
                .join()
                .expect("release thread must not panic")
                .expect("release must linearize before the waiting fail-stop");
            poisoner
                .join()
                .expect("fail-stop must complete after release");
        });

        assert!(!lease.active);
        let allocation = fs.alloc_lock.lock();
        assert_eq!(allocation.reserved_data_blocks, 0);
        assert!(allocation.delalloc_claims.is_empty());
    }

    #[test]
    fn fail_stop_inside_transactional_gate_does_not_self_deadlock_or_reopen_release() {
        let fs = make_test_fs(16);
        let mut lease = fs
            .test_reserve_clean_delalloc_lease_with_hook(|| {})
            .expect("test fixture must create one in-memory lease");

        let transaction = fs
            .lock_transactional_metadata_mutation()
            .expect("test fixture must admit its transaction owner");
        fs.fail_stop_mutations();
        assert_eq!(
            fs.lock_direct_metadata_mutation()
                .expect_err("transaction gate must still reject a direct release owner")
                .code(),
            ErrCode::EAGAIN
        );
        drop(transaction);

        assert_eq!(
            fs.test_release_clean_delalloc_lease(&mut lease, || {})
                .expect_err("release after the transaction-gate fail-stop must be rejected")
                .code(),
            ErrCode::EIO
        );
        fs.abandon_delalloc_lease_after_fail_stop(&mut lease)
            .expect("post-transaction fail-stop owner must abandon its lease");
    }

    #[test]
    fn read_extent_or_hole_propagates_extent_corruption() {
        let fs = make_test_fs(16);
        let inode = InodeRef::new(2, Box::new(Inode::default()));
        let mut buf = [0x5a; 16];

        let err = fs
            .read_extent_or_hole(&inode, 0, 0, &mut buf)
            .expect_err("invalid extent root must not be treated as a hole");

        assert_eq!(err.code(), ErrCode::EIO);
        assert_eq!(buf, [0x5a; 16]);
    }

    const TEST_BLOCK_COUNT: usize = 16;
    const TEST_BLOCK_BITMAP: PBlockId = 2;
    const TEST_INODE_BITMAP: PBlockId = 3;
    const TEST_INODE_TABLE: PBlockId = 4;
    const TEST_XATTR_BLOCK: PBlockId = 5;
    const TEST_INITIAL_FREE_BLOCKS: u64 = (TEST_BLOCK_COUNT as u64) - 5;

    struct FailingBlockDevice {
        blocks: spin::Mutex<BTreeMap<PBlockId, Block>>,
        fail_reads: spin::Mutex<Vec<PBlockId>>,
        fail_writes: spin::Mutex<Vec<PBlockId>>,
        flush_capability_queries: core::sync::atomic::AtomicUsize,
    }

    impl FailingBlockDevice {
        fn new() -> Self {
            let mut blocks = BTreeMap::new();
            for block_id in 0..TEST_BLOCK_COUNT as PBlockId {
                blocks.insert(block_id, Block::new(block_id, Box::new([0u8; BLOCK_SIZE])));
            }

            let mut sb_block = blocks.remove(&0).unwrap();
            Self::write_u32(&mut sb_block, BASE_OFFSET, 16);
            Self::write_u32(&mut sb_block, BASE_OFFSET + 4, TEST_BLOCK_COUNT as u32);
            Self::write_u32(
                &mut sb_block,
                BASE_OFFSET + 12,
                TEST_INITIAL_FREE_BLOCKS as u32,
            );
            Self::write_u32(&mut sb_block, BASE_OFFSET + 16, 15);
            Self::write_u32(&mut sb_block, BASE_OFFSET + 20, 0);
            Self::write_u32(&mut sb_block, BASE_OFFSET + 24, 2);
            Self::write_u32(&mut sb_block, BASE_OFFSET + 28, 2);
            Self::write_u32(&mut sb_block, BASE_OFFSET + 32, TEST_BLOCK_COUNT as u32);
            Self::write_u32(&mut sb_block, BASE_OFFSET + 36, TEST_BLOCK_COUNT as u32);
            Self::write_u32(&mut sb_block, BASE_OFFSET + 40, 16);
            Self::write_u16(&mut sb_block, BASE_OFFSET + 56, 0xef53);
            Self::write_u32(&mut sb_block, BASE_OFFSET + 84, 1);
            Self::write_u16(&mut sb_block, BASE_OFFSET + 88, SB_GOOD_INODE_SIZE as u16);
            Self::write_u16(&mut sb_block, BASE_OFFSET + 254, SB_GOOD_DESC_SIZE as u16);
            blocks.insert(0, sb_block);

            let mut bgdt = blocks.remove(&1).unwrap();
            Self::write_u32(&mut bgdt, 0, TEST_BLOCK_BITMAP as u32);
            Self::write_u32(&mut bgdt, 4, TEST_INODE_BITMAP as u32);
            Self::write_u32(&mut bgdt, 8, TEST_INODE_TABLE as u32);
            Self::write_u16(&mut bgdt, 12, TEST_INITIAL_FREE_BLOCKS as u16);
            Self::write_u16(&mut bgdt, 14, 15);
            blocks.insert(1, bgdt);

            let mut bitmap = blocks.remove(&TEST_BLOCK_BITMAP).unwrap();
            bitmap.data[0] = 0b0001_1111;
            blocks.insert(TEST_BLOCK_BITMAP, bitmap);

            let mut inode_bitmap = blocks.remove(&TEST_INODE_BITMAP).unwrap();
            inode_bitmap.data[0] = 0b0000_0010;
            blocks.insert(TEST_INODE_BITMAP, inode_bitmap);

            let mut inode_table = blocks.remove(&TEST_INODE_TABLE).unwrap();
            let mut inode = Inode::default();
            inode.set_mode(InodeMode::from_type_and_perm(
                FileType::RegularFile,
                InodeMode::from_bits_retain(0o644),
            ));
            inode.set_link_count(1);
            inode_table.write_offset_as(SB_GOOD_INODE_SIZE, &inode);
            blocks.insert(TEST_INODE_TABLE, inode_table);

            Self {
                blocks: spin::Mutex::new(blocks),
                fail_reads: spin::Mutex::new(Vec::new()),
                fail_writes: spin::Mutex::new(Vec::new()),
                flush_capability_queries: core::sync::atomic::AtomicUsize::new(0),
            }
        }

        fn write_u16(block: &mut Block, offset: usize, value: u16) {
            block.write_offset(offset, &value.to_le_bytes());
        }

        fn write_u32(block: &mut Block, offset: usize, value: u32) {
            block.write_offset(offset, &value.to_le_bytes());
        }

        fn fail_once_on_read(&self, block_id: PBlockId) {
            self.fail_reads.lock().push(block_id);
        }

        fn fail_once_on_write(&self, block_id: PBlockId) {
            self.fail_writes.lock().push(block_id);
        }

        fn take_failure(list: &mut Vec<PBlockId>, block_id: PBlockId) -> bool {
            if let Some(pos) = list.iter().position(|&id| id == block_id) {
                list.remove(pos);
                true
            } else {
                false
            }
        }

        fn block_bitmap_bit_is_set(&self, bit: usize) -> bool {
            let blocks = self.blocks.lock();
            let block = blocks.get(&TEST_BLOCK_BITMAP).unwrap();
            (block.data[bit / 8] & (1 << (bit % 8))) != 0
        }

        fn bg_free_blocks(&self) -> u64 {
            let blocks = self.blocks.lock();
            let block = blocks.get(&1).unwrap();
            u16::from_le_bytes(block.data[12..14].try_into().unwrap()) as u64
        }

        fn sb_free_blocks(&self) -> u64 {
            let blocks = self.blocks.lock();
            let block = blocks.get(&0).unwrap();
            u32::from_le_bytes(
                block.data[BASE_OFFSET + 12..BASE_OFFSET + 16]
                    .try_into()
                    .unwrap(),
            ) as u64
        }

        fn disk_inode_xattr_block(&self) -> PBlockId {
            let blocks = self.blocks.lock();
            let block = blocks.get(&TEST_INODE_TABLE).unwrap();
            let inode: Inode = block.read_offset_as(SB_GOOD_INODE_SIZE);
            inode.xattr_block()
        }

        fn fill_block(&self, block_id: PBlockId, byte: u8) {
            self.blocks
                .lock()
                .get_mut(&block_id)
                .unwrap()
                .data
                .fill(byte);
        }

        fn block_is_zero(&self, block_id: PBlockId) -> bool {
            self.blocks
                .lock()
                .get(&block_id)
                .unwrap()
                .data
                .iter()
                .all(|byte| *byte == 0)
        }
    }

    impl BlockDevice for FailingBlockDevice {
        fn read_block(&self, block_id: PBlockId) -> Result<Block> {
            if Self::take_failure(&mut self.fail_reads.lock(), block_id) {
                return Err(Ext4Error::new(ErrCode::EIO));
            }
            self.blocks
                .lock()
                .get(&block_id)
                .cloned()
                .ok_or_else(|| Ext4Error::new(ErrCode::EIO))
        }

        fn write_block(&self, block: &Block) -> Result<()> {
            if Self::take_failure(&mut self.fail_writes.lock(), block.id) {
                return Err(Ext4Error::new(ErrCode::EIO));
            }
            self.blocks.lock().insert(block.id, block.clone());
            Ok(())
        }

        fn flush(&self) -> Result<()> {
            Ok(())
        }
        fn supports_reliable_flush(&self) -> bool {
            self.flush_capability_queries
                .fetch_add(1, core::sync::atomic::Ordering::Relaxed);
            true
        }
    }

    fn load_failing_test_fs() -> (Arc<FailingBlockDevice>, Ext4) {
        let block_device = Arc::new(FailingBlockDevice::new());
        let mut fs = Ext4::load(block_device.clone()).unwrap();
        fs.initialize_direct().unwrap();
        (block_device, fs)
    }

    #[test]
    fn nojournal_inline_cached_admission_does_not_read_or_wait_for_capacity() {
        let (device, fs) = load_failing_test_fs();
        let inode_num = 2;
        {
            let mut blocks = device.blocks.lock();
            let table = blocks.get_mut(&TEST_INODE_TABLE).unwrap();
            let mut inode: Inode = table.read_offset_as(SB_GOOD_INODE_SIZE);
            inode.extent_init();
            table.write_offset_as(SB_GOOD_INODE_SIZE, &inode);
        }
        fs.inode_cache.lock().invalidate(inode_num);
        fs.metadata_cache.invalidate(TEST_INODE_TABLE);
        device.fail_once_on_read(TEST_INODE_TABLE);
        assert!(fs
            .try_reserve_nojournal_inline_block_cached(inode_num, 0)
            .unwrap()
            .is_none());
        assert_eq!(
            fs.reserve_nojournal_inline_block(inode_num, 0)
                .unwrap_err()
                .code(),
            ErrCode::EIO,
            "the cache-only miss must leave the injected device read unconsumed"
        );

        fs.getattr(inode_num).unwrap();
        let capability_queries = || {
            device
                .flush_capability_queries
                .load(core::sync::atomic::Ordering::Relaxed)
        };
        let before_queries = capability_queries();
        {
            let _busy = fs.alloc_lock.lock();
            assert_eq!(
                fs.try_reserve_nojournal_inline_block_cached(inode_num, 0)
                    .unwrap_err()
                    .code(),
                ErrCode::EAGAIN,
            );
        }
        let before = fs.super_block_for_stat().unwrap().1;
        device.fail_once_on_read(TEST_INODE_TABLE);
        let mut reservation = fs
            .try_reserve_nojournal_inline_block_cached(inode_num, 0)
            .unwrap()
            .unwrap();
        assert_eq!(fs.super_block_for_stat().unwrap().1, before - 1);
        assert_eq!(
            fs.try_reserve_nojournal_inline_block_cached(inode_num, 0)
                .unwrap_err()
                .code(),
            ErrCode::EEXIST,
        );
        fs.cancel_nojournal_inline_block(&mut reservation).unwrap();
        assert_eq!(fs.super_block_for_stat().unwrap().1, before);
        assert_eq!(device.fail_reads.lock().as_slice(), &[TEST_INODE_TABLE]);
        assert_eq!(capability_queries(), before_queries);
    }

    #[test]
    fn nojournal_append_rejects_zero_capacity_inline_root() {
        let (device, fs) = load_failing_test_fs();
        {
            let mut blocks = device.blocks.lock();
            let table = blocks.get_mut(&TEST_INODE_TABLE).unwrap();
            let mut inode: Inode = table.read_offset_as(SB_GOOD_INODE_SIZE);
            inode.extent_init();
            *inode.extent_root_mut().header_mut() = ExtentHeader::new(0, 0, 0, 0);
            table.write_offset_as(SB_GOOD_INODE_SIZE, &inode);
        }
        fs.inode_cache.lock().invalidate(2);
        fs.metadata_cache.invalidate(TEST_INODE_TABLE);

        assert_eq!(
            fs.reserve_nojournal_append_block(2, 0).unwrap_err().code(),
            ErrCode::EIO,
        );
    }

    #[test]
    fn nojournal_append_promotes_full_root_and_keeps_later_page_promises() {
        check_nojournal_append_promotion([5, 7, 9, 11], false);
    }

    #[test]
    fn nojournal_append_can_promote_after_an_earlier_batch_merges() {
        check_nojournal_append_promotion([7, 9, 11, 5], true);
    }

    fn check_nojournal_append_promotion(homes: [PBlockId; 4], merge_first: bool) {
        let device = Arc::new(FailingBlockDevice::new());
        {
            let mut blocks = device.blocks.lock();
            let table = blocks.get_mut(&TEST_INODE_TABLE).unwrap();
            let mut inode: Inode = table.read_offset_as(SB_GOOD_INODE_SIZE);
            inode.extent_init();
            inode.set_size(4 * BLOCK_SIZE as u64);
            inode.set_fs_block_count(4);
            let mut root = inode.extent_root_mut();
            for (logical, home) in homes.into_iter().enumerate() {
                *root.fake_extent_mut_at(logical) = Extent::new(logical as u32, home, 1).into();
            }
            root.header_mut().set_entries_count(4);
            table.write_offset_as(SB_GOOD_INODE_SIZE, &inode);
            let bitmap = blocks.get_mut(&TEST_BLOCK_BITMAP).unwrap();
            for home in homes.map(|home| home as usize) {
                bitmap.data[home / 8] |= 1 << (home % 8);
            }
            let group = blocks.get_mut(&1).unwrap();
            FailingBlockDevice::write_u16(group, 12, (TEST_INITIAL_FREE_BLOCKS - 4) as u16);
            let superblock = blocks.get_mut(&0).unwrap();
            FailingBlockDevice::write_u32(
                superblock,
                BASE_OFFSET + 12,
                (TEST_INITIAL_FREE_BLOCKS - 4) as u32,
            );
        }
        let mut fs = Ext4::load(device.clone()).unwrap();
        fs.initialize_direct().unwrap();
        let mut reservations: Vec<_> = (4..7)
            .map(|logical| fs.reserve_nojournal_append_block(2, logical).unwrap())
            .collect();
        let data = [0x67; BLOCK_SIZE];
        let batches: &[usize] = if merge_first { &[1, 1, 1] } else { &[2, 1] };
        let mut written = 0;
        for &count in batches {
            let old_size = (4 + written) as u64 * BLOCK_SIZE as u64;
            let mut pages: Vec<_> = reservations[written..written + count]
                .iter_mut()
                .map(|reservation| (&data, reservation))
                .collect();
            fs.write_nojournal_inline_blocks(
                2,
                &mut pages,
                old_size,
                None,
                old_size + count as u64 * BLOCK_SIZE as u64,
                crate::InodeTimeUpdate {
                    atime: Some((50 + written as u32).into()),
                    mtime: Some((100 + written as u32).into()),
                    ctime: Some((200 + written as u32).into()),
                },
            )
            .unwrap();
            let updated = fs.read_inode(2).unwrap();
            assert_eq!(updated.inode.atime(), (50 + written as u32).into());
            assert_eq!(updated.inode.mtime(), (100 + written as u32).into());
            assert_eq!(updated.inode.ctime(), (200 + written as u32).into());
            written += count;
            let root = updated.inode.extent_root();
            let header = root.header();
            let promoted = !merge_first || written > 1;
            assert_eq!(header.depth(), u16::from(promoted));
            assert_eq!(header.entries_count(), if promoted { 1 } else { 4 });
            assert_eq!(
                updated.inode.fs_block_count(),
                (4 + written) as u64 + u64::from(promoted),
            );
        }
        assert_eq!(
            fs.super_block_for_stat().unwrap().1,
            TEST_INITIAL_FREE_BLOCKS - 8,
        );
        let mut read = [0; BLOCK_SIZE];
        for logical in 4..7 {
            assert_eq!(
                fs.read(2, logical * BLOCK_SIZE, &mut read).unwrap(),
                BLOCK_SIZE,
            );
            assert_eq!(read, data);
        }
    }

    fn assert_xattr_alloc_rolled_back(fs: &Ext4, block_device: &FailingBlockDevice) {
        assert!(!block_device.block_bitmap_bit_is_set(TEST_XATTR_BLOCK as usize));
        assert_eq!(block_device.bg_free_blocks(), TEST_INITIAL_FREE_BLOCKS);
        assert_eq!(block_device.sb_free_blocks(), TEST_INITIAL_FREE_BLOCKS);
        assert_eq!(
            fs.read_block_group(0).unwrap().desc.get_free_blocks_count(),
            TEST_INITIAL_FREE_BLOCKS
        );
        assert_eq!(
            fs.read_super_block_cached().free_blocks_count(),
            TEST_INITIAL_FREE_BLOCKS
        );
        assert_eq!(block_device.disk_inode_xattr_block(), 0);
    }

    fn assert_allocation_state(
        fs: &Ext4,
        block_device: &FailingBlockDevice,
        allocated: bool,
        free_blocks: u64,
    ) {
        assert_eq!(
            block_device.block_bitmap_bit_is_set(TEST_XATTR_BLOCK as usize),
            allocated
        );
        assert_eq!(block_device.bg_free_blocks(), free_blocks);
        assert_eq!(block_device.sb_free_blocks(), free_blocks);
        assert_eq!(
            fs.read_block_group(0).unwrap().desc.get_free_blocks_count(),
            free_blocks
        );
        assert_eq!(
            fs.read_super_block_cached().free_blocks_count(),
            free_blocks
        );
    }

    #[test]
    fn setxattr_initializes_new_block_without_reading_previous_contents() {
        for warm_cache in [false, true] {
            let (block_device, fs) = load_failing_test_fs();
            block_device.fill_block(TEST_XATTR_BLOCK, 0xa5);
            if warm_cache {
                // Reusing a cached home must replace its previous owner's image.
                assert_eq!(fs.read_block(TEST_XATTR_BLOCK).unwrap().data[0], 0xa5);
            }
            block_device.fail_once_on_read(TEST_XATTR_BLOCK);

            fs.setxattr_with_flags(2, b"user.initialized", b"value", false, false)
                .unwrap();

            // The injected read error is still armed: initializing a fresh claim
            // must never need its prior disk contents.
            assert!(block_device.fail_reads.lock().contains(&TEST_XATTR_BLOCK));
            assert_allocation_state(&fs, &block_device, true, TEST_INITIAL_FREE_BLOCKS - 1);
            assert_eq!(block_device.disk_inode_xattr_block(), TEST_XATTR_BLOCK);
            assert!(!fs.metadata_mutations_terminal());
            assert_eq!(
                block_device
                    .read_block(TEST_XATTR_BLOCK)
                    .unwrap_err()
                    .code(),
                ErrCode::EIO
            );
            let mut value = [0; 5];
            assert_eq!(fs.getxattr(2, b"user.initialized", &mut value).unwrap(), 5);
            assert_eq!(&value, b"value");
        }
    }

    #[test]
    fn setxattr_rolls_back_when_new_xattr_block_write_fails() {
        let (block_device, fs) = load_failing_test_fs();
        block_device.fail_once_on_write(TEST_XATTR_BLOCK);

        let err = fs
            .setxattr_with_flags(2, b"user.rollback", b"value", false, false)
            .unwrap_err();

        assert_eq!(err.code(), ErrCode::EIO);
        assert_xattr_alloc_rolled_back(&fs, &block_device);
    }

    #[test]
    fn setxattr_retains_claim_and_fail_stops_when_inode_write_is_uncertain() {
        let (block_device, fs) = load_failing_test_fs();
        block_device.fail_once_on_write(TEST_INODE_TABLE);

        let err = fs
            .setxattr_with_flags(2, b"user.rollback", b"value", false, false)
            .unwrap_err();

        assert_eq!(err.code(), ErrCode::EIO);
        // A device error cannot prove the inode write did not reach disk. Keep
        // the new claim even though this particular device failed beforehand.
        assert_allocation_state(&fs, &block_device, true, TEST_INITIAL_FREE_BLOCKS - 1);
        assert_eq!(block_device.disk_inode_xattr_block(), 0);
        assert!(fs.metadata_mutations_terminal());
        assert!(fs.setxattr(2, b"user.retry", b"unsafe").is_err());
        assert_allocation_state(&fs, &block_device, true, TEST_INITIAL_FREE_BLOCKS - 1);
    }

    #[test]
    fn setxattr_rolls_back_when_new_xattr_does_not_fit() {
        let (block_device, fs) = load_failing_test_fs();
        let value = vec![0x5au8; BLOCK_SIZE];

        let err = fs
            .setxattr_with_flags(2, b"user.rollback", &value, false, false)
            .unwrap_err();

        assert_eq!(err.code(), ErrCode::ENOSPC);
        assert_xattr_alloc_rolled_back(&fs, &block_device);
    }

    #[test]
    fn publication_uses_the_changed_descriptor_block_and_each_groups_table() {
        use crate::ext4::ShortSpinLock;
        use crate::ext4_defs::{AsBytes, BlockGroupDesc};

        let mut fs = make_test_fs(8192);
        let sb = SuperBlock::validation_fixture();
        *fs.cached_super_block.lock() = sb;
        let per_block = BLOCK_SIZE / sb.desc_size();
        let last_group = per_block + 1;
        let mut tail = Box::new([0; BLOCK_SIZE]);
        for group in 0..=last_group {
            let mut bytes = [0u8; 64];
            // The table field is at byte eight. Keep neighboring groups
            // physically disjoint and in descending disk order.
            let table = 4096 - group as u32 * 32;
            bytes[8..12].copy_from_slice(&table.to_le_bytes());
            let mut desc = BlockGroupDesc::from_bytes(&bytes);
            fs.cached_block_groups.push(ShortSpinLock::new(desc));
            if group >= per_block {
                desc.set_free_blocks_count(7);
                let offset = (group - per_block) * sb.desc_size();
                tail[offset..offset + sb.desc_size()].copy_from_slice(desc.to_bytes());
            }
        }
        let previous = last_group as u32 * sb.inodes_per_group();
        let changed = previous + sb.inodes_per_group();
        let neighbor = changed - 1;
        // Compare the same slot in two different groups and two adjacent
        // slots in the last block. Only the last byte of one inode changes.
        // Invalid cache keys must be discarded without reusing the last table.
        for id in [0, previous, neighbor, changed, changed + 1] {
            fs.inode_cache
                .lock()
                .insert(InodeRef::new(id, Box::default()));
        }
        let mut image = Box::new([0; BLOCK_SIZE]);
        for slot in image.chunks_exact_mut(sb.inode_size()) {
            slot.copy_from_slice(Inode::default().to_bytes());
        }
        image[BLOCK_SIZE - 1] ^= 1;
        let mut tx = fs.transaction_start(2).unwrap();
        tx.stage(2, tail).unwrap();
        tx.stage(4096 - last_group as u64 * 32 + 15, image).unwrap();
        fs.commit_metadata_operation(tx).unwrap();
        assert_eq!(
            fs.read_block_group(per_block as u32 - 1)
                .unwrap()
                .desc
                .get_free_blocks_count(),
            0
        );
        for group in per_block..=last_group {
            assert_eq!(
                fs.read_block_group(group as u32)
                    .unwrap()
                    .desc
                    .get_free_blocks_count(),
                7
            );
        }
        let cache = fs.inode_cache.lock();
        assert!(cache.get(0).is_none());
        assert!(cache.get(changed + 1).is_none());
        assert!(cache.get(previous).is_some());
        assert!(cache.get(changed).is_none());
        assert!(cache.get(neighbor).is_some());
    }

    #[test]
    fn block_group_cache_updates_only_after_disk_write_succeeds() {
        let (block_device, fs) = load_failing_test_fs();
        let mut bg = fs.read_block_group(0).unwrap();
        bg.desc.set_free_blocks_count(TEST_INITIAL_FREE_BLOCKS - 1);
        block_device.fail_once_on_write(1);

        let err = fs.write_block_group_with_csum(&mut bg).unwrap_err();

        assert_eq!(err.code(), ErrCode::EIO);
        assert_eq!(
            fs.read_block_group(0).unwrap().desc.get_free_blocks_count(),
            TEST_INITIAL_FREE_BLOCKS
        );
        assert_eq!(block_device.bg_free_blocks(), TEST_INITIAL_FREE_BLOCKS);
    }

    #[test]
    fn alloc_block_rolls_back_when_block_group_write_fails() {
        let (block_device, fs) = load_failing_test_fs();
        let mut inode = fs.read_inode(2).unwrap();
        block_device.fail_once_on_write(1);

        let err = fs.alloc_block(&mut inode).unwrap_err();

        assert_eq!(err.code(), ErrCode::EIO);
        assert_allocation_state(&fs, &block_device, false, TEST_INITIAL_FREE_BLOCKS);
    }

    #[test]
    fn alloc_block_rolls_back_when_superblock_write_fails() {
        let (block_device, fs) = load_failing_test_fs();
        let mut inode = fs.read_inode(2).unwrap();
        block_device.fail_once_on_write(0);

        let err = fs.alloc_block(&mut inode).unwrap_err();

        assert_eq!(err.code(), ErrCode::EIO);
        assert_allocation_state(&fs, &block_device, false, TEST_INITIAL_FREE_BLOCKS);
    }

    #[test]
    fn nojournal_mount_rejects_delayed_reservation_without_restricting_eager_allocation() {
        fn assert_send<T: Send>() {}

        assert_send::<DelallocAppendBlockReservation>();
        let (block_device, fs) = load_failing_test_fs();
        let mut inode = fs.read_inode(2).unwrap();

        assert_eq!(
            fs.reserve_delalloc_lease(1, 0).unwrap_err().code(),
            ErrCode::ENOTSUP
        );
        // This call exercises the normal-build append capability boundary,
        // rather than the host-only raw lease facade.  A no-journal mount
        // must reject both before it can hand a live capability to VFS.
        assert_eq!(
            fs.reserve_delalloc_append_block_capability(2, 0)
                .unwrap_err()
                .code(),
            ErrCode::ENOTSUP
        );
        assert_eq!(fs.alloc_block(&mut inode).unwrap(), TEST_XATTR_BLOCK);
        assert_allocation_state(&fs, &block_device, true, TEST_INITIAL_FREE_BLOCKS - 1);
    }

    #[test]
    fn newly_reused_data_block_is_zeroed_before_mapping() {
        let (block_device, fs) = load_failing_test_fs();
        let mut inode = fs.read_inode(2).unwrap();
        block_device.fill_block(TEST_XATTR_BLOCK, 0xa5);

        let pblock = fs.alloc_zeroed_data_block(&mut inode).unwrap();

        assert_eq!(pblock, TEST_XATTR_BLOCK);
        assert!(block_device.block_is_zero(pblock));
        assert_allocation_state(&fs, &block_device, true, TEST_INITIAL_FREE_BLOCKS - 1);
    }

    #[test]
    fn data_block_zero_write_failure_rolls_back_allocation() {
        let (block_device, fs) = load_failing_test_fs();
        let mut inode = fs.read_inode(2).unwrap();
        block_device.fill_block(TEST_XATTR_BLOCK, 0xa5);
        block_device.fail_once_on_write(TEST_XATTR_BLOCK);

        let err = fs.alloc_zeroed_data_block(&mut inode).unwrap_err();

        assert_eq!(err.code(), ErrCode::EIO);
        assert_allocation_state(&fs, &block_device, false, TEST_INITIAL_FREE_BLOCKS);
        assert!(!block_device.block_is_zero(TEST_XATTR_BLOCK));
    }

    #[test]
    fn unpublished_extent_rollback_uses_the_tree_before_i_blocks_is_recomputed() {
        let (block_device, fs) = load_failing_test_fs();
        let initial_sb_free_inodes = fs.read_super_block_cached().free_inodes_count();
        let initial_bg_free_inodes = fs.read_block_group(0).unwrap().desc.free_inodes_count();
        let mut inode = fs
            .create_inode_with_owner(InodeMode::SOFTLINK | InodeMode::ALL_RWX, 0, 0)
            .unwrap();
        assert!(fs.inode_is_allocated(inode.id).unwrap());
        block_device.fail_once_on_write(TEST_INODE_TABLE);

        let err = fs
            .extent_query_or_create_initialized(
                &mut inode,
                0,
                1,
                Some(Box::new([0x5a; BLOCK_SIZE])),
            )
            .unwrap_err();

        assert_eq!(err.code(), ErrCode::EIO);
        assert_eq!(inode.inode.fs_block_count(), 0);
        assert_eq!(
            fs.extent_all_data_blocks(&inode).unwrap(),
            vec![TEST_XATTR_BLOCK]
        );
        assert_allocation_state(&fs, &block_device, true, TEST_INITIAL_FREE_BLOCKS - 1);

        fs.free_inode(&mut inode).unwrap();
        assert_allocation_state(&fs, &block_device, false, TEST_INITIAL_FREE_BLOCKS);
        assert!(!fs.inode_is_allocated(inode.id).unwrap());
        assert_eq!(
            fs.read_super_block_cached().free_inodes_count(),
            initial_sb_free_inodes
        );
        assert_eq!(
            fs.read_block_group(0).unwrap().desc.free_inodes_count(),
            initial_bg_free_inodes
        );
    }

    #[test]
    fn dealloc_block_rolls_back_when_block_group_write_fails() {
        let (block_device, fs) = load_failing_test_fs();
        let mut inode = fs.read_inode(2).unwrap();
        let pblock = fs.alloc_block(&mut inode).unwrap();
        assert_eq!(pblock, TEST_XATTR_BLOCK);
        assert_allocation_state(&fs, &block_device, true, TEST_INITIAL_FREE_BLOCKS - 1);
        block_device.fail_once_on_write(1);

        let err = fs.dealloc_block(&mut inode, pblock).unwrap_err();

        assert_eq!(err.code(), ErrCode::EIO);
        assert_allocation_state(&fs, &block_device, true, TEST_INITIAL_FREE_BLOCKS - 1);
    }

    #[test]
    fn dealloc_block_rolls_back_when_superblock_write_fails() {
        let (block_device, fs) = load_failing_test_fs();
        let mut inode = fs.read_inode(2).unwrap();
        let pblock = fs.alloc_block(&mut inode).unwrap();
        assert_eq!(pblock, TEST_XATTR_BLOCK);
        assert_allocation_state(&fs, &block_device, true, TEST_INITIAL_FREE_BLOCKS - 1);
        block_device.fail_once_on_write(0);

        let err = fs.dealloc_block(&mut inode, pblock).unwrap_err();

        assert_eq!(err.code(), ErrCode::EIO);
        assert_allocation_state(&fs, &block_device, true, TEST_INITIAL_FREE_BLOCKS - 1);
    }
}
