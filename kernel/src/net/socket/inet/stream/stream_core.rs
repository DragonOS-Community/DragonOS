use alloc::sync::{Arc, Weak};
use core::sync::atomic::AtomicU64;
use core::sync::atomic::{AtomicBool, AtomicI32, AtomicUsize};
use system_error::SystemError;

use crate::filesystem::vfs::{fasync::FAsyncItems, vcore::generate_inode_id, InodeId};
use crate::libs::mutex::Mutex;
use crate::libs::rwsem::RwSem;
use crate::libs::wait_queue::WaitQueue;
use crate::net::socket::common::EPollItems;
use crate::net::socket::inet::common::port::TcpPortOwner;
use crate::net::socket::inet::common::SocketDeviceBinding;
use crate::net::socket::{Socket, SocketInodeMetadata};
use crate::process::namespace::net_namespace::NetNamespace;
use crate::process::ProcessManager;

use super::constants;
use super::inner;

type EP = crate::filesystem::epoll::EPollEventType;

#[derive(Debug)]
pub struct TcpSocketOptions {
    pub(crate) nagle_enabled: AtomicBool,
    pub(crate) congestion_control:
        crate::libs::spinlock::SpinLock<smoltcp::socket::tcp::CongestionControl>,
    /// Updates are serialized with bind/connect by `TcpSocket::inner`.
    pub(crate) ipv6_only: AtomicBool,
    /// SO_SNDTIMEO (microseconds). u64::MAX means "no timeout".
    pub(crate) send_timeout_us: AtomicU64,
    /// SO_RCVTIMEO (microseconds). u64::MAX means "no timeout".
    pub(crate) recv_timeout_us: AtomicU64,

    /// TCP_INQ: whether to report inq bytes via recvmsg cmsg.
    pub(crate) tcp_inq_enabled: AtomicBool,
    /// SO_TIMESTAMP: whether to attach SCM_TIMESTAMP on recvmsg.
    pub(crate) so_timestamp_enabled: AtomicBool,
    /// IP_MTU_DISCOVER: PMTU discovery strategy.
    pub(crate) ip_mtu_discover: core::sync::atomic::AtomicI32,
    /// IPV6_MTU_DISCOVER is independent of the IPv4 option on dual-stack sockets.
    pub(crate) ipv6_mtu_discover: AtomicI32,
    pub(crate) recv_errors: [AtomicBool; 2],

    pub(crate) send_buf_size: AtomicUsize,
    pub(crate) recv_buf_size: AtomicUsize,
    /// SO_RCVLOWAT
    pub(crate) rcvlowat: AtomicI32,

    /// TCP_MAXSEG
    pub(crate) tcp_max_seg: AtomicUsize,
    /// TCP_DEFER_ACCEPT
    pub(crate) tcp_defer_accept: AtomicI32,
    /// TCP_SYNCNT
    pub(crate) tcp_syncnt: AtomicI32,
    /// TCP_WINDOW_CLAMP
    pub(crate) tcp_window_clamp: AtomicUsize,
    /// TCP_USER_TIMEOUT
    pub(crate) tcp_user_timeout: AtomicI32,

    /// SO_ATTACH_FILTER: whether a filter is attached.
    pub(crate) so_filter_attached: AtomicBool,
    /// SO_BROADCAST
    pub(crate) so_broadcast: AtomicBool,
    /// SO_PASSCRED
    pub(crate) so_passcred: AtomicBool,
    /// SO_NO_CHECK
    pub(crate) so_no_check: AtomicBool,
    /// TCP_CORK
    pub(super) tcp_cork: super::io::AtomicCorkMode,
    /// TCP_QUICKACK
    pub(crate) tcp_quickack: AtomicBool,
    /// SO_KEEPALIVE
    pub(crate) so_keepalive: AtomicBool,

    /// TCP_KEEPIDLE (seconds)
    pub(crate) tcp_keepidle_secs: AtomicI32,
    /// TCP_KEEPINTVL (seconds)
    pub(crate) tcp_keepintvl_secs: AtomicI32,
    /// TCP_KEEPCNT
    pub(crate) tcp_keepcnt: AtomicI32,

    /// SO_LINGER
    pub(crate) linger_onoff: AtomicI32,
    pub(crate) linger_linger: AtomicI32,

    /// IP_MULTICAST_TTL
    pub(crate) ip_multicast_ttl: AtomicI32,
    /// IP_MULTICAST_LOOP
    pub(crate) ip_multicast_loop: AtomicBool,

    /// SO_OOBINLINE
    pub(crate) so_oobinline: AtomicBool,
    /// TCP_LINGER2 (seconds; 0 means default)
    pub(crate) tcp_linger2_secs: AtomicI32,
}

impl TcpSocketOptions {
    /// Initialize a new or recycled passive slot under the listener writer.
    /// Rebuild the congestion controller even when the algorithm is unchanged.
    pub(super) fn apply_child_defaults(&self, socket: &mut smoltcp::socket::tcp::Socket<'_>) {
        use core::sync::atomic::Ordering::Relaxed;
        socket.set_nagle_enabled(self.nagle_enabled.load(Relaxed));
        socket.set_urgent_inline(self.so_oobinline.load(Relaxed));
        socket.set_congestion_control(*self.congestion_control.lock_irqsave());
    }

    fn new(protocol: Option<&smoltcp::socket::tcp::Socket<'_>>) -> Self {
        let (nagle, congestion, inline) = protocol.map_or(
            (true, smoltcp::socket::tcp::CongestionControl::Reno, false),
            |socket| {
                (
                    socket.nagle_enabled(),
                    socket.congestion_control(),
                    socket.urgent_inline(),
                )
            },
        );
        Self {
            nagle_enabled: AtomicBool::new(nagle),
            congestion_control: crate::libs::spinlock::SpinLock::new(congestion),
            ipv6_only: AtomicBool::new(false),
            send_timeout_us: AtomicU64::new(u64::MAX),
            recv_timeout_us: AtomicU64::new(u64::MAX),

            tcp_inq_enabled: AtomicBool::new(false),
            so_timestamp_enabled: AtomicBool::new(false),
            // Default: IP_PMTUDISC_WANT (1)
            ip_mtu_discover: core::sync::atomic::AtomicI32::new(1),
            ipv6_mtu_discover: AtomicI32::new(1),
            recv_errors: [AtomicBool::new(false), AtomicBool::new(false)],
            send_buf_size: AtomicUsize::new(inner::DEFAULT_TX_BUF_SIZE),
            recv_buf_size: AtomicUsize::new(inner::DEFAULT_RX_BUF_SIZE),
            rcvlowat: AtomicI32::new(1),

            tcp_max_seg: AtomicUsize::new(constants::DEFAULT_TCP_MSS), // Default MSS
            tcp_defer_accept: AtomicI32::new(0),
            tcp_syncnt: AtomicI32::new(constants::DEFAULT_TCP_SYNCNT), // Default 6
            tcp_window_clamp: AtomicUsize::new(0),
            tcp_user_timeout: AtomicI32::new(0),
            so_filter_attached: AtomicBool::new(false),
            so_broadcast: AtomicBool::new(false),
            so_passcred: AtomicBool::new(false),
            so_no_check: AtomicBool::new(false),
            tcp_cork: super::io::AtomicCorkMode::new(super::io::CorkMode::Off),
            tcp_quickack: AtomicBool::new(true),
            so_keepalive: AtomicBool::new(false),

            tcp_keepidle_secs: AtomicI32::new(2 * 60 * 60),
            tcp_keepintvl_secs: AtomicI32::new(75),
            tcp_keepcnt: AtomicI32::new(9),

            linger_onoff: AtomicI32::new(0),
            linger_linger: AtomicI32::new(0),

            so_oobinline: AtomicBool::new(inline),
            tcp_linger2_secs: AtomicI32::new(0),

            ip_multicast_ttl: AtomicI32::new(constants::IP_MULTICAST_TTL_DEFAULT),
            ip_multicast_loop: AtomicBool::new(constants::IP_MULTICAST_LOOP_DEFAULT),
        }
    }
}

#[cast_to([sync] Socket)]
#[derive(Debug)]
pub struct TcpSocket {
    data: crate::libs::lazy_init::Lazy<crate::cgroup::memory::owned::OwnedBox<TcpSocketData>>,
}

/// Fully born but unpublished accepted FD entity. No temporary protocol rings
/// are allocated: the existing pending child supplies its Inner at commit.
pub(super) struct PreparedAcceptedSocket {
    socket: Arc<TcpSocket>,
}

impl PreparedAcceptedSocket {
    pub(super) fn inode_uid(&self) -> usize {
        self.socket.inode_metadata.uid()
    }

    pub(super) fn memory(&self) -> &crate::net::socket::buffer::SocketMemory {
        &self.socket.memory
    }

    pub(super) fn commit(self, established: inner::Established) -> Arc<TcpSocket> {
        let socket = self.socket;
        let (send, recv, nagle, cc, keepalive, urgent_inline) = established.with(|protocol| {
            (
                protocol.send_buffer_limit(),
                protocol.receive_buffer_limit(),
                protocol.nagle_enabled(),
                protocol.congestion_control(),
                protocol.keep_alive(),
                protocol.urgent_inline(),
            )
        });
        socket
            .options
            .send_buf_size
            .store(send, core::sync::atomic::Ordering::Relaxed);
        socket
            .options
            .recv_buf_size
            .store(recv, core::sync::atomic::Ordering::Relaxed);
        socket
            .options
            .nagle_enabled
            .store(nagle, core::sync::atomic::Ordering::Relaxed);
        *socket.options.congestion_control.lock_irqsave() = cc;
        socket
            .options
            .so_keepalive
            .store(keepalive.is_some(), core::sync::atomic::Ordering::Relaxed);
        if let Some(interval) = keepalive {
            socket.options.tcp_keepidle_secs.store(
                interval.secs() as i32,
                core::sync::atomic::Ordering::Relaxed,
            );
        }
        socket
            .options
            .so_oobinline
            .store(urgent_inline, core::sync::atomic::Ordering::Relaxed);
        let policies = established.pmtu_policies();
        let error_policies = established.with(|socket| socket.recv_error_policies());
        for (option, value) in socket.options.recv_errors.iter().zip(error_policies) {
            option.store(value, core::sync::atomic::Ordering::Relaxed);
        }
        socket
            .options
            .ip_mtu_discover
            .store(policies[0] as i32, core::sync::atomic::Ordering::Relaxed);
        socket
            .options
            .ipv6_mtu_discover
            .store(policies[1] as i32, core::sync::atomic::Ordering::Relaxed);
        socket
            .inner
            .write()
            .replace(inner::Inner::Established(established));
        socket
    }
}

/// The actual socket entity is freed with the last strong reference. Weak
/// protocol identities retain only the thin Arc header, not this charged body.
#[derive(Debug)]
pub struct TcpSocketData {
    pub(crate) memory: crate::net::socket::buffer::SocketMemory,
    pub(crate) inner: RwSem<Option<inner::Inner>>,
    pub(crate) shutdown: AtomicUsize,
    /// If SHUT_WR is requested while `cork_buf` still contains bytes that have not been
    /// handed to the underlying TCP stack, defer sending FIN until those bytes are flushed.
    pub(crate) send_fin_deferred: AtomicBool,
    /// An extended error can outlive its connection. No active transport
    /// owns a subsequent batch error while the socket is disconnected.
    pub(super) disconnected_error: crate::net::socket::common::PendingError,
    pub(crate) nonblock: AtomicBool,
    pub(crate) wait_queue: WaitQueue,
    pub(crate) inode_id: InodeId,
    pub(crate) inode_metadata: SocketInodeMetadata,
    pub(crate) open_files: AtomicUsize,
    pub(crate) fsnotify_watches: AtomicUsize,
    pub(crate) self_ref: Weak<TcpSocket>,
    pub(crate) pollee: AtomicUsize,
    pub(crate) netns: Arc<NetNamespace>,
    pub(crate) device_binding: Arc<SocketDeviceBinding>,
    /// SO_REUSEADDR and bind/protocol ownership share one namespace authority.
    pub(crate) port_owner: TcpPortOwner,
    pub(crate) epoll_items: EPollItems,
    pub(crate) fasync_items: FAsyncItems,
    pub(crate) options: TcpSocketOptions,
    pub(crate) cork_buf: Mutex<super::io::CorkBuffer>,
    pub(super) owner_file: Mutex<Weak<crate::filesystem::vfs::file::File>>,
    // Most sockets never receive an extended error. Initialize the queue
    // on first insertion and keep its lock across subsequent drains.
    pub(super) error_queue: spin::Once<Mutex<super::super::common::error_queue::ErrorQueue>>,
    /// Serializes readers while a receive transaction temporarily drops the interface-wide
    /// SocketSet lock to copy data to userspace.
    pub(crate) recv_lock: Mutex<()>,
    pub(crate) resize_lock: Mutex<()>,
    pub(crate) cork_timer_active: AtomicBool,
    pub(crate) ip_version: smoltcp::wire::IpVersion,
}

impl TcpSocket {
    pub(super) fn prepare_bound_slot(
        &self,
    ) -> Result<crate::net::tcp_bounds::BoundSlotReservation, SystemError> {
        let mut recovery = crate::mm::allocation::AllocationRecoveryState::new();
        loop {
            let creator = crate::cgroup::memory::object_for_task(&ProcessManager::current_pcb());
            match self.netns.tcp_stack().reserve_bound_slot(&creator) {
                Ok(reserved) => return Ok(reserved),
                Err(error) => error.recover(&mut recovery)?,
            }
        }
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "Prepared owner, provenance and socket options have independent cancellation lifetimes"
    )]
    fn new_common(
        protocol: Option<&smoltcp::socket::tcp::Socket<'_>>,
        nonblock: bool,
        netns: Arc<NetNamespace>,
        pollee_bits: usize,
        ip_version: smoltcp::wire::IpVersion,
        me: &Weak<Self>,
        memory: crate::net::socket::buffer::SocketMemory,
        prepared_owner: Option<(TcpPortOwner, Arc<SocketDeviceBinding>)>,
    ) -> TcpSocketData {
        let inode_id = generate_inode_id();
        let inode_metadata = SocketInodeMetadata::new(inode_id);
        let (port_owner, device_binding) = prepared_owner.unwrap_or_else(|| {
            let device = Arc::new(SocketDeviceBinding::from_ifindex(0));
            let owner = netns
                .tcp_ports()
                .new_owner_with_uid(device.clone(), inode_metadata.uid());
            (owner, device)
        });
        let options = TcpSocketOptions::new(protocol);
        TcpSocketData {
            memory,
            inner: RwSem::new(None),
            shutdown: AtomicUsize::new(0),
            send_fin_deferred: AtomicBool::new(false),
            nonblock: AtomicBool::new(nonblock),
            wait_queue: WaitQueue::default(),
            inode_id,
            inode_metadata,
            open_files: AtomicUsize::new(0),
            fsnotify_watches: AtomicUsize::new(0),
            self_ref: me.clone(),
            pollee: AtomicUsize::new(pollee_bits),
            netns,
            device_binding,
            port_owner,
            epoll_items: EPollItems::default(),
            fasync_items: FAsyncItems::default(),
            options,
            cork_buf: Mutex::new(super::io::CorkBuffer::default()),
            owner_file: Mutex::new(Weak::new()),
            disconnected_error: Default::default(),
            error_queue: spin::Once::new(),
            recv_lock: Mutex::new(()),
            resize_lock: Mutex::new(()),
            cork_timer_active: AtomicBool::new(false),
            ip_version,
        }
    }

    pub fn new(nonblock: bool, ver: smoltcp::wire::IpVersion) -> Result<Arc<Self>, SystemError> {
        let netns = ProcessManager::current_netns();
        let mut recovery = crate::mm::allocation::AllocationRecoveryState::new();
        loop {
            let (account, creator) =
                crate::cgroup::memory::io::MemoryIoSource::current_socket_owners();
            let prepared = (|| {
                let memory = crate::net::socket::buffer::SocketMemory::prepare(&account, creator)?;
                let data = crate::cgroup::memory::owned::OwnedBox::<TcpSocketData>::prepare(
                    &memory.creator,
                    crate::cgroup::memory::accounting::KernelByteKind::SlabUnreclaimable,
                )?
                .try_allocate()
                .map_err(|_| SystemError::ENOMEM)?;
                let buffers = inner::PreparedBuffers::new(
                    inner::DEFAULT_RX_BUF_SIZE,
                    inner::DEFAULT_TX_BUF_SIZE,
                    &memory,
                )?;
                let socket = Arc::try_new(Self {
                    data: crate::libs::lazy_init::Lazy::new(),
                })
                .map_err(|_| SystemError::ENOMEM)?;
                Ok::<_, crate::mm::allocation::MemoryAllocationError>((
                    memory, data, buffers, socket,
                ))
            })();
            match prepared {
                Ok((memory, data, buffers, socket)) => {
                    // The only Weak is cloned into this private body. Nothing
                    // registers, upgrades, or publishes it before Lazy.init.
                    let protocol = buffers.into_socket();
                    let mut body = data.init(Self::new_common(
                        Some(&protocol),
                        nonblock,
                        netns,
                        0,
                        ver,
                        &Arc::downgrade(&socket),
                        memory,
                        None,
                    ));
                    // Install the protocol once, after the charged body is in place.
                    *body.inner.get_mut() =
                        Some(inner::Inner::Init(inner::Init::new_unbound(protocol, ver)));
                    socket.data.init(body);
                    return Ok(socket);
                }
                Err(error) => error.recover(&mut recovery)?,
            }
        }
    }

    pub(super) fn prepare_accepted(
        nonblock: bool,
        netns: Arc<NetNamespace>,
        ip_version: smoltcp::wire::IpVersion,
        memory: crate::net::socket::buffer::SocketMemory,
        binding: &crate::net::socket::inet::common::port::PreparedTcpAcceptBinding,
    ) -> Result<PreparedAcceptedSocket, crate::mm::allocation::MemoryAllocationError> {
        let data = crate::cgroup::memory::owned::OwnedBox::<TcpSocketData>::prepare(
            &memory.creator,
            crate::cgroup::memory::accounting::KernelByteKind::SlabUnreclaimable,
        )?
        .try_allocate()
        .map_err(|_| SystemError::ENOMEM)?;
        let socket = Arc::try_new(Self {
            data: crate::libs::lazy_init::Lazy::new(),
        })
        .map_err(|_| SystemError::ENOMEM)?;
        socket.data.init(data.init(Self::new_common(
            None,
            nonblock,
            netns,
            (EP::EPOLLIN.bits() | EP::EPOLLOUT.bits()) as usize,
            ip_version,
            &Arc::downgrade(&socket),
            memory,
            Some((binding.owner.clone(), binding.device.clone())),
        )));
        Ok(PreparedAcceptedSocket { socket })
    }

    #[inline]
    pub fn is_listening(&self) -> bool {
        matches!(self.inner.read().as_ref(), Some(inner::Inner::Listening(_)))
    }

    /// Capacity preparation is speculative: another socket may consume its
    /// vacancy before commit. Retry only a full-table conflict that returned
    /// the original Unbound protocol, before any connection was initiated.
    /// The attempt must release all transaction guards before returning.
    pub(super) fn with_new_handle_capacity<T>(
        &self,
        mut attempt: impl FnMut() -> Result<T, SystemError>,
    ) -> Result<T, SystemError> {
        loop {
            self.prepare_new_handle_capacity()?;
            let result = attempt();
            if !matches!(result, Err(SystemError::ENOBUFS))
                || !matches!(
                    self.inner.read().as_ref(),
                    Some(inner::Inner::Init(inner::Init::Unbound(_)))
                )
            {
                return result;
            }
            // No inner, table, registration or port guard crosses recovery.
            crate::sched::cond_resched();
        }
    }

    /// Binding an unbound protocol value is the only Init transition that
    /// needs a new table slot. Prepare the shared array before acquiring the
    /// transaction's inner guard; a racing bind may make preparation obsolete.
    pub(super) fn prepare_new_handle_capacity(&self) -> Result<(), SystemError> {
        let needs_handle = || {
            matches!(
                self.inner.read().as_ref(),
                Some(inner::Inner::Init(inner::Init::Unbound(_)))
            )
        };
        let mut recovery = crate::mm::allocation::AllocationRecoveryState::new();
        while needs_handle() {
            let creator = crate::cgroup::memory::object_for_task(&ProcessManager::current_pcb());
            match self.netns.tcp_stack().prepare_socket_capacity(&creator) {
                Ok(()) => return Ok(()),
                Err(_) if !needs_handle() => return Ok(()),
                Err(error) => error.recover(&mut recovery)?,
            }
        }
        Ok(())
    }

    #[inline]
    pub(crate) fn inq_enabled(&self) -> bool {
        self.options
            .tcp_inq_enabled
            .load(core::sync::atomic::Ordering::Relaxed)
    }

    /// Returns an owned interface snapshot for paths that need to progress smoltcp.
    ///
    /// The `inner` guard is always released before this function returns. Callers may
    /// therefore poll the interface without allowing `TcpStack::poll() -> notify()` to
    /// recursively acquire `inner` while an outer read guard is still alive.
    pub(super) fn stack_poll_snapshot(&self) -> Option<Arc<crate::net::tcp_stack::TcpStack>> {
        let inner = self.inner.read();
        match inner.as_ref() {
            None => None,
            Some(inner) => inner.stack().cloned(),
        }
    }

    #[inline]
    pub(crate) fn timestamp_enabled(&self) -> bool {
        self.options
            .so_timestamp_enabled
            .load(core::sync::atomic::Ordering::Relaxed)
    }

    /// TCP_INQ includes the urgent sequence byte and an accepted FIN; unlike
    /// FIONREAD it must not stop at a non-inline urgent mark.
    pub(super) fn tcp_inq_hint(&self) -> usize {
        self.inner
            .read()
            .as_ref()
            .and_then(|inner| {
                inner.with_socket(|socket| socket.recv_queue() + usize::from(socket.received_fin()))
            })
            .unwrap_or(0)
    }

    pub fn recv_queue_len(&self) -> usize {
        self.inner
            .read()
            .as_ref()
            .map(|inner| match inner {
                inner::Inner::Closed(_) => 0,
                _ => inner.with_socket(|s| s.ordinary_queue()).unwrap_or(0),
            })
            .unwrap_or(0)
    }

    #[inline]
    pub(crate) fn clamp_usize_to_i32(v: usize) -> i32 {
        if v > i32::MAX as usize {
            i32::MAX
        } else {
            v as i32
        }
    }
    pub fn is_nonblock(&self) -> bool {
        self.nonblock.load(core::sync::atomic::Ordering::Relaxed)
    }

    // ========== Socket option helper methods (pub(crate)) ==========
    // These methods provide internal access to private socket option fields.

    #[inline]
    pub(crate) fn send_timeout_us(&self) -> &AtomicU64 {
        &self.options.send_timeout_us
    }

    #[inline]
    pub(crate) fn recv_timeout_us(&self) -> &AtomicU64 {
        &self.options.recv_timeout_us
    }

    #[inline]
    pub(crate) fn so_timestamp_enabled(&self) -> &AtomicBool {
        &self.options.so_timestamp_enabled
    }

    #[inline]
    pub(crate) fn tcp_inq_enabled(&self) -> &AtomicBool {
        &self.options.tcp_inq_enabled
    }

    #[inline]
    pub(crate) fn tcp_max_seg(&self) -> &AtomicUsize {
        &self.options.tcp_max_seg
    }

    #[inline]
    pub(crate) fn tcp_defer_accept(&self) -> &AtomicI32 {
        &self.options.tcp_defer_accept
    }

    #[inline]
    pub(crate) fn tcp_syncnt(&self) -> &AtomicI32 {
        &self.options.tcp_syncnt
    }

    #[inline]
    pub(crate) fn tcp_window_clamp(&self) -> &AtomicUsize {
        &self.options.tcp_window_clamp
    }

    #[inline]
    pub(crate) fn tcp_user_timeout(&self) -> &AtomicI32 {
        &self.options.tcp_user_timeout
    }

    #[inline]
    pub(crate) fn ip_mtu_discover(&self) -> &AtomicI32 {
        &self.options.ip_mtu_discover
    }

    #[inline]
    pub(crate) fn so_filter_attached(&self) -> &AtomicBool {
        &self.options.so_filter_attached
    }

    #[inline]
    pub(crate) fn so_broadcast(&self) -> &AtomicBool {
        &self.options.so_broadcast
    }

    #[inline]
    pub(crate) fn so_passcred(&self) -> &AtomicBool {
        &self.options.so_passcred
    }

    #[inline]
    pub(crate) fn so_no_check(&self) -> &AtomicBool {
        &self.options.so_no_check
    }

    #[inline]
    pub(crate) fn tcp_quickack_enabled(&self) -> &AtomicBool {
        &self.options.tcp_quickack
    }

    #[inline]
    pub(crate) fn so_keepalive_enabled(&self) -> &AtomicBool {
        &self.options.so_keepalive
    }

    #[inline]
    pub(crate) fn tcp_keepidle_secs(&self) -> &AtomicI32 {
        &self.options.tcp_keepidle_secs
    }

    #[inline]
    pub(crate) fn tcp_keepintvl_secs(&self) -> &AtomicI32 {
        &self.options.tcp_keepintvl_secs
    }

    #[inline]
    pub(crate) fn tcp_keepcnt(&self) -> &AtomicI32 {
        &self.options.tcp_keepcnt
    }

    #[inline]
    pub(crate) fn linger_onoff(&self) -> &AtomicI32 {
        &self.options.linger_onoff
    }

    #[inline]
    pub(crate) fn linger_linger(&self) -> &AtomicI32 {
        &self.options.linger_linger
    }

    #[inline]
    pub(crate) fn ip_multicast_ttl(&self) -> &AtomicI32 {
        &self.options.ip_multicast_ttl
    }

    #[inline]
    pub(crate) fn ip_multicast_loop(&self) -> &AtomicBool {
        &self.options.ip_multicast_loop
    }

    #[inline]
    pub(crate) fn so_oobinline_enabled(&self) -> &AtomicBool {
        &self.options.so_oobinline
    }

    #[inline]
    pub(crate) fn tcp_linger2_secs(&self) -> &AtomicI32 {
        &self.options.tcp_linger2_secs
    }

    #[inline]
    pub(crate) fn send_buf_size(&self) -> &AtomicUsize {
        &self.options.send_buf_size
    }

    #[inline]
    pub(crate) fn send_buf_size_loaded(&self) -> usize {
        self.options
            .send_buf_size
            .load(core::sync::atomic::Ordering::Relaxed)
    }

    #[inline]
    pub(crate) fn recv_buf_size_loaded(&self) -> usize {
        self.options
            .recv_buf_size
            .load(core::sync::atomic::Ordering::Relaxed)
    }

    pub(crate) fn update_send_buffer(&self, size: usize) -> Result<(), SystemError> {
        self.update_socket_buffer(size, true)
    }

    pub(crate) fn update_receive_buffer(&self, size: usize) -> Result<(), SystemError> {
        // The protocol's serial-number/window contract supports at most 1GiB.
        if size as u64 > (1u64 << 30) {
            return Err(SystemError::ENOBUFS);
        }
        self.update_socket_buffer(size, false)
    }

    fn update_socket_buffer(&self, size: usize, send: bool) -> Result<(), SystemError> {
        let mut recovery = crate::mm::allocation::AllocationRecoveryState::new();
        loop {
            // Domain lookup precedes even the task-only resize mutex.
            let creator = crate::cgroup::memory::object_for_task(&ProcessManager::current_pcb());
            let operation = self.resize_lock.lock();
            let capacity = {
                let inner = self.inner.read();
                match inner.as_ref() {
                    Some(inner::Inner::Closed(_) | inner::Inner::Listening(_)) | None => 0,
                    Some(inner) => inner
                        .with_socket(|socket| {
                            if send {
                                socket.send_capacity()
                            } else {
                                socket.recv_capacity()
                            }
                        })
                        .unwrap_or(0),
                }
            };
            let mut candidate = if capacity != 0 && size > capacity {
                match crate::net::socket::buffer::try_owned_bytes(&self.memory.sock, &creator, size)
                {
                    Ok(buffer) => Some(smoltcp::socket::tcp::SocketBuffer::from_owned(buffer)),
                    Err(error) => {
                        drop(operation);
                        error.recover(&mut recovery)?;
                        continue;
                    }
                }
            } else {
                None
            };
            let mut retired = None;
            let mut retry = false;
            let mut notify_write = false;
            {
                let mut writer = self.inner.write();
                if let Some(inner) = writer.as_mut() {
                    inner.with_data_socket_mut(|socket| {
                        let capacity = if send {
                            socket.send_capacity()
                        } else {
                            socket.recv_capacity()
                        };
                        if size > capacity {
                            let Some(prepared) = candidate.take() else {
                                retry = true;
                                return;
                            };
                            match if send {
                                socket.replace_prepared_send_buffer(prepared)
                            } else {
                                socket.replace_prepared_receive_buffer(prepared)
                            } {
                                Ok(old) => retired = Some(old),
                                Err(prepared) => {
                                    candidate = Some(prepared);
                                    retry = true;
                                    return;
                                }
                            }
                        }
                        // A shrink retains the real old stock and queued data;
                        // future send/send_slice admission uses the new limit.
                        if send {
                            assert!(socket.set_send_buffer_limit(size));
                            notify_write = socket.can_send();
                        } else {
                            assert!(socket.set_receive_buffer_limit(size));
                        }
                    });
                }
                if !retry {
                    if send {
                        if let Some(inner::Inner::Established(established)) = writer.as_mut() {
                            established.record_send_resize(notify_write);
                        } else {
                            notify_write = false;
                        }
                    }
                    let option = if send {
                        &self.options.send_buf_size
                    } else {
                        &self.options.recv_buf_size
                    };
                    option.store(size, core::sync::atomic::Ordering::Relaxed);
                }
            }
            drop(operation);
            drop(candidate);
            drop(retired);
            if !retry {
                // SO_SNDBUF can restore write space without another packet.
                // Dispatch only the write key, after dropping all resize locks.
                if notify_write {
                    use crate::filesystem::epoll::event_poll::EventPoll;
                    if let Err(err) = EventPoll::wakeup_epoll(
                        self.epoll_items.as_ref(),
                        EP::EPOLLOUT | EP::EPOLLWRNORM,
                    ) {
                        log::warn!("TCP write-space notification failed: {:?}", err);
                    }
                    // Readers and writers share this queue. Waking just a
                    // reader can leave writers asleep until another packet.
                    self.wait_queue.wake_all();
                } else {
                    self.wait_queue.wakeup(None);
                }
                return Ok(());
            }
        }
    }

    /// Applies congestion control setting to all applicable inner states.
    pub(crate) fn apply_congestion_control(&self, cc: smoltcp::socket::tcp::CongestionControl) {
        let mut writer = self.inner.write();
        {
            let mut current = self.options.congestion_control.lock_irqsave();
            // Rebuilding the same controller would discard the live congestion
            // window. A listener can also leave all of its pending slots alone.
            if *current == cc {
                return;
            }
            *current = cc;
        }
        if let Some(inner) = writer.as_mut() {
            inner.apply_inherited_option(|s| s.set_congestion_control(cc));
        }
    }

    #[inline]
    pub(super) fn shutdown_bits(&self) -> crate::net::socket::common::ShutdownBit {
        crate::net::socket::common::ShutdownBit::from_bits_truncate(
            self.shutdown.load(core::sync::atomic::Ordering::Relaxed),
        )
    }

    #[inline]
    pub(crate) fn is_recv_shutdown(&self) -> bool {
        self.shutdown_bits()
            .contains(crate::net::socket::common::ShutdownBit::SHUT_RD)
    }

    #[inline]
    pub(crate) fn is_send_shutdown(&self) -> bool {
        self.shutdown_bits()
            .contains(crate::net::socket::common::ShutdownBit::SHUT_WR)
    }

    pub(crate) fn send_timeout(&self) -> Option<crate::time::Duration> {
        let us = self
            .send_timeout_us()
            .load(core::sync::atomic::Ordering::Relaxed);
        if us == u64::MAX {
            None
        } else {
            Some(crate::time::Duration::from_micros(us))
        }
    }

    pub(crate) fn recv_timeout(&self) -> Option<crate::time::Duration> {
        let us = self
            .recv_timeout_us()
            .load(core::sync::atomic::Ordering::Relaxed);
        if us == u64::MAX {
            None
        } else {
            Some(crate::time::Duration::from_micros(us))
        }
    }

    pub fn netns(&self) -> Arc<NetNamespace> {
        self.netns.clone()
    }
}

impl core::ops::Deref for TcpSocket {
    type Target = TcpSocketData;

    fn deref(&self) -> &TcpSocketData {
        self.data.get()
    }
}
