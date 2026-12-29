use alloc::{
    string::{String, ToString},
    sync::Arc,
    vec::Vec,
};
use core::{mem::size_of, num::NonZeroUsize};
use lru::LruCache;

use system_error::SystemError;

use crate::{
    arch::MMArch,
    filesystem::vfs::{DirectoryEntry, FileType, IndexNode, Metadata},
    libs::mutex::MutexGuard,
    mm::MemoryManagementArch,
};

use super::super::conn::DirectoryForgets;
use super::super::protocol::{
    fuse_read_struct, FuseDirent, FuseDirentPlus, FuseEntryOut, FuseOpenOut, FUSE_PARALLEL_DIROPS,
};
use super::{FuseLookupCache, FuseLookupCacheEntry, FuseNode};

impl FuseNode {
    const FUSE_NAME_MAX: usize = 1024;

    pub(super) fn directory_request(
        &self,
        opcode: u32,
        payload: &[u8],
    ) -> Result<super::FuseReply, SystemError> {
        self.conn
            .request_with_guard(opcode, self.nodeid, payload, |flags| {
                let guard =
                    (flags & FUSE_PARALLEL_DIROPS == 0).then(|| self.directory_request_lock.lock());
                self.check_not_stale()?;
                Ok(guard)
            })
    }

    #[cfg(feature = "mm_selftest")]
    pub(in crate::filesystem::fuse) fn directory_request_lock_available(&self) -> bool {
        self.directory_request_lock.try_lock().is_ok()
    }

    pub(super) fn use_readdirplus(&self, offset: u64, auto: bool) -> bool {
        if !self.conn().use_readdirplus() {
            return false;
        }
        if !auto {
            return true;
        }
        if self
            .readdirplus_advised
            .swap(false, core::sync::atomic::Ordering::AcqRel)
        {
            return true;
        }
        offset == 0
    }

    pub(super) fn advise_readdirplus(&self) {
        if self.conn().readdirplus_auto() {
            self.readdirplus_advised
                .store(true, core::sync::atomic::Ordering::Release);
        }
    }

    fn consume_readdirplus_init(&self) -> bool {
        self.readdirplus_init
            .swap(false, core::sync::atomic::Ordering::AcqRel)
    }

    pub(super) fn readdir_request_size_for_limits(max_read: usize, max_pages: usize) -> u32 {
        let max_pages_bytes = core::cmp::max(1, max_pages).saturating_mul(MMArch::PAGE_SIZE);
        let size = core::cmp::min(
            Self::READDIR_BUFFER_SIZE,
            core::cmp::min(max_read, max_pages_bytes),
        );
        debug_assert!(size <= u32::MAX as usize);
        size as u32
    }

    pub(in crate::filesystem::fuse) fn cache_lookup_child(
        &self,
        name: &str,
        child: &Arc<FuseNode>,
        generation: u64,
        valid: u64,
        valid_nsec: u32,
    ) {
        if child.nodeid() == self.nodeid {
            return;
        }
        if child.dax_dontcache() {
            self.invalidate_lookup_cache(name);
            return;
        }
        let deadline_ticks = Self::cache_deadline(valid, valid_nsec);
        let removed = {
            let mut cache = self.lock_pruned_lookup_cache();
            if self.check_not_stale().is_err() || child.check_not_stale().is_err() {
                return;
            }
            if deadline_ticks == 0 || child.dax_dontcache() {
                cache.entries.as_mut().and_then(|entries| entries.pop(name))
            } else {
                // The limit bounds eviction, not the initial size. Most
                // inodes never hold children and most directories are small.
                let entries = cache.entries.get_or_insert_with(|| {
                    let mut lru = LruCache::unbounded();
                    lru.resize(NonZeroUsize::new(Self::LOOKUP_CACHE_MAX_ENTRIES).unwrap());
                    lru
                });
                if let Some(entry) = entries.get_mut(name) {
                    if Arc::ptr_eq(&entry.child, child) {
                        entry.generation = generation;
                        entry.deadline_ticks = deadline_ticks;
                        return;
                    }
                }
                entries
                    .push(
                        name.to_string(),
                        FuseLookupCacheEntry {
                            child: child.clone(),
                            generation,
                            deadline_ticks,
                        },
                    )
                    .and_then(|(_, old)| (!Arc::ptr_eq(&old.child, child)).then_some(old))
            }
        };
        if let Some(entry) = removed {
            Self::clear_removed_lookup_entries(vec![entry]);
        }
    }

    pub(super) fn invalidate_lookup_cache(&self, name: &str) {
        if let Some(entry) = self.remove_lookup_cache_entry(name) {
            Self::clear_removed_lookup_entries(vec![entry]);
        }
    }

    pub(super) fn invalidate_child_name(&self, name: &str) {
        let removed = self.remove_lookup_cache_entry(name);
        if let Some(child) = removed.as_ref().map(|entry| entry.child.clone()) {
            child.clear_dname_if(name);
        }
        if let Some(entry) = removed {
            Self::clear_removed_lookup_entries(vec![entry]);
        }
    }

    pub(crate) fn notify_invalidate_child(
        &self,
        name: &str,
        expected_child: Option<u64>,
    ) -> Result<(), SystemError> {
        let removed = self
            .remove_lookup_cache_entry(name)
            .ok_or(SystemError::ENOENT)?;
        let matches = expected_child.is_none_or(|nodeid| removed.child.nodeid() == nodeid);
        removed.child.clear_dname_if(name);
        Self::clear_removed_lookup_entries(vec![removed]);
        self.invalidate_cached_metadata();
        if matches {
            Ok(())
        } else {
            Err(SystemError::ENOENT)
        }
    }

    pub(crate) fn notify_expire_child(&self, name: &str) -> Result<(), SystemError> {
        let mut cache = self.lookup_cache.lock();
        let entry = cache
            .entries
            .as_mut()
            .and_then(|entries| entries.peek_mut(name))
            .ok_or(SystemError::ENOENT)?;
        entry.deadline_ticks = 0;
        self.invalidate_cached_metadata();
        Ok(())
    }

    pub(super) fn lookup_cached_child(&self, name: &str) -> Option<Arc<FuseNode>> {
        let mut cache = self.lock_pruned_lookup_cache();
        let entries = cache.entries.as_mut()?;
        let entry = entries.get(name)?;
        if Self::lookup_cache_entry_expired_or_stale(entry, Self::now_ticks()) {
            // Remove the exact entry we checked. Descendants can only be
            // drained after releasing the parent directory lock.
            let removed = entries.pop(name)?;
            drop(cache);
            removed.child.clear_lookup_cache_tree();
            return None;
        }

        let child = entry.child.clone();
        drop(cache);
        if child.consume_readdirplus_init() {
            self.advise_readdirplus();
        }
        Some(child)
    }

    pub(crate) fn purge_lookup_alias(&self, child: &Arc<FuseNode>) {
        let removed = {
            let mut cache = self.lookup_cache.lock();
            let Some(entries) = cache.entries.as_mut() else {
                return;
            };
            let aliases: Vec<String> = entries
                .iter()
                .filter(|(_, entry)| Arc::ptr_eq(&entry.child, child))
                .map(|(name, _)| name.clone())
                .collect();
            aliases
                .into_iter()
                .filter_map(|name| entries.pop(&name))
                .collect()
        };
        Self::clear_removed_lookup_entries(removed);
    }

    fn remove_lookup_cache_entry(&self, name: &str) -> Option<FuseLookupCacheEntry> {
        self.lookup_cache.lock().entries.as_mut()?.pop(name)
    }

    fn lookup_cache_entry_expired_or_stale(entry: &FuseLookupCacheEntry, now: u64) -> bool {
        (entry.deadline_ticks != u64::MAX && now >= entry.deadline_ticks)
            || entry.child.dax_dontcache()
            || entry.child.check_not_stale().is_err()
            || entry.child.generation() != entry.generation
    }

    /// Reclaim expired entries from the LRU edge without scanning the cache or
    /// promoting live entries. A live oldest entry stops the best-effort pass;
    /// every named lookup still validates its target lazily.
    fn lock_pruned_lookup_cache(&self) -> MutexGuard<'_, FuseLookupCache> {
        let now = Self::now_ticks();
        let mut cache = self.lookup_cache.lock();
        let Some(entries) = cache.entries.as_mut() else {
            return cache;
        };
        let mut removed = Vec::new();
        for _ in 0..Self::LOOKUP_CACHE_PRUNE_BUDGET {
            let Some((_name, entry)) = entries.peek_lru() else {
                break;
            };
            if !Self::lookup_cache_entry_expired_or_stale(entry, now) {
                break;
            }
            if let Some((_name, entry)) = entries.pop_lru() {
                removed.push(entry);
            }
        }
        // Only subtree cleanup requires dropping the parent lock.
        if removed.is_empty() {
            return cache;
        }
        drop(cache);
        Self::clear_removed_lookup_entries(removed);
        self.lookup_cache.lock()
    }

    #[cfg(feature = "mm_selftest")]
    pub(in crate::filesystem::fuse) fn check_lookup_limit(&self, child: &Arc<FuseNode>) -> bool {
        if self.lookup_cache.lock().entries.is_some() {
            return false;
        }
        for id in 0..=Self::LOOKUP_CACHE_MAX_ENTRIES {
            self.cache_lookup_child(&id.to_string(), child, child.generation(), 60, 0);
        }
        self.lookup_cached_child("0").is_none() && self.lookup_cached_child("1").is_some()
    }

    // All children are pinned during teardown. Drop one directory at a
    // time outside its lock, without a separate traversal stack.
    pub(crate) fn drain_lookup_cache(&self) {
        let entries = self.lookup_cache.lock().entries.take();
        drop(entries);
    }

    fn take_lookup_cache_entries(&self) -> Vec<FuseLookupCacheEntry> {
        let mut cache = self.lookup_cache.lock();
        let Some(lru) = cache.entries.as_mut() else {
            return Vec::new();
        };
        let mut entries = Vec::with_capacity(lru.len());
        while let Some((_name, entry)) = lru.pop_lru() {
            entries.push(entry);
        }
        entries
    }

    pub(crate) fn clear_lookup_cache_tree(&self) {
        Self::clear_removed_lookup_entries(self.take_lookup_cache_entries());
    }

    fn clear_removed_lookup_entries(entries: Vec<FuseLookupCacheEntry>) {
        let mut stack = entries;
        while let Some(entry) = stack.pop() {
            stack.extend(entry.child.take_lookup_cache_entries());
        }
    }

    #[cfg(test)]
    fn align_dirent_record_len(base_len: usize) -> usize {
        (base_len + Self::FUSE_DIRENT_ALIGN - 1) & !(Self::FUSE_DIRENT_ALIGN - 1)
    }

    fn checked_dirent_record_len(header_len: usize, name_len: usize) -> Option<usize> {
        header_len
            .checked_add(name_len)?
            .checked_add(Self::FUSE_DIRENT_ALIGN - 1)
            .map(|len| len & !(Self::FUSE_DIRENT_ALIGN - 1))
    }

    pub(in crate::filesystem::fuse) fn next_readdirplus_lookup(
        payload: &[u8],
        pos: &mut usize,
    ) -> Option<u64> {
        while *pos < payload.len() {
            let record = &payload[*pos..];
            let plus = fuse_read_struct::<FuseDirentPlus>(record).ok()?;
            let header = size_of::<FuseDirentPlus>();
            let name_len = plus.dirent.namelen as usize;
            let name = record.get(header..header.checked_add(name_len)?)?;
            // A complete name grants a lookup even if the final padding is missing.
            let len = Self::checked_dirent_record_len(header, name_len)?;
            *pos += len.min(record.len());
            if name != b"." && name != b".." && plus.entry_out.nodeid != 0 {
                return Some(plus.entry_out.nodeid);
            }
        }
        None
    }

    fn forget_readdirplus_from(returns: &mut DirectoryForgets<'_>, payload: &[u8], mut pos: usize) {
        while let Some(nodeid) = Self::next_readdirplus_lookup(payload, &mut pos) {
            returns.forget(nodeid);
        }
    }

    fn cache_child_from_entry(
        &self,
        entry: &FuseEntryOut,
        name: &str,
        request_epoch: u64,
        auto: bool,
        returns: &mut DirectoryForgets<'_>,
    ) {
        let result = (|| {
            let md = Self::metadata_from_valid_entry(entry, SystemError::EIO, None)?;
            if entry.nodeid == self.nodeid {
                return Err(SystemError::EIO);
            }
            let fs = self.fs.upgrade().ok_or(SystemError::ENOENT)?;
            let parent = self.self_ref.upgrade().ok_or(SystemError::ENOENT)?;
            let child = fs.get_or_create_node_with_generation(
                entry.nodeid,
                Some(parent),
                Some(md.clone()),
                Some(entry.generation),
                super::LookupRef::Prepared(returns.ticket()?),
                entry.attr.flags,
            )?;
            child.set_dname(name);
            child.set_lookup_attr_flags(entry.attr.flags);
            if auto {
                child
                    .readdirplus_init
                    .store(true, core::sync::atomic::Ordering::Release);
            }
            child.merge_cached_metadata_from_daemon(
                md,
                entry.attr_valid,
                entry.attr_valid_nsec,
                request_epoch,
                entry.attr.flags,
            );
            self.cache_lookup_child(
                name,
                &child,
                entry.generation,
                entry.entry_valid,
                entry.entry_valid_nsec,
            );
            Ok::<(), SystemError>(())
        })();
        if result.is_err() {
            returns.forget(entry.nodeid);
        }
    }

    pub(super) fn parse_readdirplus_payload(
        &self,
        returns: &mut DirectoryForgets<'_>,
        payload: &[u8],
        entries: &mut Vec<DirectoryEntry>,
        mut last_off: u64,
        request_epoch: u64,
        auto: bool,
    ) -> Result<u64, SystemError> {
        // Each emitted record has at least one aligned name word. Reserve
        // once per reply so growing the output cannot strand later lookups.
        let max_entries = payload.len() / (size_of::<FuseDirentPlus>() + Self::FUSE_DIRENT_ALIGN);
        if entries.try_reserve(max_entries).is_err() {
            Self::forget_readdirplus_from(returns, payload, 0);
            return Err(SystemError::ENOMEM);
        }
        let mut pos: usize = 0;
        while pos + size_of::<FuseDirentPlus>() <= payload.len() {
            let plus: FuseDirentPlus = fuse_read_struct(&payload[pos..])?;
            let dirent = plus.dirent;
            let name_start = pos + size_of::<FuseDirentPlus>();
            let Some(rec_len) = Self::checked_dirent_record_len(
                size_of::<FuseDirentPlus>(),
                dirent.namelen as usize,
            ) else {
                Self::forget_readdirplus_from(returns, payload, pos);
                break;
            };
            if rec_len > payload.len() - pos {
                Self::forget_readdirplus_from(returns, payload, pos);
                break;
            }
            let name_end = name_start + dirent.namelen as usize;

            let name_bytes = &payload[name_start..name_end];
            if name_bytes.is_empty()
                || name_bytes.len() > Self::FUSE_NAME_MAX
                || name_bytes.contains(&b'/')
            {
                Self::forget_readdirplus_from(returns, payload, pos);
                return Err(SystemError::EIO);
            }
            let mut name = Vec::new();
            if name.try_reserve_exact(name_bytes.len()).is_err() {
                Self::forget_readdirplus_from(returns, payload, pos);
                return Err(SystemError::ENOMEM);
            }
            name.extend_from_slice(name_bytes);
            entries.push(DirectoryEntry {
                name,
                ino: dirent.ino,
                d_type: dirent.typ as u8,
                next_cookie: dirent.off,
            });
            if plus.entry_out.nodeid != 0 && name_bytes != b"." && name_bytes != b".." {
                if let Ok(name) = core::str::from_utf8(name_bytes) {
                    self.cache_child_from_entry(
                        &plus.entry_out,
                        name,
                        request_epoch,
                        auto,
                        returns,
                    );
                } else {
                    returns.forget(plus.entry_out.nodeid);
                }
            }

            last_off = dirent.off;
            pos += rec_len;
        }
        Ok(last_off)
    }

    #[cfg(feature = "mm_selftest")]
    pub(in crate::filesystem::fuse) fn check_readdirplus_rollback(
        &self,
        returns: &mut DirectoryForgets<'_>,
        capacity: usize,
    ) -> Result<bool, SystemError> {
        use crate::mm::oom::denial;
        const RECORD: usize = size_of::<FuseDirentPlus>() + FuseNode::FUSE_DIRENT_ALIGN;
        let mut payload = [0u8; 2 * RECORD];
        for (record, nodeid) in payload.chunks_exact_mut(RECORD).zip([11, 22]) {
            let mut plus: FuseDirentPlus = fuse_read_struct(record)?;
            plus.entry_out.nodeid = nodeid;
            plus.dirent.namelen = 1;
            record[..size_of::<FuseDirentPlus>()]
                .copy_from_slice(super::super::protocol::fuse_pack_struct(&plus));
            record[size_of::<FuseDirentPlus>()] = b'x';
        }
        let mut bytes = alloc::vec![0; size_of::<super::super::protocol::FuseOutHeader>()];
        let start = bytes.len();
        bytes.extend_from_slice(&payload);
        let end = bytes.len();
        let reply = super::FuseReply::from_bytes(bytes).narrow(start..end)?;
        let mut entries = Vec::with_capacity(capacity);
        let _deny = denial::Scope::enter(true);
        let reply = match returns.prepare_reply(reply) {
            Ok(reply) => reply,
            Err(err) => return Ok(err == SystemError::ENOMEM),
        };
        Ok(
            self.parse_readdirplus_payload(returns, &reply, &mut entries, 0, 0, false)
                == Err(SystemError::ENOMEM)
                && entries.is_empty(),
        )
    }

    pub(super) fn parse_readdir_payload(
        payload: &[u8],
        entries: &mut Vec<DirectoryEntry>,
        mut last_off: u64,
    ) -> Result<u64, SystemError> {
        let mut pos: usize = 0;
        while pos + size_of::<FuseDirent>() <= payload.len() {
            let dirent: FuseDirent = fuse_read_struct(&payload[pos..])?;
            let name_start = pos + size_of::<FuseDirent>();
            let Some(rec_len) =
                Self::checked_dirent_record_len(size_of::<FuseDirent>(), dirent.namelen as usize)
            else {
                break;
            };
            if rec_len > payload.len() - pos {
                break;
            }
            let name_end = name_start + dirent.namelen as usize;

            let name_bytes = &payload[name_start..name_end];
            if name_bytes.is_empty()
                || name_bytes.len() > Self::FUSE_NAME_MAX
                || name_bytes.contains(&b'/')
            {
                return Err(SystemError::EIO);
            }
            entries.push(DirectoryEntry {
                name: name_bytes.to_vec(),
                ino: dirent.ino,
                d_type: dirent.typ as u8,
                next_cookie: dirent.off,
            });

            last_off = dirent.off;
            pos += rec_len;
        }
        Ok(last_off)
    }

    // Directory operations and LINK only need the type. Avoid copying the
    // whole inode on a valid cache hit, but keep the mount access check.
    pub(super) fn entry_type(&self) -> Result<FileType, SystemError> {
        self.conn.check_allow_current_process()?;
        if let Some(kind) = self.with_valid_cached_metadata(|md| md.file_type) {
            return Ok(kind);
        }
        Ok(self.fetch_attr()?.file_type)
    }

    pub(super) fn ensure_dir(&self) -> Result<(), SystemError> {
        if self.entry_type()? != FileType::Dir {
            return Err(SystemError::ENOTDIR);
        }
        Ok(())
    }

    pub(super) fn parse_create_reply(
        payload: &[u8],
    ) -> Result<(FuseEntryOut, FuseOpenOut), SystemError> {
        let entry_size = size_of::<FuseEntryOut>();
        let open_size = size_of::<FuseOpenOut>();
        if payload.len() < entry_size + open_size {
            return Err(SystemError::EINVAL);
        }
        let entry: FuseEntryOut = fuse_read_struct(&payload[..entry_size])?;
        let open_out: FuseOpenOut = fuse_read_struct(&payload[entry_size..entry_size + open_size])?;
        Ok((entry, open_out))
    }

    // As in Linux create_new_entry, a malformed reply transfers no lookup.
    // Only failure to install an otherwise valid entry requires rollback.
    pub(super) fn new_entry_metadata(
        entry: &FuseEntryOut,
        expected_type: FileType,
    ) -> Result<Metadata, SystemError> {
        if entry.nodeid == super::FUSE_ROOT_ID {
            return Err(SystemError::EIO);
        }
        Self::metadata_from_valid_entry(entry, SystemError::EIO, Some(expected_type))
    }

    // These operations return one lookup without an open handle. Reserve
    // its return before the daemon can commit a namespace change.
    pub(super) fn request_new_entry(
        &self,
        opcode: u32,
        payload: &[u8],
        name: &str,
        expected_type: FileType,
    ) -> Result<Arc<dyn IndexNode>, SystemError> {
        let mut forget = Some(self.conn.reserve_forget()?);
        let reply = self.conn.request(opcode, self.nodeid, payload)?;
        let entry: FuseEntryOut = fuse_read_struct(&reply)?;
        let md = Self::new_entry_metadata(&entry, expected_type)?;
        let result = self.consume_entry(&entry, name, md, super::LookupRef::Prepared(&mut forget));
        if result.is_err() {
            if let Some(ticket) = forget {
                ticket.finish(entry.nodeid, 1);
            }
        }
        result.map(|child| child as Arc<dyn IndexNode>)
    }

    // CREATE owns a handle even on local failure. Its lookup must be
    // returned only after RELEASE, including when entry validation fails.
    pub(super) fn consume_create_entry(
        &self,
        entry: &FuseEntryOut,
        name: &str,
        release: &super::super::conn::PreparedRelease,
        ticket: Arc<super::PreparedForget>,
    ) -> Result<Arc<FuseNode>, SystemError> {
        let result = Self::metadata_from_valid_entry(entry, SystemError::EIO, Some(FileType::File))
            .and_then(|md| self.consume_entry(entry, name, md, super::LookupRef::Unprepared));
        match result {
            Ok(node) => {
                release.retain_lookup(node.install_forget(ticket));
                Ok(node)
            }
            Err(error) => {
                if entry.nodeid != 0 {
                    ticket.finish(entry.nodeid, 1);
                    release.retain_lookup(ticket);
                }
                Err(error)
            }
        }
    }

    fn consume_entry(
        &self,
        entry: &FuseEntryOut,
        name: &str,
        md: Metadata,
        lookup: super::LookupRef<'_>,
    ) -> Result<Arc<FuseNode>, SystemError> {
        self.check_not_stale()?;
        if entry.nodeid == self.nodeid {
            return Err(SystemError::EIO);
        }
        let fs = self.fs.upgrade().ok_or(SystemError::ENOENT)?;
        let parent = self.self_ref.upgrade().ok_or(SystemError::ENOENT)?;
        let child = fs.get_or_create_node_with_generation(
            entry.nodeid,
            Some(parent),
            Some(md.clone()),
            Some(entry.generation),
            lookup,
            entry.attr.flags,
        )?;
        child.set_lookup_attr_flags(entry.attr.flags);
        child.set_dname(name);
        self.cache_lookup_child(
            name,
            &child,
            entry.generation,
            entry.entry_valid,
            entry.entry_valid_nsec,
        );
        child.merge_cached_metadata_from_daemon(
            md,
            entry.attr_valid,
            entry.attr_valid_nsec,
            self.conn.sample_attr_epoch(),
            entry.attr.flags,
        );
        Ok(child)
    }
}

#[cfg(test)]
mod tests {
    use alloc::vec::Vec;
    use core::mem::size_of;

    use super::FuseNode;
    use crate::{
        arch::MMArch,
        filesystem::{
            fuse::protocol::{fuse_pack_struct, FuseDirent, FuseDirentPlus},
            vfs::{DT_DIR, DT_REG},
        },
        mm::MemoryManagementArch,
    };

    fn push_dirent(payload: &mut Vec<u8>, ino: u64, cookie: u64, typ: u32, name: &[u8]) {
        let dirent = FuseDirent {
            ino,
            off: cookie,
            namelen: name.len() as u32,
            typ,
        };
        payload.extend_from_slice(fuse_pack_struct(&dirent));
        payload.extend_from_slice(name);
        payload.resize(FuseNode::align_dirent_record_len(payload.len()), 0);
    }

    #[test]
    fn readdir_request_size_honors_read_and_page_limits() {
        assert_eq!(
            FuseNode::readdir_request_size_for_limits(256 * 1024, 124),
            64 * 1024
        );
        assert_eq!(
            FuseNode::readdir_request_size_for_limits(256 * 1024, 4),
            (4 * MMArch::PAGE_SIZE) as u32
        );
        assert_eq!(
            FuseNode::readdir_request_size_for_limits(8 * 1024, 124),
            8 * 1024
        );
        assert_eq!(
            FuseNode::readdir_request_size_for_limits(4 * 1024, 0),
            MMArch::PAGE_SIZE as u32
        );
    }

    #[test]
    fn readdir_parser_preserves_type_dot_entries_and_opaque_cookies() {
        let mut payload = Vec::new();
        push_dirent(&mut payload, 10, 7, DT_DIR as u32, b".");
        push_dirent(&mut payload, 11, 41, DT_REG as u32, b"file");

        let mut entries = Vec::new();
        let last = FuseNode::parse_readdir_payload(&payload, &mut entries, 0).unwrap();
        assert_eq!(last, 41);
        assert_eq!(entries.len(), 2);
        assert_eq!(entries[0].name, b".");
        assert_eq!(entries[0].next_cookie, 7);
        assert_eq!(entries[1].ino, 11);
        assert_eq!(entries[1].d_type, DT_REG as u8);
        assert_eq!(entries[1].next_cookie, 41);
    }

    #[test]
    fn readdir_parser_rejects_names_with_slashes() {
        let mut payload = Vec::new();
        push_dirent(&mut payload, 10, 1, DT_REG as u32, b"bad/name");
        let mut entries = Vec::new();
        assert_eq!(
            FuseNode::parse_readdir_payload(&payload, &mut entries, 0),
            Err(system_error::SystemError::EIO)
        );
    }

    #[test]
    fn readdir_parser_does_not_emit_record_with_truncated_padding() {
        let mut payload = Vec::new();
        push_dirent(&mut payload, 10, 7, DT_REG as u32, b"x");
        payload.pop();
        let mut entries = Vec::new();
        assert_eq!(
            FuseNode::parse_readdir_payload(&payload, &mut entries, 0),
            Ok(0)
        );
        assert!(entries.is_empty());
    }

    #[test]
    fn readdir_parser_preserves_non_utf8_names() {
        let mut payload = Vec::new();
        push_dirent(&mut payload, 10, 7, DT_REG as u32, b"f\xffo");
        let mut entries = Vec::new();
        assert_eq!(
            FuseNode::parse_readdir_payload(&payload, &mut entries, 0),
            Ok(7)
        );
        assert_eq!(entries[0].name, b"f\xffo");
    }

    #[test]
    fn readdir_parser_preserves_zero_and_repeated_cookies() {
        let mut payload = Vec::new();
        push_dirent(&mut payload, 10, 0, DT_REG as u32, b"zero");
        let mut entries = Vec::new();
        assert_eq!(
            FuseNode::parse_readdir_payload(&payload, &mut entries, 0),
            Ok(0)
        );
        assert_eq!(entries[0].next_cookie, 0);

        payload.clear();
        push_dirent(&mut payload, 10, 7, DT_REG as u32, b"first");
        push_dirent(&mut payload, 11, 7, DT_REG as u32, b"second");
        entries.clear();
        assert_eq!(
            FuseNode::parse_readdir_payload(&payload, &mut entries, 0),
            Ok(7)
        );
        assert_eq!(entries.len(), 2);
    }

    #[test]
    fn truncated_readdirplus_padding_still_visits_lookup() {
        // FuseDirentPlus is an integer-only wire structure.
        let mut plus: FuseDirentPlus = unsafe { core::mem::zeroed() };
        plus.entry_out.nodeid = 42;
        plus.dirent.namelen = 3;
        let mut payload = fuse_pack_struct(&plus).to_vec();
        payload.extend_from_slice(b"abc");
        assert!(
            FuseNode::checked_dirent_record_len(size_of::<FuseDirentPlus>(), 3).unwrap()
                > payload.len()
        );

        let mut pos = 0;
        assert_eq!(
            FuseNode::next_readdirplus_lookup(&payload, &mut pos),
            Some(42)
        );
        assert_eq!(FuseNode::next_readdirplus_lookup(&payload, &mut pos), None);
    }
}
