//! External xattr access, journal replacement and ordered nojournal ownership.
use super::{journal_transaction::Transaction, Ext4, MetadataMutationMode, SetAttr};
use crate::ext4_defs::*;
use crate::prelude::*;

#[derive(Clone, Copy)]
enum AclMetadata {
    Set {
        perm: Option<InodeMode>,
        ctime: InodeTime,
    },
    Chmod(SetAttr),
}

struct PendingXattrBlock {
    image: Block,
    shared: bool,
    empty: bool,
    inode_changed: bool,
}

impl Ext4 {
    /// Keep the inode's external block alive through its complete read. Direct
    /// final detach uses the exclusive side of this same gate; a per-inode
    /// snapshot alone cannot prevent the block from being freed and reused.
    fn lock_xattr_read_view(
        &self,
    ) -> Result<Option<super::metadata_gate::MetadataMutationGuard<'_>>> {
        if matches!(self.metadata_mode, MetadataMutationMode::Direct(_)) {
            self.metadata_mutation_barrier.try_read_view().map(Some)
        } else {
            self.lock_metadata_read_view()
        }
    }

    fn inode_xattr_body<'a>(&self, inode: &'a InodeRef) -> Result<XattrEntries<'a>> {
        let bytes = inode.inode.xattr_body()?;
        if !super::orphan::inode_checksum_valid(&self.read_super_block_cached(), inode) {
            return Err(Ext4Error::new(ErrCode::EIO));
        }
        XattrEntries::from_inode_body(bytes)
    }

    fn xattr_checksum_seed(&self) -> Result<Option<MetadataChecksumSeed>> {
        let sb = self.read_super_block_cached();
        if !sb.has_read_only_compatible_feature(SuperBlock::FEATURE_RO_COMPAT_METADATA_CSUM) {
            return Ok(None);
        }
        Ok(Some(sb.metadata_checksum_seed()))
    }

    fn verify_xattr_block_checksum(&self, block_id: PBlockId, block: &XattrBlock) -> Result<()> {
        if let Some(seed) = self.xattr_checksum_seed()? {
            if !block.verify_checksum(seed, block_id) {
                return Err(Ext4Error::new(ErrCode::EIO));
            }
        }
        Ok(())
    }

    fn update_xattr_block_checksum(
        &self,
        block_id: PBlockId,
        block: &mut XattrBlock,
    ) -> Result<()> {
        if let Some(seed) = self.xattr_checksum_seed()? {
            if !block.update_checksum(seed, block_id) {
                return Err(Ext4Error::new(ErrCode::EIO));
            }
        }
        Ok(())
    }

    pub(super) fn transaction_init_acls(
        &self,
        transaction: &mut Transaction<'_>,
        child: &mut InodeRef,
        init: super::InodeCreation<'_>,
    ) -> Result<()> {
        let mut external = None;
        for (name, value) in [
            (b"system.posix_acl_default".as_slice(), init.default_acl),
            (b"system.posix_acl_access".as_slice(), init.access_acl),
        ] {
            let Some(value) = value else { continue };
            let body = child.inode.xattr_body()?;
            let mut scratch = [0u8; 128];
            let dest = &mut scratch[..body.len()];
            match XattrEntries::from_inode_body(body)?.rewrite_body(name, Some(value), dest) {
                Ok(()) => child.inode.replace_xattr_body(dest)?,
                Err(e) if e.code() == ErrCode::ENOSPC => {
                    if external.is_none() {
                        let mut block = XattrBlock::new(Block::new(0, try_filled_bytes(0)?));
                        block.init();
                        external = Some(block);
                    }
                    if !external.as_mut().unwrap().insert(name, value) {
                        return Err(Ext4Error::new(ErrCode::ENOSPC));
                    }
                }
                Err(e) => return Err(e),
            }
        }
        if let Some(mut block) = external {
            let allocation = self.transaction_alloc_metadata_home(transaction, child.id, None)?;
            let home = allocation.first;
            self.update_xattr_block_checksum(home, &mut block)?;
            transaction.stage_new_xattr_block(allocation, block.block().data)?;
            child.inode.set_xattr_block(home);
            child
                .inode
                .set_fs_block_count(child.inode.fs_block_count() + 1);
        }
        Ok(())
    }

    /// Get extended attribute of a file.
    ///
    /// # Params
    ///
    /// * `inode` - the inode of the file
    /// * `name` - the name of the attribute
    ///
    /// # Return
    ///
    /// Return the value length. An empty buffer probes the size; a nonempty
    /// buffer must fit the whole value and is left unchanged on ERANGE.
    ///
    /// # Error
    ///
    /// `ENODATA` - the attribute does not exist
    pub fn getxattr(&self, inode: InodeId, name: &[u8], buf: &mut [u8]) -> Result<usize> {
        self.with_xattr_value(inode, name, |value| copy_xattr_value(value, buf))?
    }

    /// Consume a borrowed attribute under one metadata read view. The callback
    /// must not reenter the filesystem while the view is held.
    pub fn with_xattr_value<T>(
        &self,
        inode: InodeId,
        name: &[u8],
        consume: impl FnOnce(&[u8]) -> T,
    ) -> Result<T> {
        XattrEntry::validate_name(name)?;
        let _view = self.lock_xattr_read_view()?;
        let inode_ref = self.read_inode(inode)?;
        let body = self.inode_xattr_body(&inode_ref)?;
        if let Some(value) = body.get(name)? {
            return Ok(consume(value));
        }
        let home = inode_ref.inode.xattr_block();
        if home == 0 {
            return Err(Ext4Error::new(ErrCode::ENODATA));
        }
        let block = XattrBlock::new(self.read_block(home)?);
        self.verify_xattr_block_checksum(home, &block)?;
        let value = block
            .get(name)?
            .ok_or_else(|| Ext4Error::new(ErrCode::ENODATA))?;
        Ok(consume(value))
    }

    /// Set extended attribute of a file.
    ///
    /// # Params
    ///
    /// * `inode` - the inode of the file
    /// * `name` - the name of the attribute
    /// * `value` - the value of the attribute
    ///
    /// # Error
    ///
    /// `ENOSPC` - xattr block does not have enough space
    pub fn setxattr(&self, inode: InodeId, name: &[u8], value: &[u8]) -> Result<()> {
        self.ensure_mutable()?;
        self.setxattr_with_flags(inode, name, value, false, false)
    }

    /// Set extended attribute of a file with Linux create/replace semantics.
    ///
    /// Existing xattr blocks are modified on a cloned candidate block first and
    /// written back only after the whole operation succeeds. This preserves the
    /// old value when replacing with a value that does not fit.
    pub fn setxattr_with_flags(
        &self,
        inode: InodeId,
        name: &[u8],
        value: &[u8],
        create: bool,
        replace: bool,
    ) -> Result<()> {
        self.ensure_mutable()?;
        XattrEntry::validate_name(name)?;
        self.update_xattr(inode, name, Some(value), create, replace, None)
            .map(|_| ())
    }

    /// Remove extended attribute of a file.
    ///
    /// # Params
    ///
    /// * `inode` - the inode of the file
    /// * `name` - the name of the attribute
    ///
    /// # Error
    ///
    /// `ENODATA` - the attribute does not exist
    pub fn removexattr(&self, inode: InodeId, name: &[u8]) -> Result<()> {
        self.ensure_mutable()?;
        XattrEntry::validate_name(name)?;
        self.update_xattr(inode, name, None, false, true, None)
            .map(|_| ())
    }

    /// Publish an ACL and its corresponding mode and ctime under the same inode lock.
    /// A mode-equivalent ACL can be absent in both the old and new states.
    pub fn set_acl(
        &self,
        inode: InodeId,
        default: bool,
        value: Option<&[u8]>,
        perm: Option<InodeMode>,
        ctime: InodeTime,
    ) -> Result<bool> {
        self.ensure_mutable()?;
        let name: &[u8] = if default {
            b"system.posix_acl_default"
        } else {
            b"system.posix_acl_access"
        };
        self.update_xattr(
            inode,
            name,
            value,
            false,
            false,
            Some(AclMetadata::Set { perm, ctime }),
        )
    }

    /// Commit a non-size setattr and its corresponding access ACL together.
    pub fn setattr_with_access_acl(
        &self,
        inode: InodeId,
        attr: SetAttr,
        value: Option<&[u8]>,
    ) -> Result<()> {
        self.ensure_mutable()?;
        if attr.size.is_some() || attr.mode.is_none() {
            return Err(Ext4Error::new(ErrCode::EINVAL));
        }
        self.update_xattr(
            inode,
            b"system.posix_acl_access",
            value,
            false,
            false,
            Some(AclMetadata::Chmod(attr)),
        )
        .map(|_| ())
    }

    /// List extended attributes of a file.
    ///
    /// # Params
    ///
    /// * `inode` - the inode of the file
    ///
    /// # Returns
    ///
    /// The length of the NUL-separated byte names. An empty buffer probes
    /// the size; copying uses the same checked block snapshot.
    pub fn listxattr(&self, inode: InodeId, buf: &mut [u8]) -> Result<usize> {
        let _view = self.lock_xattr_read_view()?;
        let inode_ref = self.read_inode(inode)?;
        let body = self.inode_xattr_body(&inode_ref)?;
        let home = inode_ref.inode.xattr_block();
        if home == 0 {
            return body.list(buf);
        }
        let block = XattrBlock::new(self.read_block(home)?);
        self.verify_xattr_block_checksum(home, &block)?;
        let body_size = body.list(&mut [])?;
        if body_size == 0 {
            return block.list(buf);
        }
        let total = body_size + block.list_after(&body, &mut [])?;
        if buf.is_empty() {
            return Ok(total);
        }
        if buf.len() < total {
            return Err(Ext4Error::new(ErrCode::ERANGE));
        }
        let (inline, external) = buf.split_at_mut(body_size);
        body.list(inline)?;
        block.list_after(&body, external)?;
        Ok(total)
    }
    /// External xattr replacement is one allocation/reference/inode operation.
    /// Shared Linux xattr blocks are copied, never changed through another
    /// inode's reference. All fallible candidate construction precedes commit.
    fn update_xattr(
        &self,
        inode_id: InodeId,
        name: &[u8],
        value: Option<&[u8]>,
        create: bool,
        replace: bool,
        acl: Option<AclMetadata>,
    ) -> Result<bool> {
        let _metadata = self.lock_transactional_metadata_mutation()?;
        let _inode = self.inode_mutation_locks[self.inode_mutation_lock_index(inode_id)].lock();
        let mut inode = self.read_inode(inode_id)?;
        let old_home = inode.inode.xattr_block();
        if old_home != 0 && inode.inode.fs_block_count() == 0 {
            return Err(Ext4Error::new(ErrCode::EIO));
        }
        // At most: inode table, old/new xattr, bitmap, GDT and superblock.
        let transaction = self.transaction_start(6)?;
        // Validate the on-disk inode before changing any checksummed fields.
        let body = self.inode_xattr_body(&inode)?;
        let raw_body = inode.inode.xattr_body()?;
        let internal_value = body.get(name)?;
        let in_body = internal_value.is_some();
        // Read any external copy before changing the inode. Old writers
        // unaware of inode-body xattrs could create the same name twice.
        let (external, shared) = if old_home == 0 {
            (None, false)
        } else {
            let (header, image) = self.transaction_read_xattr_block(&transaction, old_home)?;
            (Some(XattrBlock::new(image)), header.refcount() > 1)
        };
        let external_value = external
            .as_ref()
            .map(|block| block.get(name))
            .transpose()?
            .flatten();
        let in_block = external_value.is_some();
        if let Some(update) = acl {
            if !(in_body && in_block) && internal_value.or(external_value) == value {
                if matches!(update, AclMetadata::Set { perm, .. } if perm.is_none_or(|mode| mode.perm() == inode.inode.perm()))
                {
                    return Ok(false);
                }
                return self.finish_xattr_update(transaction, &mut inode, acl, None);
            }
        }
        if create && (in_body || in_block) {
            return Err(Ext4Error::new(ErrCode::EEXIST));
        }
        if !in_body && !in_block && (replace || value.is_none()) {
            return Err(Ext4Error::new(ErrCode::ENODATA));
        }
        if in_body || (acl.is_some() && !in_block) {
            let mut scratch = [0u8; 128];
            let new_body = &mut scratch[..raw_body.len()];
            if !in_block {
                match body.rewrite_body(name, value, new_body) {
                    Ok(()) => {
                        inode.inode.replace_xattr_body(new_body)?;
                        return self.finish_xattr_update(transaction, &mut inode, acl, None);
                    }
                    Err(error) if error.code() == ErrCode::ENOSPC => {}
                    // An unrelated EA inode prevents repacking the body, but
                    // still permits adding the new ACL to an external block.
                    Err(error) if !in_body && error.code() == ErrCode::ENOTSUP => {}
                    Err(error) => return Err(error),
                }
            }
            if in_body {
                new_body.fill(0);
                body.rewrite_body(name, None, new_body)?;
                inode.inode.replace_xattr_body(new_body)?;
            }
        }
        let mut candidate = if let Some(block) = external {
            block.validate_inline()?;
            block
        } else {
            let mut block = XattrBlock::new(Block::new(0, try_filled_bytes(0)?));
            block.init();
            block
        };
        if in_block {
            candidate.remove(name);
        }
        if let Some(value) = value {
            if !candidate.insert(name, value) {
                return Err(Ext4Error::new(ErrCode::ENOSPC));
            }
        }
        let pending = PendingXattrBlock {
            empty: value.is_none() && candidate.is_empty()?,
            image: candidate.block(),
            shared,
            inode_changed: in_body || acl.is_some(),
        };
        self.finish_xattr_update(transaction, &mut inode, acl, Some(pending))
    }

    // Called only after the no-op check and construction of the final ACL.
    fn finish_xattr_update<'a>(
        &'a self,
        mut transaction: Transaction<'a>,
        inode: &mut InodeRef,
        acl: Option<AclMetadata>,
        external: Option<PendingXattrBlock>,
    ) -> Result<bool> {
        apply_acl_metadata(inode, acl);
        // The setters have already tried in-place growth. If the layout
        // remains short, merge displaced entries into the pending ACL block.
        // Retain the original image for best-effort fallback on a full disk,
        // in particular when removing the last external ACL.
        if let Some(update) = acl.filter(|_| inode.inode.short_time_fields()) {
            let attr = match update {
                AclMetadata::Chmod(attr) => attr,
                AclMetadata::Set { ctime, .. } => SetAttr {
                    ctime: Some(ctime),
                    ..Default::default()
                },
            };
            if attr.required_time_extension(&inode.inode).is_some() {
                let pending = if let Some(block) = &external {
                    let copy = Block::new(block.image.id, try_copy_bytes(&block.image.data)?);
                    Some((XattrBlock::new(copy), block.shared))
                } else {
                    None
                };
                let expanded = inode.inode.as_ref().clone();
                if self.commit_expanded_time_image(
                    transaction,
                    inode,
                    expanded,
                    Some(&attr),
                    pending,
                )? {
                    return Ok(true);
                }
                transaction = self.transaction_start(6)?;
            }
        }
        let Some(block) = external else {
            self.transaction_stage_inode_with_csum(&mut transaction, inode)?;
            return self.commit_xattr(transaction).map(|()| true);
        };
        if block.empty {
            if !self.uses_journal() {
                transaction.abort();
                return self.direct_detach_xattr_locked(inode).map(|()| true);
            }
            if let Some(home) = self.transaction_release_xattr(&mut transaction, inode)? {
                self.transaction_dealloc_block_range(&mut transaction, home, 1)?;
            }
            return self.commit_xattr(transaction).map(|()| true);
        }
        let image = self.prepare_xattr_image(
            &mut transaction,
            inode,
            XattrBlock::new(block.image),
            block.shared,
            block.inode_changed,
        )?;
        self.publish_xattr_image(transaction, inode, image, block.inode_changed)?;
        Ok(true)
    }

    // The caller holds the transactional metadata gate and inode shard.
    // A simple setattr can share this commit. Compound operations prepare
    // the layout before taking their own credits or consuming reservations.
    #[cold]
    pub(super) fn expand_time_xattrs_locked(
        &self,
        inode: &mut InodeRef,
        required: u16,
        attr: Option<&SetAttr>,
    ) -> Result<bool> {
        // First try packing inside the inode, without touching any external
        // block. The inode is a private copy and repacking only installs a
        // complete image. Publish it with the caller's original transaction.
        match inode.inode.try_expand_extra_isize(required, None) {
            Ok(()) => return Ok(false),
            Err(error) if error.code() == ErrCode::ENOTSUP => return Ok(false),
            Err(error) if error.code() == ErrCode::ENOSPC => {}
            Err(error) => return Err(error),
        }
        // Like ext4_try_to_expand_extra_isize, retain the old layout when
        // credits or space are unavailable. Never retry after publication.
        let transaction = match self.transaction_start(6) {
            Ok(transaction) => transaction,
            Err(error) if error.code() == ErrCode::ENOSPC => return Ok(false),
            Err(error) => return Err(error),
        };
        let expanded = inode.inode.as_ref().clone();
        self.commit_expanded_time_image(transaction, inode, expanded, attr, None)
    }

    #[cold]
    fn commit_expanded_time_image(
        &self,
        mut transaction: Transaction<'_>,
        inode: &mut InodeRef,
        mut expanded: Inode,
        attr: Option<&SetAttr>,
        external: Option<(XattrBlock, bool)>,
    ) -> Result<bool> {
        let old = inode.inode.xattr_block();
        let prepare = (|| {
            let (mut block, shared) = if let Some(pending) = external {
                pending
            } else if old == 0 {
                let mut block = XattrBlock::new(Block::new(0, try_filled_bytes(0)?));
                block.init();
                (block, false)
            } else {
                if inode.inode.fs_block_count() == 0 {
                    return Err(Ext4Error::new(ErrCode::EIO));
                }
                let (header, image) = self.transaction_read_xattr_block(&transaction, old)?;
                let block = XattrBlock::new(image);
                block.validate_inline()?;
                (block, header.refcount() > 1)
            };
            expanded.try_expand_extra_isize(Inode::EXTRA_ISIZE, Some(&mut block))?;
            self.prepare_xattr_image(&mut transaction, inode, block, shared, true)
        })();
        let image = match prepare {
            Ok(image) => image,
            Err(error) if matches!(error.code(), ErrCode::ENOSPC | ErrCode::ENOTSUP) => {
                return Ok(false)
            }
            Err(error) => return Err(error),
        };
        *inode.inode = expanded;
        if let Some(attr) = attr {
            Self::apply_setattr_fields(inode, attr);
        }
        self.publish_xattr_image(transaction, inode, image, true)?;
        Ok(true)
    }

    // Reserve ownership before changing the live inode. Direct must copy
    // even a private block when its contents change together with the inode.
    fn prepare_xattr_image(
        &self,
        transaction: &mut Transaction<'_>,
        inode: &InodeRef,
        candidate: XattrBlock,
        shared: bool,
        inode_changed: bool,
    ) -> Result<Block> {
        let old = inode.inode.xattr_block();
        let allocate = old == 0 || shared || (inode_changed && !self.uses_journal());
        let home = if allocate {
            if !self.uses_journal() && !self.block_device.supports_reliable_flush() {
                return Err(Ext4Error::new(ErrCode::ENOTSUP));
            }
            self.transaction_alloc_metadata_block(transaction, inode.id, None)?
        } else {
            old
        };
        let mut image = candidate.block();
        image.id = home;
        let mut header = XattrHeader::from_bytes(&image.data[..]);
        header.set_refcount(1);
        image.data[..core::mem::size_of::<XattrHeader>()].copy_from_slice(header.to_bytes());
        let mut candidate = XattrBlock::new(image);
        self.update_xattr_block_checksum(home, &mut candidate)?;
        Ok(candidate.block())
    }

    fn publish_xattr_image(
        &self,
        mut transaction: Transaction<'_>,
        inode: &mut InodeRef,
        image: Block,
        inode_changed: bool,
    ) -> Result<()> {
        let old = inode.inode.xattr_block();
        if old != image.id {
            if old == 0 {
                let blocks = inode
                    .inode
                    .fs_block_count()
                    .checked_add(1)
                    .ok_or_else(|| Ext4Error::new(ErrCode::EFBIG))?;
                inode.inode.set_fs_block_count(blocks);
            } else if self.uses_journal() {
                // Journal replacement of an existing home is only for COW.
                if self
                    .transaction_release_xattr_block(&mut transaction, old)?
                    .is_some()
                {
                    return Err(Ext4Error::new(ErrCode::EIO));
                }
            }
            inode.inode.set_xattr_block(image.id);
        }
        if inode_changed || old != image.id {
            self.transaction_stage_inode_with_csum(&mut transaction, inode)?;
        }
        if !self.uses_journal() && old != image.id {
            return self.update_xattr_direct(transaction, inode.id, image, old);
        }
        transaction.stage(image.id, image.data)?;
        self.commit_xattr(transaction)
    }

    fn commit_xattr(&self, transaction: Transaction<'_>) -> Result<()> {
        self.commit_metadata_operation(transaction)
            .map(|_| ())
            .map_err(|failure| {
                if failure.poisoned {
                    self.poison(ErrCode::EIO);
                }
                failure.error
            })
    }

    /// The caller holds the exclusive metadata gate and inode shard. Only a
    /// new home changes ownership; private, nonempty updates stay in place.
    fn update_xattr_direct(
        &self,
        mut ownership: Transaction<'_>,
        inode_id: InodeId,
        candidate: Block,
        old_home: PBlockId,
    ) -> Result<()> {
        let home = candidate.id;
        let inode_home = self.inode_disk_pos(inode_id)?.0;
        let inode_image = ownership
            .take_direct_image(inode_home)?
            .ok_or_else(|| Ext4Error::new(ErrCode::EIO))?;

        // A: allocation ownership first, while the old inode still owns its
        // old home. A failed phase is uncertain and already fail-stops.
        self.finish_direct_phase(ownership)?;
        let before_inode = (|| {
            // B: complete, checksum-correct new image must be durable before
            // any inode can make it reachable.
            self.write_block(&candidate)?;
            self.block_device.flush()?;
            let mut root = self.transaction_start(1)?;
            root.stage(inode_home, inode_image)?;
            Ok(root)
        })();
        let root = match before_inode {
            Ok(root) => root,
            Err(error) => {
                // No inode write was attempted: the new claim cannot be live.
                let rollback = (|| {
                    let mut transaction = self.transaction_start(3)?;
                    self.transaction_dealloc_block_range(&mut transaction, home, 1)?;
                    self.finish_direct_phase(transaction)
                })();
                if let Err(rollback_error) = rollback {
                    self.poison(ErrCode::EIO);
                    return Err(rollback_error);
                }
                return Err(error);
            }
        };
        // C: an attempted inode write/flush can already have published the new
        // home. Never roll back its claim after this boundary.
        self.finish_direct_phase(root)?;
        // D: use the explicit OLD home, not the now-published inode pointer.
        if old_home != 0 {
            self.direct_release_xattr_block_locked(old_home)?;
        }
        Ok(())
    }
}

fn copy_xattr_value(value: &[u8], buf: &mut [u8]) -> Result<usize> {
    if !buf.is_empty() {
        let dest = buf
            .get_mut(..value.len())
            .ok_or_else(|| Ext4Error::new(ErrCode::ERANGE))?;
        dest.copy_from_slice(value);
    }
    Ok(value.len())
}

fn apply_acl_metadata(inode: &mut InodeRef, update: Option<AclMetadata>) {
    match update {
        None => {}
        Some(AclMetadata::Chmod(attr)) => Ext4::apply_setattr_fields(inode, &attr),
        Some(AclMetadata::Set { perm, ctime }) => {
            if let Some(perm) = perm {
                inode
                    .inode
                    .set_mode((inode.inode.mode() & InodeMode::TYPE_MASK) | perm.perm());
            }
            inode.inode.set_ctime(ctime);
        }
    }
}
