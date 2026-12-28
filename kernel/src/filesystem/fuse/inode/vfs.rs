use alloc::{string::String, sync::Arc, vec::Vec};
use core::{mem::size_of, sync::atomic::Ordering};

use hashbrown::HashSet;
use system_error::SystemError;

use crate::cgroup::memory::io::MemoryIoSource;
use crate::{
    arch::MMArch,
    filesystem::{
        page_cache::PageCache,
        vfs::{
            file::{File, FileFlags, FileMode, PreopenedFile},
            permission::PermissionMask,
            syscall::RenameFlags,
            utils::DName,
            DirectoryEntry, FilePrivateData, FileSystem, FileType, IndexNode, InodeIdentity,
            InodeMode, LinkMutationCoordinator, LinkRemovalOutcome, Metadata, OpenFileBehavior,
            RenameOutcome, SetMetadataMask, XattrMutation, XattrWriteCheck,
        },
    },
    libs::{casting::DowncastArc, mutex::MutexGuard},
    mm::{
        syscall::{fadvise_end_byte, PosixFadviseFlag},
        MemoryManagementArch,
    },
    time::PosixTimeSpec,
};

use super::super::{
    private_data::{FuseFilePrivateData, FuseRelease},
    protocol::{
        fuse_pack_struct, fuse_read_struct, FuseAccessIn, FuseAttrOut, FuseCreateIn, FuseEntryOut,
        FuseFallocateIn, FuseGetxattrIn, FuseGetxattrOut, FuseLinkIn, FuseMkdirIn, FuseMknodIn,
        FuseReadIn, FuseRename2In, FuseRenameIn, FuseSetattrIn, FuseSetxattrInCompat, FuseWriteIn,
        FuseWriteOut, FATTR_ATIME, FATTR_CTIME, FATTR_GID, FATTR_MODE, FATTR_MTIME, FATTR_SIZE,
        FATTR_UID, FOPEN_DIRECT_IO, FOPEN_NONSEEKABLE, FOPEN_STREAM, FUSE_ACCESS, FUSE_CREATE,
        FUSE_FALLOCATE, FUSE_FSYNC, FUSE_FSYNCDIR, FUSE_GETXATTR, FUSE_HANDLE_KILLPRIV, FUSE_LINK,
        FUSE_LISTXATTR, FUSE_LOOKUP, FUSE_MKDIR, FUSE_MKNOD, FUSE_OPEN, FUSE_OPENDIR, FUSE_READDIR,
        FUSE_READDIRPLUS, FUSE_READLINK, FUSE_RELEASE, FUSE_RELEASEDIR, FUSE_REMOVEXATTR,
        FUSE_RENAME, FUSE_RENAME2, FUSE_RMDIR, FUSE_SETATTR, FUSE_SETXATTR, FUSE_SYMLINK,
        FUSE_UNLINK, FUSE_WRITE, FUSE_WRITEBACK_CACHE,
    },
};
use super::FuseNode;

impl FuseNode {
    pub(crate) fn lookup_name(
        &self,
        name: &[u8],
    ) -> Result<Option<Arc<dyn IndexNode>>, SystemError> {
        self.check_not_stale()?;
        self.ensure_dir()?;
        if name == b"." {
            let this = self.self_ref.upgrade().ok_or(SystemError::ENOENT)?;
            return Ok(Some(this));
        }
        if name == b".." {
            return self.parent().map(Some);
        }

        let utf8_name = core::str::from_utf8(name).ok();
        if let Some(name) = utf8_name {
            if let Some(child) = self.lookup_cached_child(name) {
                return Ok(Some(child));
            }
        }

        let names = self
            .lookup_cache
            .lock()
            .names
            .get_or_insert_with(Default::default)
            .clone();
        names.with(name, || {
            self.check_not_stale()?;
            if let Some(name) = utf8_name {
                if self.conn.permits_cached_lookup() {
                    if let Some(child) = self.lookup_cached_child(name) {
                        return Ok(Some(child as Arc<dyn IndexNode>));
                    }
                }
            }
            self.lookup_uncached_name(name, utf8_name)
        })
    }

    fn lookup_uncached_name(
        &self,
        name: &[u8],
        utf8_name: Option<&str>,
    ) -> Result<Option<Arc<dyn IndexNode>>, SystemError> {
        let request_epoch = self.conn.sample_attr_epoch();
        let reply = self.directory_request(FUSE_LOOKUP, &Self::name_payload(name));
        let payload = match reply {
            Ok(payload) => payload,
            Err(err) => {
                if let Some(name) = utf8_name {
                    self.invalidate_lookup_cache(name);
                }
                if err == SystemError::ENOENT {
                    return Ok(None);
                }
                return Err(err);
            }
        };
        let entry: FuseEntryOut = fuse_read_struct(&payload)?;
        if entry.nodeid == 0 {
            return Ok(None);
        }
        let md = Self::metadata_from_valid_entry(&entry, SystemError::ENOENT, None).inspect_err(
            |_| {
                let _ = self.conn.queue_forget(entry.nodeid, 1);
            },
        )?;
        if entry.nodeid == self.nodeid {
            let _ = self.conn.queue_forget(entry.nodeid, 1);
            return Err(SystemError::EIO);
        }

        let mut consumed = false;
        let result = (|| {
            let fs = self.fs.upgrade().ok_or(SystemError::ENOENT)?;
            let parent = self.self_ref.upgrade().ok_or(SystemError::ENOENT)?;
            let child = fs.get_or_create_node_with_generation(
                entry.nodeid,
                Some(parent),
                Some(md.clone()),
                Some(entry.generation),
                1,
                entry.attr.flags,
            )?;
            consumed = true;
            Ok(child)
        })();
        let child = match result {
            Ok(child) => child,
            Err(err) => {
                if entry.nodeid != 0 && !consumed {
                    let _ = self.conn.queue_forget(entry.nodeid, 1);
                }
                return Err(err);
            }
        };
        if let Some(name) = utf8_name {
            child.set_dname(name);
        }
        child.set_lookup_attr_flags(entry.attr.flags);
        child.merge_cached_metadata_from_daemon(
            md,
            entry.attr_valid,
            entry.attr_valid_nsec,
            request_epoch,
            entry.attr.flags,
        );
        if let Some(name) = utf8_name {
            self.cache_lookup_child(
                name,
                &child,
                entry.generation,
                entry.entry_valid,
                entry.entry_valid_nsec,
            );
        }
        self.advise_readdirplus();
        Ok(Some(child))
    }

    /// Called under setattr_lock by both public xattr removal and primary writes.
    fn removexattr_locked(
        &self,
        name: &[u8],
    ) -> Result<usize, crate::mm::allocation::MemoryAllocationError> {
        self.check_not_stale()?;
        if self.conn.no_xattr(FUSE_REMOVEXATTR) {
            return Err(SystemError::EOPNOTSUPP_OR_ENOTSUP.into());
        }
        match self.request_name_bytes(FUSE_REMOVEXATTR, self.nodeid, name) {
            Ok(_) => Ok(0),
            Err(SystemError::ENOSYS) => Err(self.fuse_xattr_unsupported(FUSE_REMOVEXATTR).into()),
            Err(err) => Err(err.into()),
        }
    }

    /// The caller holds setattr_lock across this stage and primary data I/O.
    /// Do not call public metadata setters here: they acquire that same lock.
    fn remove_write_privileges_locked(
        &self,
        stage: &mut crate::filesystem::vfs::WritePrivilegeStage<'_>,
    ) -> Result<(), crate::mm::allocation::MemoryAllocationError> {
        let metadata = self.cached_or_fetch_metadata()?;
        let context = crate::filesystem::vfs::permission::InodeOpContext::legacy();
        let remove_mode = context.cred.as_ref().is_some_and(|cred| {
            crate::filesystem::vfs::vcore::prepare_write_side_effect_metadata_with_cred(
                metadata.clone(),
                metadata.size.max(0) as usize,
                cred,
            )
            .1
            .contains(SetMetadataMask::MODE)
        });
        // Linux commoncap treats a nonpositive GETXATTR (including errors) as
        // no capability. Only a real removal error can reject this write.
        let remove_capability = self
            .getxattr(b"security.capability", &mut [])
            .is_ok_and(|size| size > 0);
        if !remove_mode && !remove_capability {
            stage.complete();
            return Ok(());
        }
        // notify_change rechecks ATTR_KILL_PRIV before entering fuse_setattr.
        let remove_capability = remove_capability
            && self
                .getxattr(b"security.capability", &mut [])
                .is_ok_and(|size| size > 0);
        let daemon_handles_mode = self.conn().has_init_flag(FUSE_HANDLE_KILLPRIV);
        let mut mode = metadata.mode;
        let mut valid = 0;
        if remove_mode && !daemon_handles_mode {
            // fuse_setattr recalculates automatic mode removal from fresh
            // daemon attributes, retaining non-executable SGID.
            mode = self.fetch_attr()?.mode;
            let previous = mode;
            mode.remove(InodeMode::S_ISUID);
            if mode.contains(InodeMode::S_IXGRP) {
                mode.remove(InodeMode::S_ISGID);
            }
            if mode != previous {
                valid = FATTR_MODE;
            }
        }
        if remove_capability {
            match self.removexattr_locked(b"security.capability") {
                Ok(_)
                | Err(crate::mm::allocation::MemoryAllocationError::System(
                    SystemError::EOPNOTSUPP_OR_ENOTSUP,
                )) => {}
                Err(error) => return Err(error),
            }
        }
        // Non-truncate MODE changes drain existing dirty data before SETATTR.
        // Release this exclusion before faulting in any user source mapping.
        let drain = valid != 0 && self.conn().has_init_flag(FUSE_WRITEBACK_CACHE);
        if drain {
            self.sync_dirty_cached_pages()?;
        }
        let barrier = drain.then(|| self.writeback_barrier.write());
        if let Some(barrier) = barrier.as_ref() {
            self.sync_dirty_cached_pages_admitted(barrier)?;
        }
        let input = FuseSetattrIn {
            valid,
            padding: 0,
            fh: 0,
            size: 0,
            lock_owner: 0,
            atime: 0,
            mtime: 0,
            ctime: 0,
            atimensec: 0,
            mtimensec: 0,
            ctimensec: 0,
            mode: mode.bits(),
            unused4: 0,
            uid: 0,
            gid: 0,
            unused5: 0,
        };
        let epoch = self.attr_version();
        let payload = self
            .conn()
            .request(FUSE_SETATTR, self.nodeid, fuse_pack_struct(&input))?;
        let output: FuseAttrOut = fuse_read_struct(&payload)?;
        // In writeback mode the daemon may still report an older EOF/cmtime.
        self.merge_cached_metadata_from_daemon(
            Self::attr_to_metadata(&output.attr),
            output.attr_valid,
            output.attr_valid_nsec,
            epoch,
            output.attr.flags,
        );
        drop(barrier);
        stage.complete();
        // notify_change snapshots this mask before fuse_setattr strips MODE
        // for a HANDLE_KILLPRIV daemon. Capability removal alone is silent.
        if remove_mode {
            stage.commit_attrib();
        }
        Ok(())
    }

    fn write_with_open(
        &self,
        offset: usize,
        len: usize,
        buf: &[u8],
        private_data: &super::super::private_data::FuseOpenPrivateData,
        owner: &Arc<crate::cgroup::memory::MemoryAccount>,
        creator: &Arc<crate::cgroup::memory::object::ObjectAccount>,
    ) -> Result<usize, crate::mm::allocation::MemoryAllocationError> {
        self.check_not_stale()?;
        self.ensure_regular()?;
        if buf.len() < len {
            return Err(SystemError::EINVAL.into());
        }
        if len > 0 {
            let end = offset.checked_add(len).ok_or(SystemError::EOVERFLOW)?;
            self.resolve_pending_short_read_truncate(end)?;
        }
        let fh = private_data.fh;
        let file_flags = private_data.open_flags;
        let fopen_flags = private_data.fopen_flags;
        if self.dax_active() {
            let lock_owner = crate::filesystem::vfs::vcore::current_file_lock_owner_id();
            loop {
                match self.dax_write_or_fuse_locked(offset, &buf[..len], private_data, lock_owner) {
                    Err(SystemError::EAGAIN_OR_EWOULDBLOCK) => {
                        if self.dax_host_invalidation_blocked() {
                            self.dax_wait_host_invalidation_interruptible()?;
                        } else {
                            self.conn().reclaim_one_dax_range_interruptible()?;
                        }
                    }
                    result => return result.map_err(Into::into),
                }
            }
        }
        let max_write = core::cmp::min(self.conn().max_write(), self.max_pages_bytes());
        if max_write == 0 {
            return Err(SystemError::EIO.into());
        }
        let cached_write =
            (fopen_flags & FOPEN_DIRECT_IO) == 0 && (file_flags & FileFlags::O_DIRECT.bits()) == 0;
        let lock_owner = if cached_write {
            0
        } else {
            crate::filesystem::vfs::vcore::current_file_lock_owner_id()
        };
        if cached_write && self.conn().has_init_flag(FUSE_WRITEBACK_CACHE) {
            let mut total_written = 0usize;
            while total_written < len {
                let chunk = core::cmp::min(max_write, len - total_written);
                let chunk_offset = offset
                    .checked_add(total_written)
                    .ok_or(SystemError::EOVERFLOW)?;
                let result = {
                    let _barrier = self.writeback_barrier.read();
                    self.try_writeback_cache_write(
                        chunk_offset,
                        &buf[total_written..total_written + chunk],
                        private_data,
                        owner,
                        creator,
                    )
                };
                match result {
                    Ok(wrote) => {
                        total_written += wrote;
                        if wrote < chunk {
                            break;
                        }
                    }
                    // Never reclaim under an outer File/Overlay transaction.
                    // A committed prefix is reported once, not replayed after
                    // admission recovery; zero-progress failure stays typed.
                    Err(_) if total_written != 0 => return Ok(total_written),
                    Err(error) => return Err(error),
                }
            }
            return Ok(total_written);
        }
        let _writeback_guard = if cached_write {
            Some(self.writeback_barrier.read())
        } else {
            None
        };
        let _direct_write_guard = if cached_write {
            None
        } else {
            Some(self.writeback_barrier.write())
        };
        let mut total_written = 0usize;
        if !cached_write {
            self.prepare_direct_io_range(
                offset,
                len,
                private_data,
                true,
                _direct_write_guard
                    .as_ref()
                    .expect("direct writeback admission guard"),
            )?;
        }
        let cached_page_cache = if cached_write {
            self.cached_page_cache()
        } else {
            None
        };
        let _cached_write_guard = cached_page_cache
            .as_ref()
            .map(|page_cache| page_cache.invalidate_write());
        if let Some(page_cache) = cached_page_cache.as_ref() {
            // Serialize ordinary cached writes against page-cache writeback so an older
            // dirty mmap page cannot be written back after the daemon sees this write.
            self.prepare_cached_write_range(page_cache, offset, len)?;
        }

        while total_written < len {
            let chunk = core::cmp::min(max_write, len - total_written);
            let chunk_offset = offset
                .checked_add(total_written)
                .ok_or(SystemError::EOVERFLOW)?;

            let write_in = FuseWriteIn {
                fh,
                offset: chunk_offset as u64,
                size: chunk as u32,
                write_flags: if cached_write {
                    0
                } else {
                    Self::direct_write_flags(lock_owner)
                },
                lock_owner,
                flags: file_flags,
                padding: 0,
            };
            let mut payload_in = Vec::with_capacity(size_of::<FuseWriteIn>() + chunk);
            payload_in.extend_from_slice(fuse_pack_struct(&write_in));
            payload_in.extend_from_slice(&buf[total_written..total_written + chunk]);
            let out: FuseWriteOut = match self
                .conn()
                .request(FUSE_WRITE, self.nodeid, &payload_in)
                .and_then(|payload| fuse_read_struct(&payload))
            {
                Ok(out) => out,
                Err(_) if total_written != 0 => break,
                Err(error) => return Err(error.into()),
            };
            if out.size as usize > chunk {
                return if total_written > 0 {
                    Ok(total_written)
                } else {
                    Err(SystemError::EIO.into())
                };
            }
            let wrote = out.size as usize;
            self.note_successful_write(chunk_offset, wrote)?;
            if wrote != 0 && (!cached_write || self.conn().has_init_flag(FUSE_HANDLE_KILLPRIV)) {
                self.expire_attributes_after_daemon_write();
            }
            let cache_result = if cached_write {
                if let Some(page_cache) = cached_page_cache.as_ref() {
                    self.update_cached_pages_after_write(
                        page_cache,
                        chunk_offset,
                        &buf[total_written..total_written + wrote],
                    )
                } else {
                    Ok(())
                }
            } else {
                self.invalidate_cached_pages_after_direct_write(chunk_offset, wrote)
            };
            total_written += wrote;
            if cache_result.is_err() {
                break;
            }
            if wrote < chunk {
                break;
            }
        }

        Ok(total_written)
    }
}

impl IndexNode for FuseNode {
    fn link_mutation_coordinator(&self) -> Option<&LinkMutationCoordinator> {
        Some(&self.link_mutation_coordinator)
    }

    fn inode_generation(&self) -> u64 {
        self.node_incarnation()
    }

    fn append_lock_fs(&self) -> Option<Arc<dyn FileSystem>> {
        self.try_fs()
    }

    fn as_any_ref(&self) -> &dyn core::any::Any {
        self
    }

    fn read_sync(&self, offset: usize, buf: &mut [u8]) -> Result<usize, SystemError> {
        let _ = (offset, buf);
        self.check_not_stale()?;
        self.ensure_regular()?;
        Err(SystemError::ENOSYS)
    }

    fn write_sync(&self, offset: usize, buf: &[u8]) -> Result<usize, SystemError> {
        let _ = (offset, buf);
        self.check_not_stale()?;
        self.ensure_regular()?;
        Err(SystemError::ENOSYS)
    }

    fn mmap(&self, start: usize, len: usize, offset: usize) -> Result<(), SystemError> {
        let _ = (start, len, offset);
        self.check_not_stale()?;
        self.ensure_regular()?;
        self.ensure_page_cache()?;
        Ok(())
    }

    fn check_mmap_file(
        &self,
        file: &Arc<crate::filesystem::vfs::file::File>,
        len: usize,
        offset: usize,
        vm_flags: crate::mm::VmFlags,
    ) -> Result<(), crate::mm::allocation::MemoryAllocationError> {
        let _ = (len, offset);
        self.check_not_stale()?;
        if file.file_type() != FileType::File {
            return Err(SystemError::EINVAL.into());
        }

        let data = file.private_data.lock();
        let FilePrivateData::Fuse(FuseFilePrivateData::File(open)) = &*data else {
            return Err(SystemError::EINVAL.into());
        };
        if !open.allows_cached_mmap(vm_flags) && !self.dax_active() {
            return Err(SystemError::ENODEV.into());
        }

        Ok(())
    }

    fn mmap_vm_flags(
        &self,
        _file: &Arc<crate::filesystem::vfs::file::File>,
        vm_flags: crate::mm::VmFlags,
    ) -> Result<crate::mm::VmFlags, SystemError> {
        if self.dax_active() {
            Ok(vm_flags | crate::mm::VmFlags::VM_MIXEDMAP)
        } else {
            Ok(vm_flags)
        }
    }

    fn mmap_file(
        &self,
        file: &Arc<crate::filesystem::vfs::file::File>,
        start: usize,
        len: usize,
        offset: usize,
        vm_flags: crate::mm::VmFlags,
    ) -> Result<Arc<crate::filesystem::vfs::file::File>, crate::mm::allocation::MemoryAllocationError>
    {
        let _ = (start, len, offset);
        self.check_not_stale()?;
        if file.file_type() != FileType::File {
            return Err(SystemError::EINVAL.into());
        }

        let direct_io = {
            let data = file.private_data.lock();
            let FilePrivateData::Fuse(FuseFilePrivateData::File(open)) = &*data else {
                return Err(SystemError::EINVAL.into());
            };
            if !open.allows_cached_mmap(vm_flags) && !self.dax_active() {
                return Err(SystemError::ENODEV.into());
            }
            open.fopen_flags & FOPEN_DIRECT_IO != 0
        };
        if direct_io && !self.dax_active() {
            self.invalidate_clean_page_cache()?;
        }

        self.ensure_page_cache()?;
        Ok(file.clone())
    }

    fn supports_posix_acl(&self) -> bool {
        // FUSE also supports passing ACL xattrs through to older daemons.
        // The actual request may still be rejected by the daemon.
        true
    }

    fn getxattr(&self, name: &[u8], buf: &mut [u8]) -> Result<usize, SystemError> {
        self.check_not_stale()?;
        if self.conn.no_xattr(FUSE_GETXATTR) {
            return Err(SystemError::EOPNOTSUPP_OR_ENOTSUP);
        }
        let requested = core::cmp::min(buf.len(), Self::XATTR_SIZE_MAX);
        let inarg = FuseGetxattrIn {
            size: requested as u32,
            padding: 0,
        };
        let payload_in = Self::pack_struct_and_name_bytes_payload(&inarg, name);
        let payload = match self.conn().request(FUSE_GETXATTR, self.nodeid, &payload_in) {
            Ok(payload) => payload,
            Err(SystemError::ENOSYS) => return Err(self.fuse_xattr_unsupported(FUSE_GETXATTR)),
            Err(err) => return Err(err),
        };

        if buf.is_empty() {
            let out: FuseGetxattrOut = fuse_read_struct(&payload)?;
            return Ok(core::cmp::min(out.size as usize, Self::XATTR_SIZE_MAX));
        }
        if payload.len() > buf.len() {
            return Err(SystemError::ERANGE);
        }
        if payload.len() > Self::XATTR_SIZE_MAX {
            return Err(SystemError::E2BIG);
        }
        buf[..payload.len()].copy_from_slice(&payload);
        Ok(payload.len())
    }

    fn mutate_xattr(
        &self,
        name: &[u8],
        mutation: XattrMutation<'_>,
        check: Option<&XattrWriteCheck<'_>>,
    ) -> Result<usize, crate::mm::allocation::MemoryAllocationError> {
        let _setattr_guard = self.setattr_lock.lock();
        if let Some(check) = check {
            check(&self.metadata()?)?;
        }
        let XattrMutation::Set(value, flags) = mutation else {
            return self.removexattr_locked(name);
        };
        self.check_not_stale()?;
        if self.conn.no_xattr(FUSE_SETXATTR) {
            return Err(SystemError::EOPNOTSUPP_OR_ENOTSUP.into());
        }
        if value.len() > Self::XATTR_SIZE_MAX {
            return Err(SystemError::E2BIG.into());
        }
        let inarg = FuseSetxattrInCompat {
            size: value.len() as u32,
            flags: flags.bits() as u32,
        };
        let mut payload_in = Self::pack_struct_and_name_bytes_payload(&inarg, name);
        payload_in.extend_from_slice(value);
        match self.conn().request(FUSE_SETXATTR, self.nodeid, &payload_in) {
            Ok(_) => Ok(0),
            Err(SystemError::ENOSYS) => Err(self.fuse_xattr_unsupported(FUSE_SETXATTR).into()),
            Err(err) => Err(err.into()),
        }
    }

    fn listxattr(&self, buf: &mut [u8]) -> Result<usize, SystemError> {
        self.check_not_stale()?;
        if self.conn.no_xattr(FUSE_LISTXATTR) {
            return Err(SystemError::EOPNOTSUPP_OR_ENOTSUP);
        }
        let requested = core::cmp::min(buf.len(), Self::XATTR_LIST_MAX);
        let inarg = FuseGetxattrIn {
            size: requested as u32,
            padding: 0,
        };
        let payload =
            match self
                .conn()
                .request(FUSE_LISTXATTR, self.nodeid, fuse_pack_struct(&inarg))
            {
                Ok(payload) => payload,
                Err(SystemError::ENOSYS) => return Err(self.fuse_xattr_unsupported(FUSE_LISTXATTR)),
                Err(err) => return Err(err),
            };

        if buf.is_empty() {
            let out: FuseGetxattrOut = fuse_read_struct(&payload)?;
            return Ok(core::cmp::min(out.size as usize, Self::XATTR_LIST_MAX));
        }
        if payload.len() > buf.len() {
            return Err(SystemError::ERANGE);
        }
        if payload.len() > Self::XATTR_LIST_MAX {
            return Err(SystemError::E2BIG);
        }
        Self::verify_xattr_list(&payload)?;
        buf[..payload.len()].copy_from_slice(&payload);
        Ok(payload.len())
    }

    fn resize_open_truncate(
        &self,
        len: usize,
        lock_owner: u64,
        data: MutexGuard<FilePrivateData>,
        context: &crate::filesystem::vfs::OpenTruncateContext,
    ) -> Result<(), crate::mm::allocation::MemoryAllocationError> {
        if self
            .conn
            .has_init_flag(super::super::protocol::FUSE_ATOMIC_O_TRUNC)
        {
            drop(data);
            return Ok(());
        }
        // Linux clears the file handle for the ATTR_OPEN truncate stage before
        // translating it to FUSE_SETATTR.  Only ftruncate carries FATTR_FH;
        // open(O_TRUNC) still carries the lock owner but is path based here.
        drop(data);
        self.resize_with_metadata(len, lock_owner, &context.requested, context.mask)
    }

    fn open(
        &self,
        mut data: MutexGuard<FilePrivateData>,
        flags: &FileFlags,
    ) -> Result<(), crate::mm::allocation::MemoryAllocationError> {
        self.check_not_stale()?;
        let md = self.cached_or_fetch_metadata()?;
        match md.file_type {
            FileType::Dir => self
                .open_common(FUSE_OPENDIR, &mut data, flags)
                .map_err(Into::into),
            FileType::File => self
                .open_common(FUSE_OPEN, &mut data, flags)
                .map_err(Into::into),
            _ => Err(SystemError::EINVAL.into()),
        }
    }

    fn configure_open_file(&self, data: &FilePrivateData, behavior: &mut OpenFileBehavior) {
        if behavior.data_file_write_checks {
            behavior.direct_io = crate::filesystem::vfs::file::DirectIoPolicy::OwnerManaged;
        }
        let mode = &mut behavior.mode;
        let fopen_flags = match data {
            FilePrivateData::Fuse(FuseFilePrivateData::File(p))
            | FilePrivateData::Fuse(FuseFilePrivateData::Dir(p)) => p.fopen_flags,
            _ => return,
        };

        if (fopen_flags & FOPEN_STREAM) != 0 {
            mode.remove(
                FileMode::FMODE_LSEEK
                    | FileMode::FMODE_PREAD
                    | FileMode::FMODE_PWRITE
                    | FileMode::FMODE_ATOMIC_POS,
            );
            mode.insert(FileMode::FMODE_STREAM);
        } else if (fopen_flags & FOPEN_NONSEEKABLE) != 0 {
            mode.remove(FileMode::FMODE_LSEEK | FileMode::FMODE_PREAD | FileMode::FMODE_PWRITE);
        }
    }

    fn flush_file(
        &self,
        data: MutexGuard<FilePrivateData>,
        lock_owner: u64,
    ) -> Result<(), crate::mm::allocation::MemoryAllocationError> {
        let fuse_data = match &*data {
            FilePrivateData::Fuse(data) => data.clone(),
            _ => return Ok(()),
        };
        drop(data);

        match fuse_data {
            FuseFilePrivateData::File(p) => {
                self.flush_open_file(&p, lock_owner).map_err(Into::into)
            }
            FuseFilePrivateData::Dir(_) | FuseFilePrivateData::Dev(_) => Ok(()),
        }
    }

    fn close(&self, data: MutexGuard<FilePrivateData>) -> Result<(), SystemError> {
        // `IndexNode::close()` is called from `File::drop()`, i.e. after the
        // last `Arc<File>` reference is gone.  User-visible FUSE_FLUSH errors
        // are handled by `flush_file()` on fd close; this final close only
        // drains dirty mappings and sends RELEASE.
        let fuse_data = match &*data {
            FilePrivateData::Fuse(data) => data.clone(),
            _ => return Ok(()),
        };
        drop(data);

        match fuse_data {
            FuseFilePrivateData::File(p) => {
                let writeback_result = if p.writeback_handle.is_some() {
                    self.sync_dirty_cached_pages()
                } else {
                    Ok(())
                };
                if let Some(handle) = &p.writeback_handle {
                    self.unregister_writeback_handle(handle);
                }
                if p.no_open {
                    return writeback_result;
                }
                let node = self.self_ref.upgrade().ok_or(SystemError::EIO)?;
                p.lifetime.close_or_defer(FuseRelease::File {
                    node,
                    fh: p.fh,
                    flags: p.open_flags,
                });
                writeback_result
            }
            FuseFilePrivateData::Dir(p) => {
                if p.no_open {
                    Ok(())
                } else {
                    self.release_common(FUSE_RELEASEDIR, p.fh, p.open_flags, 0);
                    Ok(())
                }
            }
            FuseFilePrivateData::Dev(_) => Ok(()),
        }
    }

    fn fadvise(
        &self,
        file: &Arc<File>,
        offset: i64,
        len: i64,
        advise: i32,
    ) -> Option<Result<usize, SystemError>> {
        if advise != PosixFadviseFlag::WillNeed as i32 {
            return None;
        }
        Some(fadvise_end_byte(offset, len).map(|end_byte| {
            if !self.dax_active() {
                // A hint must not pass cache admission or backend errors to
                // the caller. The existing fill path retires failed pages.
                let _ = self.try_prefetch_file_range(file, offset as usize, end_byte);
            }
            0
        }))
    }

    fn read_at(
        &self,
        offset: usize,
        len: usize,
        buf: &mut [u8],
        data: MutexGuard<FilePrivateData>,
    ) -> Result<usize, crate::mm::allocation::MemoryAllocationError> {
        self.check_not_stale()?;
        if buf.len() < len {
            return Err(SystemError::EINVAL.into());
        }
        // Establish the stable inode type before taking a regular-file open
        // context. Attribute refresh belongs to buffered I/O below; Linux does
        // not enter fuse_cache_read_iter() for DAX/direct reads.
        let cached_md = match self.cached_metadata_snapshot() {
            Some(md) => md,
            None => self.cached_or_fetch_metadata()?,
        };
        if cached_md.file_type == FileType::SymLink {
            if offset != 0 {
                return Ok(0);
            }
            let payload = self.conn().request(FUSE_READLINK, self.nodeid, &[])?;
            let n = core::cmp::min(payload.len(), len);
            buf[..n].copy_from_slice(&payload[..n]);
            return Ok(n);
        }
        if cached_md.file_type != FileType::File {
            return Err(SystemError::EINVAL.into());
        }
        let private_data = Self::fuse_file_private_snapshot(&data)?;
        drop(data);
        let fh = private_data.fh;
        let file_flags = private_data.open_flags;
        let fopen_flags = private_data.fopen_flags;

        if self.dax_active() {
            loop {
                match self.dax_read(offset, &mut buf[..len]) {
                    Err(SystemError::EAGAIN_OR_EWOULDBLOCK) => {
                        if self.dax_host_invalidation_blocked() {
                            self.dax_wait_host_invalidation_interruptible()?;
                        } else {
                            self.conn().reclaim_one_dax_range_interruptible()?;
                        }
                    }
                    result => return result.map_err(Into::into),
                }
            }
        }

        if (fopen_flags & FOPEN_DIRECT_IO) != 0 || (file_flags & FileFlags::O_DIRECT.bits()) != 0 {
            let _barrier = self.writeback_barrier.write();
            self.prepare_direct_io_range(offset, len, &private_data, false, &_barrier)?;
            let lock_owner = crate::filesystem::vfs::vcore::current_file_lock_owner_id();
            return self
                .read_direct_with_open(offset, len, buf, fh, file_flags, lock_owner)
                .map_err(Into::into);
        }

        // Match Linux fuse_cache_read_iter(): AUTO_INVAL_DATA always enters
        // attribute update (the TTL decides whether GETATTR is necessary),
        // while the other mode updates when this read crosses cached EOF. An
        // opened regular file supplies its current fh with FUSE_GETATTR_FH.
        // Permission was already checked at open, so do not repeat the mount
        // policy check on this hot path.
        let cached_size = cached_md.size.max(0) as usize;
        let crosses_cached_eof = offset.saturating_add(len) > cached_size;
        let md = if !private_data.io_config.auto_inval_data && !crosses_cached_eof {
            cached_md
        } else {
            self.update_cached_metadata_for_open_io(cached_md, fh)?
        };

        let (owner, creator) = MemoryIoSource::current_allocation_owners();
        self.try_read_cached_with_open(
            offset,
            len,
            buf,
            &private_data,
            md.size.max(0) as usize,
            &owner,
            &creator,
        )
    }

    fn write_at(
        &self,
        offset: usize,
        len: usize,
        buf: &[u8],
        data: MutexGuard<FilePrivateData>,
    ) -> Result<usize, crate::mm::allocation::MemoryAllocationError> {
        let mut noop = || {};
        let mut stage = crate::filesystem::vfs::WritePrivilegeStage::new(&mut noop);
        self.write_primary_with_privilege_stage(
            offset,
            len,
            crate::filesystem::vfs::PrimaryWriteSource::Kernel(buf),
            crate::filesystem::vfs::WriteOperation::USER_BUFFERED,
            data,
            &mut stage,
        )
        .map(|result| result.written_len)
    }

    fn write_at_with_privilege_stage(
        &self,
        offset: usize,
        len: usize,
        buf: &[u8],
        data: MutexGuard<FilePrivateData>,
        stage: &mut crate::filesystem::vfs::WritePrivilegeStage<'_>,
    ) -> Result<usize, crate::mm::allocation::MemoryAllocationError> {
        self.write_primary_with_privilege_stage(
            offset,
            len,
            crate::filesystem::vfs::PrimaryWriteSource::Kernel(buf),
            crate::filesystem::vfs::WriteOperation::USER_BUFFERED,
            data,
            stage,
        )
        .map(|result| result.written_len)
    }

    fn write_primary_with_privilege_stage(
        &self,
        offset: usize,
        len: usize,
        source: crate::filesystem::vfs::PrimaryWriteSource<'_, '_>,
        _intent: crate::filesystem::vfs::WriteOperation,
        data: MutexGuard<FilePrivateData>,
        stage: &mut crate::filesystem::vfs::WritePrivilegeStage<'_>,
    ) -> Result<
        crate::filesystem::vfs::PrimaryWriteResult,
        crate::mm::allocation::MemoryAllocationError,
    > {
        self.check_not_stale()?;
        self.ensure_regular()?;
        if matches!(&source, crate::filesystem::vfs::PrimaryWriteSource::Kernel(buf) if buf.len() < len)
        {
            return Err(SystemError::EINVAL.into());
        }
        offset.checked_add(len).ok_or(SystemError::EOVERFLOW)?;
        let private_data = Self::fuse_file_private_snapshot(&data)?;
        drop(data);
        let (owner, creator) = MemoryIoSource::current_allocation_owners();

        // One inode transaction spans all bounded chunks. User faults happen
        // before each chunk's writeback/invalidation/layout exclusion, so a
        // source mapping of this same inode can still be faulted in.
        let _inode_write = self.setattr_lock.lock();
        if len == 0 {
            return Ok(crate::filesystem::vfs::PrimaryWriteResult::new(0));
        }
        if self.dax_active() || private_data.fopen_flags & FOPEN_DIRECT_IO == 0 {
            self.remove_write_privileges_locked(stage)?;
        } else {
            // FOPEN_DIRECT_IO delegates privilege removal to WRITE after user
            // pages are copied; File must not run a second MODE transaction.
            stage.complete();
        }
        source
            .write_chunks(len, |relative, bytes| {
                let position = offset.checked_add(relative).ok_or(SystemError::EOVERFLOW)?;
                self.write_with_open(
                    position,
                    bytes.len(),
                    bytes,
                    &private_data,
                    &owner,
                    &creator,
                )
            })
            .map(crate::filesystem::vfs::PrimaryWriteResult::new)
    }

    fn metadata(&self) -> Result<Metadata, SystemError> {
        self.check_not_stale()?;
        self.cached_or_fetch_metadata()
    }

    fn cached_identity(&self) -> Option<InodeIdentity> {
        self.check_not_stale().ok()?;
        self.conn.check_allow_current_process().ok()?;
        // The daemon can update attr.ino, so identity uses the same deadline
        // as getattr rather than treating the last reply as immutable.
        self.with_valid_cached_metadata(|metadata| InodeIdentity {
            dev_id: metadata.dev_id,
            inode_id: metadata.inode_id,
        })
    }

    fn check_access(&self, mask: PermissionMask) -> Result<(), SystemError> {
        self.check_not_stale()?;
        let inarg = FuseAccessIn {
            mask: mask.bits() & PermissionMask::MAY_RWX.bits(),
            padding: 0,
        };
        let _ = self
            .conn()
            .request(FUSE_ACCESS, self.nodeid, fuse_pack_struct(&inarg))?;
        Ok(())
    }

    fn set_metadata(
        &self,
        metadata: &Metadata,
    ) -> Result<(), crate::mm::allocation::MemoryAllocationError> {
        self.check_not_stale()?;
        let _setattr_guard = self.setattr_lock.lock();
        let old = self.cached_or_fetch_metadata()?;
        let writeback_cache = self.conn().has_init_flag(FUSE_WRITEBACK_CACHE);
        if writeback_cache {
            self.sync_dirty_cached_pages()?;
        }
        let _barrier = if self.dax_active() && metadata.size != old.size {
            Some(if metadata.size < old.size {
                self.dax_layout_write_for_truncate(metadata.size.max(0) as usize)?
            } else {
                self.dax_layout_write()
            })
        } else {
            writeback_cache.then(|| self.writeback_barrier.write())
        };
        if writeback_cache {
            self.sync_dirty_cached_pages_admitted(
                _barrier.as_ref().expect("writeback admission guard"),
            )?;
        }
        if metadata.size > old.size {
            self.resolve_pending_short_read_truncate(metadata.size.max(0) as usize)?;
        }
        let mut valid = 0u32;
        if metadata.mode != old.mode {
            valid |= FATTR_MODE;
        }
        if metadata.uid != old.uid {
            valid |= FATTR_UID;
        }
        if metadata.gid != old.gid {
            valid |= FATTR_GID;
        }
        if metadata.size != old.size {
            valid |= FATTR_SIZE;
        }
        if metadata.atime != old.atime {
            valid |= FATTR_ATIME;
        }
        if metadata.mtime != old.mtime {
            valid |= FATTR_MTIME;
        }
        if metadata.ctime != old.ctime {
            valid |= FATTR_CTIME;
        }
        if valid == 0 {
            return Ok(());
        }

        let inarg = FuseSetattrIn {
            valid,
            padding: 0,
            fh: 0,
            size: metadata.size as u64,
            lock_owner: 0,
            atime: metadata.atime.tv_sec as u64,
            mtime: metadata.mtime.tv_sec as u64,
            ctime: metadata.ctime.tv_sec as u64,
            atimensec: metadata.atime.tv_nsec as u32,
            mtimensec: metadata.mtime.tv_nsec as u32,
            ctimensec: metadata.ctime.tv_nsec as u32,
            mode: metadata.mode.bits(),
            unused4: 0,
            uid: metadata.uid as u32,
            gid: metadata.gid as u32,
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
        if (valid & FATTR_SIZE) != 0 {
            self.truncate_page_cache(new_size)?;
        }
        Ok(())
    }

    fn update_atime(&self, _now: PosixTimeSpec, _relatime: bool) -> Result<(), SystemError> {
        // Every FUSE inode has S_NOATIME, as in Linux fuse_iget(). The daemon
        // owns implicit access-time updates; explicit utimensat still uses
        // set_metadata and must retain its normal SETATTR/error semantics.
        Ok(())
    }

    fn resize(&self, len: usize) -> Result<(), crate::mm::allocation::MemoryAllocationError> {
        self.setattr_size(len, None, None, None).map_err(Into::into)
    }

    fn resize_with_lock_owner(
        &self,
        len: usize,
        lock_owner: u64,
    ) -> Result<(), crate::mm::allocation::MemoryAllocationError> {
        self.setattr_size(len, Some(lock_owner), None, None)
            .map_err(Into::into)
    }

    fn resize_file(
        &self,
        len: usize,
        lock_owner: u64,
        data: MutexGuard<FilePrivateData>,
    ) -> Result<(), crate::mm::allocation::MemoryAllocationError> {
        let fuse_data = match &*data {
            FilePrivateData::Fuse(data) => data.clone(),
            _ => {
                drop(data);
                return self.resize_with_lock_owner(len, lock_owner);
            }
        };
        drop(data);

        match fuse_data {
            FuseFilePrivateData::File(p) => self
                .setattr_size(len, Some(lock_owner), Some(p.fh), None)
                .map_err(Into::into),
            _ => self.resize_with_lock_owner(len, lock_owner),
        }
    }

    fn resize_with_metadata(
        &self,
        len: usize,
        lock_owner: u64,
        metadata: &Metadata,
        mask: SetMetadataMask,
    ) -> Result<(), crate::mm::allocation::MemoryAllocationError> {
        self.setattr_size(len, Some(lock_owner), None, Some((metadata, mask)))
            .map_err(Into::into)
    }

    fn resize_file_with_metadata(
        &self,
        len: usize,
        lock_owner: u64,
        data: MutexGuard<FilePrivateData>,
        metadata: &Metadata,
        mask: SetMetadataMask,
    ) -> Result<(), crate::mm::allocation::MemoryAllocationError> {
        let fuse_data = match &*data {
            FilePrivateData::Fuse(data) => data.clone(),
            _ => {
                drop(data);
                return self.resize_with_metadata(len, lock_owner, metadata, mask);
            }
        };
        drop(data);

        match fuse_data {
            FuseFilePrivateData::File(p) => self
                .setattr_size(len, Some(lock_owner), Some(p.fh), Some((metadata, mask)))
                .map_err(Into::into),
            _ => self.resize_with_metadata(len, lock_owner, metadata, mask),
        }
    }

    fn fallocate_file(
        &self,
        mode: i32,
        offset: usize,
        len: usize,
        _lock_owner: u64,
        attrib: &mut crate::filesystem::vfs::AttribStageObserver<'_>,
        data: MutexGuard<FilePrivateData>,
    ) -> Result<(), crate::mm::allocation::MemoryAllocationError> {
        const FALLOC_FL_KEEP_SIZE: u32 = 0x01;
        const FALLOC_FL_PUNCH_HOLE: u32 = 0x02;
        const FALLOC_FL_ZERO_RANGE: u32 = 0x10;
        const FUSE_FALLOC_SUPPORTED: u32 =
            FALLOC_FL_KEEP_SIZE | FALLOC_FL_PUNCH_HOLE | FALLOC_FL_ZERO_RANGE;

        let mode_bits = mode as u32;
        if mode < 0 || mode_bits & !FUSE_FALLOC_SUPPORTED != 0 {
            return Err(SystemError::EOPNOTSUPP_OR_ENOTSUP.into());
        }
        self.check_not_stale()?;
        let new_size = offset.checked_add(len).ok_or(SystemError::EFBIG)?;
        if self.conn().no_fallocate() {
            return Err(SystemError::EOPNOTSUPP_OR_ENOTSUP.into());
        }

        let fuse_data = match &*data {
            FilePrivateData::Fuse(FuseFilePrivateData::File(data)) => data.clone(),
            _ => return Err(SystemError::EOPNOTSUPP_OR_ENOTSUP.into()),
        };
        drop(data);

        let keep_size = mode_bits & FALLOC_FL_KEEP_SIZE != 0;
        let changes_contents = mode_bits & (FALLOC_FL_PUNCH_HOLE | FALLOC_FL_ZERO_RANGE) != 0;
        // Linux serializes the dirty-range drain, file_modified(), and the
        // FALLOCATE request with the inode lock. In particular, a failed
        // writeback must not clear setid bits or publish ATTRIB.
        let _setattr_guard = self.setattr_lock.lock();
        // Fetch attributes before entering the writeback/DAX exclusion range:
        // an expired FUSE cache performs a synchronous GETATTR and the daemon
        // may need the same mapping machinery while serving it.
        let md = self.metadata()?;
        let old_size = md.size.max(0) as usize;
        if !keep_size && new_size > old_size {
            crate::filesystem::vfs::vcore::check_file_size_limit(new_size)?;
        }
        let effective_size = if keep_size {
            old_size
        } else {
            old_size.max(new_size)
        };
        let (write_metadata, write_mask) =
            crate::filesystem::vfs::vcore::prepare_write_side_effect_metadata(md, effective_size);
        if changes_contents {
            self.sync_dirty_cached_pages()?;
        }
        let block_faults = self.dax_active() && (!keep_size || changes_contents);
        let _barrier = if block_faults {
            self.dax_layout_write_for_all()?
        } else {
            self.writeback_barrier.write()
        };
        if changes_contents {
            // Close dirty admission between the first drain and exclusivity.
            self.sync_dirty_cached_pages_admitted(&_barrier)?;
        }

        let daemon_handles_killpriv = self.conn().has_init_flag(FUSE_HANDLE_KILLPRIV);
        let mode_changed = write_mask.contains(SetMetadataMask::MODE);
        if mode_changed && !daemon_handles_killpriv {
            let inarg = FuseSetattrIn {
                valid: FATTR_MODE,
                padding: 0,
                fh: 0,
                size: 0,
                lock_owner: 0,
                atime: 0,
                mtime: 0,
                ctime: 0,
                atimensec: 0,
                mtimensec: 0,
                ctimensec: 0,
                mode: write_metadata.mode.bits(),
                unused4: 0,
                uid: 0,
                gid: 0,
                unused5: 0,
            };
            let payload =
                self.conn()
                    .request(FUSE_SETATTR, self.nodeid, fuse_pack_struct(&inarg))?;
            let out: FuseAttrOut = fuse_read_struct(&payload)?;
            self.set_cached_metadata_with_valid(
                Self::attr_to_metadata(&out.attr),
                out.attr_valid,
                out.attr_valid_nsec,
                out.attr.flags,
            );
        }
        if mode_changed {
            // notify_change() publishes ATTRIB in file_modified() before the
            // filesystem operation, including when the daemon owns killpriv
            // and the later FALLOCATE request fails.
            attrib.commit();
        }

        // file_modified() updates cmtime before the FALLOCATE RPC and does not
        // roll it back when that RPC fails. Preserve the same local-cache
        // ordering. A daemon-owned killpriv transition is applied only after a
        // successful operation because the daemon owns that mode change.
        {
            let mut metadata = self.cached_metadata.lock();
            if let Some(md) = metadata.as_mut() {
                md.mtime = write_metadata.mtime;
                md.ctime = write_metadata.ctime;
                self.bump_attr_version();
            }
        }

        let in_arg = FuseFallocateIn {
            fh: fuse_data.fh,
            offset: offset as u64,
            length: len as u64,
            mode: mode as u32,
            padding: 0,
        };
        match self
            .conn()
            .request(FUSE_FALLOCATE, self.nodeid, fuse_pack_struct(&in_arg))
        {
            Ok(_) => {
                if changes_contents {
                    self.invalidate_page_cache_range(offset, len)?;
                }
                let mut metadata = self.cached_metadata.lock();
                if let Some(md) = metadata.as_mut() {
                    if !keep_size && new_size > md.size.max(0) as usize {
                        md.size = new_size as i64;
                    }
                    if mode_changed && daemon_handles_killpriv {
                        md.mode = write_metadata.mode;
                    }
                    self.bump_attr_version();
                }
                self.cached_metadata_deadline_ticks
                    .store(0, Ordering::Release);
                drop(metadata);
                Ok(())
            }
            Err(SystemError::ENOSYS) => {
                self.conn().mark_no_fallocate();
                Err(SystemError::EOPNOTSUPP_OR_ENOTSUP.into())
            }
            Err(e) => Err(e.into()),
        }
    }

    fn sync(&self) -> Result<(), SystemError> {
        self.fsync_common(false)
    }

    fn datasync(&self) -> Result<(), SystemError> {
        self.fsync_common(true)
    }

    fn page_cache(&self) -> Option<Arc<PageCache>> {
        self.cached_page_cache()
    }

    fn sync_file(
        &self,
        datasync: bool,
        data: MutexGuard<FilePrivateData>,
    ) -> Result<(), crate::mm::allocation::MemoryAllocationError> {
        let fuse_data = match &*data {
            FilePrivateData::Fuse(data) => data.clone(),
            _ => {
                drop(data);
                return self.fsync_common(datasync).map_err(Into::into);
            }
        };
        drop(data);

        match fuse_data {
            FuseFilePrivateData::File(p) => {
                let _barrier = self.writeback_barrier.write();
                let sync_result = self.sync_dirty_cached_pages_admitted(&_barrier);
                let wb_error_result = self.check_and_advance_open_wb_error(&p);
                sync_result?;
                wb_error_result?;
                self.fsync_with_fh(FUSE_FSYNC, p.fh, datasync)
                    .map_err(Into::into)
            }
            FuseFilePrivateData::Dir(p) => self
                .fsync_with_fh(FUSE_FSYNCDIR, p.fh, datasync)
                .map_err(Into::into),
            FuseFilePrivateData::Dev(_) => self.fsync_common(datasync).map_err(Into::into),
        }
    }

    fn sync_file_range(
        &self,
        start: usize,
        end: usize,
        datasync: bool,
        data: MutexGuard<FilePrivateData>,
    ) -> Result<(), crate::mm::allocation::MemoryAllocationError> {
        let fuse_data = match &*data {
            FilePrivateData::Fuse(data) => data.clone(),
            _ => {
                drop(data);
                return self.fsync_common(datasync).map_err(Into::into);
            }
        };
        drop(data);

        if let FuseFilePrivateData::File(_) = &fuse_data {
            let _barrier = self.writeback_barrier.write();
            let start_index = start >> MMArch::PAGE_SHIFT;
            let end_index = end >> MMArch::PAGE_SHIFT;
            self.sync_cached_range_admitted(start_index, end_index, &_barrier)?;
            if let FuseFilePrivateData::File(p) = fuse_data {
                self.check_and_advance_open_wb_error(&p)?;
                return self
                    .fsync_with_fh(FUSE_FSYNC, p.fh, datasync)
                    .map_err(Into::into);
            }
            unreachable!();
        }

        match fuse_data {
            FuseFilePrivateData::File(_) => unreachable!(),
            FuseFilePrivateData::Dir(p) => self
                .fsync_with_fh(FUSE_FSYNCDIR, p.fh, datasync)
                .map_err(Into::into),
            FuseFilePrivateData::Dev(_) => self.fsync_common(datasync).map_err(Into::into),
        }
    }

    fn fs(&self) -> Arc<dyn FileSystem> {
        self.fs.upgrade().unwrap()
    }

    fn try_fs(&self) -> Option<Arc<dyn FileSystem>> {
        self.fs.upgrade().map(|fs| fs as Arc<dyn FileSystem>)
    }

    fn list(&self) -> Result<Vec<String>, SystemError> {
        self.list_entries()?
            .expect("FUSE provides native directory entries")
            .into_iter()
            .map(|entry| String::from_utf8(entry.name).map_err(|_| SystemError::EIO))
            .collect()
    }

    fn list_entries(&self) -> Result<Option<Vec<DirectoryEntry>>, SystemError> {
        self.check_not_stale()?;
        self.ensure_dir()?;

        // OPENDIR
        let mut pdata = FilePrivateData::Unused;
        let flags = FileFlags::O_RDONLY;
        self.open_common(FUSE_OPENDIR, &mut pdata, &flags)?;
        let FilePrivateData::Fuse(FuseFilePrivateData::Dir(dir_p)) = &pdata else {
            return Err(SystemError::EINVAL);
        };
        let fh = dir_p.fh;
        let open_flags = dir_p.open_flags;
        let no_open = dir_p.no_open;
        // Linux issues uncached READDIR with a single PAGE_SIZE output page. DragonOS keeps the
        // existing larger batch when the connection supports it, but must not exceed either the
        // mount's max_read value or the negotiated max_pages descriptor bound.
        let readdir_size = self.readdir_request_size();

        let mut entries: Vec<DirectoryEntry> = Vec::new();
        let mut requested_offsets = HashSet::new();
        let mut offset: u64 = 0;

        let result = (|| {
            loop {
                if !requested_offsets.insert(offset) {
                    break;
                }
                let mut use_readdirplus = self.use_readdirplus(offset);
                let read_in = FuseReadIn {
                    fh,
                    offset,
                    size: readdir_size,
                    read_flags: 0,
                    lock_owner: 0,
                    flags: open_flags,
                    padding: 0,
                };
                let opcode = if use_readdirplus {
                    FUSE_READDIRPLUS
                } else {
                    FUSE_READDIR
                };
                let request_epoch = self.conn.sample_attr_epoch();
                let reply = self.directory_request(opcode, fuse_pack_struct(&read_in));
                let payload = match reply {
                    Ok(v) => v,
                    Err(SystemError::ENOSYS) if use_readdirplus => {
                        self.conn.disable_readdirplus();
                        requested_offsets.remove(&offset);
                        use_readdirplus = false;
                        continue;
                    }
                    Err(e) => return Err(e),
                };
                if payload.is_empty() {
                    break;
                }

                let mut last_off: u64 = offset;
                if use_readdirplus {
                    last_off = self.parse_readdirplus_payload(
                        &payload,
                        &mut entries,
                        last_off,
                        request_epoch,
                    )?;
                } else {
                    last_off = Self::parse_readdir_payload(&payload, &mut entries, last_off)?;
                }

                if last_off == offset {
                    // Avoid infinite loop if userspace doesn't advance offsets.
                    break;
                }
                offset = last_off;
            }
            Ok(Some(entries))
        })();

        // RELEASEDIR (best-effort)
        if !no_open {
            self.release_common(FUSE_RELEASEDIR, fh, open_flags, 0);
        }
        result
    }

    fn find(&self, name: &str) -> Result<Arc<dyn IndexNode>, SystemError> {
        self.find_bytes(name.as_bytes())
    }

    fn supports_parallel_lookup(&self) -> bool {
        true
    }

    fn find_bytes(&self, name: &[u8]) -> Result<Arc<dyn IndexNode>, SystemError> {
        self.lookup_name(name)?.ok_or(SystemError::ENOENT)
    }

    fn parent(&self) -> Result<Arc<dyn IndexNode>, SystemError> {
        let fs = self.fs.upgrade().ok_or(SystemError::ENOENT)?;
        if let Some(parent) = self.parent.lock().clone() {
            return Ok(parent);
        }
        let parent_nodeid = *self.parent_nodeid.lock();
        if parent_nodeid == self.nodeid {
            return Ok(fs.root_node());
        }
        Err(SystemError::ESTALE)
    }

    fn create(
        &self,
        name: &str,
        file_type: FileType,
        mode: InodeMode,
    ) -> Result<Arc<dyn IndexNode>, crate::mm::allocation::MemoryAllocationError> {
        self.check_not_stale()?;
        self.ensure_dir()?;
        if file_type != FileType::File {
            return self.create_with_data(name, file_type, mode, 0);
        }

        if self.conn().no_create() {
            return self.create_with_data(name, file_type, mode, 0);
        }

        let inarg = FuseCreateIn {
            flags: FileFlags::O_RDONLY.bits(),
            mode: (InodeMode::S_IFREG | mode).bits(),
            umask: 0,
            open_flags: 0,
        };
        let payload_in = Self::pack_struct_and_name_payload(&inarg, name);

        let payload = match self.conn().request(FUSE_CREATE, self.nodeid, &payload_in) {
            Ok(v) => v,
            Err(SystemError::ENOSYS) => {
                self.conn().mark_no_create();
                return self.create_with_data(name, file_type, mode, 0);
            }
            Err(e) => return Err(e.into()),
        };
        let (entry, open_out) = Self::parse_create_reply(&payload)?;
        if entry.nodeid != 0 {
            self.release_common_for_node(
                FUSE_RELEASE,
                entry.nodeid,
                open_out.fh,
                FileFlags::O_RDONLY.bits(),
                0,
            );
        }
        self.create_node_from_entry(&entry, Some(name), FileType::File)
            .map_err(Into::into)
    }

    fn create_and_open(
        &self,
        name: &str,
        mode: InodeMode,
        flags: &FileFlags,
    ) -> Result<PreopenedFile, crate::mm::allocation::MemoryAllocationError> {
        self.check_not_stale()?;
        self.ensure_dir()?;
        if self.conn().no_create() {
            return Err(SystemError::ENOSYS.into());
        }

        // Linux fuse_create_open() forwards creation flags, excluding the
        // tty-only flag. O_CLOEXEC is per-fd state and must not reach FUSE.
        let file_flags = flags.bits() & !FileFlags::O_CLOEXEC.bits();
        let create_flags = file_flags & !FileFlags::O_NOCTTY.bits();
        let inarg = FuseCreateIn {
            flags: create_flags,
            mode: (InodeMode::S_IFREG | mode).bits(),
            umask: 0,
            open_flags: 0,
        };
        let payload_in = Self::pack_struct_and_name_payload(&inarg, name);
        let payload = match self.conn().request(FUSE_CREATE, self.nodeid, &payload_in) {
            Ok(payload) => payload,
            Err(SystemError::ENOSYS) => {
                self.conn().mark_no_create();
                return Err(SystemError::ENOSYS.into());
            }
            Err(err) => return Err(err.into()),
        };
        let (entry, open_out) = Self::parse_create_reply(&payload)?;

        let inode = match self.create_node_from_entry(&entry, Some(name), FileType::File) {
            Ok(inode) => inode,
            Err(err) => {
                if entry.nodeid != 0 {
                    self.release_common_for_node(
                        FUSE_RELEASE,
                        entry.nodeid,
                        open_out.fh,
                        file_flags,
                        0,
                    );
                }
                return Err(err.into());
            }
        };
        let fuse_inode = match inode.clone().downcast_arc::<FuseNode>() {
            Some(inode) => inode,
            None => {
                self.release_common_for_node(
                    FUSE_RELEASE,
                    entry.nodeid,
                    open_out.fh,
                    file_flags,
                    0,
                );
                return Err(SystemError::EIO.into());
            }
        };

        let mut private_data = FilePrivateData::default();
        if let Err(err) = fuse_inode.set_open_private_data(
            &mut private_data,
            FUSE_OPEN,
            open_out.fh,
            file_flags,
            open_out.open_flags,
            false,
        ) {
            self.release_common_for_node(FUSE_RELEASE, entry.nodeid, open_out.fh, file_flags, 0);
            return Err(err.into());
        }

        let preopened = PreopenedFile::new(inode, private_data);
        fuse_inode.finish_open_cache_state(FUSE_OPEN, flags, open_out.open_flags)?;
        Ok(preopened)
    }

    fn create_with_data(
        &self,
        name: &str,
        file_type: FileType,
        mode: InodeMode,
        _data: usize,
    ) -> Result<Arc<dyn IndexNode>, crate::mm::allocation::MemoryAllocationError> {
        self.check_not_stale()?;
        self.ensure_dir()?;

        match file_type {
            FileType::Dir => {
                let inarg = FuseMkdirIn {
                    mode: (InodeMode::S_IFDIR | mode).bits(),
                    umask: 0,
                };
                let payload_in = Self::pack_struct_and_name_payload(&inarg, name);
                let payload = self.conn().request(FUSE_MKDIR, self.nodeid, &payload_in)?;
                let entry: FuseEntryOut = fuse_read_struct(&payload)?;
                self.create_node_from_entry(&entry, Some(name), FileType::Dir)
                    .map_err(Into::into)
            }
            FileType::File => {
                let inarg = FuseMknodIn {
                    mode: (InodeMode::S_IFREG | mode).bits(),
                    rdev: 0,
                    umask: 0,
                    padding: 0,
                };
                let payload_in = Self::pack_struct_and_name_payload(&inarg, name);
                let payload = self.conn().request(FUSE_MKNOD, self.nodeid, &payload_in)?;
                let entry: FuseEntryOut = fuse_read_struct(&payload)?;
                self.create_node_from_entry(&entry, Some(name), FileType::File)
                    .map_err(Into::into)
            }
            FileType::SymLink => {
                let mut payload_in = Vec::with_capacity(name.len() + 2);
                payload_in.push(0);
                payload_in.extend_from_slice(name.as_bytes());
                payload_in.push(0);
                let payload = self
                    .conn()
                    .request(FUSE_SYMLINK, self.nodeid, &payload_in)?;
                let entry: FuseEntryOut = fuse_read_struct(&payload)?;
                self.create_node_from_entry(&entry, Some(name), FileType::SymLink)
                    .map_err(Into::into)
            }
            _ => Err(SystemError::ENOSYS.into()),
        }
    }

    fn symlink(
        &self,
        name: &str,
        target: &str,
    ) -> Result<Arc<dyn IndexNode>, crate::mm::allocation::MemoryAllocationError> {
        self.check_not_stale()?;
        self.ensure_dir()?;
        let payload_in = Self::pack_two_names_payload(target, name);
        let payload = self
            .conn()
            .request(FUSE_SYMLINK, self.nodeid, &payload_in)?;
        let entry: FuseEntryOut = fuse_read_struct(&payload)?;
        self.create_node_from_entry(&entry, Some(name), FileType::SymLink)
            .map_err(Into::into)
    }

    fn link(
        &self,
        name: &str,
        other: &Arc<dyn IndexNode>,
    ) -> Result<(), crate::mm::allocation::MemoryAllocationError> {
        self.check_not_stale()?;
        self.ensure_dir()?;
        let target = other
            .as_any_ref()
            .downcast_ref::<FuseNode>()
            .ok_or(SystemError::EXDEV)?;
        let expected_type = target.cached_or_fetch_metadata()?.file_type;
        let inarg = FuseLinkIn {
            oldnodeid: target.nodeid,
        };
        let payload_in = Self::pack_struct_and_name_payload(&inarg, name);
        let request_epoch = self.conn.sample_attr_epoch();
        let payload = self.conn().request(FUSE_LINK, self.nodeid, &payload_in)?;
        let entry: FuseEntryOut = fuse_read_struct(&payload)?;
        let mut consumed = false;
        let result = (|| {
            let md =
                Self::metadata_from_valid_entry(&entry, SystemError::EIO, Some(expected_type))?;
            let fs = self.fs.upgrade().ok_or(SystemError::ENOENT)?;
            let parent = self.self_ref.upgrade().ok_or(SystemError::ENOENT)?;
            let child = fs.get_or_create_node_for_link(
                entry.nodeid,
                Some(parent),
                Some(md.clone()),
                Some(entry.generation),
                1,
                entry.attr.flags,
            )?;
            consumed = true;
            child.set_lookup_attr_flags(entry.attr.flags);
            child.merge_cached_metadata_from_daemon(
                md,
                entry.attr_valid,
                entry.attr_valid_nsec,
                request_epoch,
                entry.attr.flags,
            );
            Ok(())
        })();
        if result.is_err() && entry.nodeid != 0 && !consumed {
            let _ = self.conn.queue_forget(entry.nodeid, 1);
        }
        if result.is_ok() {
            self.invalidate_lookup_cache(name);
        }
        result
    }

    fn unlink(
        &self,
        name: &str,
    ) -> Result<LinkRemovalOutcome, crate::mm::allocation::MemoryAllocationError> {
        self.check_not_stale()?;
        self.ensure_dir()?;
        let target = match self.lookup_cached_child(name) {
            Some(target) => target,
            None => self
                .find(name)?
                .downcast_arc::<FuseNode>()
                .ok_or(SystemError::EIO)?,
        };
        let _ = self.request_name(FUSE_UNLINK, self.nodeid, name)?;
        self.invalidate_child_name(name);
        target.note_link_removed(false).map_err(Into::into)
    }

    fn rmdir(&self, name: &str) -> Result<(), crate::mm::allocation::MemoryAllocationError> {
        self.check_not_stale()?;
        self.ensure_dir()?;
        let target = match self.lookup_cached_child(name) {
            Some(target) => target,
            None => self
                .find(name)?
                .downcast_arc::<FuseNode>()
                .ok_or(SystemError::EIO)?,
        };
        let _ = self.request_name(FUSE_RMDIR, self.nodeid, name)?;
        self.invalidate_child_name(name);
        let outcome = target.note_link_removed(true)?;
        debug_assert_eq!(outcome, LinkRemovalOutcome::LastLink);
        Ok(())
    }

    fn move_to(
        &self,
        old_name: &str,
        target: &Arc<dyn IndexNode>,
        new_name: &str,
        flag: RenameFlags,
    ) -> Result<RenameOutcome, crate::mm::allocation::MemoryAllocationError> {
        self.check_not_stale()?;
        self.ensure_dir()?;
        let target_any = target
            .as_any_ref()
            .downcast_ref::<FuseNode>()
            .ok_or(SystemError::EXDEV)?;

        let mut payload_in = Vec::new();
        let opcode = if flag.is_empty() {
            let inarg = FuseRenameIn {
                newdir: target_any.nodeid,
            };
            payload_in.extend_from_slice(fuse_pack_struct(&inarg));
            FUSE_RENAME
        } else {
            let inarg = FuseRename2In {
                newdir: target_any.nodeid,
                flags: flag.bits(),
                padding: 0,
            };
            payload_in.extend_from_slice(fuse_pack_struct(&inarg));
            FUSE_RENAME2
        };
        payload_in.extend_from_slice(old_name.as_bytes());
        payload_in.push(0);
        payload_in.extend_from_slice(new_name.as_bytes());
        payload_in.push(0);
        let cached_old = match self.lookup_cached_child(old_name) {
            Some(node) => Some(node),
            None => Some(
                self.find(old_name)?
                    .downcast_arc::<FuseNode>()
                    .ok_or(SystemError::EIO)?,
            ),
        };
        let cached_new = match target_any.lookup_cached_child(new_name) {
            Some(node) => Some(node),
            None => match target_any.find(new_name) {
                Ok(inode) => Some(inode.downcast_arc::<FuseNode>().ok_or(SystemError::EIO)?),
                Err(SystemError::ENOENT) => None,
                Err(error) => return Err(error.into()),
            },
        };
        if cached_old
            .as_ref()
            .zip(cached_new.as_ref())
            .is_some_and(|(old, new)| old.nodeid == new.nodeid)
        {
            return Ok(RenameOutcome::NoOp);
        }
        let r = self.conn().request(opcode, self.nodeid, &payload_in);
        if opcode == FUSE_RENAME2 && matches!(r, Err(SystemError::ENOSYS)) {
            return Err(SystemError::EINVAL.into());
        }
        let _ = r?;
        self.invalidate_lookup_cache(old_name);
        target_any.invalidate_lookup_cache(new_name);
        if let Some(node) = cached_old {
            node.set_parent_nodeid(target_any.nodeid);
            node.set_parent(Some(
                target_any.self_ref.upgrade().ok_or(SystemError::ENOENT)?,
            ));
            node.set_dname(new_name);
        }
        let mut replaced = None;
        if let Some(node) = cached_new {
            if flag.contains(RenameFlags::EXCHANGE) {
                node.set_parent_nodeid(self.nodeid);
                node.set_parent(Some(self.self_ref.upgrade().ok_or(SystemError::ENOENT)?));
                node.set_dname(old_name);
            } else {
                let directory = node.cached_file_type() == Some(FileType::Dir);
                replaced = Some(node.note_link_removed(directory)?);
                node.clear_dname_if(new_name);
            }
        }
        Ok(if flag.contains(RenameFlags::EXCHANGE) {
            RenameOutcome::Exchange
        } else {
            RenameOutcome::Moved { replaced }
        })
    }

    fn absolute_path(&self) -> Result<String, SystemError> {
        Ok(format!("fuse:{}", self.nodeid))
    }

    fn dname(&self) -> Result<DName, SystemError> {
        self.name
            .lock()
            .as_ref()
            .map(|name| DName(Arc::new(name.clone())))
            .ok_or(SystemError::ENOENT)
    }
}
