use alloc::sync::Arc;
use alloc::vec::Vec;
use core::sync::atomic::AtomicUsize;
use system_error::SystemError;

use crate::filesystem::vfs::iov::IoVecs;
use crate::filesystem::vfs::{fasync::FAsyncItems, InodeId};
use crate::libs::wait_queue::WaitQueue;
use crate::mm::MemoryManagementArch;
use crate::net::socket::common::EPollItems;
use crate::net::socket::posix::IpOption;
use crate::net::socket::unix::utils::{CmsgBuffer, SOL_SOCKET};
use crate::net::socket::{
    common::ShutdownBit, endpoint::Endpoint, Socket, SocketInodeMetadata, PMSG, PSO, PSOL,
};
use crate::time::syscall::PosixTimeval;

mod bound;
mod constants;
mod icmp_error;
mod info;
mod inner;
mod option;
mod registration;
mod snapshot;
pub(crate) use snapshot::TcpRow;
mod urgent;
pub use option::Options as TcpOption;
use option::Options;

use super::{InetSocket, TcpPoll, UNSPECIFIED_LOCAL_ENDPOINT_V4};

type EP = crate::filesystem::epoll::EPollEventType;

mod events;
mod io;
use crate::net::socket::recv_buffer::{ReceiveAttempt, RecvBuffer};
use crate::net::socket::recv_timeout::ReceiveTimeout;
pub(crate) use io::CorkBuffer;
use io::{TcpPeekCursor, TcpReceiveTarget};
mod lifecycle;
mod poll_util;
mod stream_core;

pub use stream_core::TcpSocket;

impl TcpSocket {
    fn recv_with_target(
        &self,
        target: &mut TcpReceiveTarget<'_, '_>,
        flags: PMSG,
    ) -> Result<usize, SystemError> {
        let nonblock = self.is_nonblock() || flags.contains(PMSG::DONTWAIT);
        let mut timeout = ReceiveTimeout::new(self.recv_timeout());
        let waitall = flags.contains(PMSG::WAITALL);
        let mut cursor = TcpPeekCursor::default();
        let mut total_read = 0usize;

        let ret = loop {
            match self.try_recv_target(target, total_read, flags, &mut cursor) {
                Ok(ReceiveAttempt::NeedBuffer(required)) => {
                    // No protocol bytes have been consumed; all receive and
                    // SocketSet guards were released by the admission attempt.
                    if let Err(error) = target.prepare(required) {
                        break if total_read > 0 {
                            Ok(total_read)
                        } else {
                            Err(error)
                        };
                    }
                    continue;
                }
                Ok(ReceiveAttempt::Ready(n)) => {
                    total_read += n;
                    if cursor.boundary {
                        break Ok(total_read);
                    }
                    if n == 0 {
                        // EOF or no more bytes available.
                        break Ok(total_read);
                    }
                    if total_read == target.len() {
                        break Ok(total_read);
                    }
                    // A bounded PEEK staging window is not a protocol short
                    // read. Keep copying queued suffixes; only a real EAGAIN
                    // decides whether this call may wait for more data.
                    if !flags.contains(PMSG::PEEK) && (nonblock || !waitall) {
                        break Ok(total_read);
                    }
                    continue;
                }
                Err(SystemError::EAGAIN_OR_EWOULDBLOCK) => {
                    if nonblock {
                        break if total_read > 0 {
                            Ok(total_read)
                        } else {
                            Err(SystemError::EAGAIN_OR_EWOULDBLOCK)
                        };
                    }
                    if total_read > 0 && !waitall {
                        break Ok(total_read);
                    }
                    // Poll in a loop until no more events. This is critical for loopback:
                    // - Poll 1: TX sends data to loopback queue, RX processes existing packets
                    // - Poll 2: RX processes the data we just transmitted (loopback roundtrip)
                    // Without this loop, we'd wait for the poll thread to complete the roundtrip.
                    if let Some(iface) = self.stack_poll_snapshot() {
                        poll_util::poll_stack_batch(iface.as_ref());
                    }
                    let wait_ret = timeout
                        .wait_io(&self.wait_queue, || self.recv_target_ready(flags, &cursor));
                    cursor.waited();
                    if let Err(e) = wait_ret {
                        if total_read > 0 {
                            break Ok(total_read);
                        }
                        break Err(e);
                    }
                }
                Err(e) => {
                    if total_read > 0 {
                        break Ok(total_read);
                    }
                    break Err(e);
                }
            }
        };

        if let Ok(n) = ret {
            if n > 0 {
                self.notify();
            }
        }
        ret
    }

    /// Shared scalar/vectored receive-source admission and protected payload
    /// policy; recvmsg adapts error-queue and urgent ancillary output.
    fn recv_user_buffer(
        &self,
        buffer: &mut crate::syscall::user_buffer::UserBuffer<'_>,
        flags: PMSG,
    ) -> Result<usize, SystemError> {
        if flags.contains(PMSG::OOB) {
            return self.recv_urgent_to_user(buffer, flags);
        }
        if flags.contains(PMSG::TRUNC) {
            self.recv_with_target(&mut TcpReceiveTarget::Discard(buffer.len()), flags)
        } else if flags.contains(PMSG::PEEK) {
            self.recv_with_target(
                &mut TcpReceiveTarget::Peek {
                    user_buffer: buffer,
                    staging: RecvBuffer::default(),
                },
                flags,
            )
        } else {
            self.recv_to_user_buffer_impl(
                buffer,
                self.is_nonblock() || flags.contains(PMSG::DONTWAIT),
                flags.contains(PMSG::WAITALL),
            )
        }
    }

    fn send_with_progress(
        &self,
        buffer: &[u8],
        flags: PMSG,
        report_error: bool,
    ) -> Result<usize, SystemError> {
        if buffer.is_empty() {
            // Linux 语义：write(fd, "", 0) / send(fd, ..., 0) 直接返回 0。
            return Ok(0);
        }

        if self.is_nonblock() || flags.contains(PMSG::DONTWAIT) {
            let mut ret = self.try_send(buffer, flags, report_error);
            // Drain pending ACKs before reporting a full loopback send buffer,
            // so the caller does not immediately see a stale POLLOUT transition.
            if ret == Err(SystemError::EAGAIN_OR_EWOULDBLOCK) {
                if let Some(stack) = self.stack_poll_snapshot() {
                    poll_util::poll_stack_batch(stack.as_ref());
                    ret = self.try_send(buffer, flags, report_error);
                }
            }
            if let Ok(n) = ret {
                if n > 0 {
                    self.notify();
                }
            }
            return ret;
        }

        // Linux 语义（tcp_sendmsg）：阻塞发送会尽量持续发送直到：
        // 1) 请求数据全部写入；或
        // 2) 在尚未写入任何字节前遇到错误（返回错误）；或
        // 3) 已写入部分数据后遇到错误/中断（返回短写）。
        let mut total_sent = 0usize;

        while total_sent < buffer.len() {
            match self.try_send(
                &buffer[total_sent..],
                flags,
                report_error && total_sent == 0,
            ) {
                Ok(n) => {
                    if n == 0 {
                        if total_sent > 0 {
                            break;
                        }
                        return Err(SystemError::EAGAIN_OR_EWOULDBLOCK);
                    }
                    total_sent += n;
                    self.notify();
                    continue;
                }
                Err(SystemError::EAGAIN_OR_EWOULDBLOCK) => {
                    // loopback 场景需要把协议栈推进到“真正可写/不可写”的稳定状态，避免丢唤醒。
                    if let Some(iface) = self.stack_poll_snapshot() {
                        poll_util::poll_stack_batch(iface.as_ref());
                    }

                    // 与 recv/connect 同理，不能只看缓存事件位；等待前需要主动刷新。
                    let events = self.check_io_event();
                    if events.intersects(EP::EPOLLOUT | EP::EPOLLHUP | EP::EPOLLERR) {
                        continue;
                    }

                    let wait_ret = self.wait_queue.wait_event_io_interruptible_timeout(
                        || {
                            self.check_io_event()
                                .intersects(EP::EPOLLOUT | EP::EPOLLHUP | EP::EPOLLERR)
                        },
                        self.send_timeout(),
                    );
                    if let Err(e) = wait_ret {
                        if total_sent > 0 {
                            break;
                        }
                        return Err(e);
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

        Ok(total_sent)
    }

    /// Keep on-wire IPv4 addresses internally, and preserve AF_INET6 at the
    /// sockaddr ABI boundary for mapped connections accepted by dual-stack TCP.
    fn name_endpoint(&self, mut endpoint: smoltcp::wire::IpEndpoint) -> Endpoint {
        if self.ip_version == smoltcp::wire::IpVersion::Ipv6 {
            if let smoltcp::wire::IpAddress::Ipv4(addr) = endpoint.addr {
                endpoint.addr = smoltcp::wire::IpAddress::Ipv6(addr.to_ipv6_mapped());
            }
        }
        Endpoint::ip(
            crate::net::socket::endpoint::InetEndpoint::from(endpoint)
                .with_scope(self.device_binding.ifindex() as u32),
        )
    }
}

impl Socket for TcpSocket {
    fn bind_endpoint_from_user(
        &self,
        addr: *const crate::net::posix::SockAddr,
        len: u32,
    ) -> Result<Endpoint, SystemError> {
        super::common::bind::endpoint_from_user_preserving_mapped(addr, len, self.ip_version)
    }
    fn endpoint_from_user(
        &self,
        addr: *const crate::net::posix::SockAddr,
        len: u32,
    ) -> Result<Endpoint, SystemError> {
        crate::net::posix::SockAddr::to_endpoint_preserving_mapped(addr, len)
    }

    fn netns(&self) -> Arc<crate::process::namespace::net_namespace::NetNamespace> {
        TcpSocket::netns(self)
    }

    fn fsnotify_watch_counter(&self) -> &AtomicUsize {
        &self.fsnotify_watches
    }

    fn set_nonblocking(&self, nonblocking: bool) {
        self.nonblock
            .store(nonblocking, core::sync::atomic::Ordering::Relaxed);
    }

    fn recvfrom_addr_behavior(&self, flags: PMSG) -> crate::net::socket::RecvFromAddrBehavior {
        // Extended errors report the original destination. Keep the ordinary
        // stream adapter's existing ignored-address contract independent.
        if flags.contains(PMSG::ERRQUEUE) {
            crate::net::socket::RecvFromAddrBehavior::Write
        } else {
            crate::net::socket::RecvFromAddrBehavior::Ignore
        }
    }

    fn open_file_counter(&self) -> &AtomicUsize {
        &self.open_files
    }

    fn wait_queue(&self) -> &WaitQueue {
        &self.wait_queue
    }

    fn local_endpoint(&self) -> Result<Endpoint, SystemError> {
        let inner = self.inner.read();
        let inner = inner.as_ref().ok_or(SystemError::ENOTCONN)?;
        Ok(self.name_endpoint(inner.local_endpoint()))
    }

    fn remote_endpoint(&self) -> Result<Endpoint, SystemError> {
        let inner = self.inner.read();
        let inner = inner.as_ref().ok_or(SystemError::ENOTCONN)?;
        inner
            .peer_endpoint()
            .map(|endpoint| self.name_endpoint(endpoint))
            .ok_or(SystemError::ENOTCONN)
    }

    fn option(&self, level: PSOL, name: usize, value: &mut [u8]) -> Result<usize, SystemError> {
        match level {
            PSOL::IPV6 => self.get_ipv6_option(name, value),
            PSOL::IP => {
                let optname =
                    IpOption::try_from(name as u32).map_err(|_| SystemError::ENOPROTOOPT)?;
                self.get_ip_option(optname, value)
            }
            PSOL::TCP => {
                let opt = Options::try_from(name as i32).map_err(|_| SystemError::ENOPROTOOPT)?;
                self.get_tcp_option(opt, value)
            }
            PSOL::SOCKET => {
                let opt = PSO::try_from(name as u32).map_err(|_| SystemError::ENOPROTOOPT)?;
                self.get_socket_option(opt, value)
            }
            _ => Err(SystemError::ENOPROTOOPT),
        }
    }

    fn bind(&self, endpoint: Endpoint) -> Result<(), SystemError> {
        if let Endpoint::Ip(addr) = endpoint {
            return self.do_bind_scoped(addr);
        }
        // log::debug!("TcpSocket::bind: invalid endpoint");
        return Err(SystemError::EINVAL);
    }

    fn connect(&self, endpoint: Endpoint) -> Result<(), SystemError> {
        let Endpoint::Ip(endpoint) = endpoint else {
            // log::debug!("TcpSocket::connect: invalid endpoint");
            return Err(SystemError::EINVAL);
        };
        self.start_connect_scoped(endpoint)?; // Only Nonblock or error will return error.

        return loop {
            match self.check_connect() {
                Err(SystemError::EAGAIN_OR_EWOULDBLOCK) => {
                    // log::debug!("TcpSocket::connect: wait for Established");
                    let mut completed = None;
                    wq_wait_event_interruptible!(
                        self.wait_queue(),
                        {
                            // 关键：不要等待 `self.inner` 变成 Established。
                            // `self.inner` 的状态转换是由 check_connect() 完成的；
                            // 协议栈可能已经完成握手并发出通知，但外层 inner 尚未转换。
                            // 只等待 “inner 已 Established” 会错过这次状态变化。
                            // 这里把 check_connect() 本身作为条件的一部分：
                            // - 入队 waker 后再次读取协议状态并完成外层状态转换
                            // - 即使错过了一次 wake，也不会永远睡下去
                            if completed.is_some() {
                                true
                            } else {
                                let result = self.check_connect();
                                if matches!(result, Err(SystemError::EAGAIN_OR_EWOULDBLOCK)) {
                                    false
                                } else {
                                    completed = Some(result);
                                    true
                                }
                            }
                        },
                        {}
                    )?;
                    // The wait predicate performs the state transition from
                    // Connecting. Return that exact one-shot result instead
                    // of calling check_connect() again after it has replaced
                    // the state with Init or Established.
                    if let Some(result) = completed {
                        break result;
                    }
                }
                result => {
                    // log::debug!("TcpSocket::connect: done -> {:?}", result);
                    break result;
                }
            }
        };
    }

    fn listen(&self, backlog: usize) -> Result<(), SystemError> {
        self.do_listen(backlog)
    }

    fn accept(&self) -> Result<(Arc<dyn Socket>, Endpoint), SystemError> {
        if self.is_nonblock() {
            self.try_accept()
        } else {
            loop {
                match self.try_accept() {
                    Err(SystemError::EAGAIN_OR_EWOULDBLOCK) => {
                        wq_wait_event_interruptible!(self.wait_queue, self.incoming(), {})?;
                    }
                    result => break result,
                }
            }
        }
        .map(|(sock, ep)| {
            let endpoint = sock.name_endpoint(ep);
            (sock as Arc<dyn Socket>, endpoint)
        })
    }

    fn recv(&self, buffer: &mut [u8], flags: PMSG) -> Result<usize, SystemError> {
        if flags.contains(PMSG::ERRQUEUE) {
            return self.recv_error_to_buffer(buffer).map(|(len, _)| len);
        }
        if flags.contains(PMSG::OOB) {
            let byte = self.take_urgent_for_receive(flags)?;
            return Ok(match (byte, buffer.first_mut()) {
                (Some(byte), Some(output)) => {
                    if !flags.contains(PMSG::TRUNC) {
                        *output = byte;
                    }
                    1
                }
                _ => 0,
            });
        }
        self.recv_with_target(&mut TcpReceiveTarget::Buffer(buffer), flags)
    }

    fn read_to_user_buffer(
        &self,
        user_buffer: &mut crate::syscall::user_buffer::UserBuffer<'_>,
    ) -> Result<usize, SystemError> {
        self.read_to_user_buffer_impl(user_buffer)
    }

    fn send(&self, buffer: &[u8], flags: PMSG) -> Result<usize, SystemError> {
        self.send_with_progress(buffer, flags, true)
    }

    fn send_buffer_size(&self) -> usize {
        self.send_buf_size_loaded()
    }

    fn recv_buffer_size(&self) -> usize {
        self.recv_buf_size_loaded()
    }

    fn recv_bytes_available(&self) -> usize {
        // Linux ioctl(FIONREAD/TIOCINQ) on TCP sockets reports the number of bytes
        // currently in the receive queue. For non-established sockets, report 0.
        self.recv_queue_len()
    }

    fn shutdown(&self, how: ShutdownBit) -> Result<(), SystemError> {
        self.do_shutdown(how)
    }

    fn socket_inode_id(&self) -> InodeId {
        self.inode_id
    }

    fn inode_metadata(&self) -> &SocketInodeMetadata {
        &self.inode_metadata
    }

    fn do_close(&self) -> Result<(), SystemError> {
        self.close_socket()
    }

    fn set_option(&self, level: PSOL, name: usize, val: &[u8]) -> Result<(), SystemError> {
        match level {
            PSOL::IPV6 => self.set_ipv6_option(name, val),
            PSOL::IP => {
                let opt = crate::net::socket::IpOption::try_from(name as u32)
                    .map_err(|_| SystemError::ENOPROTOOPT)?;
                self.set_ip_option(opt, val)
            }
            PSOL::SOCKET => {
                let opt = PSO::try_from(name as u32).map_err(|_| SystemError::ENOPROTOOPT)?;
                self.set_socket_option(opt, val)
            }
            PSOL::TCP => {
                let opt = option::Options::try_from(name as i32)?;
                // log::debug!("TCP Option: {:?}, value = {:?}", opt, val);
                self.set_tcp_option(opt, val)
            }
            _ => Ok(()),
        }
    }

    fn recv_from(
        &self,
        buffer: &mut [u8],
        flags: PMSG,
        _address: Option<Endpoint>,
    ) -> Result<(usize, Endpoint), SystemError> {
        if flags.contains(PMSG::ERRQUEUE) {
            return self.recv_error_to_buffer(buffer);
        }
        // Linux 语义：对普通 SOCK_STREAM(TCP) 的 recvfrom(2)，addr 参数被忽略。
        // “不写回 sockaddr” 的行为在 syscall 层做特殊处理，避免修改用户缓冲区。
        let n = self.recv(buffer, flags)?;
        // 返回值仅用于统一接口；不会被写回给用户。
        let ep = self.remote_endpoint().unwrap_or_else(|_| {
            self.local_endpoint()
                .unwrap_or(Endpoint::ip(UNSPECIFIED_LOCAL_ENDPOINT_V4))
        });
        Ok((n, ep))
    }

    fn recv_from_user_buffer(
        &self,
        buffer: &mut crate::syscall::user_buffer::UserBuffer<'_>,
        flags: PMSG,
    ) -> Result<(usize, Endpoint), SystemError> {
        if flags.contains(PMSG::ERRQUEUE) {
            return self.recv_error_to_user(buffer);
        }
        let n = self.recv_user_buffer(buffer, flags)?;
        // TCP ignores source-address output, as in the kernel-buffer adapter.
        let endpoint = self.remote_endpoint().unwrap_or_else(|_| {
            self.local_endpoint()
                .unwrap_or(Endpoint::ip(UNSPECIFIED_LOCAL_ENDPOINT_V4))
        });
        Ok((n, endpoint))
    }

    fn recv_needs_pre_wait(&self, flags: PMSG) -> bool {
        !flags.intersects(PMSG::ERRQUEUE | PMSG::OOB)
    }

    fn recv_msg(
        &self,
        msg: &mut crate::net::posix::MsgHdr,
        flags: PMSG,
        iovs: &crate::syscall::iov::IoVecs,
    ) -> Result<usize, SystemError> {
        if flags.contains(PMSG::ERRQUEUE) {
            return self.recv_icmp_error(msg, iovs);
        }
        // One logical buffer serves ordinary and urgent receives; ancillary
        // TCP_INQ observes the protocol sequence space in both cases.
        let total = iovs.total_len();
        let mut user_buffer = crate::syscall::user_buffer::UserBuffer::new_vectored(iovs, total);
        let (written, output_flags) = if flags.contains(PMSG::OOB) {
            self.recv_urgent_msg(&mut user_buffer, flags)?
        } else {
            (
                self.recv_user_buffer(&mut user_buffer, flags)?,
                PMSG::empty(),
            )
        };
        msg.msg_flags = output_flags.bits() as i32;
        msg.msg_namelen = 0;

        // Ancillary data: SO_TIMESTAMP and TCP_INQ.
        let mut cmsg_write_off = 0usize;
        if (!msg.msg_control.is_null() && msg.msg_controllen != 0) || self.inq_enabled() {
            let mut cbuf = CmsgBuffer {
                ptr: msg.msg_control,
                len: msg.msg_controllen,
                write_off: &mut cmsg_write_off,
            };

            if self.timestamp_enabled() && !flags.contains(PMSG::OOB) {
                let now_ns = crate::time::timekeeping::do_gettimeofday().to_ns();
                let tv = PosixTimeval::from_ns(now_ns);
                let tv_bytes: &[u8] = unsafe {
                    core::slice::from_raw_parts(
                        (&tv as *const PosixTimeval) as *const u8,
                        core::mem::size_of::<PosixTimeval>(),
                    )
                };
                // SCM_TIMESTAMP uses the same numeric value as SO_TIMESTAMP (29).
                let cmsg_type = PSO::TIMESTAMP_OLD as i32;
                cbuf.put(
                    &mut msg.msg_flags,
                    SOL_SOCKET,
                    cmsg_type,
                    core::mem::size_of::<PosixTimeval>(),
                    tv_bytes,
                )?;
            }

            if self.inq_enabled() {
                let inq = TcpSocket::clamp_usize_to_i32(self.tcp_inq_hint());
                let inq_bytes = inq.to_ne_bytes();
                cbuf.put(
                    &mut msg.msg_flags,
                    PSOL::TCP as i32,
                    option::Options::INQ as i32,
                    core::mem::size_of::<i32>(),
                    &inq_bytes,
                )?;
            }
        }

        msg.msg_controllen = cmsg_write_off;
        Ok(written)
    }

    fn send_msg(&self, msg: &crate::net::posix::MsgHdr, flags: PMSG) -> Result<usize, SystemError> {
        // TCP: msg_name 作为目的地址被忽略，等价于 send(2)。
        let iovs = unsafe { IoVecs::from_user(msg.msg_iov, msg.msg_iovlen, false)? };
        let data = iovs.gather()?;
        self.send(&data, flags)
    }

    fn send_to(
        &self,
        buffer: &[u8],
        flags: PMSG,
        _address: Endpoint,
    ) -> Result<usize, SystemError> {
        // Linux 语义：对已连接 SOCK_STREAM(TCP)，sendto(2) 的地址参数被忽略。
        self.send(buffer, flags)
    }

    fn send_user_buffer(
        &self,
        reader: &crate::syscall::user_access::UserBufferReader<'_>,
        len: usize,
        flags: PMSG,
        _address: Option<Endpoint>,
    ) -> Result<usize, SystemError> {
        const STREAM_SEND_CHUNK: usize = crate::arch::MMArch::PAGE_SIZE;
        if len == 0 {
            return self.send_with_progress(&[], flags, true);
        }
        // Retain bounded user-memory staging while carrying progress across
        // chunks: an error following an earlier chunk must remain pending.
        let scratch_len = core::cmp::min(STREAM_SEND_CHUNK, len);
        let mut scratch = Vec::new();
        scratch
            .try_reserve(scratch_len)
            .map_err(|_| SystemError::ENOMEM)?;
        scratch.resize(scratch_len, 0);
        let mut total = 0;
        while total < len {
            let want = core::cmp::min(scratch.len(), len - total);
            if let Err(error) = reader.copy_from_user(&mut scratch[..want], total) {
                return if total == 0 { Err(error) } else { Ok(total) };
            }
            match self.send_with_progress(&scratch[..want], flags, total == 0) {
                Ok(sent) => {
                    total += sent;
                    if sent < want {
                        break;
                    }
                }
                Err(error) => return if total == 0 { Err(error) } else { Ok(total) },
            }
        }
        Ok(total)
    }

    fn epoll_items(&self) -> &EPollItems {
        &self.epoll_items
    }

    fn set_owner_file(&self, file: alloc::sync::Weak<crate::filesystem::vfs::file::File>) {
        *self.owner_file.lock() = file;
    }

    fn fasync_items(&self) -> &FAsyncItems {
        &self.fasync_items
    }

    fn check_io_event(&self) -> crate::filesystem::epoll::EPollEventType {
        self.update_events();
        EP::from_bits_truncate(self.do_poll() as u32)
    }

    fn ioctl(
        &self,
        cmd: u32,
        arg: usize,
        _private_data: &crate::filesystem::vfs::FilePrivateData,
    ) -> Result<usize, SystemError> {
        if cmd == 0x8905 {
            // SIOCATMARK
            let at_mark = self
                .inner
                .read()
                .as_ref()
                .and_then(|inner| inner.with_socket(|socket| socket.at_urgent_mark()))
                .unwrap_or(false) as i32;
            let mut output = crate::syscall::user_access::UserBufferWriter::new(
                arg as *mut i32,
                core::mem::size_of::<i32>(),
                true,
            )?;
            output.buffer_protected(0)?.write_one(0, &at_mark)?;
            return Ok(0);
        }
        Err(SystemError::ENOSYS)
    }
}

impl InetSocket for TcpSocket {
    fn handle_tcp_icmp(&self, feedback: &crate::net::icmp_error::IcmpErrorFeedback) {
        self.receive_icmp_error(feedback);
    }
    fn refill_tcp_listener(&self) {
        self.refill_listener_once();
    }
    fn prepare_tcp_syn(&self, local: smoltcp::wire::IpEndpoint, device: u32) {
        let needs_refill = {
            let mut inner = self.inner.write();
            match inner.as_mut() {
                Some(inner::Inner::Listening(listener)) => listener.prepare_syn(local, device),
                _ => false,
            }
        };
        if needs_refill {
            // Prepare outside inner/SocketSet guards, then revalidate and
            // commit before the current SYN is dispatched. TcpStack retains
            // poll serialization so competing ingress cannot steal this slot.
            self.refill_listener_once();
        }
    }

    fn on_tcp_poll(&self) -> TcpPoll {
        // An empty epoll key is an unfiltered wakeup. Do not generate one
        // just because another socket in this namespace made progress.
        let action = self.refresh_events(true);
        if !matches!(action, TcpPoll::IdleListener) {
            self.notify_urgent_owner();
        }
        action
    }

    fn on_iface_events(&self) {
        // TcpStack::poll() 在网络轮询任务或系统调用上下文中推进 smoltcp socket 状态。
        // 这里负责把 smoltcp 的状态变化同步到 TcpSocket 的 pollee/Connecting 结果中，
        // 以便 connect/accept/epoll 等等待者能被正确唤醒并观察到状态前进。
        //
        // 重要：driver/net/mod.rs 已保证 notify() 调用时不再持有 bounds 读锁，
        // 因此这里可以安全地获取 self.inner 的 RwLock 并更新事件。
        self.update_events();
        self.notify_urgent_owner();
    }
}
