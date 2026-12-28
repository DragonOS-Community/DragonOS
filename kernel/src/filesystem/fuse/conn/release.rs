//! A RELEASE has no reply payload or waiting task. Prepare its exact wire
//! buffer, ordinary FIFO credit and reply key before creating a daemon handle.
//! Insertion into the reply table, not a capacity estimate, owns the key:
//! unrelated removals can reduce the spare capacity of an open-addressed map.
use alloc::sync::{Arc, Weak};
use core::mem::{offset_of, size_of};
use core::sync::atomic::{AtomicU64, Ordering};

use system_error::SystemError;

use super::super::{
    inode::FuseNode,
    protocol::{
        fuse_pack_struct, FuseForgetIn, FuseInHeader, FuseReleaseIn, FUSE_FORGET, FUSE_OPEN,
        FUSE_OPENDIR, FUSE_RELEASE, FUSE_RELEASEDIR,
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

/// One ticket per opened inode. A daemon reply may run on the transport
/// thread, so retain only lookup debt there. Holding the inode would keep
/// the connection alive and could run blocking DAX cleanup on that thread.
#[derive(Debug)]
pub(in crate::filesystem::fuse) struct PreparedForget {
    conn: Weak<FuseConn>,
    request: Option<Arc<FuseRequest>>,
    nodeid: AtomicU64,
    nlookup: AtomicU64,
}

impl PreparedForget {
    pub(in crate::filesystem::fuse) fn finish(&self, nodeid: u64, nlookup: u64) {
        self.nodeid.store(nodeid, Ordering::Relaxed);
        self.nlookup.store(nlookup, Ordering::Release);
    }
}

impl Drop for PreparedForget {
    fn drop(&mut self) {
        let Some(mut request) = self.request.take() else {
            return;
        };
        let Some(conn) = self.conn.upgrade() else {
            return;
        };
        let nlookup = self.nlookup.load(Ordering::Acquire);
        let nodeid = self.nodeid.load(Ordering::Relaxed);
        let unique = request.unique;
        let bytes = &mut Arc::get_mut(&mut request).unwrap().bytes;
        let len = bytes.len();
        let offset = offset_of!(FuseInHeader, nodeid);
        bytes[offset..offset + size_of::<u64>()].copy_from_slice(&nodeid.to_ne_bytes());
        bytes[size_of::<FuseInHeader>()..]
            .copy_from_slice(fuse_pack_struct(&FuseForgetIn { nlookup }));
        {
            let mut inner = conn.lock_inner();
            if !inner.connected || inner.teardown_started {
                return;
            }
            inner.forget_reserved -= 1;
            // Failed CREATE and concurrent preparation can leave unused tickets.
            if nlookup == 0 || !inner.mounted || !inner.initialized {
                return;
            }
            let queue = if conn.request_transport == FuseRequestTransport::VirtioFs {
                &mut inner.hiprio_pending
            } else {
                &mut inner.pending
            };
            request.stats_mark_queued();
            stats::on_fuse_request_queued(len, true);
            debug_assert!(queue.len() < queue.capacity());
            queue.push_back(request);
        }
        conn.notify_request(unique, FUSE_FORGET, len, true, false);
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
        {
            let mut inner = conn.lock_inner();
            // Disconnect and unmount retire the entire table atomically.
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
            inner.pending.push_back(req);
        }
        conn.notify_request(unique, opcode, len, false, false);
    }
}

impl FuseConnInner {
    pub(super) fn reserve_request(
        &mut self,
        hiprio: bool,
        transport: FuseRequestTransport,
    ) -> Result<(), SystemError> {
        let mut reserved = if hiprio { 0 } else { self.release_reserved };
        if hiprio == (transport == FuseRequestTransport::VirtioFs) {
            reserved += self.forget_reserved;
        }
        let queue = if hiprio {
            &mut self.hiprio_pending
        } else {
            &mut self.pending
        };
        queue
            .try_reserve(reserved + 1)
            .map_err(|_| SystemError::ENOMEM)
    }

    pub(super) fn pop_ordinary(&mut self) -> Option<Arc<FuseRequest>> {
        let request = self.pending.pop_front()?;
        if matches!(request.opcode, FUSE_RELEASE | FUSE_RELEASEDIR) {
            if let Some(state) = self.releases.get_mut(&request.unique) {
                state.phase = ReleasePhase::Delivered(request.opcode);
            }
        }
        Some(request)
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
        let request = self.build_request(
            self.alloc_unique(),
            FUSE_FORGET,
            0,
            &[0; size_of::<FuseForgetIn>()],
            FuseRequestCred::nocreds(),
            FuseReplyRouting::NoReply,
        )?;
        let mut ticket = Arc::try_new(PreparedForget {
            conn: Arc::downgrade(self),
            request: None,
            nodeid: AtomicU64::new(0),
            nlookup: AtomicU64::new(0),
        })
        .map_err(|_| SystemError::ENOMEM)?;
        let mut inner = self.lock_inner();
        if !inner.connected || inner.teardown_started {
            return Err(SystemError::ENOTCONN);
        }
        inner.reserve_request(
            self.request_transport == FuseRequestTransport::VirtioFs,
            self.request_transport,
        )?;
        inner.forget_reserved += 1;
        Arc::get_mut(&mut ticket).unwrap().request = Some(request);
        Ok(ticket)
    }

    pub(in crate::filesystem::fuse) fn prepare_release(
        self: &Arc<Self>,
        open: u32,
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
                forget: None,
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
            let Some(ReleasePhase::Delivered(opcode)) =
                inner.releases.get(&unique).map(|s| s.phase)
            else {
                return false;
            };
            (opcode, inner.releases.remove(&unique))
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
    node.inc_lookup(1);
    // An OPEN failure must not create a wire request or keep queue credit.
    drop(conn.prepare_release(FUSE_OPEN)?);
    if !conn.lock_inner().releases.is_empty() || conn.has_pending_requests() {
        return Ok(false);
    }

    let mut ticket = conn.prepare_release(FUSE_OPEN)?;
    ticket.retain_lookup(node.prepare_open_forget()?.ok_or(SystemError::EIO)?);
    ticket.arm(11, 41, 1);
    ticket.bind(node.clone());
    let mut other = conn.prepare_release(FUSE_OPEN)?;
    other.retain_lookup(node.prepare_open_forget()?.ok_or(SystemError::EIO)?);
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
    let mut directory = conn.prepare_release(FUSE_OPENDIR)?;
    directory.arm(12, 42, 0);
    let mut aborted = conn.prepare_release(FUSE_OPEN)?;
    let orphan = FuseNode::new(Weak::new(), conn.clone(), 13, 1, None, None, 0);
    orphan.inc_lookup(1);
    aborted.retain_lookup(orphan.prepare_open_forget()?.ok_or(SystemError::EIO)?);
    aborted.arm(13, 43, 0);
    aborted.bind(orphan);
    let mut late = conn.prepare_release(FUSE_OPEN)?;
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
