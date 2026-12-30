//! TCP socket option handling.
//!
//! This module contains `TcpSocket` methods for setting socket options
//! at SOL_SOCKET, SOL_TCP, and SOL_IP levels.

use num_traits::{FromPrimitive, ToPrimitive};
use system_error::SystemError;

use super::constants;
use super::info;
use super::inner;
use crate::net::socket::inet::InetSocket;

use crate::libs::byte_parser;
use crate::net::socket::common::{parse_timeval_opt, write_timeval_opt, ShutdownBit};
use crate::net::socket::{AddressFamily, IpOption, PSO, PSOCK, PSOL};
use crate::process::cred::CAPFlags;
use crate::process::ProcessManager;

#[derive(Debug, Clone, Copy, PartialEq, Eq, FromPrimitive, ToPrimitive)]
pub enum Options {
    /// Turn off Nagle's algorithm.
    NoDelay = 1,
    /// Limit MSS.
    MaxSegment = 2,
    /// Never send partially complete segments.
    Cork = 3,
    /// Start keeplives after this period.
    KeepIdle = 4,
    /// Interval between keepalives.
    KeepIntvl = 5,
    /// Number of keepalives before death.
    KeepCnt = 6,
    /// Number of SYN retransmits.
    Syncnt = 7,
    /// Lifetime for orphaned FIN-WAIT-2 state.
    Linger2 = 8,
    /// Wake up listener only when data arrive.
    DeferAccept = 9,
    /// Bound advertised window
    WindowClamp = 10,
    /// Information about this connection.
    Info = 11,
    /// Block/reenable quick acks.
    QuickAck = 12,
    /// Congestion control algorithm.
    Congestion = 13,
    /// TCP MD5 Signature (RFC2385).
    Md5Sig = 14,
    /// Use linear timeouts for thin streams
    ThinLinearTimeouts = 16,
    /// Fast retrans. after 1 dupack.
    ThinDupack = 17,
    /// How long for loss retry before timeout.
    UserTimeout = 18,
    /// TCP sock is under repair right now.
    Repair = 19,
    RepairQueue = 20,
    QueueSeq = 21,
    #[allow(clippy::enum_variant_names)]
    RepairOptions = 22,
    /// Enable FastOpen on listeners
    FastOpen = 23,
    Timestamp = 24,
    /// Limit number of unsent bytes in write queue.
    NotSentLowat = 25,
    /// Get Congestion Control (optional) info.
    CCInfo = 26,
    /// Record SYN headers for new connections.
    SaveSyn = 27,
    /// Get SYN headers recorded for connection.
    SavedSyn = 28,
    /// Get/set window parameters.
    RepairWindow = 29,
    /// Attempt FastOpen with connect.
    FastOpenConnect = 30,
    /// Attach a ULP to a TCP connection.
    ULP = 31,
    /// TCP MD5 Signature with extensions.
    Md5SigExt = 32,
    /// Set the key for Fast Open(cookie).
    FastOpenKey = 33,
    /// Enable TFO without a TFO cookie.
    FastOpenNoCookie = 34,
    ZeroCopyReceive = 35,
    /// Notify bytes available to read as a cmsg on read.
    INQ = 36,
    /// delay outgoing packets by XX usec
    TxDelay = 37,
}

impl TryFrom<i32> for Options {
    type Error = system_error::SystemError;

    fn try_from(value: i32) -> Result<Self, Self::Error> {
        match <Self as FromPrimitive>::from_i32(value) {
            Some(p) => Ok(p),
            None => Err(Self::Error::EINVAL),
        }
    }
}

impl From<Options> for i32 {
    fn from(val: Options) -> Self {
        <Options as ToPrimitive>::to_i32(&val).unwrap()
    }
}

enum KeepAliveUpdate {
    Enabled(bool),
    Idle(i32),
}

/// TCP socket option setters.
impl super::TcpSocket {
    fn set_pmtu_discover_option(
        &self,
        version: smoltcp::wire::IpVersion,
        val: &[u8],
    ) -> Result<(), SystemError> {
        let value = byte_parser::read_i32(val)?;
        if !(0..=5).contains(&value) {
            return Err(SystemError::EINVAL);
        }
        // Same inner -> SocketSet order as bind/connect/passive-open setup.
        let mut guard = self.inner.write();
        let atomic = match version {
            smoltcp::wire::IpVersion::Ipv4 => &self.options.ip_mtu_discover,
            smoltcp::wire::IpVersion::Ipv6 => &self.options.ipv6_mtu_discover,
        };
        if let Some(state) = guard.as_mut() {
            match state {
                inner::Inner::Listening(listener) => {
                    listener.set_pmtu_discover(version, value as u8)
                }
                state => state.for_each_socket_mut(|socket| {
                    let family = socket
                        .local_endpoint()
                        .map_or(self.ip_version, |local| local.addr.version());
                    if family == version {
                        socket
                            .set_pmtu_discover(value as u8)
                            .expect("validated PMTU policy");
                    }
                }),
            }
        }
        atomic.store(value, core::sync::atomic::Ordering::Relaxed);
        Ok(())
    }

    /// Snapshot transport identity first, then resolve the current path after
    /// dropping protocol locks. Route lookup must never follow SocketSet locks.
    fn socket_path_mtu(&self) -> Result<usize, SystemError> {
        let (local, remote, required_oif, route_cookie) = {
            let guard = self.inner.read();
            let state = guard.as_ref().ok_or(SystemError::ENOTCONN)?;
            if !matches!(
                state,
                inner::Inner::Connecting(_) | inner::Inner::Established(_)
            ) {
                return Err(SystemError::ENOTCONN);
            }
            let (oif, cookie) = state
                .with_socket(|socket| (socket.bound_device(), socket.tx_route_cookie()))
                .ok_or(SystemError::ENOTCONN)?;
            (
                state.local_endpoint(),
                state
                    .transport_remote_endpoint()
                    .ok_or(SystemError::ENOTCONN)?,
                oif.map(core::num::NonZeroU32::get),
                cookie,
            )
        };
        let netns = self.netns();
        let (source, destination) = crate::net::icmp_error::routed_output_flow(
            &netns,
            local,
            remote,
            smoltcp::wire::IpProtocol::Tcp,
        );
        let router = netns.router();
        let routes = crate::net::route::lock_output_routes(router, netns.device_list());
        let route = crate::net::route::pmtu::lookup_output_route(
            &routes,
            required_oif,
            (local.addr, remote.addr),
            (source, destination),
            route_cookie,
        )
        .ok_or(SystemError::ENOTCONN)?;
        Ok(crate::net::route::pmtu::path_mtu(&netns, route, source, destination).path)
    }

    pub(super) fn set_ipv6_option(&self, name: usize, val: &[u8]) -> Result<(), SystemError> {
        use crate::net::socket::PIPV6;
        if self.ip_version != smoltcp::wire::IpVersion::Ipv6 {
            return Err(SystemError::ENOPROTOOPT);
        }
        match name {
            name if name == PIPV6::RECVERR as usize => {
                self.set_recv_error_policy(
                    smoltcp::wire::IpVersion::Ipv6,
                    byte_parser::read_i32(val)? != 0,
                );
                Ok(())
            }
            name if name == PIPV6::V6ONLY as usize => self.set_ipv6_only(val),
            name if name == PIPV6::MTU_DISCOVER as usize => {
                self.set_pmtu_discover_option(smoltcp::wire::IpVersion::Ipv6, val)
            }
            _ => Err(SystemError::ENOPROTOOPT),
        }
    }

    pub(super) fn get_ipv6_option(
        &self,
        name: usize,
        value: &mut [u8],
    ) -> Result<usize, SystemError> {
        use crate::net::socket::PIPV6;
        if self.ip_version != smoltcp::wire::IpVersion::Ipv6 {
            // IPv4 TCP delegates non-TCP getsockopt levels to ip_getsockopt,
            // which rejects non-SOL_IP levels with EOPNOTSUPP (Linux 6.6).
            // setsockopt deliberately retains its distinct ENOPROTOOPT errno.
            return Err(SystemError::EOPNOTSUPP_OR_ENOTSUP);
        }
        match name {
            name if name == PIPV6::RECVERR as usize => Self::write_i32_opt(
                value,
                i32::from(self.recv_error_policy(smoltcp::wire::IpVersion::Ipv6)),
            ),
            name if name == PIPV6::V6ONLY as usize => self.get_ipv6_only(value),
            name if name == PIPV6::MTU_DISCOVER as usize => {
                Self::write_atomic_i32(value, &self.options.ipv6_mtu_discover)
            }
            name if name == PIPV6::MTU as usize => {
                Self::write_i32_opt(value, self.socket_path_mtu()?.min(i32::MAX as usize) as i32)
            }
            _ => Err(SystemError::ENOPROTOOPT),
        }
    }

    pub(super) fn set_ipv6_only(&self, val: &[u8]) -> Result<(), SystemError> {
        if self.ip_version != smoltcp::wire::IpVersion::Ipv6 {
            return Err(SystemError::ENOPROTOOPT);
        }
        let value = byte_parser::read_i32(val)? != 0;
        let guard = self.inner.write();
        if !matches!(
            guard.as_ref(),
            Some(inner::Inner::Init(inner::Init::Unbound(_)))
        ) {
            return Err(SystemError::EINVAL);
        }
        self.options
            .ipv6_only
            .store(value, core::sync::atomic::Ordering::Relaxed);
        Ok(())
    }

    pub(super) fn get_ipv6_only(&self, value: &mut [u8]) -> Result<usize, SystemError> {
        if self.ip_version != smoltcp::wire::IpVersion::Ipv6 {
            return Err(SystemError::EOPNOTSUPP_OR_ENOTSUP);
        }
        Self::write_bool_opt_i32(value, &self.options.ipv6_only)
    }

    const MAX_TCP_KEEPIDLE: i32 = 32767;
    const MAX_TCP_KEEPINTVL: i32 = 32767;
    const MAX_TCP_KEEPCNT: i32 = 127;

    fn update_keepalive(&self, update: KeepAliveUpdate) {
        use core::sync::atomic::Ordering::Relaxed;

        let mut guard = self.inner.write();
        match update {
            KeepAliveUpdate::Enabled(on) => {
                if self.so_keepalive_enabled().swap(on, Relaxed) == on {
                    return;
                }
            }
            KeepAliveUpdate::Idle(seconds) => {
                self.tcp_keepidle_secs().store(seconds, Relaxed);
                if !self.so_keepalive_enabled().load(Relaxed) {
                    return;
                }
            }
        }
        let interval = self.so_keepalive_enabled().load(Relaxed).then(|| {
            smoltcp::time::Duration::from_secs(self.tcp_keepidle_secs().load(Relaxed) as u64)
        });
        let Some(inner) = guard.as_mut() else { return };
        if let inner::Inner::Listening(listener) = inner {
            listener.set_keepalive(interval);
            return;
        }
        let changed = inner.with_data_socket_mut(|socket| {
            socket.update_keep_alive(interval, crate::time::Instant::now().into())
        });
        if changed == Some(true) {
            let stack = inner.stack().cloned();
            drop(guard);
            if let Some(stack) = stack {
                stack.request_poll();
            }
        }
    }

    #[inline]
    fn set_bool_option(
        atomic: &core::sync::atomic::AtomicBool,
        val: &[u8],
        on_set: impl FnOnce(bool) -> Result<(), SystemError>,
    ) -> Result<(), SystemError> {
        let on = byte_parser::read_bool_flag(val)?;
        atomic.store(on, core::sync::atomic::Ordering::Relaxed);
        on_set(on)
    }

    #[inline]
    fn write_bool_opt_u32(
        value: &mut [u8],
        atomic: &core::sync::atomic::AtomicBool,
    ) -> Result<usize, SystemError> {
        let v = if atomic.load(core::sync::atomic::Ordering::Relaxed) {
            1
        } else {
            0
        };
        Self::write_u32_opt(value, v)
    }

    #[inline]
    fn write_bool_opt_i32(
        value: &mut [u8],
        atomic: &core::sync::atomic::AtomicBool,
    ) -> Result<usize, SystemError> {
        let v = if atomic.load(core::sync::atomic::Ordering::Relaxed) {
            1
        } else {
            0
        };
        Self::write_i32_opt(value, v)
    }

    /// Helper to write a u32 value to an option buffer.
    #[inline]
    fn write_u32_opt(value: &mut [u8], v: u32) -> Result<usize, SystemError> {
        Ok(crate::net::socket::common::write_u32_getsockopt(value, v))
    }

    /// Helper to write an i32 value to an option buffer.
    #[inline]
    fn write_i32_opt(value: &mut [u8], v: i32) -> Result<usize, SystemError> {
        Ok(crate::net::socket::common::write_i32_getsockopt(value, v))
    }

    /// Helper to write a linger struct (two i32 fields) to an option buffer.
    #[inline]
    fn write_linger_opt(value: &mut [u8], onoff: i32, linger: i32) -> Result<usize, SystemError> {
        Ok(crate::net::socket::common::write_linger_getsockopt(
            value, onoff, linger,
        ))
    }

    /// Helper to read an atomic usize value and write as u32 to an option buffer.
    #[inline]
    fn write_atomic_usize_as_u32(
        value: &mut [u8],
        atomic: &core::sync::atomic::AtomicUsize,
    ) -> Result<usize, SystemError> {
        let v = atomic.load(core::sync::atomic::Ordering::Relaxed);
        Self::write_u32_opt(value, v as u32)
    }

    /// Helper to read an atomic i32 value and write to an option buffer.
    #[inline]
    fn write_atomic_i32(
        value: &mut [u8],
        atomic: &core::sync::atomic::AtomicI32,
    ) -> Result<usize, SystemError> {
        let v = atomic.load(core::sync::atomic::Ordering::Relaxed);
        Self::write_i32_opt(value, v)
    }

    /// Helper to get a socket property with a default for closed/uninitialized states.
    ///
    /// This pattern is repeated when getting socket options that need to handle
    /// cases where the socket is closed or not yet initialized.
    #[inline]
    fn with_socket_property<F, R>(&self, default: R, f: F) -> R
    where
        F: FnOnce(&inner::Inner) -> R,
    {
        match self.inner.read().as_ref() {
            Some(inner::Inner::Closed(_)) | None => default,
            Some(inner) => f(inner),
        }
    }

    #[inline]
    fn effective_sockbuf_bytes(requested: usize, min: usize, max: usize) -> usize {
        requested.saturating_mul(2).clamp(min, max)
    }

    #[inline]
    fn effective_sockbuf_bytes_force(requested: usize, min: usize) -> usize {
        let max_val = (i32::MAX as usize) / 2;
        let requested = requested.min(max_val);
        requested.saturating_mul(2).max(min)
    }

    /// Sets a SOL_SOCKET option.
    pub(super) fn set_socket_option(&self, opt: PSO, val: &[u8]) -> Result<(), SystemError> {
        match opt {
            PSO::BINDTODEVICE => {
                let mut inner = self.inner.write();
                let mut update = self.device_binding.prepare_update(&self.netns, val)?;
                let device = update
                    .target_iface()
                    .and_then(|iface| core::num::NonZeroU32::new(iface.nic_id() as u32));
                match inner.as_mut().expect("TCP state is present") {
                    inner::Inner::Listening(listener) => {
                        listener.set_bound_device(device, self.listener_options());
                        update.commit();
                    }
                    inner::Inner::Closed(_) => update.commit(),
                    state => state.for_each_socket_mut(|socket| {
                        socket.set_bound_device(device);
                        // Commit before releasing the transport lock. A close
                        // may then fall back to the descriptor binding.
                        update.commit();
                    }),
                }
                Ok(())
            }
            PSO::SNDTIMEO_OLD | PSO::SNDTIMEO_NEW => {
                let d = parse_timeval_opt(val)?;
                let us = d.map(|v| v.total_micros()).unwrap_or(u64::MAX);
                self.send_timeout_us()
                    .store(us, core::sync::atomic::Ordering::Relaxed);
                Ok(())
            }
            PSO::RCVTIMEO_OLD | PSO::RCVTIMEO_NEW => {
                let d = parse_timeval_opt(val)?;
                let us = d.map(|v| v.total_micros()).unwrap_or(u64::MAX);
                self.recv_timeout_us()
                    .store(us, core::sync::atomic::Ordering::Relaxed);
                Ok(())
            }
            PSO::TIMESTAMP_OLD | PSO::TIMESTAMP_NEW => {
                Self::set_bool_option(self.so_timestamp_enabled(), val, |_| Ok(()))
            }
            PSO::SNDBUF | PSO::SNDBUFFORCE => {
                let requested = byte_parser::read_u32(val)? as usize;
                if matches!(opt, PSO::SNDBUFFORCE) {
                    let cred = ProcessManager::current_cred();
                    if !cred.has_capability(CAPFlags::CAP_NET_ADMIN) {
                        return Err(SystemError::EPERM);
                    }
                }
                let size = if matches!(opt, PSO::SNDBUFFORCE) {
                    Self::effective_sockbuf_bytes_force(requested, constants::SOCK_MIN_SNDBUF)
                } else {
                    let requested = requested.min(constants::MAX_SOCKET_BUFFER);
                    Self::effective_sockbuf_bytes(
                        requested,
                        constants::SOCK_MIN_SNDBUF,
                        constants::MAX_SOCKET_BUFFER,
                    )
                };
                self.update_send_buffer(size)
            }
            PSO::RCVBUF | PSO::RCVBUFFORCE => {
                let requested = byte_parser::read_u32(val)? as usize;
                if matches!(opt, PSO::RCVBUFFORCE) {
                    let cred = ProcessManager::current_cred();
                    if !cred.has_capability(CAPFlags::CAP_NET_ADMIN) {
                        return Err(SystemError::EPERM);
                    }
                }
                let size = if matches!(opt, PSO::RCVBUFFORCE) {
                    Self::effective_sockbuf_bytes_force(requested, constants::SOCK_MIN_RCVBUF)
                } else {
                    let requested = requested.min(constants::MAX_SOCKET_BUFFER);
                    Self::effective_sockbuf_bytes(
                        requested,
                        constants::SOCK_MIN_RCVBUF,
                        constants::MAX_SOCKET_BUFFER,
                    )
                };
                self.update_receive_buffer(size)
            }
            PSO::ATTACH_FILTER => {
                self.so_filter_attached()
                    .store(true, core::sync::atomic::Ordering::Relaxed);
                Ok(())
            }
            PSO::DETACH_FILTER => {
                if self
                    .so_filter_attached()
                    .swap(false, core::sync::atomic::Ordering::Relaxed)
                {
                    Ok(())
                } else {
                    Err(SystemError::ENOENT)
                }
            }
            PSO::KEEPALIVE => {
                self.update_keepalive(KeepAliveUpdate::Enabled(byte_parser::read_bool_flag(val)?));
                Ok(())
            }
            PSO::REUSEADDR => {
                self.port_owner
                    .set_reuse_addr(byte_parser::read_i32(val)? != 0);
                Ok(())
            }
            PSO::REUSEPORT => {
                let value = byte_parser::read_i32(val)? != 0;
                let inner = self.inner.write();
                self.port_owner.set_reuse_port(value);
                if matches!(inner.as_ref(), Some(super::inner::Inner::Listening(_))) {
                    self.netns
                        .tcp_stack()
                        .set_listener_reuseport(self.port_owner.poll_id(), value);
                }
                Ok(())
            }
            PSO::BROADCAST => Self::set_bool_option(self.so_broadcast(), val, |_| Ok(())),
            PSO::PASSCRED => Self::set_bool_option(self.so_passcred(), val, |_| Ok(())),
            PSO::NO_CHECK => Self::set_bool_option(self.so_no_check(), val, |_| Ok(())),
            PSO::LINGER => {
                if val.len() < 8 {
                    return Err(SystemError::EINVAL);
                }
                let l_onoff = i32::from_ne_bytes([val[0], val[1], val[2], val[3]]);
                let l_linger = i32::from_ne_bytes([val[4], val[5], val[6], val[7]]);
                let on = if l_onoff != 0 { 1 } else { 0 };
                self.linger_onoff()
                    .store(on, core::sync::atomic::Ordering::Relaxed);
                if on != 0 {
                    let v = if l_linger < 0 { i32::MAX } else { l_linger };
                    self.linger_linger()
                        .store(v, core::sync::atomic::Ordering::Relaxed);
                }
                Ok(())
            }
            PSO::RCVLOWAT => {
                let mut v = byte_parser::read_i32(val)?;
                if v < 0 {
                    v = i32::MAX;
                } else if v == 0 {
                    v = 1;
                }
                self.options
                    .rcvlowat
                    .store(v, core::sync::atomic::Ordering::Relaxed);
                Ok(())
            }
            PSO::OOBINLINE => {
                let enabled = byte_parser::read_bool_flag(val)?;
                let mut inner = self.inner.write();
                self.so_oobinline_enabled()
                    .store(enabled, core::sync::atomic::Ordering::Relaxed);
                if let Some(inner) = inner.as_mut() {
                    inner.apply_inherited_option(|socket| socket.set_urgent_inline(enabled));
                }
                drop(inner);
                self.notify();
                Ok(())
            }
            _ => Ok(()), // Accept and ignore other SOL_SOCKET options
        }
    }

    /// Sets a SOL_IP option.
    pub(super) fn set_ip_option(&self, opt: IpOption, val: &[u8]) -> Result<(), SystemError> {
        match opt {
            IpOption::RECVERR => {
                self.set_recv_error_policy(
                    smoltcp::wire::IpVersion::Ipv4,
                    byte_parser::read_i32(val)? != 0,
                );
                Ok(())
            }
            IpOption::MTU_DISCOVER => {
                self.set_pmtu_discover_option(smoltcp::wire::IpVersion::Ipv4, val)
            }
            IpOption::MULTICAST_TTL => {
                let v = byte_parser::read_i32(val)?;
                if !(0..=255).contains(&v) {
                    return Err(SystemError::EINVAL);
                }
                self.ip_multicast_ttl()
                    .store(v, core::sync::atomic::Ordering::Relaxed);
                Ok(())
            }
            IpOption::MULTICAST_LOOP => {
                Self::set_bool_option(self.ip_multicast_loop(), val, |_| Ok(()))
            }
            _ => Ok(()), // Ignore unsupported IP options
        }
    }

    /// Sets a SOL_TCP option.
    pub(super) fn set_tcp_option(&self, opt: Options, val: &[u8]) -> Result<(), SystemError> {
        match opt {
            Options::NoDelay => {
                self.set_nodelay(byte_parser::read_bool_flag(val)?);
                Ok(())
            }
            Options::KeepIdle => {
                let v = byte_parser::read_i32(val)?;
                if !(1..=Self::MAX_TCP_KEEPIDLE).contains(&v) {
                    return Err(SystemError::EINVAL);
                }
                self.update_keepalive(KeepAliveUpdate::Idle(v));
                Ok(())
            }
            Options::KeepIntvl => {
                let v = byte_parser::read_i32(val)?;
                if !(1..=Self::MAX_TCP_KEEPINTVL).contains(&v) {
                    return Err(SystemError::EINVAL);
                }
                self.tcp_keepintvl_secs()
                    .store(v, core::sync::atomic::Ordering::Relaxed);
                Ok(())
            }
            Options::KeepCnt => {
                let v = byte_parser::read_i32(val)?;
                if !(1..=Self::MAX_TCP_KEEPCNT).contains(&v) {
                    return Err(SystemError::EINVAL);
                }
                self.tcp_keepcnt()
                    .store(v, core::sync::atomic::Ordering::Relaxed);
                Ok(())
            }
            Options::INQ => Self::set_bool_option(self.tcp_inq_enabled(), val, |_| Ok(())),
            Options::QuickAck => {
                let value = byte_parser::read_i32(val)?;
                let mut guard = self.inner.write();
                let mut enabled = value != 0;
                let mut stack = None;
                if enabled {
                    if let Some(inner) = guard.as_mut() {
                        if inner.with_data_socket_mut(|socket| socket.request_quick_ack())
                            == Some(true)
                        {
                            // Linux returns to ping-pong mode after an even-valued push.
                            enabled = value & 1 != 0;
                            stack = inner.stack().cloned();
                        }
                    }
                }
                self.tcp_quickack_enabled()
                    .store(enabled, core::sync::atomic::Ordering::Relaxed);
                drop(guard);
                // Polling may synchronously notify this same socket.
                if let Some(stack) = stack {
                    stack.poll();
                }
                Ok(())
            }
            Options::Cork => {
                self.set_cork(byte_parser::read_bool_flag(val)?);
                Ok(())
            }
            Options::Congestion => {
                let s = byte_parser::read_string(val)?;
                let cc = match s {
                    "reno" => smoltcp::socket::tcp::CongestionControl::Reno,
                    "cubic" => smoltcp::socket::tcp::CongestionControl::Cubic,
                    _ => return Err(SystemError::ENOENT),
                };
                self.apply_congestion_control(cc);
                Ok(())
            }
            // The copy layer accepts TCP_ULP's bounded string ABI, but no ULP
            // registry or attachment mechanism exists yet. Linux reports
            // ENOENT when the requested ULP cannot be found; never claim that
            // an unsupported transport transform was installed.
            Options::ULP => Err(SystemError::ENOENT),
            Options::MaxSegment => {
                let v = byte_parser::read_u32(val)?;
                if !(constants::TCP_MIN_MSS..=constants::MAX_TCP_WINDOW).contains(&v) {
                    return Err(SystemError::EINVAL);
                }
                self.tcp_max_seg()
                    .store(v as usize, core::sync::atomic::Ordering::Relaxed);
                Ok(())
            }
            Options::DeferAccept => {
                let v = byte_parser::read_i32(val)?.max(0);
                self.tcp_defer_accept()
                    .store(v, core::sync::atomic::Ordering::Relaxed);
                Ok(())
            }
            Options::Syncnt => {
                let v = byte_parser::read_i32(val)?;
                if !(1..=127).contains(&v) {
                    return Err(SystemError::EINVAL);
                }
                self.tcp_syncnt()
                    .store(v, core::sync::atomic::Ordering::Relaxed);
                Ok(())
            }
            Options::WindowClamp => {
                let v = byte_parser::read_u32(val)?;
                let v = if v == 0 {
                    let is_closed = matches!(
                        self.inner.read().as_ref(),
                        Some(inner::Inner::Init(_)) | None
                    );
                    if !is_closed {
                        return Err(SystemError::EINVAL);
                    }
                    0
                } else {
                    // 当 TCP_WINDOW_CLAMP < (min SO_RCVBUF)/2 时，应当被提升到 (min SO_RCVBUF)/2。
                    //
                    // Linux 中 TCP_WINDOW_CLAMP 最小值由 SOCK_MIN_RCVBUF/2 决定，
                    // DragonOS 同样用 SOCK_MIN_RCVBUF/2（与 TCP_SKB_MIN_TRUESIZE 保持一致）表达该下限。
                    let min_window_clamp = (constants::SOCK_MIN_RCVBUF / 2) as u32;
                    v.max(min_window_clamp)
                };
                self.tcp_window_clamp()
                    .store(v as usize, core::sync::atomic::Ordering::Relaxed);
                Ok(())
            }
            Options::UserTimeout => {
                let v = byte_parser::read_i32(val)?;
                if v < 0 {
                    return Err(SystemError::EINVAL);
                }
                self.tcp_user_timeout()
                    .store(v, core::sync::atomic::Ordering::Relaxed);
                Ok(())
            }
            Options::Linger2 => {
                let v = byte_parser::read_i32(val)?;
                let v = if v < 0 {
                    -1
                } else {
                    v.min(constants::TCP_FIN_TIMEOUT_MAX)
                };
                self.tcp_linger2_secs()
                    .store(v, core::sync::atomic::Ordering::Relaxed);
                Ok(())
            }
            _ => Ok(()), // Silently ignore unsupported TCP options
        }
    }

    /// Gets a SOL_SOCKET option.
    pub(super) fn get_socket_option(
        &self,
        opt: PSO,
        value: &mut [u8],
    ) -> Result<usize, SystemError> {
        match opt {
            PSO::BINDTODEVICE => {
                let _state = self.inner.read();
                self.device_binding.get(&self.netns, value)
            }
            PSO::ACCEPTCONN => {
                let shutdown = self.shutdown.load(core::sync::atomic::Ordering::Acquire);
                let is_listening = self.is_listening();
                // shutdown(SHUT_RD) on a listening socket stops it from being a listener (SO_ACCEPTCONN=0).
                let v = if is_listening && (shutdown & ShutdownBit::SHUT_RD.bits() as usize) == 0 {
                    1i32
                } else {
                    0i32
                };
                Self::write_i32_opt(value, v)
            }
            PSO::ERROR => {
                let err = self
                    .take_socket_option_error()
                    .map(|error| -error.to_posix_errno())
                    .unwrap_or(0);
                self.update_events();
                Self::write_i32_opt(value, err)
            }
            PSO::TYPE => Self::write_i32_opt(value, PSOCK::Stream as i32),
            PSO::DOMAIN => {
                let domain = match self.ip_version {
                    smoltcp::wire::IpVersion::Ipv6 => AddressFamily::INet6,
                    smoltcp::wire::IpVersion::Ipv4 => AddressFamily::INet,
                };
                Self::write_i32_opt(value, domain as i32)
            }
            PSO::PROTOCOL => Self::write_i32_opt(value, PSOL::TCP as i32),
            PSO::SNDTIMEO_OLD | PSO::SNDTIMEO_NEW => {
                let us = self
                    .send_timeout_us()
                    .load(core::sync::atomic::Ordering::Relaxed);
                let us = if us == u64::MAX { 0 } else { us };
                Ok(write_timeval_opt(value, us))
            }
            PSO::RCVTIMEO_OLD | PSO::RCVTIMEO_NEW => {
                let us = self
                    .recv_timeout_us()
                    .load(core::sync::atomic::Ordering::Relaxed);
                let us = if us == u64::MAX { 0 } else { us };
                Ok(write_timeval_opt(value, us))
            }
            PSO::RCVLOWAT => {
                let v = self
                    .options
                    .rcvlowat
                    .load(core::sync::atomic::Ordering::Relaxed);
                Self::write_i32_opt(value, v)
            }
            PSO::KEEPALIVE => Self::write_bool_opt_i32(value, self.so_keepalive_enabled()),
            PSO::REUSEADDR => Self::write_i32_opt(value, i32::from(self.port_owner.reuse_addr())),
            PSO::REUSEPORT => Self::write_i32_opt(value, i32::from(self.port_owner.reuse_port())),
            PSO::BROADCAST => Self::write_bool_opt_i32(value, self.so_broadcast()),
            PSO::PASSCRED => Self::write_bool_opt_i32(value, self.so_passcred()),
            PSO::NO_CHECK => Self::write_bool_opt_i32(value, self.so_no_check()),
            PSO::OOBINLINE => Self::write_bool_opt_i32(value, self.so_oobinline_enabled()),
            PSO::LINGER => {
                let on = self
                    .linger_onoff()
                    .load(core::sync::atomic::Ordering::Relaxed);
                let linger = self
                    .linger_linger()
                    .load(core::sync::atomic::Ordering::Relaxed);
                Self::write_linger_opt(value, on, linger)
            }
            _ => {
                // Most SOL_SOCKET options are handled by sys_getsockopt directly.
                Err(SystemError::ENOPROTOOPT)
            }
        }
    }

    /// Gets a SOL_IP option.
    pub(super) fn get_ip_option(
        &self,
        opt: IpOption,
        value: &mut [u8],
    ) -> Result<usize, SystemError> {
        match opt {
            IpOption::RECVERR => Self::write_i32_opt(
                value,
                i32::from(self.recv_error_policy(smoltcp::wire::IpVersion::Ipv4)),
            ),
            IpOption::MTU_DISCOVER => Self::write_atomic_i32(value, self.ip_mtu_discover()),
            IpOption::MTU => {
                Self::write_i32_opt(value, self.socket_path_mtu()?.min(i32::MAX as usize) as i32)
            }
            IpOption::MULTICAST_TTL => Self::write_atomic_i32(value, self.ip_multicast_ttl()),
            IpOption::MULTICAST_LOOP => Self::write_bool_opt_i32(value, self.ip_multicast_loop()),
            _ => Err(SystemError::ENOPROTOOPT),
        }
    }

    /// Gets a SOL_TCP option.
    pub(super) fn get_tcp_option(
        &self,
        opt: Options,
        value: &mut [u8],
    ) -> Result<usize, SystemError> {
        match opt {
            Options::NoDelay => {
                let nagle_enabled = self
                    .options
                    .nagle_enabled
                    .load(core::sync::atomic::Ordering::Relaxed);
                let nodelay: u32 = if nagle_enabled { 0 } else { 1 };
                Self::write_u32_opt(value, nodelay)
            }
            Options::INQ => Self::write_bool_opt_u32(value, self.tcp_inq_enabled()),
            Options::QuickAck => Self::write_bool_opt_u32(value, self.tcp_quickack_enabled()),
            Options::Cork => Self::write_i32_opt(value, i32::from(self.cork_enabled())),
            Options::Congestion => {
                let cc_name = *self.options.congestion_control.lock_irqsave();

                let name = match cc_name {
                    smoltcp::socket::tcp::CongestionControl::Reno => "reno",
                    smoltcp::socket::tcp::CongestionControl::Cubic => "cubic",
                    _ => "reno",
                };

                let name_bytes = name.as_bytes();
                // Linux TCP_CA_NAME_MAX is 16
                let max_len = 16;
                let len = core::cmp::min(value.len(), max_len);

                // Fill with 0
                value[..len].fill(0);
                // Copy name
                let copy_len = core::cmp::min(len, name_bytes.len());
                value[..copy_len].copy_from_slice(&name_bytes[..copy_len]);

                Ok(len)
            }
            Options::MaxSegment => Self::write_atomic_usize_as_u32(value, self.tcp_max_seg()),
            Options::DeferAccept => Self::write_atomic_i32(value, self.tcp_defer_accept()),
            Options::Syncnt => Self::write_atomic_i32(value, self.tcp_syncnt()),
            Options::KeepIdle => Self::write_atomic_i32(value, self.tcp_keepidle_secs()),
            Options::KeepIntvl => Self::write_atomic_i32(value, self.tcp_keepintvl_secs()),
            Options::KeepCnt => Self::write_atomic_i32(value, self.tcp_keepcnt()),
            Options::WindowClamp => Self::write_atomic_usize_as_u32(value, self.tcp_window_clamp()),
            Options::UserTimeout => Self::write_atomic_i32(value, self.tcp_user_timeout()),
            Options::Linger2 => {
                let stored = self
                    .tcp_linger2_secs()
                    .load(core::sync::atomic::Ordering::Relaxed);
                let v = if stored < 0 {
                    -1
                } else if stored == 0 {
                    constants::TCP_FIN_TIMEOUT_DEFAULT
                } else {
                    stored
                };
                Self::write_i32_opt(value, v)
            }
            Options::Info => self.get_tcp_info(value),
            _ => Err(SystemError::ENOPROTOOPT),
        }
    }

    /// Get TCP_INFO for this socket.
    fn get_tcp_info(&self, value: &mut [u8]) -> Result<usize, SystemError> {
        use info::TcpInfoCollector;

        // For closed/unconnected sockets, return default info
        let info = self.with_socket_property(info::PosixTcpInfo::default(), |inner| {
            inner
                .with_socket(|socket| TcpInfoCollector::new(socket).collect())
                .unwrap_or_else(|| {
                    let mut info = info::PosixTcpInfo::default();
                    if matches!(inner, super::inner::Inner::Listening(_)) {
                        info.tcpi_state = info::TcpState::Listen as u8;
                    }
                    info
                })
        });

        // Copy the info struct to the output buffer
        let info_bytes = unsafe {
            core::slice::from_raw_parts(
                &info as *const info::PosixTcpInfo as *const u8,
                core::mem::size_of::<info::PosixTcpInfo>(),
            )
        };

        let len = core::cmp::min(value.len(), info_bytes.len());
        if len > 0 {
            value[..len].copy_from_slice(&info_bytes[..len]);
        }

        Ok(len)
    }
}
