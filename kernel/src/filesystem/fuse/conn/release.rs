//! A RELEASE has no reply payload or waiting task. Prepare its exact wire
//! buffer, ordinary FIFO credit and reply key before creating a daemon handle.
//! Insertion into the reply table, not a capacity estimate, owns the key:
//! unrelated removals can reduce the spare capacity of an open-addressed map.
use alloc::sync::{Arc, Weak};
use core::mem::{offset_of, size_of};
use core::sync::atomic::{AtomicU64, Ordering};

use hashbrown::hash_map::Entry;
use system_error::SystemError;

use super::super::{
    inode::FuseNode,
    protocol::{
        fuse_pack_struct, FuseBatchForgetIn, FuseDirentPlus, FuseForgetIn, FuseForgetOne,
        FuseInHeader, FuseReleaseIn, FUSE_BATCH_FORGET, FUSE_FORGET, FUSE_OPEN, FUSE_OPENDIR,
        FUSE_RELEASE, FUSE_RELEASEDIR,
    },
};
use super::{
    request::FuseReplyRouting, stats, trace, FuseConn, FuseConnInner, FuseRequest, FuseRequestCred,
    FuseRequestTransport,
};

#[derive(Debug)]
pub(super) struct ReleaseState {
    pub(super) phase: ReleasePhase,
    forget: Option<Arc<PreparedForget>>,
}

#[derive(Debug, Clone, Copy)]
pub(super) enum ReleasePhase {
    Reserved,
    Queued,
    Delivered(u32),
}

/// One ticket per inode with prepared lookup debt. A daemon reply may run on the transport
/// thread, so retain only lookup debt there. Holding the inode would keep
/// the connection alive and could run blocking DAX cleanup on that thread.
#[derive(Debug, Default)]
pub(in crate::filesystem::fuse) struct PreparedForget {
    conn: Weak<FuseConn>,
    request: Option<Arc<FuseRequest>>,
    nodeid: AtomicU64,
    nlookup: AtomicU64,
}

// A READDIRPLUS reply may grant multiple lookups. Reserve one bounded
// rollback message before asking the daemon, then prepare individual
// returns only for entries that we actually try to cache.
pub(in crate::filesystem::fuse) struct DirectoryForgets<'a> {
    conn: &'a Arc<FuseConn>,
    batch: Option<Arc<FuseRequest>>,
    spare: Option<PreparedForget>,
}

impl FuseConn {
    pub(in crate::filesystem::fuse) fn reserve_directory_forgets(
        self: &Arc<Self>,
        size: u32,
    ) -> Result<DirectoryForgets<'_>, SystemError> {
        let hiprio = self.request_transport == FuseRequestTransport::VirtioFs;

        let batch = {
            let mut inner = self.lock_inner();
            if !inner.connected || inner.teardown_started {
                return Err(SystemError::ENOTCONN);
            }
            inner.reserve_request(hiprio, self.request_transport)?;
            inner.forget_reserved += 1;
            inner.unused_dir_forget.take()
        };
        let mut returns = DirectoryForgets {
            conn: self,
            batch,
            spare: None,
        };
        // Only untouched, unpublished requests can be reused. Their
        // unique IDs have never been visible to the daemon.
        if returns.batch.is_none() {
            returns.batch = Some(self.build_request(
                self.alloc_unique(),
                FUSE_BATCH_FORGET,
                0,
                &[0; size_of::<FuseBatchForgetIn>()],
                FuseRequestCred::nocreds(),
                FuseReplyRouting::NoReply,
            )?);
        }
        // Transport-owned replies cannot be repurposed on allocation failure.
        if hiprio {
            returns.reserve_records(size as usize)?;
        }
        Ok(returns)
    }
}

impl DirectoryForgets<'_> {
    fn reserve_records(&mut self, size: usize) -> Result<(), SystemError> {
        // Include malformed records with an empty name and no padding.
        let additional = size / size_of::<FuseDirentPlus>() * size_of::<FuseForgetOne>();
        let batch = self.batch.as_mut().unwrap();
        if batch.bytes.capacity() - batch.bytes.len() >= additional {
            return Ok(());
        }
        Arc::get_mut(batch)
            .unwrap()
            .bytes
            .try_reserve_exact(additional)
            .map_err(|_| SystemError::ENOMEM)
    }

    pub(in crate::filesystem::fuse) fn prepare_reply(
        &mut self,
        reply: super::super::reply::FuseReply,
    ) -> Result<super::super::reply::FuseReply, SystemError> {
        if self.conn.request_transport == FuseRequestTransport::VirtioFs
            || self.reserve_records(reply.len()).is_ok()
        {
            return Ok(reply);
        }

        // No entry has been published. Compact the owned device reply in
        // place, consuming a complete record before overwriting its prefix.
        let (mut bytes, range) = reply.into_device_bytes()?;
        let req = Arc::get_mut(self.batch.as_mut().unwrap()).unwrap();
        const _: () = assert!(
            size_of::<FuseInHeader>() + size_of::<FuseBatchForgetIn>() + size_of::<FuseForgetOne>()
                <= size_of::<FuseDirentPlus>()
        );
        let mut end = req.bytes.len();
        let mut pos = range.start;
        while let Some(nodeid) = FuseNode::next_readdirplus_lookup(&bytes[..range.end], &mut pos) {
            let item = FuseForgetOne { nodeid, nlookup: 1 };
            bytes[end..end + size_of::<FuseForgetOne>()].copy_from_slice(fuse_pack_struct(&item));
            end += size_of::<FuseForgetOne>();
        }
        if end > req.bytes.len() {
            bytes[..req.bytes.len()].copy_from_slice(&req.bytes);
            bytes.truncate(end);
            req.bytes = bytes;
        }
        Err(SystemError::ENOMEM)
    }

    // A cache hit on an existing owner does not consume a ticket. Keep
    // that credit for the next entry instead of cycling the queue lock.
    pub(in crate::filesystem::fuse) fn ticket(
        &mut self,
    ) -> Result<&mut Option<PreparedForget>, SystemError> {
        if self.spare.is_none() {
            self.spare = Some(self.conn.reserve_forget()?);
        }
        Ok(&mut self.spare)
    }

    pub(in crate::filesystem::fuse) fn forget(&mut self, nodeid: u64) {
        // Keep ordinary device returns inline whenever space is available.
        if let Some(ticket) = self.spare.take().or_else(|| {
            if self.conn.request_transport == FuseRequestTransport::Device {
                self.conn.reserve_forget().ok()
            } else {
                None
            }
        }) {
            ticket.finish(nodeid, 1);
            return;
        }
        let req = self.batch.as_mut().unwrap();
        Arc::get_mut(req)
            .unwrap()
            .bytes
            .extend_from_slice(fuse_pack_struct(&FuseForgetOne { nodeid, nlookup: 1 }));
    }
}

impl Drop for DirectoryForgets<'_> {
    fn drop(&mut self) {
        let mut batch = self.batch.take();
        let header = size_of::<FuseInHeader>();
        let count = batch.as_ref().map_or(0, |req| {
            (req.bytes.len() - header - size_of::<FuseBatchForgetIn>()) / size_of::<FuseForgetOne>()
        });
        if count != 0 {
            let bytes = &mut Arc::get_mut(batch.as_mut().unwrap()).unwrap().bytes;
            let len = bytes.len() as u32;
            bytes[..4].copy_from_slice(&len.to_ne_bytes());
            bytes[header..header + size_of::<FuseBatchForgetIn>()].copy_from_slice(
                fuse_pack_struct(&FuseBatchForgetIn {
                    count: count as u32,
                    dummy: 0,
                }),
            );
        }
        let mut inner = self.conn.lock_inner();
        if !inner.connected || inner.teardown_started {
            return;
        }
        inner.forget_reserved -= 1;
        if let Some(spare) = self.spare.as_mut() {
            // An unused ticket has no lookup debt. Return its queue credit
            // under the same lock and leave buffer disposal to field drop.
            debug_assert_eq!(*spare.nlookup.get_mut(), 0);
            spare.conn = Weak::new();
            inner.forget_reserved -= 1;
        }
        if !inner.mounted || !inner.initialized {
            return;
        }
        if count == 0 {
            // Keep at most one rollback buffer per active connection.
            if !inner.no_readdirplus && inner.unused_dir_forget.is_none() {
                inner.unused_dir_forget = batch;
            }
            return;
        }
        let req = batch.unwrap();
        let unique = req.unique;
        let len = req.bytes.len();
        req.stats_mark_queued();
        if self.conn.request_transport == FuseRequestTransport::VirtioFs {
            inner.hiprio_pending.push_back(req);
        } else {
            inner.pending.push_back(super::QueueEntry::Request(req));
        }
        stats::on_fuse_request_queued(len, true);
        let reader = inner.reader.take();
        drop(inner);
        self.conn
            .notify_request(reader, unique, FUSE_BATCH_FORGET, len, true, false);
    }
}

impl PreparedForget {
    pub(in crate::filesystem::fuse) fn finish(&self, nodeid: u64, nlookup: u64) {
        self.nodeid.store(nodeid, Ordering::Relaxed);
        self.nlookup.store(nlookup, Ordering::Release);
    }
}

impl Drop for PreparedForget {
    fn drop(&mut self) {
        let Some(conn) = self.conn.upgrade() else {
            return;
        };
        let nlookup = self.nlookup.load(Ordering::Acquire);
        let nodeid = self.nodeid.load(Ordering::Relaxed);
        let len = size_of::<FuseInHeader>() + size_of::<FuseForgetIn>();
        let unique;
        let reader = {
            let mut inner = conn.lock_inner();
            if !inner.connected || inner.teardown_started {
                return;
            }
            inner.forget_reserved -= 1;
            let Some(nlookup) = core::num::NonZeroU64::new(nlookup) else {
                return;
            };
            if !inner.mounted || !inner.initialized {
                return;
            }
            if let Some(mut request) = self.request.take() {
                unique = request.unique;
                let bytes = &mut Arc::get_mut(&mut request).unwrap().bytes;
                let offset = offset_of!(FuseInHeader, nodeid);
                bytes[offset..offset + size_of::<u64>()].copy_from_slice(&nodeid.to_ne_bytes());
                bytes[size_of::<FuseInHeader>()..].copy_from_slice(fuse_pack_struct(
                    &FuseForgetIn {
                        nlookup: nlookup.get(),
                    },
                ));
                request.stats_mark_queued();
                debug_assert!(inner.hiprio_pending.len() < inner.hiprio_pending.capacity());
                inner.hiprio_pending.push_back(request);
            } else {
                debug_assert!(inner.pending.len() < inner.pending.capacity());
                unique = conn.alloc_unique();
                stats::on_fuse_queue_owner_acquired();
                inner
                    .pending
                    .push_back(super::QueueEntry::Forget(super::DeviceForget {
                        unique,
                        nodeid,
                        nlookup,
                    }));
            }
            stats::on_fuse_request_queued(len, true);
            inner.reader.take()
        };
        conn.notify_request(reader, unique, FUSE_FORGET, len, true, false);
    }
}

// An installed node already owns the connection. Keeping just one strong
// owner also keeps the ticket within the old deferred callback's three words.
enum ReleaseOwner {
    Reserved(Arc<FuseConn>),
    Armed(Arc<FuseConn>),
    Bound(Arc<FuseNode>),
}

pub(in crate::filesystem::fuse) struct PreparedRelease {
    request: Option<Arc<FuseRequest>>,
    owner: ReleaseOwner,
}

impl PreparedRelease {
    fn bytes(&mut self) -> &mut [u8] {
        // The ticket is the sole owner until it moves the request to the FIFO.
        &mut Arc::get_mut(self.request.as_mut().unwrap()).unwrap().bytes
    }

    /// From here on even a failed local open must release the daemon handle.
    pub(in crate::filesystem::fuse) fn arm(&mut self, nodeid: u64, fh: u64, flags: u32) {
        let bytes = self.bytes();
        let offset = offset_of!(FuseInHeader, nodeid);
        bytes[offset..offset + size_of::<u64>()].copy_from_slice(&nodeid.to_ne_bytes());
        bytes[size_of::<FuseInHeader>()..].copy_from_slice(fuse_pack_struct(&FuseReleaseIn {
            fh,
            flags,
            release_flags: 0,
            lock_owner: 0,
        }));
        let ReleaseOwner::Reserved(conn) = &self.owner else {
            unreachable!("only a fresh reservation may be armed");
        };
        self.owner = ReleaseOwner::Armed(conn.clone());
    }

    pub(in crate::filesystem::fuse) fn bind(&mut self, node: Arc<FuseNode>) {
        self.owner = ReleaseOwner::Bound(node);
    }

    pub(in crate::filesystem::fuse) fn retain_lookup(&self, ticket: Arc<PreparedForget>) {
        let conn = match &self.owner {
            ReleaseOwner::Reserved(conn) | ReleaseOwner::Armed(conn) => conn,
            ReleaseOwner::Bound(node) => node.conn(),
        };
        let unique = self.request.as_ref().unwrap().unique;
        let mut inner = conn.lock_inner();
        if let Some(state) = inner.releases.get_mut(&unique) {
            debug_assert!(state.forget.is_none());
            state.forget = Some(ticket);
        }
    }

    pub(in crate::filesystem::fuse) fn set_flags(&mut self, flags: u32) {
        let offset = size_of::<FuseInHeader>() + offset_of!(FuseReleaseIn, flags);
        self.bytes()[offset..offset + size_of::<u32>()].copy_from_slice(&flags.to_ne_bytes());
    }
}

impl Drop for PreparedRelease {
    fn drop(&mut self) {
        let (conn, armed) = match &self.owner {
            ReleaseOwner::Reserved(conn) => (conn, false),
            ReleaseOwner::Armed(conn) => (conn, true),
            ReleaseOwner::Bound(node) => (node.conn(), true),
        };
        let req = self.request.take().unwrap();
        let (unique, opcode, len) = (req.unique, req.opcode, req.bytes.len());
        let reader = {
            let mut inner = conn.lock_inner();
            // Teardown closes admission. Disconnect retires any remaining reservations.
            if !inner.connected || inner.teardown_started {
                return;
            }
            inner.release_reserved -= 1;
            if !armed {
                let state = inner.releases.remove(&unique);
                drop(inner);
                drop(state);
                return;
            }
            inner.releases.get_mut(&unique).unwrap().phase = ReleasePhase::Queued;
            req.stats_mark_queued();
            stats::on_fuse_request_queued(len, false);
            stats::on_fuse_processing_begin();
            debug_assert!(inner.pending.len() < inner.pending.capacity());
            inner.pending.push_back(super::QueueEntry::Request(req));
            inner.reader.take()
        };
        conn.notify_request(reader, unique, opcode, len, false, false);
    }
}

impl FuseConnInner {
    #[inline]
    pub(super) fn reserve_request(
        &mut self,
        hiprio: bool,
        transport: FuseRequestTransport,
    ) -> Result<(), SystemError> {
        // Once teardown starts only DESTROY can still be queued. Unpublished
        // closes retain their accounting until disconnect but need no FIFO space.
        let mut reserved = if hiprio || self.teardown_started {
            0
        } else {
            self.release_reserved
        };
        if hiprio == (transport == FuseRequestTransport::VirtioFs) {
            reserved += self.forget_reserved;
        }
        if hiprio {
            self.hiprio_pending.try_reserve(reserved + 1)
        } else {
            self.pending.try_reserve(reserved + 1)
        }
        .map_err(|_| SystemError::ENOMEM)
    }

    #[inline]
    pub(super) fn pop_ordinary(&mut self) -> Option<super::QueueEntry> {
        let entry = self.pending.pop_front()?;
        let Some(request) = entry.request() else {
            return Some(entry);
        };
        if matches!(request.opcode, FUSE_RELEASE | FUSE_RELEASEDIR) {
            if let Some(state) = self.releases.get_mut(&request.unique) {
                state.phase = ReleasePhase::Delivered(request.opcode);
            }
        }
        Some(entry)
    }

    pub(super) fn retire_releases(&mut self) -> (usize, super::HashMap<u64, ReleaseState>) {
        let published = self.releases.len() - self.release_reserved;
        self.forget_reserved = 0;
        self.release_reserved = 0;
        for _ in 0..published {
            stats::on_fuse_processing_end();
        }
        (published, core::mem::take(&mut self.releases))
    }
}

impl FuseConn {
    pub(in crate::filesystem::fuse) fn prepare_forget(
        self: &Arc<Self>,
    ) -> Result<Arc<PreparedForget>, SystemError> {
        Arc::try_new(self.reserve_forget()?).map_err(|_| SystemError::ENOMEM)
    }

    pub(in crate::filesystem::fuse) fn reserve_forget(
        self: &Arc<Self>,
    ) -> Result<PreparedForget, SystemError> {
        // Only virtiofs needs an asynchronously owned wire buffer.
        let request = if self.request_transport == FuseRequestTransport::VirtioFs {
            Some(self.build_request(
                self.alloc_unique(),
                FUSE_FORGET,
                0,
                &[0; size_of::<FuseForgetIn>()],
                FuseRequestCred::nocreds(),
                FuseReplyRouting::NoReply,
            )?)
        } else {
            None
        };
        let mut inner = self.lock_inner();
        if !inner.connected || inner.teardown_started {
            return Err(SystemError::ENOTCONN);
        }
        inner.reserve_request(
            self.request_transport == FuseRequestTransport::VirtioFs,
            self.request_transport,
        )?;
        inner.forget_reserved += 1;
        Ok(PreparedForget {
            conn: Arc::downgrade(self),
            request,
            nodeid: AtomicU64::new(0),
            nlookup: AtomicU64::new(0),
        })
    }

    pub(in crate::filesystem::fuse) fn prepare_release(
        self: &Arc<Self>,
        open: u32,
        forget: Option<Arc<PreparedForget>>,
    ) -> Result<PreparedRelease, SystemError> {
        let opcode = match open {
            FUSE_OPEN => FUSE_RELEASE,
            FUSE_OPENDIR => FUSE_RELEASEDIR,
            _ => return Err(SystemError::EINVAL),
        };
        let unique = self.alloc_unique();
        let request = self.build_request(
            unique,
            opcode,
            0,
            &[0; size_of::<FuseReleaseIn>()],
            FuseRequestCred::nocreds(),
            FuseReplyRouting::Normal,
        )?;
        let mut inner = self.lock_inner();
        if !inner.connected || inner.teardown_started {
            return Err(SystemError::ENOTCONN);
        }
        inner.reserve_request(false, self.request_transport)?;
        inner
            .releases
            .try_reserve(1)
            .map_err(|_| SystemError::ENOMEM)?;
        inner.releases.insert(
            unique,
            ReleaseState {
                phase: ReleasePhase::Reserved,
                forget,
            },
        );
        inner.release_reserved += 1;
        Ok(PreparedRelease {
            request: Some(request),
            owner: ReleaseOwner::Reserved(self.clone()),
        })
    }

    /// Only a request transferred to the reader can accept a terminal reply.
    pub(super) fn complete_release(&self, unique: u64, error: i32, payload: usize) -> bool {
        let (opcode, state) = {
            let mut inner = self.lock_inner();
            let Entry::Occupied(entry) = inner.releases.entry(unique) else {
                return false;
            };
            let ReleasePhase::Delivered(opcode) = entry.get().phase else {
                return false;
            };
            (opcode, entry.remove())
        };
        let error = if payload == 0 {
            error
        } else {
            SystemError::EIO.to_posix_errno()
        };
        stats::on_fuse_processing_end();
        stats::on_fuse_reply_complete(opcode, error, payload);
        trace::trace_fuse_reply_complete(unique, opcode, error, payload as u64);
        if error != 0 {
            log::warn!(
                "fuse: release failed opcode={} unique={} error={}",
                opcode,
                unique,
                error
            );
        }
        drop(state);
        true
    }
}

#[cfg(any(test, feature = "mm_selftest"))]
pub(super) fn check_deferred_release() -> Result<bool, SystemError> {
    use super::super::{
        private_data::FuseOpenLifetime,
        protocol::{fuse_read_struct, FuseOutHeader},
    };
    use super::FuseReply;

    let conn = FuseConn::new_for_virtiofs(8192, 8192);
    {
        let mut inner = conn.lock_inner();
        inner.mounted = true;
        inner.initialized = true;
    }
    let node = FuseNode::new(Weak::new(), conn.clone(), 11, 1, None, None, 0);
    node.record_lookup(super::super::inode::LookupRef::Prepared(&mut Some(
        conn.reserve_forget()?,
    )));
    #[cfg(feature = "mm_selftest")]
    {
        // Failed promotion must leave the private reservation retryable.
        let _deny = crate::mm::oom::denial::Scope::enter(true);
        if !matches!(node.prepare_open_forget(), Err(SystemError::ENOMEM)) {
            return Ok(false);
        }
    }
    if conn.lock_inner().forget_reserved != 1 {
        return Ok(false);
    }
    // An OPEN failure must not create a wire request or keep queue credit.
    drop(conn.prepare_release(FUSE_OPEN, None)?);
    if !conn.lock_inner().releases.is_empty() || conn.has_pending_requests() {
        return Ok(false);
    }

    let mut ticket = conn.prepare_release(FUSE_OPEN, node.prepare_open_forget()?)?;
    ticket.arm(11, 41, 1);
    ticket.bind(node.clone());
    let mut other = conn.prepare_release(FUSE_OPEN, node.prepare_open_forget()?)?;
    other.arm(11, 44, 1);
    node.inc_lookup(2);
    other.bind(node);
    let unique = ticket.request.as_ref().unwrap().unique;
    let reply = FuseOutHeader {
        unique,
        len: size_of::<FuseOutHeader>() as u32,
        error: 0,
    };
    let reply = || FuseReply::from_bytes(fuse_pack_struct(&reply).to_vec());
    #[cfg(feature = "mm_selftest")]
    log::info!(
        "fuse release sizes: request={} wire={} ticket={} lifetime={} table_entry={} forget={} forget_wire={}",
        size_of::<FuseRequest>(),
        size_of::<FuseInHeader>() + size_of::<FuseReleaseIn>(),
        size_of::<Option<PreparedRelease>>(),
        size_of::<FuseOpenLifetime>(),
        size_of::<(u64, ReleaseState)>(),
        size_of::<PreparedForget>(),
        size_of::<FuseInHeader>() + size_of::<FuseForgetIn>()
    );
    let ack = FuseOutHeader {
        unique,
        len: size_of::<FuseOutHeader>() as u32,
        error: 0,
    };
    let duplicate = reply();
    if conn.write_owned_reply(reply()) != Err(SystemError::ENOENT) {
        return Ok(false);
    }
    let lifetime = Arc::new(FuseOpenLifetime::new(Some(ticket)));
    let first = lifetime.try_pin().ok_or(SystemError::EIO)?;
    let last = lifetime.try_pin().ok_or(SystemError::EIO)?;
    let mut directory = conn.prepare_release(FUSE_OPENDIR, None)?;
    directory.arm(12, 42, 0);
    let mut aborted = conn.prepare_release(FUSE_OPEN, None)?;
    let orphan = FuseNode::new(Weak::new(), conn.clone(), 13, 1, None, None, 0);
    orphan.inc_lookup(1);
    aborted.retain_lookup(orphan.prepare_open_forget()?.ok_or(SystemError::EIO)?);
    aborted.arm(13, 43, 0);
    aborted.bind(orphan);
    let mut late = conn.prepare_release(FUSE_OPEN, None)?;
    late.arm(14, 45, 0);

    #[cfg(feature = "mm_selftest")]
    let _deny = crate::mm::oom::denial::Scope::enter(true);
    lifetime.close_or_defer(2);
    drop(first);
    if lifetime.try_pin().is_some() || conn.has_pending_requests() {
        return Ok(false);
    }
    drop(last);
    drop(other);
    drop(directory);
    if conn.has_pending_high_priority_requests() {
        return Ok(false);
    }
    let request = conn.dequeue_virtiofs_ordinary_request(8192)?;
    let header: FuseInHeader = fuse_read_struct(request.bytes())?;
    let args: FuseReleaseIn = fuse_read_struct(&request.bytes()[size_of::<FuseInHeader>()..])?;
    // The second handle completes first. Its reply must not return the
    // lookup debt until the other handle has reached a terminal state.
    let second = conn.dequeue_virtiofs_ordinary_request(8192)?;
    let second_ack = FuseOutHeader {
        unique: second.unique,
        len: size_of::<FuseOutHeader>() as u32,
        error: 0,
    };
    conn.write_reply(fuse_pack_struct(&second_ack))?;
    let ok = !conn.has_pending_high_priority_requests()
        && header.unique == unique
        && header.opcode == FUSE_RELEASE
        && header.nodeid == 11
        && args.fh == 41
        && args.flags == 2
        && args.release_flags == 0
        && args.lock_owner == 0
        && conn.write_reply(fuse_pack_struct(&ack))? == size_of::<FuseOutHeader>()
        && conn.write_owned_reply(duplicate) == Err(SystemError::ENOENT);
    let forget = conn.dequeue_virtiofs_high_priority_request(8192)?;
    let header: FuseInHeader = fuse_read_struct(forget.bytes())?;
    let args: FuseForgetIn = fuse_read_struct(&forget.bytes()[size_of::<FuseInHeader>()..])?;
    let ok = ok && header.opcode == FUSE_FORGET && header.nodeid == 11 && args.nlookup == 3;
    let dir = conn.dequeue_virtiofs_ordinary_request(8192)?;
    let ok = ok && dir.opcode == FUSE_RELEASEDIR && !conn.has_pending_requests();
    drop(aborted);
    conn.disconnect_requests();
    drop(late);
    Ok(ok && !conn.has_processing_request(dir.unique) && !conn.has_pending_requests())
}

#[cfg(test)]
#[test]
fn close_releases_once_after_the_last_pin() {
    assert!(check_deferred_release().unwrap());
}
