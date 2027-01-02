use crate::net::socket::recv_buffer::{ReceiveAttempt, RecvBuffer};
use crate::net::socket::timeout::SocketTimeout;
use crate::{
    filesystem::epoll::{event_poll::EventPoll, EPollEventType},
    filesystem::vfs::{
        fasync::{FAsyncItems, FASYNC_POLL_HUP, FASYNC_POLL_IN, FASYNC_POLL_OUT},
        vcore::generate_inode_id,
        InodeId,
    },
    libs::mutex::Mutex,
    libs::rwsem::RwSem,
    mm::MemoryManagementArch,
    net::socket::{self, *},
};
use crate::{
    libs::wait_queue::WaitQueue,
    net::{
        posix::MsgHdr,
        socket::{
            common::{
                parse_timeval_opt, write_i32_getsockopt, write_linger_getsockopt,
                write_timeval_opt, write_u32_getsockopt, EPollItems,
            },
            endpoint::Endpoint,
            unix::{
                stream::inner::{get_backlog, Backlog},
                UnixEndpoint, UnixSocketType,
            },
        },
    },
};
use alloc::sync::{Arc, Weak};
use core::num::Wrapping;
use core::sync::atomic::{AtomicBool, AtomicI32, AtomicU64, AtomicUsize, Ordering};
use inner::{Connected, Init, Inner, ListenerConfig, StreamReadOutcome};
use system_error::SystemError;

use crate::net::socket::unix::{nobody_ucred, write_peercred_option, SocketCred, UCred};
use crate::process::namespace::net_namespace::NetNamespace;
use crate::process::ProcessManager;
use crate::syscall::user_access::UserBufferReader;
use crate::time::{Duration, Instant};

// Use common ancillary message types from parent module
use super::{cmsg_align, CmsgBuffer, Cmsghdr, MSG_CTRUNC, SCM_CREDENTIALS, SCM_RIGHTS, SOL_SOCKET};

#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
struct Linger {
    l_onoff: i32,
    l_linger: i32,
}

impl Linger {
    const SIZE: usize = core::mem::size_of::<Linger>();

    fn from_optval(optval: &[u8]) -> Result<Self, SystemError> {
        if optval.len() < Self::SIZE {
            return Err(SystemError::EINVAL);
        }
        let mut on = [0u8; 4];
        let mut linger = [0u8; 4];
        on.copy_from_slice(&optval[..4]);
        linger.copy_from_slice(&optval[4..8]);
        let l_onoff = i32::from_ne_bytes(on);
        let l_linger = i32::from_ne_bytes(linger);
        if l_linger < 0 {
            return Err(SystemError::EINVAL);
        }
        Ok(Self { l_onoff, l_linger })
    }

    fn write_to(&self, out: &mut [u8]) -> usize {
        write_linger_getsockopt(out, self.l_onoff, self.l_linger)
    }
}

pub mod inner;

fn ring_cap_for_effective_sockbuf(effective: usize) -> usize {
    // Underlying ring buffer requires power-of-two capacity.
    let mut cap = effective.next_power_of_two();
    cap = core::cmp::max(cap, inner::UNIX_STREAM_DEFAULT_BUF_SIZE);
    cap = core::cmp::min(cap, UnixStreamSocket::MAX_RING_SOCKET_BUF_CAPACITY);
    cap
}

#[cast_to([sync] Socket)]
#[derive(Debug)]
pub struct UnixStreamSocket {
    /// Current socket state.
    ///
    /// Two invariants govern every access:
    ///
    /// * **I1 — lifetime.** Any path that entered through a file descriptor
    ///   (every `net/syscall/*` entry point, and the VFS read/write paths) must
    ///   keep that descriptor's `Arc<File>` for as long as it uses the socket;
    ///   `SocketFdRef` is the tool for that. Holding the file makes
    ///   `File::drop -> IndexNode::close()` impossible, so `inner` cannot move to
    ///   `None` while the operation is in flight.
    /// * **I2 — terminal state.** `inner` only ever *persists* as `None` after
    ///   `do_close()`, which runs from the final `IndexNode::close()` of an
    ///   fd-backed socket (`open_file_counter` 1 -> 0) or directly for an
    ///   embryonic, not-yet-accepted child. `try_connect()` and `listen()` do
    ///   `take()` an `Inner` to rebuild it, but they hold the write lock across
    ///   the whole `take()`/`replace()` window, so no concurrent observer can
    ///   see the interim value, and they always put an `Inner` back before
    ///   returning — including on their error paths.
    ///
    /// Predicates and wait conditions can still be re-evaluated after a
    /// concurrent close, so they go through [`Self::map_inner`] and answer a
    /// defined terminal value instead of panicking.
    inner: RwSem<Option<Inner>>,
    // One socket-wide slot for deferred receive errors and peer resets.
    pending_error: crate::net::socket::common::PendingError,
    //todo options
    epitems: EPollItems,
    fasync_items: FAsyncItems,
    wait_queue: Arc<WaitQueue>,
    inode_id: InodeId,
    inode_metadata: SocketInodeMetadata,
    open_files: AtomicUsize,
    fsnotify_watches: AtomicUsize,
    netns: Arc<NetNamespace>,
    self_weak: Weak<UnixStreamSocket>,
    /// Peer socket for socket pairs (used for SIGIO notification)
    peer: Mutex<Option<Weak<UnixStreamSocket>>>,
    /// Connection-time identity of the other Unix endpoint.
    peer_cred: Mutex<Option<SocketCred>>,

    is_nonblocking: AtomicBool,
    is_seqpacket: bool,

    passcred: AtomicBool,
    reuse_options: super::UnixReuseOptions,

    linger: Mutex<Linger>,

    sndbuf: AtomicUsize,
    rcvbuf: AtomicUsize,
    rcvlowat: AtomicI32,
    send_timeout_us: AtomicU64,
    recv_timeout_us: AtomicU64,
}

impl UnixStreamSocket {
    fn unix_socket_type(&self) -> UnixSocketType {
        if self.is_seqpacket {
            UnixSocketType::SeqPacket
        } else {
            UnixSocketType::Stream
        }
    }

    /// 默认的元数据缓冲区大小
    #[allow(dead_code)]
    pub const DEFAULT_METADATA_BUF_SIZE: usize = 1024;
    pub const MIN_SOCKET_BUF_SIZE: usize = 1024;
    /// Linux defaults `net.core.wmem_max`/`rmem_max` to SK_WMEM_MAX/SK_RMEM_MAX
    /// and stores the doubled effective value for SO_SNDBUF/SO_RCVBUF.
    const MAX_EFFECTIVE_SOCKET_BUF_SIZE: usize = 425_984;
    /// Internal Unix stream rings require power-of-two capacity. Keep this
    /// separate from the Linux-visible SO_SNDBUF/SO_RCVBUF value.
    const MAX_RING_SOCKET_BUF_CAPACITY: usize = 524_288;

    pub(super) fn new_init(
        init: Init,
        is_nonblocking: bool,
        is_seqpacket: bool,
        netns: Arc<NetNamespace>,
    ) -> Arc<Self> {
        let inode_id = generate_inode_id();
        Arc::new_cyclic(|self_weak| Self {
            pending_error: Default::default(),
            inner: RwSem::new(Some(Inner::Init(init))),
            wait_queue: Arc::new(WaitQueue::default()),
            inode_id,
            inode_metadata: SocketInodeMetadata::new(inode_id),
            open_files: AtomicUsize::new(0),
            fsnotify_watches: AtomicUsize::new(0),
            netns,
            self_weak: self_weak.clone(),
            is_nonblocking: AtomicBool::new(is_nonblocking),
            is_seqpacket,
            epitems: EPollItems::default(),
            fasync_items: FAsyncItems::default(),
            peer: Mutex::new(None),
            peer_cred: Mutex::new(None),
            passcred: AtomicBool::new(false),
            reuse_options: super::UnixReuseOptions::default(),

            linger: Mutex::new(Linger::default()),

            sndbuf: AtomicUsize::new(inner::UNIX_STREAM_DEFAULT_BUF_SIZE),
            rcvbuf: AtomicUsize::new(inner::UNIX_STREAM_DEFAULT_BUF_SIZE),
            rcvlowat: AtomicI32::new(1),
            send_timeout_us: AtomicU64::new(u64::MAX),
            recv_timeout_us: AtomicU64::new(u64::MAX),
        })
    }

    pub(super) fn new_connected(
        connected: Connected,
        is_nonblocking: bool,
        is_seqpacket: bool,
        netns: Arc<NetNamespace>,
    ) -> Arc<Self> {
        let inode_id = generate_inode_id();
        Arc::new_cyclic(|self_weak| Self {
            pending_error: Default::default(),
            inner: RwSem::new(Some(Inner::Connected(connected))),
            wait_queue: Arc::new(WaitQueue::default()),
            inode_id,
            inode_metadata: SocketInodeMetadata::new(inode_id),
            open_files: AtomicUsize::new(0),
            fsnotify_watches: AtomicUsize::new(0),
            netns,
            self_weak: self_weak.clone(),
            is_nonblocking: AtomicBool::new(is_nonblocking),
            is_seqpacket,
            epitems: EPollItems::default(),
            fasync_items: FAsyncItems::default(),
            peer: Mutex::new(None),
            peer_cred: Mutex::new(None),
            passcred: AtomicBool::new(false),
            reuse_options: super::UnixReuseOptions::default(),

            linger: Mutex::new(Linger::default()),

            sndbuf: AtomicUsize::new(inner::UNIX_STREAM_DEFAULT_BUF_SIZE),
            rcvbuf: AtomicUsize::new(inner::UNIX_STREAM_DEFAULT_BUF_SIZE),
            rcvlowat: AtomicI32::new(1),
            send_timeout_us: AtomicU64::new(u64::MAX),
            recv_timeout_us: AtomicU64::new(u64::MAX),
        })
    }

    fn parse_i32_opt(optval: &[u8]) -> Result<i32, SystemError> {
        if optval.len() < 4 {
            return Err(SystemError::EINVAL);
        }
        let mut raw = [0u8; 4];
        raw.copy_from_slice(&optval[..4]);
        Ok(i32::from_ne_bytes(raw))
    }

    fn effective_sockbuf(requested: usize) -> usize {
        let requested = core::cmp::max(Self::MIN_SOCKET_BUF_SIZE, requested);
        let effective = requested.saturating_mul(2);
        core::cmp::min(effective, Self::MAX_EFFECTIVE_SOCKET_BUF_SIZE)
    }

    fn send_timeout(&self) -> Option<Duration> {
        let us = self.send_timeout_us.load(Ordering::Relaxed);
        if us == u64::MAX {
            None
        } else {
            Some(Duration::from_micros(us))
        }
    }

    fn recv_timeout(&self) -> Option<Duration> {
        let us = self.recv_timeout_us.load(Ordering::Relaxed);
        if us == u64::MAX {
            None
        } else {
            Some(Duration::from_micros(us))
        }
    }

    fn wake_peer_writable(&self) {
        if let Some(peer_weak) = self.peer.lock().as_ref() {
            if let Some(peer) = peer_weak.upgrade() {
                peer.wake_self_writable();
            }
        }
    }

    fn is_self_writable_now(&self) -> bool {
        let inner_guard = self.inner.read();
        let Some(inner) = inner_guard.as_ref() else {
            return false;
        };
        let Inner::Connected(connected) = inner else {
            return false;
        };
        let sndbuf = self.sndbuf.load(Ordering::Relaxed);
        let min_write = if self.is_seqpacket {
            core::mem::size_of::<u32>()
        } else {
            1
        };
        connected.send_state(min_write, sndbuf).0
    }

    fn wake_self_writable(&self) {
        self.wait_queue
            .wakeup(Some(crate::process::ProcessState::Blocked(true)));
        if self.is_self_writable_now() {
            let _ = EventPoll::wakeup_epoll(
                self.epoll_items().as_ref(),
                EPollEventType::EPOLLOUT
                    | EPollEventType::EPOLLWRNORM
                    | EPollEventType::EPOLLWRBAND,
            );
            self.fasync_items.send_sigio(FASYNC_POLL_OUT);
        }
    }

    fn wake_self_readable(&self) {
        self.fasync_items.send_sigio(FASYNC_POLL_IN);
        self.wait_queue
            .wakeup(Some(crate::process::ProcessState::Blocked(true)));
        let _ = EventPoll::wakeup_epoll(
            self.epoll_items().as_ref(),
            EPollEventType::EPOLLIN | EPollEventType::EPOLLRDNORM,
        );
    }

    fn wake_peer_readable(&self) {
        if let Some(peer_weak) = self.peer.lock().as_ref() {
            if let Some(peer) = peer_weak.upgrade() {
                peer.wake_self_readable();
            }
        }
    }

    pub fn new(is_nonblocking: bool, is_seqpacket: bool) -> Arc<Self> {
        let netns = ProcessManager::current_netns();
        Self::new_init(Init::new(), is_nonblocking, is_seqpacket, netns)
    }

    pub fn new_pair(is_nonblocking: bool, is_seqpacket: bool) -> (Arc<Self>, Arc<Self>) {
        let (conn_a, conn_b) = Connected::new_pair(None, None);
        let peer_cred = SocketCred::peer();
        let netns = ProcessManager::current_netns();
        let socket_a = Self::new_connected(conn_a, is_nonblocking, is_seqpacket, netns.clone());
        let socket_b = Self::new_connected(conn_b, is_nonblocking, is_seqpacket, netns);
        *socket_a.peer_cred.lock() = Some(peer_cred.clone());
        *socket_b.peer_cred.lock() = Some(peer_cred);

        // Set up peer references for SIGIO notification
        *socket_a.peer.lock() = Some(Arc::downgrade(&socket_b));
        *socket_b.peer.lock() = Some(Arc::downgrade(&socket_a));

        (socket_a, socket_b)
    }

    pub fn ioctl_fionread(&self) -> usize {
        match self
            .inner
            .read()
            .as_ref()
            .expect("UnixStreamSocket inner is None")
        {
            Inner::Connected(connected) => connected.readable_len(self.is_seqpacket),
            _ => 0,
        }
    }

    pub fn ioctl_tiocoutq(&self) -> usize {
        match self
            .inner
            .read()
            .as_ref()
            .expect("UnixStreamSocket inner is None")
        {
            Inner::Connected(connected) => connected.outq_len(self.is_seqpacket),
            _ => 0,
        }
    }

    fn try_send_with_meta(
        &self,
        buffer: &[u8],
        cred: Option<SocketCred>,
        rights: &[Arc<crate::filesystem::vfs::file::File>],
    ) -> Result<(usize, Wrapping<usize>, usize), SystemError> {
        let is_seqpacket = self.is_seqpacket;
        let sndbuf = self.sndbuf.load(Ordering::Relaxed);
        self.map_inner(Err(SystemError::ENOTCONN), |inner| match inner {
            Inner::Connected(connected) => connected.try_send(
                &self.pending_error,
                buffer,
                is_seqpacket,
                sndbuf,
                cred,
                rights,
            ),
            _ => {
                // log::error!("the socket is not connected");
                Err(SystemError::ENOTCONN)
            }
        })
    }

    fn try_connect(&self, backlog: &Arc<Backlog>) -> Result<(), SystemError> {
        let mut writer = self.inner.write();
        // A concurrent close makes the socket terminal; report it instead of
        // panicking. Unreachable for fd-backed callers, which hold the file.
        let Some(inner) = writer.take() else {
            return Err(SystemError::ENOTCONN);
        };

        let (inner, result) = match inner {
            Inner::Init(init) => {
                let this = self
                    .self_weak
                    .upgrade()
                    .expect("UnixStreamSocket self_weak upgrade failed");
                let snd = self.sndbuf.load(Ordering::Relaxed);
                let rcv = self.rcvbuf.load(Ordering::Relaxed);
                let client_cred = SocketCred::peer();
                match backlog.push_incoming(init, this, client_cred, self.is_seqpacket, snd, rcv) {
                    Ok(connected) => (Inner::Connected(connected), Ok(())),
                    Err((init, err)) => (Inner::Init(init), Err(err)),
                }
            }
            Inner::Listener(inner) => (Inner::Listener(inner), Err(SystemError::EINVAL)),
            Inner::Connected(connected) => (Inner::Connected(connected), Err(SystemError::EISCONN)),
        };

        match result {
            Ok(()) | Err(SystemError::EINPROGRESS) => {}
            _ => {}
        }

        writer.replace(inner);

        result
    }

    /// Attempt exactly one `accept(2)` without waiting.
    ///
    /// `nonblock` is the descriptor's non-blocking mode, sampled once by the
    /// caller. It selects both whether [`Self::accept`] waits at all and the
    /// error an empty queue reports (`EAGAIN` for `O_NONBLOCK`, `EINVAL` for a
    /// latched receive shutdown, mirroring `__skb_recv_datagram()`), so it must
    /// stay the same value across the whole call: re-reading it per attempt
    /// could pair `EAGAIN` with a terminal `is_acceptable()` after another
    /// thread flips the mode, and the retry loop would then spin without ever
    /// sleeping.
    fn try_accept_once(
        &self,
        passcred: bool,
        nonblock: bool,
    ) -> Result<(Arc<dyn Socket>, Endpoint), SystemError> {
        self.map_inner_mut(Err(SystemError::EINVAL), |inner| match inner {
            Inner::Listener(listener) => listener.try_accept(passcred, nonblock),
            _ => {
                log::error!("the socket is not listening");
                Err(SystemError::EINVAL)
            }
        })
    }

    fn is_nonblocking(&self) -> bool {
        self.is_nonblocking
            .load(core::sync::atomic::Ordering::Relaxed)
    }

    /// Run `f` against the current [`Inner`], or answer `when_closed` when the
    /// socket has already reached its terminal state.
    ///
    /// `inner` is set to `None` exactly once, by `do_close()` when the last open
    /// file description disappears (see the field comment above). System calls
    /// keep that description alive for their whole duration, so a well-behaved
    /// caller never observes `None` here; but queries and wait predicates can be
    /// re-evaluated after a concurrent `close()`, and turning that into a panic
    /// would take the whole kernel down. Funnelling every such query through
    /// this helper keeps the "already closed" answer in one place instead of
    /// repeating `expect()` at each call site.
    fn map_inner<R>(&self, when_closed: R, f: impl FnOnce(&Inner) -> R) -> R {
        let guard = self.inner.read();
        match guard.as_ref() {
            Some(inner) => f(inner),
            None => when_closed,
        }
    }

    /// `map_inner` for the read-modify-write state transitions.
    fn map_inner_mut<R>(&self, when_closed: R, f: impl FnOnce(&mut Inner) -> R) -> R {
        let mut guard = self.inner.write();
        match guard.as_mut() {
            Some(inner) => f(inner),
            None => when_closed,
        }
    }

    fn can_recv(&self) -> bool {
        self.map_inner(false, |inner| match inner {
            Inner::Connected(connected) => {
                connected.recv_ready(self.is_seqpacket)
                    || connected.recv_closed()
                    || self.pending_error.is_pending()
            }
            _ => false,
        })
    }

    fn is_acceptable(&self) -> bool {
        self.map_inner(false, |inner| match inner {
            Inner::Listener(listener) => listener.is_acceptable(),
            _ => false,
        })
    }

    fn admit_seqpacket_receive(&self) -> Result<(), SystemError> {
        if self.is_seqpacket {
            if let Some(error) = self.take_hard_error() {
                return Err(error);
            }
        }
        Ok(())
    }

    fn send_with_timeout(
        &self,
        buffer: &[u8],
        flags: socket::PMSG,
        cred: Option<SocketCred>,
        rights: &[Arc<crate::filesystem::vfs::file::File>],
    ) -> Result<(usize, Wrapping<usize>, usize), SystemError> {
        // Linux: zero-length send on stream sockets succeeds immediately.
        if !self.is_seqpacket && buffer.is_empty() {
            return Ok((0, Wrapping(0), 0));
        }

        let nonblock = self.is_nonblocking() || flags.contains(socket::PMSG::DONTWAIT);

        if self.is_seqpacket {
            if let Some(error) = self.take_hard_error() {
                return Err(error);
            }
            // For SOCK_SEQPACKET, reject messages larger than SO_SNDBUF.
            // Account for our internal 4-byte record header.
            let needed = buffer.len().saturating_add(core::mem::size_of::<u32>());
            if needed > self.sndbuf.load(Ordering::Relaxed) {
                return Err(SystemError::EMSGSIZE);
            }
        }

        let deadline = self.send_timeout().map(|t| Instant::now() + t);
        let mut total_sent = 0usize;
        let mut total_written_len = 0usize;
        let mut first_start: Option<Wrapping<usize>> = None;
        let mut seqpacket_zero_len_enqueued = false;

        loop {
            let pending = &buffer[total_sent..];
            let chunk_rights = if total_sent == 0 { rights } else { &[] };
            match self.try_send_with_meta(pending, cred.clone(), chunk_rights) {
                Ok((sent, start, written_len)) => {
                    if sent == 0 {
                        if self.is_seqpacket && written_len != 0 {
                            if first_start.is_none() {
                                first_start = Some(start);
                            }
                            total_written_len += written_len;
                            seqpacket_zero_len_enqueued = true;
                            break;
                        }
                        if total_sent == 0 {
                            return Err(SystemError::EAGAIN_OR_EWOULDBLOCK);
                        }
                        break;
                    }
                    if first_start.is_none() {
                        first_start = Some(start);
                    }
                    total_sent += sent;
                    total_written_len += written_len;

                    // Match Linux unix_stream_sendmsg behavior: make each chunk
                    // visible to blocking readers immediately, otherwise a large
                    // sendmsg can deadlock with a sleeping reader.
                    if !self.is_seqpacket && total_sent < buffer.len() {
                        self.wake_peer_readable();
                    }

                    if total_sent >= buffer.len() || nonblock || self.is_seqpacket {
                        break;
                    }
                }
                Err(SystemError::ENOBUFS) if nonblock => {
                    if total_sent == 0 {
                        return Err(SystemError::EAGAIN_OR_EWOULDBLOCK);
                    }
                    break;
                }
                Err(SystemError::ENOBUFS) => {
                    let timeout = deadline
                        .map(|d| d.duration_since(Instant::now()).unwrap_or(Duration::ZERO));
                    self.wait_queue.wait_event_interruptible_timeout(
                        || {
                            if self.pending_error.is_pending() {
                                return true;
                            }
                            self.map_inner(true, |inner| match inner {
                                Inner::Connected(connected) => {
                                    let sndbuf = self.sndbuf.load(Ordering::Relaxed);
                                    let need = if self.is_seqpacket {
                                        pending.len().saturating_add(core::mem::size_of::<u32>())
                                    } else {
                                        1
                                    };
                                    let (writable, closed) = connected.send_state(need, sndbuf);
                                    if closed {
                                        return true;
                                    }
                                    writable
                                }
                                _ => true,
                            })
                        },
                        timeout,
                    )?;

                    // After waiting for space, sock_alloc_send_pskb checks
                    // a pending error before shutdown, unlike initial admission.
                    if let Some(error) = self.pending_error.take() {
                        if total_sent > 0 {
                            break;
                        }
                        return Err(error);
                    }

                    if let Some(d) = deadline {
                        if Instant::now() >= d {
                            if total_sent > 0 {
                                break;
                            }
                            return Err(SystemError::EAGAIN_OR_EWOULDBLOCK);
                        }
                    }
                }
                Err(e) => {
                    if total_sent > 0 {
                        break;
                    }
                    return Err(e);
                }
            }
        }

        if total_sent == 0 {
            if seqpacket_zero_len_enqueued {
                return Ok((0, first_start.unwrap_or(Wrapping(0)), total_written_len));
            }
            return Err(SystemError::EAGAIN_OR_EWOULDBLOCK);
        }

        Ok((
            total_sent,
            first_start.expect("send_with_timeout has bytes but no start"),
            total_written_len,
        ))
    }

    /// Wake everything waiting on this descriptor after `shutdown(2)` changed
    /// its state, whether that call landed on this socket or on its peer.
    ///
    /// Mirrors the `sk_state_change()` calls of `unix_shutdown()` — one on the
    /// socket itself and, when it has a peer, the mirrored one on `other`. Both
    /// end up in `sock_def_wakeup()`, which wakes *every* `sk_sleep` waiter.
    /// The caller must have released the inner lock first: a waiter re-reads
    /// `inner`, and a pending writer would otherwise keep this reader blocked
    /// (`rwsem.rs`).
    fn wake_shutdown_waiters(&self) {
        self.wait_queue
            .wakeup_all(Some(crate::process::ProcessState::Blocked(true)));
        let _ = EventPoll::wakeup_epoll(self.epoll_items().as_ref(), self.check_io_event());
    }

    fn recv_user(
        &self,
        user_buffer: &mut crate::syscall::user_buffer::UserBuffer<'_>,
        flags: socket::PMSG,
    ) -> Result<usize, SystemError> {
        let waitall = !self.is_seqpacket
            && flags.contains(socket::PMSG::WAITALL)
            && !flags.intersects(socket::PMSG::PEEK | socket::PMSG::TRUNC);
        let mut copied = 0;
        let nonblock = self.is_nonblocking() || flags.contains(socket::PMSG::DONTWAIT);
        let mut timeout = SocketTimeout::new(self.recv_timeout());
        loop {
            self.admit_seqpacket_receive()?;
            let mut queue_consumed = false;
            let result = match self.inner.read().as_ref().expect("inner is None") {
                Inner::Connected(connected) => connected.try_recv_to_user(
                    &self.pending_error,
                    user_buffer,
                    self.is_seqpacket,
                    flags,
                    copied,
                    &mut queue_consumed,
                ),
                _ => Err(if self.is_seqpacket {
                    SystemError::ENOTCONN
                } else {
                    SystemError::EINVAL
                }),
            };
            if queue_consumed {
                self.wake_peer_writable();
            }

            match result {
                Err(SystemError::EAGAIN_OR_EWOULDBLOCK) if !nonblock => {
                    if let Err(error) = timeout.wait(&self.wait_queue, || self.can_recv()) {
                        return if copied == 0 { Err(error) } else { Ok(copied) };
                    }
                }
                Ok(0) => return Ok(copied),
                Ok(n) => {
                    copied += n;
                    if !waitall || copied == user_buffer.len() {
                        return Ok(copied);
                    }
                }
                Err(_) if copied != 0 => return Ok(copied),
                Err(error) => return Err(error),
            }
        }
    }
}

impl Socket for UnixStreamSocket {
    fn netns(&self) -> Arc<crate::process::namespace::net_namespace::NetNamespace> {
        self.netns.clone()
    }

    fn take_hard_error(&self) -> Option<SystemError> {
        self.pending_error.take()
    }

    fn set_hard_error(&self, error: SystemError) {
        self.pending_error.set(error);
    }

    fn fsnotify_watch_counter(&self) -> &AtomicUsize {
        &self.fsnotify_watches
    }

    fn open_file_counter(&self) -> &AtomicUsize {
        &self.open_files
    }

    fn recv_bytes_available(&self) -> usize {
        self.ioctl_fionread()
    }

    fn send_bytes_available(&self) -> Result<usize, SystemError> {
        Ok(self.ioctl_tiocoutq())
    }

    fn set_nonblocking(&self, nonblocking: bool) {
        self.is_nonblocking
            .store(nonblocking, core::sync::atomic::Ordering::Relaxed);
    }

    fn connect(&self, server_endpoint: Endpoint) -> Result<(), SystemError> {
        let endpoint = UnixEndpoint::try_from(server_endpoint)?;

        let timeout = self.send_timeout();
        let started = Instant::now();
        let mut retry = None;
        loop {
            let remote_addr = endpoint.connect_in(&self.netns, self.unix_socket_type())?;
            let backlog = match get_backlog(&remote_addr) {
                Ok(backlog) => backlog,
                Err(error) => {
                    // The listener can close after name resolution but before
                    // its backlog is found. Retry only if the name now denotes
                    // another socket instance; a stable miss is a real refusal.
                    let current = endpoint.connect_in(&self.netns, self.unix_socket_type())?;
                    if current == remote_addr {
                        return Err(error);
                    }
                    get_backlog(&current)?
                }
            };
            let result = self.try_connect(&backlog);
            // Release the previous wait's responsibility after the enqueue
            // attempt, before registering another wait. Its original backlog
            // may differ from the freshly resolved one after a rebind.
            drop(retry.take());
            match result {
                Err(SystemError::ECONNREFUSED) if backlog.is_closed() => continue,
                Err(SystemError::EAGAIN_OR_EWOULDBLOCK) => {
                    if self.is_nonblocking() {
                        return Err(SystemError::EAGAIN_OR_EWOULDBLOCK);
                    }
                    let remaining = timeout.map(|limit| {
                        let elapsed = Instant::now().saturating_sub(started);
                        Duration::from_micros(
                            limit.total_micros().saturating_sub(elapsed.total_micros()),
                        )
                    });
                    let result = backlog.wait_for_space(remaining);

                    // A wakeup can make the predicate true even if a signal is
                    // pending. Preserve Linux's signal priority before retrying.
                    if matches!(result, Err(SystemError::ERESTARTSYS))
                        || crate::arch::ipc::signal::Signal::signal_pending_state(
                            true,
                            false,
                            &ProcessManager::current_pcb(),
                        )
                    {
                        return Err(if timeout.is_some() {
                            SystemError::EINTR
                        } else {
                            SystemError::ERESTARTSYS
                        });
                    }

                    retry = Some(result?);
                }
                result => return result,
            }
        }
    }

    fn bind(&self, endpoint: Endpoint) -> Result<(), SystemError> {
        let addr = UnixEndpoint::try_from(endpoint)?;
        let socket_mode = self.inode_metadata.mode();
        let mut recovery = crate::mm::allocation::AllocationRecoveryState::new();
        loop {
            let candidate = addr.clone();
            let result = {
                let mut writer = self.inner.write();
                match writer.as_mut().expect("UnixStreamSocket inner is None") {
                    Inner::Init(init) => {
                        init.bind(candidate, &self.netns, self.unix_socket_type(), socket_mode)
                    }
                    Inner::Connected(connected) => {
                        connected.bind(candidate, &self.netns, self.unix_socket_type(), socket_mode)
                    }
                    Inner::Listener(_) => candidate.bind_unnamed().map_err(Into::into),
                }
            };
            match result {
                Ok(()) => return Ok(()),
                Err(error) => error.recover(&mut recovery)?,
            }
        }
    }

    fn listen(&self, backlog: usize) -> Result<(), SystemError> {
        const SOMAXCONN: usize = 4096;
        let backlog = backlog.min(SOMAXCONN);
        let peer_cred = SocketCred::peer();

        let mut writer = self.inner.write();

        // A concurrent close makes the socket terminal; report it instead of
        // panicking. Unreachable for fd-backed callers, which hold the file.
        let Some(taken) = writer.take() else {
            return Err(SystemError::EINVAL);
        };
        let (inner, err) = match taken {
            Inner::Init(init) => {
                let config = ListenerConfig {
                    backlog,
                    is_seqpacket: self.is_seqpacket,
                    listener: self.self_weak.clone(),
                    sndbuf_effective: self.sndbuf.load(Ordering::Relaxed),
                    rcvbuf_effective: self.rcvbuf.load(Ordering::Relaxed),
                    netns: self.netns.clone(),
                    peer_cred: peer_cred.clone(),
                };
                match init.listen(config) {
                    Ok(listener) => (Inner::Listener(listener), None),
                    Err((err, init)) => (Inner::Init(init), Some(err)),
                }
            }
            Inner::Listener(listener) => {
                listener.listen(backlog, peer_cred);
                (Inner::Listener(listener), None)
            }
            Inner::Connected(connected) => (Inner::Connected(connected), Some(SystemError::EINVAL)),
        };

        writer.replace(inner);
        drop(writer);

        if let Some(err) = err {
            return Err(err);
        }

        return Ok(());
    }

    fn accept(&self) -> Result<(Arc<dyn Socket>, Endpoint), SystemError> {
        // Sample the descriptor's non-blocking mode once and use that same
        // value for every attempt, like Linux `__sys_accept4_file()` does with
        // `sock->file->f_flags`; see `try_accept_once()`.
        let passcred = self.passcred.load(core::sync::atomic::Ordering::Relaxed);
        let nonblock = self.is_nonblocking();

        if nonblock {
            return self.try_accept_once(passcred, nonblock);
        }

        loop {
            match self.try_accept_once(passcred, nonblock) {
                Err(SystemError::EAGAIN_OR_EWOULDBLOCK) => {
                    wq_wait_event_interruptible!(self.wait_queue, self.is_acceptable(), {})?
                }
                result => break result,
            }
        }
    }

    fn set_option(&self, level: PSOL, optname: usize, optval: &[u8]) -> Result<(), SystemError> {
        if !matches!(level, PSOL::SOCKET) {
            return Err(SystemError::ENOPROTOOPT);
        }

        let opt = crate::net::socket::PSO::try_from(optname as u32)
            .map_err(|_| SystemError::ENOPROTOOPT)?;
        match opt {
            crate::net::socket::PSO::REUSEADDR | crate::net::socket::PSO::REUSEPORT => {
                self.reuse_options.set(opt, optval)
            }
            crate::net::socket::PSO::SNDBUF | crate::net::socket::PSO::SNDBUFFORCE => {
                let requested = Self::parse_i32_opt(optval)?;
                if requested < 0 {
                    return Err(SystemError::EINVAL);
                }

                let effective = Self::effective_sockbuf(requested as usize);
                let old_effective = self.sndbuf.load(Ordering::Relaxed);

                let new_cap = ring_cap_for_effective_sockbuf(effective);
                if let Some(inner) = self.inner.read().as_ref() {
                    match inner {
                        Inner::Connected(connected) => {
                            let cur = connected.send_capacity();
                            if new_cap > cur {
                                connected.resize_sendbuf(new_cap)?;
                            }
                        }
                        Inner::Listener(listener) => {
                            listener.set_sndbuf_effective(effective);
                        }
                        Inner::Init(_) => {}
                    }
                }
                self.sndbuf.store(effective, Ordering::SeqCst);
                if effective > old_effective {
                    self.wake_self_writable();
                }
                Ok(())
            }
            crate::net::socket::PSO::RCVBUF | crate::net::socket::PSO::RCVBUFFORCE => {
                let requested = Self::parse_i32_opt(optval)?;
                if requested < 0 {
                    return Err(SystemError::EINVAL);
                }

                let effective = Self::effective_sockbuf(requested as usize);
                let old_effective = self.rcvbuf.load(Ordering::Relaxed);

                let new_cap = ring_cap_for_effective_sockbuf(effective);
                if let Some(inner) = self.inner.read().as_ref() {
                    match inner {
                        Inner::Connected(connected) => {
                            let cur = connected.recv_capacity();
                            if new_cap > cur {
                                connected.resize_recvbuf(new_cap)?;
                            }
                        }
                        Inner::Listener(listener) => {
                            listener.set_rcvbuf_effective(effective);
                        }
                        Inner::Init(_) => {}
                    }
                }
                self.rcvbuf.store(effective, Ordering::SeqCst);
                if effective > old_effective {
                    self.wake_peer_writable();
                }
                Ok(())
            }
            crate::net::socket::PSO::LINGER => {
                let linger = Linger::from_optval(optval)?;
                *self.linger.lock() = linger;
                Ok(())
            }
            crate::net::socket::PSO::SNDTIMEO_OLD | crate::net::socket::PSO::SNDTIMEO_NEW => {
                let d = parse_timeval_opt(optval)?;
                let us = d.map(|v| v.total_micros()).unwrap_or(u64::MAX);
                self.send_timeout_us.store(us, Ordering::SeqCst);
                Ok(())
            }
            crate::net::socket::PSO::RCVTIMEO_OLD | crate::net::socket::PSO::RCVTIMEO_NEW => {
                let d = parse_timeval_opt(optval)?;
                let us = d.map(|v| v.total_micros()).unwrap_or(u64::MAX);
                self.recv_timeout_us.store(us, Ordering::SeqCst);
                Ok(())
            }
            crate::net::socket::PSO::RCVLOWAT => {
                let mut v = Self::parse_i32_opt(optval)?;
                if v < 0 {
                    v = i32::MAX;
                } else if v == 0 {
                    v = 1;
                }
                self.rcvlowat.store(v, Ordering::SeqCst);
                Ok(())
            }
            crate::net::socket::PSO::PASSCRED => {
                if optval.len() < 4 {
                    return Err(SystemError::EINVAL);
                }
                let mut v = [0u8; 4];
                v.copy_from_slice(&optval[..4]);
                let on = i32::from_ne_bytes(v) != 0;
                self.passcred
                    .store(on, core::sync::atomic::Ordering::Relaxed);
                Ok(())
            }
            _ => Err(SystemError::ENOPROTOOPT),
        }
    }

    fn wait_queue(&self) -> &WaitQueue {
        return &self.wait_queue;
    }

    fn local_endpoint(&self) -> Result<Endpoint, SystemError> {
        let addr: Endpoint = match self
            .inner
            .read()
            .as_ref()
            .expect("UnixStreamSocket inner is None")
        {
            Inner::Init(init) => init
                .endpoint()
                .unwrap_or(Endpoint::Unix(UnixEndpoint::Unnamed)),
            Inner::Connected(connected) => connected.endpoint(),
            Inner::Listener(listener) => listener.endpoint(),
        };

        Ok(addr)
    }

    fn remote_endpoint(&self) -> Result<Endpoint, SystemError> {
        let peer_addr = match self
            .inner
            .read()
            .as_ref()
            .expect("UnixStreamSocket inner is None")
        {
            Inner::Connected(connected) => connected.peer_endpoint(),
            _ => return Err(SystemError::ENOTCONN),
        };

        Ok(peer_addr.into())
    }

    fn recv(&self, buffer: &mut [u8], _flags: socket::PMSG) -> Result<usize, SystemError> {
        let nonblock = self.is_nonblocking() || _flags.contains(socket::PMSG::DONTWAIT);
        let mut timeout = SocketTimeout::new(self.recv_timeout());
        let waitall = !self.is_seqpacket
            && _flags.contains(socket::PMSG::WAITALL)
            && !_flags.contains(socket::PMSG::PEEK)
            && !_flags.contains(socket::PMSG::TRUNC);
        let mut total_read = 0usize;

        loop {
            // Like skb_recv_datagram, select the pending error before a record.
            self.admit_seqpacket_receive()?;

            let peek = _flags.contains(socket::PMSG::PEEK);
            let result = if self.is_seqpacket {
                match self.inner.read().as_ref().expect("inner is None") {
                    Inner::Connected(connected) => connected
                        .try_recv_seqpacket_meta(buffer, peek)
                        .map(|record| match record {
                            Some(meta) => {
                                StreamReadOutcome::Data(if _flags.contains(socket::PMSG::TRUNC) {
                                    meta.orig_len
                                } else {
                                    meta.copy_len
                                })
                            }
                            None => StreamReadOutcome::Eof,
                        }),
                    _ => Err(SystemError::ENOTCONN),
                }
            } else {
                match self.inner.read().as_ref().expect("inner is None") {
                    Inner::Connected(connected) => connected.try_recv_stream(
                        &self.pending_error,
                        &mut buffer[total_read..],
                        peek,
                    ),
                    _ => Err(SystemError::EINVAL),
                }
            };

            match result {
                Err(SystemError::EAGAIN_OR_EWOULDBLOCK) if !nonblock => {
                    if total_read > 0 && !waitall {
                        return Ok(total_read);
                    }
                    if let Err(error) = timeout.wait(&self.wait_queue, || self.can_recv()) {
                        return if total_read != 0 {
                            Ok(total_read)
                        } else {
                            Err(error)
                        };
                    }
                    continue;
                }
                Ok(StreamReadOutcome::Eof) => return Ok(total_read),
                Ok(StreamReadOutcome::Data(n)) => {
                    if !peek && (n != 0 || self.is_seqpacket) {
                        self.wake_peer_writable();
                    }
                    total_read += n;
                    if n == 0 {
                        return Ok(total_read);
                    }
                    if total_read == buffer.len() {
                        return Ok(total_read);
                    }
                    if !waitall {
                        return Ok(total_read);
                    }
                    continue;
                }
                Err(e) => {
                    if total_read > 0 {
                        return Ok(total_read);
                    }
                    return Err(e);
                }
            }
        }
    }

    fn recv_from(
        &self,
        buffer: &mut [u8],
        _flags: socket::PMSG,
        _address: Option<Endpoint>,
    ) -> Result<(usize, Endpoint), SystemError> {
        // 对于流式 Unix Socket，recv_from 与 recv 类似
        // 直接调用 try_recv 并返回对端地址
        let recv_len = self.recv(buffer, _flags)?;

        // 获取对端地址
        let peer_endpoint = match self
            .inner
            .read()
            .as_ref()
            .expect("UnixStreamSocket inner is None")
        {
            Inner::Connected(connected) => connected.peer_endpoint(),
            _ => return Err(SystemError::ENOTCONN),
        };

        Ok((recv_len, peer_endpoint.into()))

        // if flags.contains(PMSG::OOB) {
        //     return Err(SystemError::EOPNOTSUPP_OR_ENOTSUP);
        // }
        // if !flags.contains(PMSG::DONTWAIT) {
        //     loop {
        //         log::debug!("socket try recv from");

        //         wq_wait_event_interruptible!(
        //             self.wait_queue,
        //             self.can_recv()? || self.is_peer_shutdown()?,
        //             {}
        //         )?;
        //         // connect锁和flag判断顺序不正确，应该先判断在
        //         log::debug!("try recv");

        //         match &*self.inner.write() {
        //             Inner::Connected(connected) => match connected.try_recv(buffer) {
        //                 Ok(usize) => {
        //                     log::debug!("recvs from successfully");
        //                     return Ok((usize, connected.peer_endpoint().unwrap().clone()));
        //                 }
        //                 Err(_) => continue,
        //             },
        //             _ => {
        //                 log::error!("the socket is not connected");
        //                 return Err(SystemError::ENOTCONN);
        //             }
        //         }
        //     }
        // } else {
        //     unimplemented!("unimplemented non_block")
        // }
    }

    fn read_to_user_buffer(
        &self,
        user_buffer: &mut crate::syscall::user_buffer::UserBuffer<'_>,
    ) -> Result<usize, SystemError> {
        if user_buffer.is_empty() {
            return Ok(0);
        }

        self.recv_user(user_buffer, socket::PMSG::empty())
    }

    fn recv_from_user_buffer(
        &self,
        buffer: &mut crate::syscall::user_buffer::UserBuffer<'_>,
        flags: socket::PMSG,
    ) -> Result<(usize, Endpoint), SystemError> {
        // Zero-length receives still select a record and handle SCM_RIGHTS
        // and pending reset ordering. No user memory is touched.
        if buffer.is_empty() {
            return self.recv_from(&mut [], flags, None);
        }
        let n = self.recv_user(buffer, flags)?;
        Ok((n, self.remote_endpoint()?))
    }

    fn recv_msg(
        &self,
        _msg: &mut MsgHdr,
        _flags: socket::PMSG,
        iovs: &crate::syscall::iov::IoVecs,
        deadline: Option<crate::time::Instant>,
    ) -> Result<usize, SystemError> {
        let msg = _msg;

        let control_ptr = msg.msg_control;
        let control_len = msg.msg_controllen;

        // Scatter destination is described by msg_iov/msg_iovlen in user memory.
        let total = iovs.total_len();

        // Read payload first.
        let nonblock = self.is_nonblocking() || _flags.contains(socket::PMSG::DONTWAIT);
        let mut timeout = SocketTimeout::for_receive(self.recv_timeout(), deadline);
        let peek = _flags.contains(socket::PMSG::PEEK);
        let want_creds = self.passcred.load(core::sync::atomic::Ordering::Relaxed);

        let (payload_copy_len, truncated, ret_len, scm_cred, scm_rights) = if self.is_seqpacket {
            let mut buf = RecvBuffer::default();
            loop {
                self.admit_seqpacket_receive()?;
                let result = {
                    let inner = self.inner.read();
                    match inner.as_ref().expect("UnixStreamSocket inner is None") {
                        Inner::Connected(connected) => {
                            connected.try_recv_seqpacket_recvmsg(&mut buf, total, peek)
                        }
                        _ => Err(SystemError::ENOTCONN),
                    }
                };
                match result {
                    Ok(ReceiveAttempt::Ready(Some(meta))) => {
                        if !peek {
                            self.wake_peer_writable();
                        }
                        let copy_len = meta.copy_len;
                        let orig_len = meta.orig_len;
                        let truncated = meta.truncated;
                        if copy_len != 0 {
                            iovs.scatter_exact(buf.bytes(copy_len))?;
                        }
                        let ret_len = if _flags.contains(socket::PMSG::TRUNC) {
                            orig_len
                        } else {
                            copy_len
                        };
                        break (
                            copy_len,
                            truncated,
                            ret_len,
                            meta.scm_cred.filter(|_| want_creds).map(|c| c.visible()),
                            meta.scm_rights,
                        );
                    }
                    Ok(ReceiveAttempt::Ready(None)) => {
                        msg.msg_flags = 0;
                        msg.msg_controllen = 0;
                        return Ok(0);
                    }
                    Ok(ReceiveAttempt::NeedBuffer(required)) => buf.prepare(required)?,
                    Err(SystemError::EAGAIN_OR_EWOULDBLOCK) if !nonblock => {
                        timeout.wait(&self.wait_queue, || self.can_recv())?;
                    }
                    Err(e) => return Err(e),
                }
            }
        } else {
            let mut user_buffer =
                crate::syscall::user_buffer::UserBuffer::new_vectored(iovs, total);
            loop {
                let result = {
                    let inner = self.inner.read();
                    match inner.as_ref().expect("UnixStreamSocket inner is None") {
                        Inner::Connected(connected) => connected.try_recv_stream_recvmsg_meta(
                            &self.pending_error,
                            &mut user_buffer,
                            peek,
                            want_creds,
                        ),
                        _ => Err(SystemError::EINVAL),
                    }
                };
                match result {
                    Ok(StreamReadOutcome::Data(meta)) => {
                        let n = meta.copy_len;
                        break (
                            n,
                            false,
                            n,
                            meta.scm_cred.map(|c| c.visible()),
                            meta.scm_rights,
                        );
                    }
                    Ok(StreamReadOutcome::Eof) => {
                        // scm_recv_unix emits zeroed SCM_CREDENTIALS on EOF
                        // when SO_PASSCRED is enabled.
                        let cred = want_creds.then_some(UCred {
                            pid: 0,
                            uid: 0,
                            gid: 0,
                        });
                        break (0, false, 0, cred, alloc::vec::Vec::new());
                    }
                    Err(SystemError::EAGAIN_OR_EWOULDBLOCK) if !nonblock => {
                        timeout.wait(&self.wait_queue, || self.can_recv())?;
                    }
                    Err(e) => return Err(e),
                }
            }
        };

        if !self.is_seqpacket && payload_copy_len != 0 && !peek {
            self.wake_peer_writable();
        }

        // Default: no flags.
        msg.msg_flags = 0;
        if truncated {
            msg.msg_flags |= socket::PMSG::TRUNC.bits() as i32;
        }
        // Default: no control returned.
        msg.msg_controllen = 0;

        let has_rights = !scm_rights.is_empty();
        if !want_creds && !has_rights {
            // No ancillary to return.
            return Ok(ret_len);
        }

        // If userspace didn't provide a control buffer, just report truncation.
        if control_ptr == 0 || control_len == 0 {
            msg.msg_flags |= MSG_CTRUNC;
            msg.msg_controllen = 0;
            return Ok(ret_len);
        }

        let hdr_len = core::mem::size_of::<Cmsghdr>();
        let mut write_off = 0usize;

        // 1) SCM_CREDENTIALS (if enabled)
        if want_creds {
            let remaining = control_len.saturating_sub(write_off);
            let data_avail = remaining.saturating_sub(cmsg_align(hdr_len));
            let full_data_len = core::mem::size_of::<UCred>();
            let cred_copy_len = core::cmp::min(data_avail, full_data_len);

            let cred_to_send = scm_cred.unwrap_or_else(nobody_ucred);
            let cred_bytes: &[u8] = unsafe {
                core::slice::from_raw_parts(
                    (&cred_to_send as *const UCred) as *const u8,
                    full_data_len,
                )
            };
            let mut buf = CmsgBuffer {
                ptr: control_ptr,
                len: control_len,
                write_off: &mut write_off,
            };
            let _ = buf.put(
                &mut msg.msg_flags,
                SOL_SOCKET,
                SCM_CREDENTIALS,
                full_data_len,
                &cred_bytes[..cred_copy_len],
            );
        }

        // 2) SCM_RIGHTS
        if has_rights {
            let mut buf = CmsgBuffer {
                ptr: control_ptr,
                len: control_len,
                write_off: &mut write_off,
            };
            buf.put_rights(
                &mut msg.msg_flags,
                &scm_rights,
                _flags.contains(socket::PMSG::CMSG_CLOEXEC),
            );
        }

        msg.msg_controllen = write_off;
        Ok(ret_len)
    }

    fn send(&self, buffer: &[u8], _flags: socket::PMSG) -> Result<usize, SystemError> {
        let peer_passcred = self
            .peer
            .lock()
            .as_ref()
            .and_then(|w| w.upgrade())
            .map(|p| p.passcred.load(core::sync::atomic::Ordering::Relaxed))
            .unwrap_or(false);
        let auto_attach =
            self.passcred.load(core::sync::atomic::Ordering::Relaxed) || peer_passcred;
        let cred = auto_attach.then(SocketCred::sender);
        let result = self.send_with_timeout(buffer, _flags, cred, &[]);

        // If send succeeded, notify peer's fasync_items for SIGIO
        if result
            .as_ref()
            .is_ok_and(|(_, _, written_len)| *written_len > 0)
        {
            // Wake EPOLLIN waiters on the peer. This is required for EPOLLET semantics
            // in gVisor tests (a second write should re-trigger EPOLLIN even if the
            // socket remains readable).
            self.wake_peer_readable();
        }

        result.map(|(n, _, _)| n)
    }

    fn send_msg(
        &self,
        msg: crate::net::socket::SendMessage<'_>,
        _flags: socket::PMSG,
    ) -> Result<usize, SystemError> {
        if !self.is_seqpacket && msg.destination.is_some() {
            return Err(SystemError::EISCONN);
        }
        if self.is_seqpacket {
            self.prepare_user_send(msg.iovs.total_len(), msg.destination.as_ref())?;
        }

        // Parse SCM_RIGHTS / SCM_CREDENTIALS from msg_control (if present).
        let mut rights_files: alloc::vec::Vec<
            alloc::sync::Arc<crate::filesystem::vfs::file::File>,
        > = alloc::vec::Vec::new();
        let mut force_creds = false;

        if msg.msg_control != 0 && msg.msg_controllen != 0 {
            if msg.msg_controllen < core::mem::size_of::<Cmsghdr>() {
                return Err(SystemError::EINVAL);
            }

            let reader =
                UserBufferReader::new(msg.msg_control as *const u8, msg.msg_controllen, true)?;
            let mut off = 0usize;
            while off + core::mem::size_of::<Cmsghdr>() <= msg.msg_controllen {
                let hdr = reader.read_one_from_user::<Cmsghdr>(off)?;
                if hdr.cmsg_len < core::mem::size_of::<Cmsghdr>() {
                    return Err(SystemError::EINVAL);
                }
                if off + hdr.cmsg_len > msg.msg_controllen {
                    return Err(SystemError::EINVAL);
                }

                if hdr.cmsg_level == SOL_SOCKET && hdr.cmsg_type == SCM_RIGHTS {
                    let data_off = off + core::mem::size_of::<Cmsghdr>();
                    let data_len = hdr.cmsg_len - core::mem::size_of::<Cmsghdr>();
                    if !data_len.is_multiple_of(core::mem::size_of::<i32>()) {
                        return Err(SystemError::EINVAL);
                    }

                    let fd_count = data_len / core::mem::size_of::<i32>();
                    if fd_count != 0 {
                        let mut fds: alloc::vec::Vec<i32> = alloc::vec![0; fd_count];
                        reader.copy_from_user::<i32>(&mut fds, data_off)?;

                        let fd_table_binding = ProcessManager::current_pcb().fd_table();
                        let fd_table = fd_table_binding.read();
                        for fd in fds {
                            let file = fd_table.get_file_by_fd(fd).ok_or(SystemError::EBADF)?;
                            rights_files.push(file);
                        }
                    }
                }

                if hdr.cmsg_level == SOL_SOCKET && hdr.cmsg_type == SCM_CREDENTIALS {
                    let want = core::mem::size_of::<Cmsghdr>() + core::mem::size_of::<UCred>();
                    if hdr.cmsg_len != want {
                        return Err(SystemError::EINVAL);
                    }
                    force_creds = true;
                }

                off += cmsg_align(hdr.cmsg_len);
            }
        }

        let buf = if self.is_seqpacket {
            msg.gather_record()?
        } else {
            self.prepare_user_send(msg.iovs.total_len(), None)?;
            msg.iovs.gather()?
        };
        let peer_passcred = self
            .peer
            .lock()
            .as_ref()
            .and_then(|w| w.upgrade())
            .map(|p| p.passcred.load(core::sync::atomic::Ordering::Relaxed))
            .unwrap_or(false);
        let auto_attach =
            self.passcred.load(core::sync::atomic::Ordering::Relaxed) || peer_passcred;
        let cred = (force_creds || auto_attach).then(SocketCred::sender);

        // Stream chunks and seqpacket records publish bytes and SCM together.
        let (sent, _, written_len) = self.send_with_timeout(&buf, _flags, cred, &rights_files)?;

        if written_len > 0 {
            self.wake_peer_readable();
        }

        Ok(sent)
    }

    fn send_to(
        &self,
        buffer: &[u8],
        flags: socket::PMSG,
        _address: Endpoint,
    ) -> Result<usize, SystemError> {
        // Linux AF_UNIX semantics (as exercised by gVisor):
        // - SOCK_STREAM: sendto() with a destination address on a connected socket -> EISCONN.
        //               sendto() on an unconnected socket -> EOPNOTSUPP (address is ignored).
        // - SOCK_SEQPACKET: sendto() ignores the destination address entirely.
        //                  Connected -> behaves like send(2).
        //                  Unconnected -> ENOTCONN.
        let connected = matches!(
            self.inner
                .read()
                .as_ref()
                .expect("UnixStreamSocket inner is None"),
            Inner::Connected(_)
        );

        if !connected {
            return Err(if self.is_seqpacket {
                SystemError::ENOTCONN
            } else {
                SystemError::EOPNOTSUPP_OR_ENOTSUP
            });
        }

        if self.is_seqpacket {
            // Ignore destination address.
            return self.send(buffer, flags);
        }

        // Connected stream socket with a destination address.
        let _ = _address;
        Err(SystemError::EISCONN)
    }

    fn prepare_user_send(&self, len: usize, address: Option<&Endpoint>) -> Result<(), SystemError> {
        if self.is_seqpacket {
            if let Some(error) = self.take_hard_error() {
                return Err(error);
            }
            if len.saturating_add(core::mem::size_of::<u32>()) > self.sndbuf.load(Ordering::Relaxed)
            {
                return Err(SystemError::EMSGSIZE);
            }
        } else if len != 0 && address.is_none() && self.pending_error.is_pending() {
            return self.map_inner(Err(SystemError::ENOTCONN), |inner| match inner {
                Inner::Connected(connected) => {
                    connected.check_stream_send_error(&self.pending_error)
                }
                _ => Err(SystemError::ENOTCONN),
            });
        }
        Ok(())
    }

    fn send_user_buffer(
        &self,
        reader: &crate::syscall::user_access::UserBufferReader<'_>,
        len: usize,
        flags: socket::PMSG,
        address: Option<Endpoint>,
    ) -> Result<usize, SystemError> {
        self.prepare_user_send(len, address.as_ref())?;

        if self.is_seqpacket {
            let data = crate::net::socket::base::copy_user_buffer_to_vec(reader, len)?;
            return if let Some(endpoint) = address {
                self.send_to(&data, flags, endpoint)
            } else {
                self.send(&data, flags)
            };
        }

        const STREAM_SEND_CHUNK: usize = crate::arch::MMArch::PAGE_SIZE;
        // Like unix_stream_sendmsg, publish only complete copy units bounded
        // by half SO_SNDBUF minus its overhead. Retain our bounded scratch cap;
        // it does not reproduce Linux's allocator-specific large skb layout.
        let copy_chunk = STREAM_SEND_CHUNK.min(
            self.send_buffer_size()
                .saturating_div(2)
                .saturating_sub(64)
                .max(1),
        );
        crate::net::socket::base::send_user_buffer_via_kernel_buf(
            self, reader, len, flags, address, copy_chunk,
        )
    }

    fn send_buffer_size(&self) -> usize {
        self.sndbuf.load(Ordering::Relaxed)
    }

    fn recv_buffer_size(&self) -> usize {
        self.rcvbuf.load(Ordering::Relaxed)
    }

    fn epoll_items(&self) -> &EPollItems {
        &self.epitems
    }

    fn fasync_items(&self) -> &FAsyncItems {
        &self.fasync_items
    }

    fn option(&self, level: PSOL, name: usize, value: &mut [u8]) -> Result<usize, SystemError> {
        if !matches!(level, PSOL::SOCKET) {
            return Err(SystemError::ENOPROTOOPT);
        }

        let opt =
            crate::net::socket::PSO::try_from(name as u32).map_err(|_| SystemError::ENOPROTOOPT)?;
        match opt {
            crate::net::socket::PSO::ERROR => {
                let error = self.take_hard_error().map_or(0, |e| -e.to_posix_errno());
                Ok(write_i32_getsockopt(value, error))
            }

            crate::net::socket::PSO::REUSEADDR | crate::net::socket::PSO::REUSEPORT => {
                self.reuse_options.get(opt, value)
            }
            crate::net::socket::PSO::TYPE => {
                let v = if self.is_seqpacket {
                    PSOCK::SeqPacket as i32
                } else {
                    PSOCK::Stream as i32
                };
                Ok(write_i32_getsockopt(value, v))
            }
            crate::net::socket::PSO::PEERCRED => {
                let peer_cred = match self.inner.read().as_ref() {
                    Some(Inner::Connected(_)) => self.peer_cred.lock().clone(),
                    Some(Inner::Listener(listener)) => Some(listener.peer_cred()),
                    _ => None,
                };
                Ok(write_peercred_option(value, peer_cred.as_ref()))
            }
            crate::net::socket::PSO::DOMAIN => {
                let v = AddressFamily::Unix as i32;
                Ok(write_i32_getsockopt(value, v))
            }
            crate::net::socket::PSO::PROTOCOL => {
                let v: i32 = 0;
                Ok(write_i32_getsockopt(value, v))
            }
            crate::net::socket::PSO::SNDBUF => {
                let v = self.send_buffer_size() as u32;
                Ok(write_u32_getsockopt(value, v))
            }
            crate::net::socket::PSO::RCVBUF => {
                let v = self.recv_buffer_size() as u32;
                Ok(write_u32_getsockopt(value, v))
            }
            crate::net::socket::PSO::SNDTIMEO_OLD | crate::net::socket::PSO::SNDTIMEO_NEW => {
                let us = self.send_timeout_us.load(Ordering::Relaxed);
                let us = if us == u64::MAX { 0 } else { us };
                Ok(write_timeval_opt(value, us))
            }
            crate::net::socket::PSO::RCVTIMEO_OLD | crate::net::socket::PSO::RCVTIMEO_NEW => {
                let us = self.recv_timeout_us.load(Ordering::Relaxed);
                let us = if us == u64::MAX { 0 } else { us };
                Ok(write_timeval_opt(value, us))
            }
            crate::net::socket::PSO::RCVLOWAT => {
                let v = self.rcvlowat.load(Ordering::Relaxed);
                Ok(write_i32_getsockopt(value, v))
            }
            crate::net::socket::PSO::PASSCRED => {
                let v: i32 = if self.passcred.load(Ordering::Relaxed) {
                    1
                } else {
                    0
                };
                Ok(write_i32_getsockopt(value, v))
            }
            crate::net::socket::PSO::LINGER => {
                let linger = *self.linger.lock();
                Ok(linger.write_to(value))
            }
            crate::net::socket::PSO::ACCEPTCONN => {
                let is_listening = matches!(
                    self.inner
                        .read()
                        .as_ref()
                        .expect("UnixStreamSocket inner is None"),
                    Inner::Listener(_)
                );
                let v: i32 = if is_listening { 1 } else { 0 };
                Ok(write_i32_getsockopt(value, v))
            }
            _ => Err(SystemError::ENOPROTOOPT),
        }
    }

    fn do_close(&self) -> Result<(), SystemError> {
        // Close semantics for unix stream/seqpacket sockets:
        // - Mark both directions shutdown so peer sees EOF on read and EPIPE on write.
        // - Drop Listener to unregister backlog.
        let Some(inner) = self.inner.write().take() else {
            // Already closed.
            return Ok(());
        };

        match inner {
            Inner::Connected(connected) => {
                // Closing with unread records can reset the peer. The close
                // predicate also handles Linux's empty-head record exception.
                // Both socketpair and backlog connections publish peer links
                // before use. Publish a reset before making EOF visible.
                let peer = self.peer.lock().as_ref().and_then(Weak::upgrade);
                if let Some(peer) = &peer {
                    if connected.has_unread_for_reset(self.is_seqpacket) {
                        peer.set_hard_error(SystemError::ECONNRESET);
                    }
                }

                // Inform peer that we will no longer receive or send.
                connected.shutdown_recv();
                connected.shutdown_send();

                // Wake local waiters.
                self.wait_queue
                    .wakeup(Some(crate::process::ProcessState::Blocked(true)));

                // Wake peer waiters/epoll so blocking read/write can observe shutdown.
                if let Some(peer) = peer {
                    peer.wait_queue
                        .wakeup(Some(crate::process::ProcessState::Blocked(true)));
                    let _ = EventPoll::wakeup_epoll(
                        peer.epoll_items().as_ref(),
                        EPollEventType::EPOLLIN
                            | EPollEventType::EPOLLRDNORM
                            | EPollEventType::EPOLLERR
                            | EPollEventType::EPOLLHUP
                            | EPollEventType::EPOLLOUT
                            | EPollEventType::EPOLLWRNORM
                            | EPollEventType::EPOLLWRBAND,
                    );
                    peer.fasync_items.send_sigio(FASYNC_POLL_HUP);
                }
            }
            Inner::Listener(_listener) => {
                // Drop unregisters the backlog.
            }
            Inner::Init(_init) => {
                // Nothing special.
            }
        }

        Ok(())
    }

    fn shutdown(&self, how: common::ShutdownBit) -> Result<(), SystemError> {
        let inner_guard = self.inner.read();
        let Some(inner) = inner_guard.as_ref() else {
            // Unreachable for fd-backed callers: they hold the file description
            // for the whole syscall, so a concurrent `close()` cannot take the
            // inner state away. `EINVAL` is the defensive answer every
            // stale-handle path here gives; it is not a Linux-defined outcome.
            return Err(SystemError::EINVAL);
        };

        match inner {
            Inner::Listener(listener) => {
                // Linux `unix_shutdown()` (`net/unix/af_unix.c`) does not
                // look at the connection state: it latches `sk_shutdown` and wakes
                // the socket's own `sk_sleep`. That is precisely what makes
                // `shutdown(listener, SHUT_RD)` the legal release for a blocked
                // `accept()`; `close()` deliberately does not (see `do_close()` and
                // `unix_release_sock()`), matching Linux.
                listener.set_shutdown(how);
                drop(inner_guard);

                self.wake_shutdown_waiters();
                Ok(())
            }
            Inner::Init(init) => {
                // Same rule as for a listener: `unix_shutdown()` latches
                // `sk_shutdown` and returns 0 for a socket that is not connected
                // yet, so a descriptor that never reached `connect(2)`/
                // `listen(2)` must answer `0` too.
                //
                // The latch is not decoration: `listen()` and `into_connected()`
                // hand the bits over to the form the socket turns into, so a
                // `SHUT_RD` latched here still refuses connectors with
                // `ECONNREFUSED`, still fails `accept(2)` with `EINVAL`, and a
                // latched direction still becomes EOF/EPIPE on the connection
                // that is established later.
                init.set_shutdown_bits(how);
                drop(inner_guard);

                self.wake_shutdown_waiters();
                Ok(())
            }
            Inner::Connected(connected) => {
                // For a connected unix socket, shutdown updates per-direction state:
                // - SHUT_RD: mark incoming direction as recv-shutdown (peer writes -> EPIPE)
                // - SHUT_WR: mark outgoing direction as send-shutdown (our writes -> EPIPE, peer reads -> EOF when drained)
                connected.apply_shutdown(how);

                // Do not retain our inner lock while waking the peer. The peer can be
                // shutting down the opposite endpoint concurrently and epoll wakeup
                // may query its socket state.
                drop(inner_guard);

                // Local waiters may also need to observe a newly disabled direction.
                self.wake_shutdown_waiters();

                // The shutdown bits live in the rings shared with the peer, but a
                // blocked peer sleeps on its own socket wait queue. Waking only this
                // endpoint leaves a peer read/write asleep after the condition has
                // become final (notably SOCK_SEQPACKET read after SHUT_WR).
                let peer = self.peer.lock().as_ref().and_then(Weak::upgrade);
                if let Some(peer) = peer {
                    peer.wake_shutdown_waiters();
                    if how.is_both_shutdown() {
                        peer.fasync_items.send_sigio(FASYNC_POLL_HUP);
                    } else if how.is_send_shutdown() {
                        peer.fasync_items.send_sigio(FASYNC_POLL_IN);
                    }
                }

                Ok(())
            }
        }
    }

    fn check_io_event(&self) -> crate::filesystem::epoll::EPollEventType {
        let mut events = self
            .inner
            .read()
            .as_ref()
            .map(|inner| {
                inner.check_io_events(self.sndbuf.load(Ordering::Relaxed), self.is_seqpacket)
            })
            // Concurrent close has already made the socket terminal and
            // emitted its wakeups. Event queries racing with it must observe
            // HUP rather than panic on the consumed Inner value.
            .unwrap_or(EPollEventType::EPOLLHUP);
        if self.pending_error.is_pending() {
            events |= EPollEventType::EPOLLERR;
        }
        events
    }

    fn socket_inode_id(&self) -> InodeId {
        self.inode_id
    }

    fn inode_metadata(&self) -> &SocketInodeMetadata {
        &self.inode_metadata
    }
}
