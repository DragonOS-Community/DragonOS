use crate::net::socket::timeout::SocketTimeout;
use crate::{
    filesystem::epoll::{event_poll::EventPoll, EPollEventType},
    filesystem::vfs::{
        fasync::{FAsyncItems, FASYNC_POLL_IN},
        vcore::generate_inode_id,
        InodeId, InodeMode,
    },
    libs::mutex::Mutex,
    libs::rwsem::RwSem,
    libs::wait_queue::WaitQueue,
    net::{
        posix::MsgHdr,
        socket::{
            self,
            common::{
                parse_timeval_opt, write_i32_getsockopt, write_timeval_opt, write_u32_getsockopt,
                EPollItems,
            },
            endpoint::Endpoint,
            recv_buffer::RecvBuffer,
            unix::{UnixBinding, UnixEndpoint, UnixEndpointBound, UnixSocketType},
            AddressFamily, Socket, SocketInodeMetadata, PMSG, PSOCK, PSOL,
        },
    },
};
use alloc::{
    collections::VecDeque,
    sync::{Arc, Weak},
    vec::Vec,
};
use core::sync::atomic::{AtomicBool, AtomicI32, AtomicU64, AtomicUsize, Ordering};
use hashbrown::HashMap;
use system_error::SystemError;

use crate::time::Duration;

use crate::process::namespace::net_namespace::NetNamespace;
use crate::{
    filesystem::vfs::file::File,
    net::socket::unix::{nobody_ucred, write_peercred_option, SocketCred, UCred},
    process::ProcessManager,
    syscall::user_access::UserBufferReader,
};

// Use common ancillary message types from parent module
use super::{cmsg_align, CmsgBuffer, Cmsghdr, MSG_CTRUNC, SCM_CREDENTIALS, SCM_RIGHTS, SOL_SOCKET};

/// Unix 域数据报消息
#[derive(Debug, Clone)]
struct DatagramMessage {
    /// 消息数据
    data: Vec<u8>,
    /// SCM_RIGHTS file list associated with this datagram.
    rights: Vec<Arc<File>>,

    /// SCM_CREDENTIALS associated with this datagram.
    ///
    /// Present when explicitly provided via sendmsg SCM_CREDENTIALS or when
    /// credentials were auto-attached at send time due to SO_PASSCRED.
    creds: Option<SocketCred>,
    /// 发送方地址
    sender_addr: Option<UnixEndpointBound>,
    /// 发送端 SO_SNDBUF 记账的长度
    sender_accounted_len: usize,
}

/// Identity and lengths of the single record selected by recvmsg.
struct DatagramRecvMeta {
    copy_len: usize,
    orig_len: usize,
    sender_addr: Option<UnixEndpointBound>,
    rights: Vec<Arc<File>>,
    creds: Option<SocketCred>,
}

impl DatagramMessage {
    fn new(
        data: Vec<u8>,
        sender_addr: Option<UnixEndpointBound>,
        rights: Vec<Arc<File>>,
        creds: Option<SocketCred>,
    ) -> Self {
        let sender_accounted_len = data.len();
        Self {
            data,
            rights,
            creds,
            sender_addr,
            sender_accounted_len,
        }
    }
}

/// Unix 域数据报 Socket 的内部状态
#[derive(Debug)]
struct Inner {
    /// 本地绑定地址
    local_addr: Option<UnixBinding>,
    /// 连接的对端地址（用于 connect 后的 send）
    peer_addr: Option<UnixEndpointBound>,
    peer_cred: Option<SocketCred>,
    closed: bool,
    /// 接收队列 - 保存接收到的数据报
    recv_queue: VecDeque<DatagramMessage>,
    /// 接收队列的最大容量（消息数量）
    recv_queue_capacity: usize,
}

impl Inner {
    const DEFAULT_RECV_QUEUE_CAPACITY: usize = 4096;

    fn new() -> Self {
        Self {
            local_addr: None,
            peer_addr: None,
            peer_cred: None,
            closed: false,
            recv_queue: VecDeque::new(),
            recv_queue_capacity: Self::DEFAULT_RECV_QUEUE_CAPACITY,
        }
    }

    fn bind(
        &mut self,
        endpoint: UnixEndpoint,
        netns: &Arc<NetNamespace>,
        socket_mode: InodeMode,
    ) -> Result<(), crate::mm::allocation::MemoryAllocationError> {
        if self.local_addr.is_some() {
            return endpoint.bind_unnamed().map_err(Into::into);
        }
        let bound_addr = endpoint.bind_in(netns, UnixSocketType::Datagram, socket_mode)?;
        self.local_addr = Some(bound_addr);
        Ok(())
    }

    fn local_endpoint(&self) -> Option<UnixEndpointBound> {
        self.local_addr.as_ref().map(UnixBinding::address)
    }

    fn peer_endpoint(&self) -> Option<UnixEndpointBound> {
        self.peer_addr.clone()
    }

    fn push_message(&mut self, msg: DatagramMessage) -> Result<(), SystemError> {
        if self.closed {
            return Err(SystemError::ECONNREFUSED);
        }
        if self.recv_queue.len() >= self.recv_queue_capacity {
            return Err(SystemError::ENOBUFS);
        }
        self.recv_queue.push_back(msg);
        Ok(())
    }

    fn pop_message(&mut self) -> Option<DatagramMessage> {
        self.recv_queue.pop_front()
    }

    fn has_message(&self) -> bool {
        !self.recv_queue.is_empty()
    }
}

/// Unix 域数据报 Socket 的绑定表
/// 用于根据地址查找对应的 socket
struct BindTable {
    sockets: RwSem<HashMap<UnixEndpointBound, Weak<UnixDatagramSocket>>>,
}

impl BindTable {
    fn new() -> Self {
        Self {
            sockets: RwSem::new(HashMap::new()),
        }
    }

    fn register(
        &self,
        addr: &UnixEndpointBound,
        socket: &Arc<UnixDatagramSocket>,
    ) -> Result<(), SystemError> {
        let mut sockets = self.sockets.write();
        if sockets.get(addr).and_then(Weak::upgrade).is_some() {
            return Err(SystemError::EADDRINUSE);
        }
        sockets.insert(addr.clone(), Arc::downgrade(socket));
        Ok(())
    }

    fn unregister(&self, addr: &UnixEndpointBound, socket: &UnixDatagramSocket) {
        let mut sockets = self.sockets.write();
        if sockets
            .get(addr)
            .is_some_and(|entry| core::ptr::eq(entry.as_ptr(), socket))
        {
            sockets.remove(addr);
        }
    }

    fn lookup(&self, addr: &UnixEndpointBound) -> Option<Arc<UnixDatagramSocket>> {
        self.sockets.read().get(addr).and_then(Weak::upgrade)
    }
}

lazy_static! {
    static ref BIND_TABLE: BindTable = BindTable::new();
}

/// Unix 域数据报 Socket
///
/// 实现无连接的、可靠的、保持消息边界的数据报传输。
/// 与 UDP 不同，Unix 域数据报在本地是可靠的（不会丢包）。
#[derive(Debug)]
#[cast_to([sync] Socket)]
pub struct UnixDatagramSocket {
    inner: Mutex<Inner>,
    pending_error: crate::net::socket::common::PendingError,
    epitems: EPollItems,
    fasync_items: FAsyncItems,
    wait_queue: Arc<WaitQueue>,
    inode_id: InodeId,
    inode_metadata: SocketInodeMetadata,
    open_files: AtomicUsize,
    fsnotify_watches: AtomicUsize,
    netns: Arc<NetNamespace>,
    is_nonblocking: AtomicBool,
    sndbuf: AtomicUsize,
    snd_used: AtomicUsize,
    rcvbuf: AtomicUsize,
    rcvlowat: AtomicI32,
    send_timeout_us: AtomicU64,
    recv_timeout_us: AtomicU64,
    self_weak: Weak<UnixDatagramSocket>,

    passcred: AtomicBool,
    reuse_options: super::UnixReuseOptions,

    is_read_shutdown: AtomicBool,
    is_write_shutdown: AtomicBool,
}

impl UnixDatagramSocket {
    fn forget_dead_peer(&self, expected: &UnixEndpointBound) {
        let mut inner = self.inner.lock();
        if inner.peer_addr.as_ref() == Some(expected) {
            inner.peer_addr = None;
        }
    }

    /// 默认的缓冲区大小
    pub const DEFAULT_BUF_SIZE: usize = 64 * 1024;
    pub const MIN_SOCKET_BUF_SIZE: usize = 1024;
    /// 单个消息的最大大小
    // Linux unix-dgram does not impose a tiny 64KiB limit; large datagrams are allowed
    // and failures are generally reported as ENOBUFS when memory/socket buffers are insufficient.
    // gVisor tests require at least 4MiB.
    pub const MAX_MSG_SIZE: usize = 16 * 1024 * 1024;

    pub fn new(is_nonblocking: bool) -> Arc<Self> {
        let netns = ProcessManager::current_netns();
        let inode_id = generate_inode_id();
        Arc::new_cyclic(|weak| Self {
            inner: Mutex::new(Inner::new()),
            pending_error: Default::default(),
            epitems: EPollItems::default(),
            fasync_items: FAsyncItems::default(),
            wait_queue: Arc::new(WaitQueue::default()),
            inode_id,
            inode_metadata: SocketInodeMetadata::new(inode_id),
            open_files: AtomicUsize::new(0),
            fsnotify_watches: AtomicUsize::new(0),
            netns: netns.clone(),
            is_nonblocking: AtomicBool::new(is_nonblocking),
            sndbuf: AtomicUsize::new(Self::DEFAULT_BUF_SIZE),
            snd_used: AtomicUsize::new(0),
            rcvbuf: AtomicUsize::new(Self::DEFAULT_BUF_SIZE),
            rcvlowat: AtomicI32::new(1),
            send_timeout_us: AtomicU64::new(u64::MAX),
            recv_timeout_us: AtomicU64::new(u64::MAX),
            self_weak: weak.clone(),

            passcred: AtomicBool::new(false),
            reuse_options: super::UnixReuseOptions::default(),

            is_read_shutdown: AtomicBool::new(false),
            is_write_shutdown: AtomicBool::new(false),
        })
    }

    /// 创建一对已连接的 Unix 数据报 socket
    pub fn new_pair(is_nonblocking: bool) -> Result<(Arc<Self>, Arc<Self>), SystemError> {
        let socket_a = Self::new(is_nonblocking);
        let socket_b = Self::new(is_nonblocking);
        let peer_cred = SocketCred::peer();

        let netns = socket_a.netns.clone();

        // 为每个 socket 分配一个临时的抽象地址
        let addr_a = UnixBinding::abstract_name(
            netns
                .unix_abstract_table()
                .alloc_ephemeral_abstract_name(UnixSocketType::Datagram)?,
        );
        let addr_b = UnixBinding::abstract_name(
            netns
                .unix_abstract_table()
                .alloc_ephemeral_abstract_name(UnixSocketType::Datagram)?,
        );

        let peer_a = addr_a.address();
        let peer_b = addr_b.address();

        // 设置本地和对端地址
        {
            let mut inner_a = socket_a.inner.lock();
            inner_a.local_addr = Some(addr_a);
            inner_a.peer_addr = Some(peer_b.clone());
            inner_a.peer_cred = Some(peer_cred.clone());
        }
        {
            let mut inner_b = socket_b.inner.lock();
            inner_b.local_addr = Some(addr_b);
            inner_b.peer_addr = Some(peer_a.clone());
            inner_b.peer_cred = Some(peer_cred);
        }

        // 注册到绑定表
        BIND_TABLE.register(&peer_a, &socket_a)?;
        BIND_TABLE.register(&peer_b, &socket_b)?;

        Ok((socket_a, socket_b))
    }

    pub fn ioctl_fionread(&self) -> usize {
        let inner = self.inner.lock();
        inner.recv_queue.front().map(|m| m.data.len()).unwrap_or(0)
    }

    pub fn ioctl_tiocoutq(&self) -> usize {
        // For datagram sockets, TIOCOUTQ is not relied upon by our current tests.
        // Returning 0 is consistent with an empty send queue in the common case.
        0
    }

    fn is_nonblocking(&self) -> bool {
        self.is_nonblocking.load(Ordering::Relaxed)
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

    fn parse_u32_opt(optval: &[u8]) -> Result<u32, SystemError> {
        if optval.len() < core::mem::size_of::<u32>() {
            return Err(SystemError::EINVAL);
        }
        let mut raw = [0u8; 4];
        raw.copy_from_slice(&optval[..4]);
        Ok(u32::from_ne_bytes(raw))
    }

    fn parse_i32_opt(optval: &[u8]) -> Result<i32, SystemError> {
        if optval.len() < core::mem::size_of::<i32>() {
            return Err(SystemError::EINVAL);
        }
        let mut raw = [0u8; 4];
        raw.copy_from_slice(&optval[..4]);
        Ok(i32::from_ne_bytes(raw))
    }

    fn effective_sockbuf(requested: usize) -> usize {
        // Linux sk_{snd,rcv}buf 通常会把用户设置值放大（常见为 2x）用于 bookkeeping。
        let requested = core::cmp::max(Self::MIN_SOCKET_BUF_SIZE, requested);
        requested.saturating_mul(2)
    }

    fn admit_record(&self, len: usize, check_peer: bool) -> Result<(), SystemError> {
        if len > Self::MAX_MSG_SIZE || len > self.sndbuf.load(Ordering::Relaxed) {
            return Err(SystemError::EMSGSIZE);
        }
        // Linux 6.6 checks the connected peer before consuming an error.
        // sendmsg already validated its peer. Avoid a second lookup unless
        // an unnamed send has an error to consume.
        if check_peer {
            if !self.pending_error.is_pending() {
                return Ok(());
            }
            if self.inner.lock().peer_addr.is_none() {
                return Err(SystemError::ENOTCONN);
            }
        }
        if let Some(error) = self.pending_error.take() {
            return Err(error);
        }
        Ok(())
    }

    fn can_retry_send(&self, len: usize) -> bool {
        let sndbuf = self.sndbuf.load(Ordering::Relaxed);
        let used = self.snd_used.load(Ordering::Relaxed);
        used.saturating_add(len) <= sndbuf || self.pending_error.is_pending()
    }

    fn try_account_send_buffer(&self, len: usize) -> Result<(), SystemError> {
        loop {
            let sndbuf = self.sndbuf.load(Ordering::Relaxed);
            // For datagram sockets, the whole message must fit in the send buffer.
            // If the message itself is larger than SO_SNDBUF, Linux returns EMSGSIZE.
            if len > sndbuf {
                return Err(SystemError::EMSGSIZE);
            }
            let used = self.snd_used.load(Ordering::Relaxed);
            if used.saturating_add(len) > sndbuf {
                return Err(SystemError::ENOBUFS);
            }
            if self
                .snd_used
                .compare_exchange(used, used + len, Ordering::SeqCst, Ordering::Relaxed)
                .is_ok()
            {
                return Ok(());
            }
        }
    }

    fn unaccount_send_buffer(&self, len: usize) {
        self.snd_used.fetch_sub(len, Ordering::SeqCst);
        self.wait_queue
            .wakeup(Some(crate::process::ProcessState::Blocked(true)));

        // Notify EPOLLOUT waiters that send buffer space is available again.
        let _ = EventPoll::wakeup_epoll(
            self.epoll_items().as_ref(),
            EPollEventType::EPOLLOUT | EPollEventType::EPOLLWRNORM,
        );
    }

    fn release_sender_accounting(sender_addr: &Option<UnixEndpointBound>, accounted_len: usize) {
        if let Some(ref addr) = sender_addr {
            if let Some(sender_socket) = BIND_TABLE.lookup(addr) {
                sender_socket.unaccount_send_buffer(accounted_len);
            }
        }
    }

    /// 发送数据报到指定地址
    fn try_send_to(
        &self,
        buffer: &[u8],
        target_addr: &UnixEndpointBound,
    ) -> Result<usize, SystemError> {
        self.try_send_to_with_rights(buffer, target_addr, Vec::new(), false)
    }

    fn try_send_to_with_rights(
        &self,
        buffer: &[u8],
        target_addr: &UnixEndpointBound,
        rights: Vec<Arc<File>>,
        force_creds: bool,
    ) -> Result<usize, SystemError> {
        let buf_len = buffer.len();
        if buf_len > Self::MAX_MSG_SIZE {
            return Err(SystemError::EMSGSIZE);
        }
        // sock_alloc_send_pskb checks the hard error before charging a record.
        if let Some(error) = self.pending_error.take() {
            return Err(error);
        }
        if self.is_write_shutdown.load(Ordering::Acquire) {
            return Err(SystemError::EPIPE);
        }

        // 查找目标 socket
        let target_socket = BIND_TABLE
            .lookup(target_addr)
            .ok_or(SystemError::ECONNREFUSED)?;

        if target_socket.is_read_shutdown.load(Ordering::Acquire) {
            return Err(SystemError::EPIPE);
        }

        // 获取发送方地址
        let sender_addr = { self.inner.lock().local_endpoint() };

        // 发送侧 SO_SNDBUF 记账。gVisor 用例依赖：缓冲区满时非阻塞 send 返回 EWOULDBLOCK，
        // 增大 SO_SNDBUF 后可继续 send。
        self.try_account_send_buffer(buf_len)?;

        // Attach SCM_CREDENTIALS if:
        // - sender explicitly asked via sendmsg SCM_CREDENTIALS, or
        // - SO_PASSCRED was enabled on either endpoint at send time.
        let attach_creds = force_creds
            || self.passcred.load(Ordering::Acquire)
            || target_socket.passcred.load(Ordering::Acquire);
        let creds = if attach_creds {
            Some(SocketCred::sender())
        } else {
            None
        };

        // 创建消息
        let msg = DatagramMessage::new(buffer.to_vec(), sender_addr, rights, creds);

        // 将消息放入目标 socket 的接收队列
        {
            let mut target_inner = target_socket.inner.lock();
            if let Err(e) = target_inner.push_message(msg) {
                // 回滚记账并返回错误
                self.unaccount_send_buffer(buf_len);
                return Err(e);
            }
        }

        // 唤醒目标 socket 的等待队列
        target_socket
            .wait_queue
            .wakeup(Some(crate::process::ProcessState::Blocked(true)));

        // Notify epoll waiters: new data is readable.
        let _ = EventPoll::wakeup_epoll(
            target_socket.epoll_items().as_ref(),
            EPollEventType::EPOLLIN | EPollEventType::EPOLLRDNORM,
        );

        // 发送 fasync 信号
        target_socket.fasync_items.send_sigio(FASYNC_POLL_IN);

        Ok(buf_len)
    }

    /// 从接收队列接收数据报
    ///
    /// 此函数尝试从接收队列中取出一条数据报，并将其数据复制到提供的缓冲区中。
    /// 支持通过 `peek` 参数实现 MSG_PEEK 语义（查看但不消费消息）。
    ///
    /// # 参数
    ///
    /// * `buffer` - 用于接收数据的输出缓冲区
    /// * `peek` - 是否启用 PEEK 模式。为 `true` 时仅查看消息而不从队列中移除，
    ///   也不会释放发送端的 SO_SNDBUF 记账
    ///
    /// # 返回值
    ///
    /// 成功时返回 `Ok((copy_len, sender_addr, orig_len))`，其中：
    ///
    /// * `copy_len` - 实际复制到 `buffer` 中的字节数。若缓冲区大小不足，
    ///   此值会小于消息原始长度（数据报会被静默截断）
    /// * `sender_addr` - 发送方的绑定地址。如果发送方未绑定地址则为 `None`
    /// * `orig_len` - 消息的原始长度（未截断前的字节数），可用于判断
    ///   是否发生截断以及设置 MSG_TRUNC 标志
    ///
    /// # 错误
    ///
    /// * `SystemError::EAGAIN_OR_EWOULDBLOCK` - 接收队列为空
    fn try_recv_from(
        &self,
        buffer: &mut [u8],
        peek: bool,
    ) -> Result<(usize, Option<UnixEndpointBound>, usize), SystemError> {
        let mut inner = self.inner.lock();
        if let Some(error) = self.pending_error.take() {
            return Err(error);
        }

        if peek {
            let msg = inner
                .recv_queue
                .front()
                .ok_or(SystemError::EAGAIN_OR_EWOULDBLOCK)?;

            let orig_len = msg.data.len();

            let copy_len = core::cmp::min(buffer.len(), orig_len);
            buffer[..copy_len].copy_from_slice(&msg.data[..copy_len]);

            // MSG_PEEK must not consume the message and must not release sender accounting.
            return Ok((copy_len, msg.sender_addr.clone(), orig_len));
        }

        let msg = inner
            .pop_message()
            .ok_or(SystemError::EAGAIN_OR_EWOULDBLOCK)?;

        let orig_len = msg.data.len();

        let copy_len = core::cmp::min(buffer.len(), orig_len);
        buffer[..copy_len].copy_from_slice(&msg.data[..copy_len]);

        // 释放发送端 SO_SNDBUF 记账并唤醒等待发送者。
        Self::release_sender_accounting(&msg.sender_addr, msg.sender_accounted_len);

        // 如果缓冲区太小，数据会被截断（SOCK_DGRAM 行为）
        Ok((copy_len, msg.sender_addr, orig_len))
    }

    /// Select one record for recvfrom or recvmsg. A consumed datagram owns
    /// its payload throughout copyout. Only PEEK needs a private snapshot.
    fn recv_record(
        &self,
        capacity: usize,
        flags: PMSG,
        deadline: Option<crate::time::Instant>,
        copy: impl FnOnce(&[u8]) -> Result<(), SystemError>,
    ) -> Result<DatagramRecvMeta, SystemError> {
        let peek = flags.contains(PMSG::PEEK);
        // Sample the wait policy only if no record is ready. Keep the
        // original budget across wakeups and retries.
        let mut timeout = None;
        let mut snapshot = RecvBuffer::default();

        loop {
            let mut inner = self.inner.lock();
            if let Some(error) = self.pending_error.take() {
                return Err(error);
            }
            let Some(head) = inner.recv_queue.front() else {
                drop(inner);
                if timeout.is_none() && (flags.contains(PMSG::DONTWAIT) || self.is_nonblocking()) {
                    return Err(SystemError::EAGAIN_OR_EWOULDBLOCK);
                }
                timeout
                    .get_or_insert_with(|| {
                        SocketTimeout::for_receive(self.recv_timeout(), deadline)
                    })
                    .wait(&self.wait_queue, || self.can_recv())?;
                continue;
            };
            let orig_len = head.data.len();
            let copy_len = capacity.min(orig_len);
            if peek {
                if snapshot.capacity() < copy_len {
                    // Allocation can sleep. Reselect the current head on retry.
                    drop(inner);
                    snapshot.prepare(copy_len)?;
                    continue;
                }
                snapshot
                    .bytes_mut(copy_len)
                    .copy_from_slice(&head.data[..copy_len]);
                let meta = DatagramRecvMeta {
                    copy_len,
                    orig_len,
                    sender_addr: head.sender_addr.clone(),
                    rights: head.rights.clone(),
                    creds: head.creds.clone(),
                };
                drop(inner);
                copy(snapshot.bytes(copy_len))?;
                return Ok(meta);
            }

            let msg = inner.pop_message().ok_or(SystemError::EIO)?;
            drop(inner);
            Self::release_sender_accounting(&msg.sender_addr, msg.sender_accounted_len);
            copy(&msg.data[..copy_len])?;
            return Ok(DatagramRecvMeta {
                copy_len,
                orig_len,
                sender_addr: msg.sender_addr,
                rights: msg.rights,
                creds: msg.creds,
            });
        }
    }

    fn recv_return_len(copy_len: usize, orig_len: usize, flags: PMSG) -> usize {
        if flags.contains(PMSG::TRUNC) {
            orig_len
        } else {
            copy_len
        }
    }

    fn convert_enobufs_to_eagain(result: Result<usize, SystemError>) -> Result<usize, SystemError> {
        match result {
            Ok(len) => Ok(len),
            Err(SystemError::ENOBUFS) => Err(SystemError::EAGAIN_OR_EWOULDBLOCK),
            Err(e) => Err(e),
        }
    }

    fn can_recv(&self) -> bool {
        let inner = self.inner.lock();
        self.pending_error.is_pending() || inner.has_message()
    }
}

impl Socket for UnixDatagramSocket {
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
        self.is_nonblocking.store(nonblocking, Ordering::Relaxed);
    }

    fn connect(&self, endpoint: Endpoint) -> Result<(), SystemError> {
        let unix_endpoint = UnixEndpoint::try_from(endpoint)?;
        let peer_addr = unix_endpoint.connect_in(&self.netns, UnixSocketType::Datagram)?;
        BIND_TABLE
            .lookup(&peer_addr)
            .ok_or(SystemError::ECONNREFUSED)?;
        let mut inner = self.inner.lock();
        if inner.closed {
            return Err(SystemError::EBADF);
        }
        inner.peer_addr = Some(peer_addr);
        Ok(())
    }

    fn bind(&self, endpoint: Endpoint) -> Result<(), SystemError> {
        let unix_endpoint = UnixEndpoint::try_from(endpoint)?;
        let socket_mode = self.inode_metadata.mode();
        let mut recovery = crate::mm::allocation::AllocationRecoveryState::new();
        let (mut inner, was_unbound) = loop {
            let candidate = unix_endpoint.clone();
            let mut inner = self.inner.lock();
            if inner.closed {
                return Err(SystemError::EBADF);
            }
            let was_unbound = inner.local_addr.is_none();
            match inner.bind(candidate, &self.netns, socket_mode) {
                Ok(()) => break (inner, was_unbound),
                Err(error) => {
                    drop(inner);
                    error.recover(&mut recovery)?;
                }
            }
        };
        if was_unbound {
            let addr = inner.local_endpoint().ok_or(SystemError::EINVAL)?;
            let this = self.self_weak.upgrade().ok_or(SystemError::EBADF)?;
            if let Err(error) = BIND_TABLE.register(&addr, &this) {
                let retired = inner.local_addr.take();
                drop(inner);
                drop(retired);
                return Err(error);
            }
        }

        Ok(())
    }

    fn listen(&self, _backlog: usize) -> Result<(), SystemError> {
        // 数据报 socket 不支持 listen
        Err(SystemError::EOPNOTSUPP_OR_ENOTSUP)
    }

    fn accept(&self) -> Result<(Arc<dyn Socket>, Endpoint), SystemError> {
        // 数据报 socket 不支持 accept
        Err(SystemError::EOPNOTSUPP_OR_ENOTSUP)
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
                let requested = Self::parse_u32_opt(optval)? as usize;
                let new_size = Self::effective_sockbuf(requested);
                self.sndbuf.store(new_size, Ordering::SeqCst);
                self.wait_queue
                    .wakeup(Some(crate::process::ProcessState::Blocked(true)));
                Ok(())
            }
            crate::net::socket::PSO::RCVBUF | crate::net::socket::PSO::RCVBUFFORCE => {
                let requested = Self::parse_u32_opt(optval)? as usize;
                let new_size = Self::effective_sockbuf(requested);
                self.rcvbuf.store(new_size, Ordering::SeqCst);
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
                self.passcred.store(on, Ordering::Release);
                Ok(())
            }
            _ => Err(SystemError::ENOPROTOOPT),
        }
    }

    fn wait_queue(&self) -> &WaitQueue {
        &self.wait_queue
    }

    fn local_endpoint(&self) -> Result<Endpoint, SystemError> {
        let inner = self.inner.lock();
        let addr = inner
            .local_endpoint()
            .map(|a| Endpoint::Unix(a.into()))
            .unwrap_or(Endpoint::Unix(UnixEndpoint::Unnamed));
        Ok(addr)
    }

    fn remote_endpoint(&self) -> Result<Endpoint, SystemError> {
        let inner = self.inner.lock();
        inner
            .peer_endpoint()
            .map(|a| Endpoint::Unix(a.into()))
            .ok_or(SystemError::ENOTCONN)
    }

    fn recv(&self, buffer: &mut [u8], flags: socket::PMSG) -> Result<usize, SystemError> {
        let peek = flags.contains(PMSG::PEEK);
        let nonblock = self.is_nonblocking() || flags.contains(PMSG::DONTWAIT);
        let mut timeout = SocketTimeout::new(self.recv_timeout());

        if nonblock {
            return self
                .try_recv_from(buffer, peek)
                .map(|(copy_len, _addr, orig_len)| {
                    Self::recv_return_len(copy_len, orig_len, flags)
                });
        }

        loop {
            match self.try_recv_from(buffer, peek) {
                Ok((copy_len, _addr, orig_len)) => {
                    return Ok(Self::recv_return_len(copy_len, orig_len, flags));
                }
                Err(SystemError::EAGAIN_OR_EWOULDBLOCK) => {
                    timeout.wait(&self.wait_queue, || self.can_recv())?;
                }
                Err(e) => return Err(e),
            }
        }
    }

    fn recv_from(
        &self,
        buffer: &mut [u8],
        flags: socket::PMSG,
        _address: Option<Endpoint>,
    ) -> Result<(usize, Endpoint), SystemError> {
        let peek = flags.contains(PMSG::PEEK);
        let nonblock = self.is_nonblocking() || flags.contains(PMSG::DONTWAIT);
        let mut timeout = SocketTimeout::new(self.recv_timeout());

        let do_recv = |buffer: &mut [u8]| -> Result<(usize, Endpoint), SystemError> {
            let (copy_len, addr, orig_len) = self.try_recv_from(buffer, peek)?;
            let endpoint = addr
                .map(|a| Endpoint::Unix(a.into()))
                .unwrap_or(Endpoint::Unix(UnixEndpoint::Unnamed));
            let ret_len = Self::recv_return_len(copy_len, orig_len, flags);
            Ok((ret_len, endpoint))
        };

        if nonblock {
            return do_recv(buffer);
        }

        loop {
            match do_recv(buffer) {
                Ok(result) => return Ok(result),
                Err(SystemError::EAGAIN_OR_EWOULDBLOCK) => {
                    timeout.wait(&self.wait_queue, || self.can_recv())?;
                }
                Err(e) => return Err(e),
            }
        }
    }

    fn recv_from_user_buffer(
        &self,
        buffer: &mut crate::syscall::user_buffer::UserBuffer<'_>,
        flags: PMSG,
    ) -> Result<(usize, Endpoint), SystemError> {
        let received = self.recv_record(buffer.len(), flags, None, |bytes| {
            buffer.write_to_user(0, bytes).map(|_| ())
        })?;
        let endpoint = received
            .sender_addr
            .map(|addr| Endpoint::Unix(addr.into()))
            .unwrap_or(Endpoint::Unix(UnixEndpoint::Unnamed));
        let len = Self::recv_return_len(received.copy_len, received.orig_len, flags);
        Ok((len, endpoint))
    }

    fn read_to_user_buffer(
        &self,
        user_buffer: &mut crate::syscall::user_buffer::UserBuffer<'_>,
    ) -> Result<usize, SystemError> {
        crate::net::socket::base::read_to_user_buffer_via_kernel_buf(
            self,
            user_buffer,
            self.recv_buffer_size(),
        )
    }

    fn recv_msg(
        &self,
        msg: &mut MsgHdr,
        flags: socket::PMSG,
        iovs: &crate::syscall::iov::IoVecs,
        deadline: Option<crate::time::Instant>,
    ) -> Result<usize, SystemError> {
        // recvmsg semantics:
        // - Deliver SCM_RIGHTS if present on the next datagram.
        // - If payload is truncated, set MSG_TRUNC.
        // - If control buffer is insufficient or missing, set MSG_CTRUNC.
        // - Fill msg_name/msg_namelen when provided.

        let capacity = iovs.total_len();
        let DatagramRecvMeta {
            copy_len: payload_copy_len,
            sender_addr,
            orig_len,
            rights,
            creds,
        } = self.recv_record(capacity, flags, deadline, |bytes| {
            iovs.scatter_exact(bytes).map(|_| ())
        })?;

        // 写回来源地址
        let endpoint = sender_addr
            .map(|a| Endpoint::Unix(a.into()))
            .unwrap_or(Endpoint::Unix(UnixEndpoint::Unnamed));
        msg.msg_namelen = endpoint.write_to_user_msghdr(msg.msg_name, msg.msg_namelen)?;

        msg.msg_flags = 0;
        if orig_len > capacity {
            msg.msg_flags |= PMSG::TRUNC.bits() as i32;
        }

        // Default: no control.
        let control_ptr = msg.msg_control;
        let control_len = msg.msg_controllen;
        msg.msg_controllen = 0;

        let want_creds = self.passcred.load(Ordering::Acquire);
        let has_rights = !rights.is_empty();

        if !want_creds && !has_rights {
            return Ok(Self::recv_return_len(payload_copy_len, orig_len, flags));
        }

        if control_ptr == 0 || control_len == 0 {
            msg.msg_flags |= MSG_CTRUNC;
            return Ok(Self::recv_return_len(payload_copy_len, orig_len, flags));
        }

        let hdr_len = core::mem::size_of::<Cmsghdr>();
        let mut write_off = 0usize;

        // 1) SCM_CREDENTIALS (if enabled)
        if want_creds {
            let remaining = control_len.saturating_sub(write_off);
            if remaining < hdr_len {
                msg.msg_flags |= MSG_CTRUNC;
                msg.msg_controllen = write_off;
                return Ok(Self::recv_return_len(payload_copy_len, orig_len, flags));
            }

            let data_avail = remaining.saturating_sub(cmsg_align(hdr_len));
            let full_data_len = core::mem::size_of::<UCred>();
            let cred_copy_len = core::cmp::min(data_avail, full_data_len);

            let cred_to_send = creds
                .as_ref()
                .map_or_else(nobody_ucred, SocketCred::visible);
            let cred_bytes: &[u8] = unsafe {
                core::slice::from_raw_parts(
                    (&cred_to_send as *const UCred) as *const u8,
                    full_data_len,
                )
            };

            // Linux uses the full ucred length for CMSG_LEN/CMSG_SPACE and clamps cmsg_len
            // if the provided buffer is smaller. gVisor asserts this behavior.
            let mut buf = CmsgBuffer {
                ptr: control_ptr,
                len: control_len,
                write_off: &mut write_off,
            };
            buf.put(
                &mut msg.msg_flags,
                SOL_SOCKET,
                SCM_CREDENTIALS,
                full_data_len,
                &cred_bytes[..cred_copy_len],
            )?;
        }

        // 2) SCM_RIGHTS (if present)
        if has_rights {
            let mut buf = CmsgBuffer {
                ptr: control_ptr,
                len: control_len,
                write_off: &mut write_off,
            };
            buf.put_rights(
                &mut msg.msg_flags,
                &rights,
                flags.contains(socket::PMSG::CMSG_CLOEXEC),
            );
        }

        msg.msg_controllen = write_off;

        Ok(Self::recv_return_len(payload_copy_len, orig_len, flags))
    }

    fn send(&self, buffer: &[u8], flags: socket::PMSG) -> Result<usize, SystemError> {
        // send 需要先 connect
        let peer_addr = self
            .inner
            .lock()
            .peer_endpoint()
            .ok_or(SystemError::ENOTCONN)?;

        let nonblock = self.is_nonblocking() || flags.contains(PMSG::DONTWAIT);
        if nonblock {
            let result = Self::convert_enobufs_to_eagain(self.try_send_to(buffer, &peer_addr));
            if result == Err(SystemError::ECONNREFUSED) {
                self.forget_dead_peer(&peer_addr);
            }
            return result;
        }

        loop {
            match self.try_send_to(buffer, &peer_addr) {
                Ok(len) => return Ok(len),
                Err(SystemError::ENOBUFS) => {
                    self.wait_queue.wait_event_interruptible_timeout(
                        || self.can_retry_send(buffer.len()),
                        self.send_timeout(),
                    )?;
                }
                Err(SystemError::ECONNREFUSED) => {
                    self.forget_dead_peer(&peer_addr);
                    return Err(SystemError::ECONNREFUSED);
                }
                Err(e) => return Err(e),
            }
        }
    }

    fn send_msg(
        &self,
        mut msg: crate::net::socket::SendMessage<'_>,
        _flags: socket::PMSG,
    ) -> Result<usize, SystemError> {
        // Parse SCM_RIGHTS / SCM_CREDENTIALS from msg_control.
        let mut rights_files: Vec<Arc<File>> = Vec::new();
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
                        let mut fds: Vec<i32> = vec![0; fd_count];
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
                    // SCM_CREDENTIALS must carry a full ucred.
                    let want = core::mem::size_of::<Cmsghdr>() + core::mem::size_of::<UCred>();
                    if hdr.cmsg_len != want {
                        return Err(SystemError::EINVAL);
                    }
                    force_creds = true;
                }

                off += cmsg_align(hdr.cmsg_len);
            }
        }

        // Linux validates the address or connected peer before admitting
        // the record, but looks up an explicit destination after the copy.
        let destination = msg.destination.take();
        let connected_send = destination.is_none();
        let gather = || {
            self.admit_record(msg.iovs.total_len(), false)?;
            msg.gather_record()
        };
        let (target_addr, buf) = if let Some(endpoint) = destination {
            let address = UnixEndpoint::try_from(endpoint)?;
            if matches!(address, UnixEndpoint::Unnamed) {
                return Err(SystemError::EINVAL);
            }
            let buf = gather()?;
            (
                address.connect_in(&self.netns, UnixSocketType::Datagram)?,
                buf,
            )
        } else {
            let peer = self
                .inner
                .lock()
                .peer_endpoint()
                .ok_or(SystemError::ENOTCONN)?;
            (peer, gather()?)
        };
        let nonblock = self.is_nonblocking() || _flags.contains(PMSG::DONTWAIT);
        if nonblock {
            let result = Self::convert_enobufs_to_eagain(self.try_send_to_with_rights(
                &buf,
                &target_addr,
                rights_files,
                force_creds,
            ));
            if connected_send && result == Err(SystemError::ECONNREFUSED) {
                self.forget_dead_peer(&target_addr);
            }
            return result;
        }

        loop {
            match self.try_send_to_with_rights(
                &buf,
                &target_addr,
                rights_files.clone(),
                force_creds,
            ) {
                Ok(len) => return Ok(len),
                Err(SystemError::ENOBUFS) => {
                    self.wait_queue.wait_event_interruptible_timeout(
                        || self.can_retry_send(buf.len()),
                        self.send_timeout(),
                    )?;
                }
                Err(SystemError::ECONNREFUSED) if connected_send => {
                    self.forget_dead_peer(&target_addr);
                    return Err(SystemError::ECONNREFUSED);
                }
                Err(e) => return Err(e),
            }
        }
    }

    fn send_to(
        &self,
        buffer: &[u8],
        flags: socket::PMSG,
        address: Endpoint,
    ) -> Result<usize, SystemError> {
        let unix_endpoint = UnixEndpoint::try_from(address)?;
        let target_addr = unix_endpoint.connect_in(&self.netns, UnixSocketType::Datagram)?;

        let nonblock = self.is_nonblocking() || flags.contains(PMSG::DONTWAIT);
        if nonblock {
            return Self::convert_enobufs_to_eagain(self.try_send_to(buffer, &target_addr));
        }

        loop {
            match self.try_send_to(buffer, &target_addr) {
                Ok(len) => return Ok(len),
                Err(SystemError::ENOBUFS) => {
                    self.wait_queue.wait_event_interruptible_timeout(
                        || self.can_retry_send(buffer.len()),
                        self.send_timeout(),
                    )?;
                }
                Err(e) => return Err(e),
            }
        }
    }

    fn prepare_user_send(&self, len: usize, address: Option<&Endpoint>) -> Result<(), SystemError> {
        if let Some(endpoint) = address {
            if !matches!(
                endpoint,
                Endpoint::Unix(UnixEndpoint::File(_) | UnixEndpoint::Abstract(_))
            ) {
                return Err(SystemError::EINVAL);
            }
        }
        self.admit_record(len, address.is_none())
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
            crate::net::socket::PSO::REUSEADDR | crate::net::socket::PSO::REUSEPORT => {
                self.reuse_options.get(opt, value)
            }
            crate::net::socket::PSO::ERROR => Ok(write_i32_getsockopt(
                value,
                self.take_hard_error().map_or(0, |e| -e.to_posix_errno()),
            )),
            crate::net::socket::PSO::TYPE => {
                let v = PSOCK::Datagram as i32;
                Ok(write_i32_getsockopt(value, v))
            }
            crate::net::socket::PSO::PEERCRED => {
                let peer_cred = self.inner.lock().peer_cred.clone();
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
                let v: i32 = if self.passcred.load(Ordering::Acquire) {
                    1
                } else {
                    0
                };
                Ok(write_i32_getsockopt(value, v))
            }
            _ => Err(SystemError::ENOPROTOOPT),
        }
    }

    fn do_close(&self) -> Result<(), SystemError> {
        let mut inner = self.inner.lock();
        if inner.closed {
            return Ok(());
        }
        inner.closed = true;
        if let Some(ref addr) = inner.local_addr {
            BIND_TABLE.unregister(&addr.address, self);
        }
        let local_addr = inner.local_addr.take();
        inner.peer_addr.take();
        drop(inner);
        drop(local_addr);

        // 清空接收队列并释放所有发送端记账
        // 注意：需要在获取 inner 锁之后操作，但释放记账时不能持有 inner 锁
        // 因为 release_sender_accounting 可能需要查找 BIND_TABLE
        let messages_to_release: Vec<(Option<UnixEndpointBound>, usize)> = {
            let mut inner = self.inner.lock();
            inner
                .recv_queue
                .drain(..)
                .map(|msg| (msg.sender_addr, msg.sender_accounted_len))
                .collect()
        };

        // 释放所有发送端记账（不持有 inner 锁）
        for (sender_addr, accounted_len) in messages_to_release {
            Self::release_sender_accounting(&sender_addr, accounted_len);
        }

        Ok(())
    }

    fn shutdown(&self, _how: socket::common::ShutdownBit) -> Result<(), SystemError> {
        if _how.is_recv_shutdown() {
            self.is_read_shutdown.store(true, Ordering::Release);
        }
        if _how.is_send_shutdown() {
            self.is_write_shutdown.store(true, Ordering::Release);
        }

        self.wait_queue
            .wakeup(Some(crate::process::ProcessState::Blocked(true)));
        Ok(())
    }

    fn check_io_event(&self) -> crate::filesystem::epoll::EPollEventType {
        let mut events = EPollEventType::empty();

        let inner = self.inner.lock();
        if self.pending_error.is_pending() {
            events |= EPollEventType::EPOLLERR;
        }
        if inner.has_message() {
            events |= EPollEventType::EPOLLIN;
        }
        // 数据报 socket 总是可写的（除非队列满）
        events |= EPollEventType::EPOLLOUT;

        events
    }

    fn socket_inode_id(&self) -> InodeId {
        self.inode_id
    }

    fn inode_metadata(&self) -> &SocketInodeMetadata {
        &self.inode_metadata
    }
}

impl Drop for UnixDatagramSocket {
    fn drop(&mut self) {
        // 从绑定表中注销，释放地址
        let inner = self.inner.lock();
        if let Some(ref addr) = inner.local_addr {
            BIND_TABLE.unregister(&addr.address, self);
        }
        // 注意：不在这里释放接收队列中的记账
        // 因为 Drop 运行时其他 socket 可能已经被 drop，访问它们不安全
        // 正常的关闭流程应该通过 do_close 完成
    }
}
