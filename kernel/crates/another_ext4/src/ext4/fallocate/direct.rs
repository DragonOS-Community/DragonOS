//! Nojournal range changes flush private nodes and their ownership before the
//! inode root, then retire the superseded blocks. Only affected paths are
//! copied. Unchanged subtrees keep their existing homes. The phases order
//! persistence but do not make a complete operation crash atomic.
use super::PreallocationProgress;
use crate::ext4::low_level::DIRECT_RANGE_MAX_BLOCKS;
use crate::ext4::DelallocLease;
use crate::ext4::{
    extent::ExtentEditTrace,
    journal_transaction::{write_private_blocks, Transaction},
    Ext4,
};
use crate::{constants::*, ext4_defs::*, prelude::*};

const DATA_BATCH: usize = 64;
const TREE_BATCH: usize = 128;
// Each bounded claim can touch bitmap, descriptor and superblock homes. Tree
// edits additionally stage their private node and the one inode-table home.
const PHASE_CREDITS: usize = (DATA_BATCH + 2 * TREE_BATCH) * 4 + 1;

/// Timestamp updates carried by an existing inode image publication.
#[derive(Clone, Copy, Default)]
pub struct InodeTimeUpdate {
    pub atime: Option<InodeTime>,
    pub mtime: Option<InodeTime>,
    pub ctime: Option<InodeTime>,
}

/// One promised nojournal hole, including space for a private leaf when needed.
#[derive(Debug)]
pub struct NojournalInlineReservation {
    lease: DelallocLease,
    owner: (InodeId, u32),
    logical: LBlockId,
}

fn inline_free_entries(inode: &InodeRef) -> Result<usize> {
    let root = inode.inode.extent_root();
    let header = root.header();
    if !header.check_magic()
        || header.max_entries_count() == 0
        || usize::from(header.max_entries_count()) > root.entry_capacity()
    {
        return Err(Ext4Error::new(ErrCode::EIO));
    }
    if header.depth() != 0 {
        return Err(Ext4Error::new(ErrCode::ENOTSUP));
    }
    usize::from(header.max_entries_count())
        .checked_sub(usize::from(header.entries_count()))
        .ok_or_else(|| Ext4Error::new(ErrCode::EIO))
}

#[derive(Clone, Copy)]
enum Edit {
    Allocate {
        first: LBlockId,
        count: usize,
        contiguous: bool,
    },
    Punch {
        first: LBlockId,
        end: LBlockId,
    },
    PublishWritten {
        first: LBlockId,
        end: LBlockId,
        completed_end: u64,
    },
}

struct NodeImage {
    old: PBlockId,
    home: PBlockId,
    image: Box<[u8; BLOCK_SIZE]>,
    reachable: bool,
}

struct Prepared {
    inode: InodeRef,
    nodes: Vec<NodeImage>,
    claims: Vec<PBlockId>,
    allocated_data: Option<(PBlockId, u32)>,
    retire: Vec<PBlockId>,
    removed_data: Option<(PBlockId, u32)>,
}

fn reserved<T>(capacity: usize) -> Result<Vec<T>> {
    let mut result = Vec::new();
    result
        .try_reserve_exact(capacity)
        .map_err(|_| Ext4Error::new(ErrCode::ENOMEM))?;
    Ok(result)
}

fn unique_push(homes: &mut Vec<PBlockId>, home: PBlockId) {
    if !homes.contains(&home) {
        homes.push(home);
    }
}

/// Walk only explicitly traced nodes, never the unmodified subtree behind a
/// shared pointer. Depth decreases on every edge; aliases/cycles are rejected.
fn mark_reachable(node: &ExtentNode<'_>, images: &mut [NodeImage]) -> Result<()> {
    let mut pending = reserved(TREE_BATCH)?;
    let queue_children = |node: &ExtentNode<'_>, pending: &mut Vec<(usize, u16)>| -> Result<()> {
        if node.header().depth() == 0 {
            return Ok(());
        }
        for index in 0..usize::from(node.header().entries_count()) {
            let home = node.extent_index_at(index).leaf();
            if let Some(position) = images.iter().position(|image| image.old == home) {
                if pending.len() == TREE_BATCH {
                    return Err(Ext4Error::new(ErrCode::EIO));
                }
                pending.push((position, node.header().depth() - 1));
            }
        }
        Ok(())
    };
    queue_children(node, &mut pending)?;
    // Collect the bounded reachable traversal before updating flags, keeping
    // node images borrowed rather than copying 4K at every recursion level.
    let mut reachable = reserved(TREE_BATCH)?;
    while let Some((position, depth)) = pending.pop() {
        if reachable.contains(&position) {
            return Err(Ext4Error::new(ErrCode::EIO));
        }
        reachable.push(position);
        let child = ExtentNode::from_bytes(&*images[position].image);
        if child.header().depth() != depth {
            return Err(Ext4Error::new(ErrCode::EIO));
        }
        queue_children(&child, &mut pending)?;
    }
    for position in reachable {
        images[position].reachable = true;
    }
    Ok(())
}

fn relocate(node: &mut ExtentNodeMut<'_>, locations: &[(PBlockId, PBlockId)]) {
    if node.header().depth() == 0 {
        return;
    }
    for index in 0..usize::from(node.header().entries_count()) {
        let pointer = node.extent_index_mut_at(index);
        if let Some((_, new)) = locations.iter().find(|(old, _)| *old == pointer.leaf()) {
            *pointer = ExtentIndex::new(pointer.start_lblock(), *new);
        }
    }
}

impl Ext4 {
    /// Evict just the inode-table home so a test device can inject a read
    /// failure while staging the root after the ownership flush.
    #[cfg(feature = "test-api")]
    pub fn test_evict_nojournal_inode_table(&self, inode_id: InodeId) -> Result<PBlockId> {
        let (home, _) = self.inode_disk_pos(inode_id)?;
        if self.metadata_cache.invalidate(home) {
            self.metadata_mutation_barrier.notify_progress();
        }
        Ok(home)
    }

    /// Promise capacity before dirtying a new logical block. The caller owns
    /// the VFS inode lifetime and must drain earlier promises before changing
    /// its extent geometry. A cold inode lookup can perform metadata I/O.
    pub fn reserve_nojournal_inline_block(
        &self,
        inode_id: InodeId,
        logical: LBlockId,
    ) -> Result<NojournalInlineReservation> {
        self.reserve_nojournal_inline_block_inner(inode_id, logical, false, false)?
            .ok_or_else(|| Ext4Error::new(ErrCode::EIO))
    }

    /// Reserve a page for buffered EOF growth. Writeback must present the
    /// entire growth prefix before it can publish an external leaf and EOF.
    pub fn reserve_nojournal_append_block(
        &self,
        inode_id: InodeId,
        logical: LBlockId,
    ) -> Result<NojournalInlineReservation> {
        self.reserve_nojournal_inline_block_inner(inode_id, logical, false, true)?
            .ok_or_else(|| Ext4Error::new(ErrCode::EIO))
    }

    /// Try the same admission using only a resident inode image. A cache miss
    /// returns None. Contended metadata or allocation locks return EAGAIN.
    pub fn try_reserve_nojournal_inline_block_cached(
        &self,
        inode_id: InodeId,
        logical: LBlockId,
    ) -> Result<Option<NojournalInlineReservation>> {
        self.reserve_nojournal_inline_block_inner(inode_id, logical, true, false)
    }

    /// Warm the resident inode and wait out the lower admission locks.
    /// The fault caller must release its address-space guard first.
    pub fn wait_nojournal_inline_admission(&self, inode: InodeId) -> Result<()> {
        self.ensure_mutable()?;
        let _metadata = self.lock_direct_metadata_mutation()?;
        let _inode = self.inode_mutation_locks[self.inode_mutation_lock_index(inode)].lock();
        self.read_inode(inode)?;
        let _allocation = self.alloc_lock.lock();
        self.read_super_block_cached();
        self.ensure_mutable()
    }

    fn reserve_nojournal_inline_block_inner(
        &self,
        inode_id: InodeId,
        logical: LBlockId,
        cached_only: bool,
        append: bool,
    ) -> Result<Option<NojournalInlineReservation>> {
        if cached_only {
            if matches!(
                self.metadata_mode,
                crate::ext4::MetadataMutationMode::ReadOnly
            ) {
                return Err(Ext4Error::new(ErrCode::EROFS));
            }
            let poisoned = self
                .poisoned
                .try_lock()
                .ok_or_else(|| Ext4Error::new(ErrCode::EAGAIN))?;
            if let Some(code) = *poisoned {
                return Err(Ext4Error::new(code));
            }
        } else {
            self.ensure_mutable()?;
        }
        let supported = if cached_only {
            self.direct_mount_reliable_flush
        } else {
            self.supports_direct_range_stage()
        };
        if !supported {
            return Err(Ext4Error::new(ErrCode::ENOTSUP));
        }
        if logical == MAX_BLOCKS {
            return Err(Ext4Error::new(ErrCode::EFBIG));
        }
        let _mutation = self.lock_direct_metadata_mutation()?;
        let _inode_mutation = self.inode_mutation_locks[self.inode_mutation_lock_index(inode_id)]
            .try_lock()
            .ok_or_else(|| Ext4Error::new(ErrCode::EAGAIN))?;
        let (owner, inline_slots, available_slots) = if cached_only {
            let cache = self
                .inode_cache
                .try_lock()
                .ok_or_else(|| Ext4Error::new(ErrCode::EAGAIN))?;
            let Some(inode) = cache.entries.get(&inode_id) else {
                return Ok(None);
            };
            let (owner, slots) = self.inline_hole_capacity(inode, logical)?;
            (owner, slots, slots)
        } else {
            let inode = self.read_inode(inode_id)?;
            if inode.inode.extent_root().header().depth() == 1 {
                self.validate_range_inode(&inode)?;
                (
                    (inode_id, inode.inode.generation()),
                    0,
                    self.external_hole_slots(&inode, logical, append)?,
                )
            } else {
                let (owner, slots) = self.inline_hole_capacity(&inode, logical)?;
                let root = inode.inode.extent_root();
                let entries = usize::from(root.header().entries_count());
                let at_right_edge = entries == 0 || {
                    let last = root.extent_at(entries - 1);
                    u64::from(logical)
                        >= u64::from(last.start_lblock()) + u64::from(last.block_count())
                };
                let available_slots = if append && at_right_edge {
                    ExtentNode::entry_capacity_for(BLOCK_SIZE) - entries
                } else {
                    slots
                };
                (owner, slots, available_slots)
            }
        };
        let lease = self.reserve_inline_block_locked(
            owner,
            logical,
            inline_slots,
            available_slots,
            cached_only,
        )?;
        Ok(Some(NojournalInlineReservation {
            lease,
            owner,
            logical,
        }))
    }

    fn inline_hole_capacity(
        &self,
        inode: &InodeRef,
        logical: LBlockId,
    ) -> Result<((InodeId, u32), usize)> {
        self.validate_range_inode(inode)?;
        let free_entries = inline_free_entries(inode)?;
        let root = inode.inode.extent_root();
        self.validate_extent_node(inode.id, &root)?;
        if root.search_allocated_extent(logical).is_ok() {
            return Err(Ext4Error::new(ErrCode::EEXIST));
        }
        Ok(((inode.id, inode.inode.generation()), free_entries))
    }

    /// Cancel an unconsumed promise or abandon it after fail-stop. A clean
    /// gate collision leaves it live for retry. A promise already settled on
    /// this mount can be cancelled again.
    pub fn cancel_nojournal_inline_block(
        &self,
        reservation: &mut NojournalInlineReservation,
    ) -> Result<()> {
        let lease = &mut reservation.lease;
        if !lease.belongs_to_mount(self.delalloc_mount_generation()) {
            return Err(Ext4Error::new(ErrCode::EINVAL));
        }
        if !lease.active {
            return Ok(());
        }
        if !self.metadata_mutations_terminal() {
            match self.release_delalloc_lease_batch(&mut [lease]) {
                Ok(()) => return Ok(()),
                Err(error) if !self.metadata_mutations_terminal() => return Err(error),
                Err(_) => {}
            }
        }
        self.abandon_delalloc_lease_after_fail_stop(lease)
    }

    /// Publish sorted logical holes from full, EOF-zeroed page snapshots. The
    /// VFS owns the writeback claim and keeps the inode stable until return.
    /// It supplies an EOF whose dependencies are durable or present in this
    /// batch. The optional old EOF image contains the full initialized page.
    /// Extending through a mapped old EOF without this image requires proof
    /// that all newly visible bytes in that page already hold the right data.
    /// On a recoverable error the same promises remain live for retry. A
    /// caller giving up after any error must cancel its promises.
    pub fn write_nojournal_inline_blocks(
        &self,
        inode_id: InodeId,
        pages: &mut [(&[u8; BLOCK_SIZE], &mut NojournalInlineReservation)],
        expected_durable_end: u64,
        old_tail: Option<&[u8; BLOCK_SIZE]>,
        durable_end: u64,
        times: InodeTimeUpdate,
    ) -> Result<()> {
        self.ensure_mutable()?;
        if !self.supports_direct_range_stage() {
            return Err(Ext4Error::new(ErrCode::ENOTSUP));
        }
        let _mutation = self.lock_transactional_metadata_mutation()?;
        let _inode_mutation = self.inode_mutation_locks[self.inode_mutation_lock_index(inode_id)]
            .try_lock()
            .ok_or_else(|| Ext4Error::new(ErrCode::EAGAIN))?;
        let mut inode = self.read_inode(inode_id)?;
        self.validate_range_inode(&inode)?;
        let old_end = inode.inode.size();
        if old_end != expected_durable_end {
            return Err(Ext4Error::new(ErrCode::EAGAIN));
        }
        let external = inode.inode.extent_root().header().depth() == 1;
        let may_promote =
            !pages.is_empty() && !external && pages.len() > inline_free_entries(&inode)?;
        let may_edit_leaf = !pages.is_empty() && (external || may_promote);
        if may_edit_leaf && pages.len() > DATA_BATCH {
            return Err(Ext4Error::new(ErrCode::ENOTSUP));
        }
        if durable_end.div_ceil(BLOCK_SIZE as u64) > u64::from(MAX_BLOCKS) {
            return Err(Ext4Error::new(ErrCode::EFBIG));
        }
        let owner = (inode_id, inode.inode.generation());
        let mount = self.delalloc_mount_generation();
        if (pages.is_empty() && old_tail.is_none())
            || durable_end < old_end
            || pages
                .windows(2)
                .any(|pair| pair[0].1.logical >= pair[1].1.logical)
            || pages.iter().any(|(_, reservation)| {
                reservation.owner != owner
                    || !reservation.lease.active
                    || !reservation.lease.belongs_to_mount(mount)
                    || u64::from(reservation.logical) * BLOCK_SIZE as u64 >= durable_end
            })
        {
            return Err(Ext4Error::new(ErrCode::EINVAL));
        }
        if durable_end > old_end && (may_edit_leaf || old_tail.is_some()) {
            // A mapped partial EOF is supplied separately. Every other page
            // exposing new bytes must have its own snapshot and reservation.
            let first = old_end / BLOCK_SIZE as u64 + u64::from(old_tail.is_some());
            let growth = first..durable_end.div_ceil(BLOCK_SIZE as u64);
            let submitted = pages.iter().map(|(_, r)| u64::from(r.logical));
            if !submitted.skip_while(|&block| block < first).eq(growth) {
                return Err(Ext4Error::new(ErrCode::EINVAL));
            }
        } else if may_promote {
            return Err(Ext4Error::new(ErrCode::ENOTSUP));
        }
        let tail_home = if old_tail.is_some() {
            if old_end.is_multiple_of(BLOCK_SIZE as u64) || durable_end <= old_end {
                return Err(Ext4Error::new(ErrCode::EINVAL));
            }
            let logical = LBlockId::try_from(old_end / BLOCK_SIZE as u64)
                .map_err(|_| Ext4Error::new(ErrCode::EFBIG))?;
            let extent = self
                .allocated_extent_at_or_after(&inode, logical, None)?
                .filter(|extent| extent.start_lblock() <= logical && !extent.is_unwritten())
                .ok_or_else(|| Ext4Error::new(ErrCode::EINVAL))?;
            self.validate_data_blocks(extent.start_pblock(), u64::from(extent.block_count()))?;
            Some(extent.start_pblock() + u64::from(logical - extent.start_lblock()))
        } else {
            None
        };
        if let Some(required) =
            inode
                .inode
                .required_time_extension(times.atime, times.mtime, times.ctime, None)
        {
            self.expand_time_xattrs_locked(&mut inode, required, None)?;
        }
        let mut trace = may_edit_leaf.then(ExtentEditTrace::new).transpose()?;
        let mut retire = reserved(if may_edit_leaf { pages.len() } else { 0 })?;
        let mut metadata_debits = reserved(if may_edit_leaf { pages.len() } else { 0 })?;
        let mut claims = reserved(pages.len() * if may_edit_leaf { 2 } else { 1 })?;
        let mut debits = reserved(pages.len())?;
        let mut ownership =
            self.transaction_start(pages.len() * if may_edit_leaf { 7 } else { 3 } + 1)?;
        let prepared = (|| {
            let mut candidate = InodeRef::new(
                inode_id,
                Box::try_new(inode.inode.as_ref().clone())
                    .map_err(|_| Ext4Error::new(ErrCode::ENOMEM))?,
            );
            for (page, (_, reservation)) in pages.iter().enumerate() {
                let (range, debit) = self.transaction_alloc_delalloc_range(
                    &mut ownership,
                    inode_id,
                    None,
                    false,
                    1,
                    &reservation.lease,
                )?;
                debits.push(debit);
                claims.push(range.first);
                let extent = Extent::new(reservation.logical, range.first, 1);
                let root = candidate.inode.extent_root();
                if may_promote
                    && root.header().depth() == 0
                    && root.header().entries_count() == root.header().max_entries_count()
                    && !Extent::can_append(
                        root.extent_at(usize::from(root.header().entries_count()) - 1),
                        &extent,
                    )
                {
                    let (leaf, debit) = self.transaction_alloc_delalloc_metadata_block(
                        &mut ownership,
                        inode_id,
                        None,
                        &reservation.lease,
                    )?;
                    metadata_debits.push((page, debit));
                    trace.as_mut().unwrap().record_new(leaf.first)?;
                    self.stage_inline_extent_promotion(
                        &mut ownership,
                        &mut candidate,
                        leaf.first,
                        extent,
                    )?;
                    continue;
                }
                self.transaction_insert_allocated_extent_traced(
                    &mut ownership,
                    &mut candidate,
                    &extent,
                    trace.as_mut(),
                )?;
            }
            let blocks = inode
                .inode
                .fs_block_count()
                .checked_add((claims.len() + metadata_debits.len()) as u64)
                .ok_or_else(|| Ext4Error::new(ErrCode::EIO))?;
            candidate.inode.set_fs_block_count(blocks);
            candidate.inode.set_size(durable_end);
            if let Some(atime) = times.atime {
                candidate.inode.set_atime(atime);
            }
            if let Some(mtime) = times.mtime {
                candidate.inode.set_mtime(mtime);
            }
            if let Some(ctime) = times.ctime {
                candidate.inode.set_ctime(ctime);
            }
            if let (Some(home), Some(data)) = (tail_home, old_tail) {
                self.block_device.write_blocks(home, &data[..])?;
                if pages.is_empty() {
                    // An empty ownership phase issues no barrier. Persist the
                    // existing block before the inode exposes the new EOF.
                    self.block_device.flush()?;
                }
            }
            let data_images = claims
                .iter()
                .copied()
                .zip(pages.iter().map(|(data, _)| *data));
            write_private_blocks(self.block_device.as_ref(), data_images)?;
            let nodes = if let Some(trace) = &trace {
                if trace.new_tree_homes.len() != metadata_debits.len()
                    || trace.touched_tree_homes.len() > pages.len()
                {
                    return Err(Ext4Error::new(ErrCode::EIO));
                }
                self.prepare_private_nodes(
                    &mut candidate,
                    &mut ownership,
                    trace,
                    &mut claims,
                    &mut retire,
                    |tx| {
                        // Only a pre-existing external node needs a private
                        // copy. Its batch admission reserved a block per page.
                        let page = metadata_debits.len();
                        let lease = &pages[page].1.lease;
                        let (range, debit) = self
                            .transaction_alloc_delalloc_metadata_block(tx, inode_id, None, lease)?;
                        metadata_debits.push((page, debit));
                        Ok(range.first)
                    },
                )?
            } else {
                ownership.take_direct_image(self.inode_disk_pos(inode_id)?.0)?;
                Vec::new()
            };
            Ok((candidate, nodes))
        })();
        let result = match prepared {
            Ok((candidate, nodes)) => self.execute_direct_range(
                &mut inode,
                ownership,
                Prepared {
                    inode: candidate,
                    nodes,
                    claims,
                    allocated_data: None,
                    retire,
                    removed_data: None,
                },
            ),
            Err(error) => {
                ownership.abort();
                Err(error)
            }
        };
        let restore = result.is_err() && !self.metadata_mutations_terminal();
        let mut settlement_error = None;
        if restore {
            for (_, debit) in metadata_debits.drain(..).rev() {
                if let Err(error) = self.rollback_delalloc_allocation(debit) {
                    self.poison(ErrCode::EIO);
                    settlement_error.get_or_insert(error);
                }
            }
        }
        let mut metadata = metadata_debits.iter_mut().peekable();
        for (page, (mut debit, (_, reservation))) in
            debits.into_iter().zip(pages.iter_mut()).enumerate()
        {
            let settlement = if restore {
                self.rollback_delalloc_allocation(debit)
            } else {
                let leaf_debit = if metadata.peek().is_some_and(|(owner, _)| *owner == page) {
                    metadata.next().map(|(_, debit)| debit)
                } else {
                    None
                };
                self.finalize_delalloc_append_block(&mut reservation.lease, &mut debit, leaf_debit)
            };
            if let Err(error) = settlement {
                self.poison(ErrCode::EIO);
                settlement_error.get_or_insert(error);
            }
        }
        if self.metadata_mutations_terminal() {
            for (_, reservation) in pages
                .iter_mut()
                .filter(|(_, reservation)| reservation.lease.active)
            {
                if let Err(error) =
                    self.abandon_delalloc_lease_after_fail_stop(&mut reservation.lease)
                {
                    settlement_error.get_or_insert(error);
                }
            }
        }
        settlement_error.map_or(result, Err)
    }

    /// Caller holds the metadata mutation gate and inode mutation lock.
    /// Establish the forward link before publishing the list head. The inode
    /// still carries its old size until the separate size publication phase.
    pub(in crate::ext4) fn direct_enroll_linked_tail_locked(
        &self,
        inode: &mut InodeRef,
    ) -> Result<()> {
        use crate::ext4::orphan::LegacyOrphanMembership;
        if !self.block_device.supports_reliable_flush() {
            return Err(Ext4Error::new(ErrCode::ENOTSUP));
        }
        let mut fresh = self.read_inode_uncached(inode.id)?;
        if fresh.inode.generation() != inode.inode.generation()
            || fresh.inode.link_count() == 0
            || !fresh.inode.is_file()
            || !fresh.inode.uses_extents()
            || self.legacy_orphan_membership(&fresh)? != LegacyOrphanMembership::Absent
        {
            return Err(Ext4Error::new(ErrCode::EIO));
        }
        let mut sb = self.read_super_block_cached();
        fresh.inode.set_next_orphan(sb.last_orphan());
        let mut target = self.transaction_start(1)?;
        self.transaction_stage_inode_with_csum(&mut target, &mut fresh)?;
        self.finish_direct_phase(target)?;

        let result = (|| {
            let mut head = self.transaction_start(1)?;
            self.index_orphan_add(&mut head, fresh.id, sb.last_orphan())?;
            sb.set_last_orphan(fresh.id);
            self.transaction_stage_super_block(&mut head, &sb)?;
            self.finish_direct_phase(head)
        })();
        if result.is_err() {
            self.fail_stop_mutations();
        }
        result?;
        *inode = fresh;
        Ok(())
    }

    /// Reload after enrollment, including a possibly shared inode-table home,
    /// so publishing attributes cannot overwrite the durable orphan link.
    pub(in crate::ext4) fn direct_publish_size_attrs_locked(
        &self,
        inode: &mut InodeRef,
        attr: &crate::SetAttr,
    ) -> Result<()> {
        let mut fresh = self.read_inode_uncached(inode.id)?;
        if fresh.inode.generation() != inode.inode.generation() {
            return Err(Ext4Error::new(ErrCode::EIO));
        }
        Self::apply_setattr_fields(&mut fresh, attr);
        let mut transaction = self.transaction_start(1)?;
        self.transaction_stage_inode_with_csum(&mut transaction, &mut fresh)?;
        self.finish_direct_phase(transaction)?;
        *inode = fresh;
        Ok(())
    }

    /// Bypass the list node durably before clearing its outgoing link. For a
    /// non-head node the predecessor may share this inode-table block; each
    /// phase reads its image afresh rather than restoring a stale snapshot.
    pub(in crate::ext4) fn direct_unlink_tail_orphan_locked(
        &self,
        inode: &mut InodeRef,
    ) -> Result<()> {
        let fresh = self.read_inode_uncached(inode.id)?;
        if fresh.inode.generation() != inode.inode.generation() || fresh.inode.link_count() == 0 {
            return Err(Ext4Error::new(ErrCode::EIO));
        }
        let mut sb = self.read_super_block_cached();
        let mut incoming = self.transaction_start(1)?;
        self.transaction_orphan_del(&mut incoming, &fresh, &mut sb)?;
        self.finish_direct_phase(incoming)?;

        let result = (|| {
            let mut fresh = self.read_inode_uncached(inode.id)?;
            fresh.inode.set_next_orphan(0);
            let mut target = self.transaction_start(1)?;
            self.transaction_stage_inode_with_csum(&mut target, &mut fresh)?;
            self.finish_direct_phase(target)?;
            *inode = fresh;
            Ok(())
        })();
        // The incoming link is already durable: there is no rollback to the
        // old chain, even if preparing the final target image fails.
        if result.is_err() {
            self.fail_stop_mutations();
        }
        result
    }

    pub(in crate::ext4) fn direct_preallocate_range_batch_locked(
        &self,
        inode: &mut InodeRef,
        offset: usize,
        len: usize,
    ) -> Result<PreallocationProgress> {
        let end = offset
            .checked_add(len)
            .ok_or_else(|| Ext4Error::new(ErrCode::EFBIG))?;
        let first = (offset / BLOCK_SIZE) as LBlockId;
        let next = self.allocated_extent_at_or_after(inode, first, None)?;
        if let Some(extent) = next {
            if extent.start_lblock() <= first {
                let stop = extent
                    .start_lblock()
                    .checked_add(extent.block_count())
                    .ok_or_else(|| Ext4Error::new(ErrCode::EIO))?;
                return Ok(PreallocationProgress {
                    next_offset: (stop as usize * BLOCK_SIZE).min(end),
                });
            }
        }
        let limit = end
            .div_ceil(BLOCK_SIZE)
            .min(next.map_or(usize::MAX, |extent| extent.start_lblock() as usize));
        let mut count = (limit - first as usize).min(DIRECT_RANGE_MAX_BLOCKS);
        let mut contiguous = count > 1;
        loop {
            let mut ownership = self.transaction_start(PHASE_CREDITS)?;
            match self.prepare_direct_range(
                inode,
                Edit::Allocate {
                    first,
                    count,
                    contiguous,
                },
                &mut ownership,
            ) {
                // Shrink only unpublished private preparation, never retry an
                // operation after ownership or a new root has reached disk.
                Err(error)
                    if count > 1 && matches!(error.code(), ErrCode::ENOSPC | ErrCode::E2BIG) =>
                {
                    if contiguous {
                        contiguous = false;
                        count = count.min(DATA_BATCH);
                    } else {
                        count /= 2;
                    }
                }
                result => {
                    let prepared = result?;
                    self.execute_direct_range(inode, ownership, prepared)?;
                    return Ok(PreallocationProgress {
                        next_offset: ((first as usize + count) * BLOCK_SIZE).min(end),
                    });
                }
            }
        }
    }

    pub(in crate::ext4) fn direct_punch_extent_slice_locked(
        &self,
        inode: &mut InodeRef,
        first: LBlockId,
        end: LBlockId,
    ) -> Result<()> {
        self.direct_range_edit_locked(inode, Edit::Punch { first, end })
    }

    /// Caller owns the exclusive metadata gate and inode mutation lock, and
    /// has durably written the physical block images. Publish
    /// the conversion together with the actual completed byte EOF.
    pub(in crate::ext4) fn direct_publish_written_range_locked(
        &self,
        inode: &mut InodeRef,
        first: LBlockId,
        end: LBlockId,
        completed_end: u64,
    ) -> Result<()> {
        if first >= end || completed_end.div_ceil(BLOCK_SIZE as u64) != u64::from(end) {
            return Err(Ext4Error::new(ErrCode::EINVAL));
        }
        self.direct_range_edit_locked(
            inode,
            Edit::PublishWritten {
                first,
                end,
                completed_end,
            },
        )
    }

    fn prepare_direct_range(
        &self,
        original: &InodeRef,
        edit: Edit,
        transaction: &mut Transaction<'_>,
    ) -> Result<Prepared> {
        let mut inode = InodeRef::new(
            original.id,
            Box::try_new(original.inode.as_ref().clone())
                .map_err(|_| Ext4Error::new(ErrCode::ENOMEM))?,
        );
        let mut trace = ExtentEditTrace::new()?;
        let mut claims = reserved(DATA_BATCH + 2 * TREE_BATCH)?;
        let mut retire = reserved(2 * TREE_BATCH)?;
        let mut removed_data = None;
        let mut allocated_data = None;
        match edit {
            Edit::Allocate {
                first,
                count,
                contiguous,
            } => {
                let mut logical = first;
                let end = first + count as u32;
                while logical < end {
                    let (home, blocks) = if contiguous {
                        let blocks = end - logical;
                        let range = self.transaction_alloc_range(
                            transaction,
                            inode.id,
                            None,
                            false,
                            blocks,
                        )?;
                        allocated_data = Some((range.first, blocks));
                        (range.first, blocks)
                    } else {
                        let home =
                            self.transaction_alloc_metadata_block(transaction, inode.id, None)?;
                        claims.push(home);
                        (home, 1)
                    };
                    let mut extent = Extent::new(logical, home, blocks as u16);
                    // Reads produce logical zero until the write path persists a
                    // complete block and publishes its initialized extent.
                    extent.mark_unwritten();
                    self.transaction_insert_allocated_extent_traced(
                        transaction,
                        &mut inode,
                        &extent,
                        Some(&mut trace),
                    )?;
                    logical += blocks;
                }
            }
            Edit::Punch { first, end } => {
                let extent = self
                    .allocated_extent_at_or_after(&inode, first, Some(transaction))?
                    .ok_or_else(|| Ext4Error::new(ErrCode::ENOENT))?;
                let home = extent
                    .start_pblock()
                    .checked_add(u64::from(
                        first
                            .checked_sub(extent.start_lblock())
                            .ok_or_else(|| Ext4Error::new(ErrCode::EINVAL))?,
                    ))
                    .ok_or_else(|| Ext4Error::new(ErrCode::EIO))?;
                removed_data = Some((home, end - first));
                for home in self.transaction_splice_allocated_extent_traced(
                    transaction,
                    &mut inode,
                    first,
                    end,
                    false,
                    Some(&mut trace),
                )? {
                    unique_push(&mut retire, home);
                }
            }
            Edit::PublishWritten {
                first,
                end,
                completed_end,
            } => {
                let extent = self
                    .allocated_extent_at_or_after(&inode, first, Some(transaction))?
                    .ok_or_else(|| Ext4Error::new(ErrCode::ENOENT))?;
                if extent.start_lblock() > first {
                    return Err(Ext4Error::new(ErrCode::ENOENT));
                }
                if end - extent.start_lblock() > extent.block_count() {
                    self.initialize_unwritten_leaf_range(
                        transaction,
                        &mut inode,
                        first,
                        end,
                        &mut trace,
                    )?;
                } else if extent.is_unwritten() {
                    for home in self.transaction_splice_allocated_extent_traced(
                        transaction,
                        &mut inode,
                        first,
                        end,
                        true,
                        Some(&mut trace),
                    )? {
                        unique_push(&mut retire, home);
                    }
                }
                // The payload is already durable: never zero it here. The
                // same B publication makes both initialization and EOF visible.
                inode.inode.set_size(inode.inode.size().max(completed_end));
            }
        }
        let id = inode.id;
        let nodes = self.prepare_private_nodes(
            &mut inode,
            transaction,
            &trace,
            &mut claims,
            &mut retire,
            |tx| self.transaction_alloc_metadata_block(tx, id, None),
        )?;
        let removed_count = removed_data.map_or(0, |(_, count)| u64::from(count));
        let blocks = original
            .inode
            .fs_block_count()
            .checked_add(
                claims.len() as u64 + allocated_data.map_or(0, |(_, count)| u64::from(count)),
            )
            .and_then(|blocks| blocks.checked_sub(retire.len() as u64))
            .and_then(|blocks| blocks.checked_sub(removed_count))
            .ok_or_else(|| Ext4Error::new(ErrCode::EIO))?;
        inode.inode.set_fs_block_count(blocks);
        Ok(Prepared {
            inode,
            nodes,
            claims,
            allocated_data,
            retire,
            removed_data,
        })
    }

    /// Move reachable modified nodes to private homes before publishing the root.
    /// The caller supplies the allocator so a delayed write can spend its lease.
    fn prepare_private_nodes(
        &self,
        inode: &mut InodeRef,
        transaction: &mut Transaction<'_>,
        trace: &ExtentEditTrace,
        claims: &mut Vec<PBlockId>,
        retire: &mut Vec<PBlockId>,
        mut allocate_copy: impl FnMut(&mut Transaction<'_>) -> Result<PBlockId>,
    ) -> Result<Vec<NodeImage>> {
        let mut nodes = reserved(trace.touched_tree_homes.len())?;
        let mut locations = reserved(trace.touched_tree_homes.len())?;
        for home in &trace.new_tree_homes {
            unique_push(claims, *home);
        }
        for home in &trace.touched_tree_homes {
            let image = try_copy_bytes(&*transaction.read(self, *home)?)?;
            nodes.push(NodeImage {
                old: *home,
                home: *home,
                image,
                reachable: false,
            });
        }
        mark_reachable(&inode.inode.extent_root(), &mut nodes)?;
        for node in &mut nodes {
            if !node.reachable {
                unique_push(retire, node.old);
            } else if !trace.new_tree_homes.contains(&node.old) {
                node.home = allocate_copy(transaction)?;
                unique_push(claims, node.home);
                unique_push(retire, node.old);
                locations.push((node.old, node.home));
            }
        }
        relocate(&mut inode.inode.extent_root_mut(), &locations);
        for node in &mut nodes {
            if node.reachable {
                relocate(&mut ExtentNodeMut::from_bytes(&mut *node.image), &locations);
                Self::set_extent_block_checksum(
                    self.read_super_block_cached().metadata_checksum_seed(),
                    inode,
                    &mut node.image,
                );
            }
            transaction.take_direct_image(node.old)?;
        }
        transaction.take_direct_image(self.inode_disk_pos(inode.id)?.0)?;
        Ok(nodes)
    }

    fn direct_release_claims(
        &self,
        homes: &[PBlockId],
        data: Option<(PBlockId, u32)>,
    ) -> Result<()> {
        if homes.is_empty() && data.is_none() {
            return Ok(());
        }
        let mut transaction = self.transaction_start(PHASE_CREDITS)?;
        for home in homes {
            self.transaction_dealloc_block_range(&mut transaction, *home, 1)?;
        }
        if let Some((home, count)) = data {
            self.transaction_dealloc_block_range(&mut transaction, home, count)?;
        }
        self.finish_direct_phase(transaction)
    }

    fn direct_range_edit_locked(&self, inode: &mut InodeRef, edit: Edit) -> Result<()> {
        if !self.block_device.supports_reliable_flush() {
            return Err(Ext4Error::new(ErrCode::ENOTSUP));
        }
        let mut ownership = self.transaction_start(PHASE_CREDITS)?;
        let prepared = self.prepare_direct_range(inode, edit, &mut ownership)?;
        self.execute_direct_range(inode, ownership, prepared)
    }

    fn execute_direct_range(
        &self,
        inode: &mut InodeRef,
        ownership: Transaction<'_>,
        mut prepared: Prepared,
    ) -> Result<()> {
        // The old root cannot reference these newly claimed homes. Write their
        // images privately; the allocation metadata flush below also orders
        // them before the inode publishes its new root.
        for node in prepared.nodes.into_iter().filter(|node| node.reachable) {
            if !self.block_device.supports_reliable_flush() {
                return Err(Ext4Error::new(ErrCode::ENOTSUP));
            }
            debug_assert!(prepared.claims.contains(&node.home));
            let result = self
                .block_device
                .write_block(&Block::new(node.home, node.image));
            if self.metadata_cache.invalidate(node.home) {
                self.metadata_mutation_barrier.notify_progress();
            }
            result?;
        }
        self.finish_direct_phase(ownership)?;
        let publish_root = (|| {
            let mut root = self.transaction_start(1)?;
            self.transaction_stage_inode_with_csum(&mut root, &mut prepared.inode)?;
            self.finish_direct_phase(root)
        })();
        if let Err(error) = publish_root {
            // If a root write was attempted, the phase has fail-stopped.
            // Otherwise the new allocations are still unreachable.
            if !self.metadata_mutations_terminal()
                && self
                    .direct_release_claims(&prepared.claims, prepared.allocated_data)
                    .is_err()
            {
                self.poison(ErrCode::EIO);
            }
            return Err(error);
        }
        *inode = prepared.inode;
        // C: reload committed allocation metadata, then retire only unreachable
        // old paths/data and any newly allocated node detached during planning.
        if let Err(error) = self.direct_release_claims(&prepared.retire, prepared.removed_data) {
            self.poison(ErrCode::EIO);
            return Err(error);
        }
        Ok(())
    }
}
