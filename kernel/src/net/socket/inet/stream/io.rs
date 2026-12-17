use alloc::boxed::Box;
use core::sync::atomic::Ordering;

use system_error::SystemError;

use crate::exception::workqueue::{schedule_work, Work};
use crate::net::socket::recv_buffer::{ReceiveAttempt, RecvBuffer};
use crate::net::socket::timeout::SocketTimeout;
use crate::net::socket::PMSG;
use crate::net::tcp_stack::TcpStack;
use crate::syscall::user_buffer::UserBuffer;
use crate::time::timer::{next_n_us_timer_jiffies, Timer, TimerFunction};

use alloc::sync::{Arc, Weak};

use super::constants;
use super::inner;
use super::TcpSocket;

/// Writers serialize mode transitions and payload changes with cork_buf.
/// Both Off and Draining report a disabled TCP_CORK to the application.
#[atomic_enum]
#[derive(PartialEq, Eq)]
pub(super) enum CorkMode {
    Off,
    Enabled,
    Draining,
}

/// Accepted cork bytes waiting for space in the transport send queue.
#[derive(Debug, Default)]
pub(crate) struct CorkBuffer {
    bytes: alloc::vec::Vec<u8>,
    start: usize,
    urgent_end: Option<usize>,
}
impl CorkBuffer {
    fn pending(&self) -> &[u8] {
        &self.bytes[self.start..]
    }

    pub(super) fn pending_len(&self) -> usize {
        self.pending().len()
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.pending().is_empty()
    }

    fn append(&mut self, data: &[u8], urgent: bool) {
        if self.start != 0 {
            self.bytes.drain(..self.start);
            self.start = 0;
        }
        self.bytes.extend_from_slice(data);
        if urgent {
            self.urgent_end = Some(self.bytes.len());
        }
    }

    fn consume(&mut self, sent: usize) {
        self.start += sent;
        if self.is_empty() {
            self.bytes.clear();
            self.start = 0;
        }
        self.urgent_end = self
            .urgent_end
            .and_then(|end| end.checked_sub(sent))
            .filter(|end| *end != 0);
    }

    pub(crate) fn enqueue_into(&mut self, socket: &mut smoltcp::socket::tcp::Socket) {
        if socket.can_send() {
            if let Ok(sent) = socket.send_slice_with_urgent(self.pending(), self.urgent_end) {
                self.consume(sent);
            }
        }
    }
}

const USER_RECV_STAGING_SIZE: usize = 64 * 1024;

/// Logical receive capacity is independent of payload storage: TCP TRUNC
/// discards/counts bytes, and PEEK stages only bytes that are actually queued.
pub(super) enum TcpReceiveTarget<'a, 'b> {
    Buffer(&'a mut [u8]),
    Discard(usize),
    Peek {
        user_buffer: &'a mut UserBuffer<'b>,
        staging: RecvBuffer,
    },
}

impl TcpReceiveTarget<'_, '_> {
    pub(super) fn len(&self) -> usize {
        match self {
            Self::Buffer(bytes) => bytes.len(),
            Self::Discard(limit) => *limit,
            Self::Peek { user_buffer, .. } => user_buffer.len(),
        }
    }

    pub(super) fn prepare(&mut self, required: usize) -> Result<(), SystemError> {
        match self {
            Self::Peek { staging, .. } => staging.prepare(required),
            _ => unreachable!("only a lazy TCP peek needs storage admission"),
        }
    }
}

/// A call-local TCP peek sequence, distinct from the number of bytes already
/// returned to the caller. The transport owns the receive-head sequence.
#[derive(Default)]
pub(super) struct TcpPeekCursor {
    sequence: Option<smoltcp::wire::TcpSeqNumber>,
    observed_head: Option<smoltcp::wire::TcpSeqNumber>,
    after_wait: bool,
    skipped: usize,
    pub(super) boundary: bool,
}

impl TcpPeekCursor {
    fn sync(&mut self, head: smoltcp::wire::TcpSeqNumber, copied: usize) -> usize {
        let reset = self.sequence.is_none()
            || self.observed_head != Some(head)
            || (self.after_wait
                && self.sequence.is_some_and(|sequence| {
                    sequence
                        .0
                        .wrapping_sub(copied.wrapping_add(self.skipped) as i32)
                        != head.0
                }));
        if reset {
            self.sequence = Some(head);
            self.skipped = 0;
        }
        self.observed_head = Some(head);
        self.after_wait = false;
        self.offset(head)
    }

    fn offset(&self, head: smoltcp::wire::TcpSeqNumber) -> usize {
        // Do not use SeqNumber subtraction: stale cursors and large copied
        // counts must never trigger its signed underflow/usize overflow panic.
        self.sequence.map_or(0, |sequence| {
            sequence.0.wrapping_sub(head.0).max(0) as usize
        })
    }

    fn advance(&mut self, count: usize) {
        if let Some(sequence) = self.sequence.as_mut() {
            sequence.0 = sequence.0.wrapping_add(count as i32);
        }
    }

    pub(super) fn waited(&mut self) {
        self.after_wait = true;
    }
}

// Declare before recv_lock so even a failed copy or a staging retry
// publishes any receive-head change after releasing all socket guards.
struct ReceiveProgress<'a> {
    owner: &'a TcpSocket,
    consumed: bool,
}

impl ReceiveProgress<'_> {
    fn ordinary_span(
        &mut self,
        socket: &mut smoltcp::socket::tcp::Socket,
        offset: usize,
        limit: usize,
        peek: bool,
    ) -> smoltcp::socket::tcp::ReceiveSpan {
        let span = socket.receive_span(offset, limit);
        if !peek && limit != 0 && span.offset != offset {
            // This is a protocol hole, not user payload. Passing it clears the
            // mark independently of an earlier OOB read of the saved byte.
            let skip = span.offset - offset;
            let _ = socket.recv(|bytes| {
                let n = skip.min(bytes.len());
                self.consumed |= n != 0;
                (n, ())
            });
            return socket.receive_span(0, limit);
        }
        span
    }
}

impl Drop for ReceiveProgress<'_> {
    fn drop(&mut self) {
        if self.consumed {
            // A competing PEEK must recheck its cursor. Consumption itself
            // is not a fresh readable edge. ACK processing notifies writers.
            self.owner.wait_queue.wake_all();
            self.owner.poll_recv_progress();
        }
    }
}

impl TcpSocket {
    fn peek_terminal(&self, socket: &smoltcp::socket::tcp::Socket) -> bool {
        use smoltcp::socket::tcp::State;
        self.is_recv_shutdown()
            || socket.pending_error().is_some()
            || matches!(
                socket.state(),
                State::CloseWait
                    | State::LastAck
                    | State::Closing
                    | State::TimeWait
                    | State::Closed
            )
    }

    pub(super) fn recv_target_ready(&self, flags: PMSG, cursor: &TcpPeekCursor) -> bool {
        if !flags.contains(PMSG::PEEK) {
            return self.recv_wait_ready();
        }
        {
            let inner = self.inner.read();
            if let Some(inner::Inner::Established(established)) = inner.as_ref() {
                return established.with_mut(|socket| {
                    let head = socket.recv_head_seq();
                    cursor.observed_head != Some(head)
                        || socket.receive_span(cursor.offset(head), usize::MAX).len != 0
                        || self.peek_terminal(socket)
                });
            }
        }
        self.recv_wait_ready()
    }

    pub(super) fn cork_enabled(&self) -> bool {
        self.options.tcp_cork.load(Ordering::Acquire) == CorkMode::Enabled
    }

    pub(super) fn set_cork(&self, enabled: bool) {
        let cork = self.cork_buf.lock();
        if enabled {
            self.options
                .tcp_cork
                .store(CorkMode::Enabled, Ordering::Release);
            return;
        }
        self.options
            .tcp_cork
            .store(CorkMode::Draining, Ordering::Release);
        // Explicit uncork pushes accepted bytes without consuming SO_ERROR.
        let _ = self.push_cork(cork);
    }

    fn needs_cork_flush(&self) -> bool {
        match self.options.tcp_cork.load(Ordering::Acquire) {
            CorkMode::Off => false,
            CorkMode::Enabled => self.is_send_shutdown(),
            CorkMode::Draining => true,
        }
    }

    pub(super) fn retry_cork_flush(&self) {
        if !self.needs_cork_flush() {
            return;
        }
        let cork = self.cork_buf.lock();
        // A concurrent re-enable may have started a new batch.
        if !self.needs_cork_flush() || cork.is_empty() {
            return;
        }
        let _ = self.push_cork(cork);
    }

    fn maybe_schedule_cork_timeout(&self) {
        if !self.cork_enabled() {
            return;
        }

        if self.cork_buf.lock().is_empty() {
            return;
        }

        if self
            .cork_timer_active
            .compare_exchange(
                false,
                true,
                core::sync::atomic::Ordering::AcqRel,
                core::sync::atomic::Ordering::Relaxed,
            )
            .is_err()
        {
            return;
        }

        let timer = Timer::new(
            Box::new(CorkFlushTimer {
                socket: self.self_ref.clone(),
            }),
            next_n_us_timer_jiffies(constants::TCP_CORK_FLUSH_TIMEOUT_US),
        );
        timer.activate();
    }

    fn handle_cork_timeout(&self) {
        self.cork_timer_active
            .store(false, core::sync::atomic::Ordering::Release);

        if self.cork_buf.lock().is_empty() {
            return;
        }

        if let Err(e) = self.flush_cork_buffer() {
            if e == SystemError::EAGAIN_OR_EWOULDBLOCK {
                self.maybe_schedule_cork_timeout();
            }
        }
    }

    // Called with the empty cork buffer locked. Shutdown and enqueue use the
    // same cork -> inner order, so no data can be published behind this FIN.
    fn maybe_complete_shutdown_wr_fin(&self) -> Option<Arc<TcpStack>> {
        if !self.is_send_shutdown() {
            return None;
        }
        let mut writer = self.inner.write();
        let Some(inner::Inner::Established(established)) = writer.as_mut() else {
            return None;
        };
        if !self
            .send_fin_deferred
            .swap(false, core::sync::atomic::Ordering::Relaxed)
        {
            return None;
        }
        established.with_mut(|socket| socket.close());
        Some(established.stack().clone())
    }

    fn recv_reset_result(
        socket: &mut smoltcp::socket::tcp::Socket,
        report_error: bool,
    ) -> Result<usize, SystemError> {
        // A short successful read must leave the error for the next syscall.
        if !report_error && socket.pending_error().is_some() {
            return Ok(0);
        }
        socket
            .take_error()
            .map(inner::transport_error)
            .map_or(Ok(0), Err)
    }

    fn recv_established(
        socket: &mut smoltcp::socket::tcp::Socket,
        current_buf: &mut [u8],
        limit: usize,
        flags: PMSG,
        report_error: bool,
        progress: &mut ReceiveProgress<'_>,
        cursor: &mut TcpPeekCursor,
    ) -> Result<usize, SystemError> {
        let peek_offset = if flags.contains(PMSG::PEEK) {
            cursor.offset(socket.recv_head_seq())
        } else {
            0
        };
        let span = progress.ordinary_span(socket, peek_offset, limit, flags.contains(PMSG::PEEK));
        if flags.contains(PMSG::PEEK) && span.len == 0 && limit != 0 && socket.can_recv() {
            return if progress.owner.peek_terminal(socket) {
                Ok(0)
            } else {
                Err(SystemError::EAGAIN_OR_EWOULDBLOCK)
            };
        }
        let copy_len = current_buf.len().min(span.len);
        let result = progress.owner.recv_established_payload(
            socket,
            &mut current_buf[..copy_len],
            span.len,
            flags,
            report_error,
            span.offset,
        );
        if let Ok(count) = result {
            if count != 0 {
                progress.consumed |= !flags.contains(PMSG::PEEK);
                if flags.contains(PMSG::PEEK) {
                    cursor.skipped += span.offset.saturating_sub(peek_offset);
                    cursor.sequence = Some(socket.recv_head_seq() + span.offset);
                }
                cursor.boundary = span.boundary && count == span.len;
            }
        }
        result
    }

    fn recv_established_payload(
        &self,
        socket: &mut smoltcp::socket::tcp::Socket,
        current_buf: &mut [u8],
        limit: usize,
        flags: PMSG,
        report_error: bool,
        peek_offset: usize,
    ) -> Result<usize, SystemError> {
        if flags.contains(PMSG::PEEK) && socket.can_recv() && socket.recv_queue() <= peek_offset {
            // Already-peeked bytes are not new readiness. Drain unseen bytes
            // before observing FIN, local shutdown or a pending reset.
            return if self.peek_terminal(socket) {
                if socket.pending_error().is_some() {
                    Self::recv_reset_result(socket, report_error)
                } else {
                    Ok(0)
                }
            } else {
                Err(SystemError::EAGAIN_OR_EWOULDBLOCK)
            };
        }
        if !socket.can_recv() {
            if socket.may_recv() && socket.pending_error().is_some() {
                return Self::recv_reset_result(socket, report_error);
            }
            if !socket.may_recv() {
                let result = if flags.contains(PMSG::PEEK) {
                    socket.peek(0).map(|_| ())
                } else {
                    socket.recv(|_data| (0usize, ()))
                };
                return match result {
                    Ok(()) => Ok(0),
                    Err(smoltcp::socket::tcp::RecvError::Finished) => Ok(0),
                    Err(smoltcp::socket::tcp::RecvError::InvalidState) => {
                        Self::recv_reset_result(socket, report_error)
                    }
                };
            }
            // Linux drains queued bytes before observing local SHUT_RD. It
            // does not freeze the readable length when shutdown is requested.
            return if self.is_recv_shutdown() {
                Ok(0)
            } else {
                Err(SystemError::EAGAIN_OR_EWOULDBLOCK)
            };
        }

        // A zero-capacity request still observes empty-queue/error/EOF state.
        if limit == 0 {
            return Ok(0);
        }

        // gVisor tcp_socket.cc MsgTrunc* tests: for TCP stream, MSG_TRUNC means
        // "report the length but don't copy payload into userspace".
        // - Without MSG_PEEK: also consume (discard) the bytes.
        // - With MSG_PEEK: do not consume.
        if flags.contains(PMSG::TRUNC) {
            if flags.contains(PMSG::PEEK) {
                let queued = socket.recv_queue().saturating_sub(peek_offset);
                return Ok(core::cmp::min(limit, queued));
            }

            let mut total = 0usize;
            while total < limit {
                if !socket.can_recv() {
                    break;
                }

                let want = limit - total;
                let got = match socket.recv(|data| {
                    let take = core::cmp::min(want, data.len());
                    // Discard without copying.
                    (take, take)
                }) {
                    Ok(n) => n,
                    Err(smoltcp::socket::tcp::RecvError::InvalidState) => {
                        return Err(SystemError::ENOTCONN);
                    }
                    Err(smoltcp::socket::tcp::RecvError::Finished) => {
                        return Ok(total);
                    }
                };

                if got == 0 {
                    break;
                }
                total += got;
            }

            if total == 0 {
                return Err(SystemError::EAGAIN_OR_EWOULDBLOCK);
            }
            return Ok(total);
        }

        if flags.contains(PMSG::PEEK) {
            return match socket.peek_slice_at(peek_offset, current_buf) {
                Ok(size) => Ok(size),
                Err(smoltcp::socket::tcp::RecvError::InvalidState) => {
                    Self::recv_reset_result(socket, report_error)
                }
                Err(smoltcp::socket::tcp::RecvError::Finished) => Ok(0),
            };
        }

        // smoltcp::tcp::Socket::recv_slice() 只会出队一段“连续”的 rx buffer。
        // 对于环形缓冲区发生 wrap 的情况，即使队列里有更多数据也可能只读到一部分。
        // Linux 的 stream socket 行为：一次 recv 尽量返回当前已到达的所有数据(直到用户缓冲区满)。
        let mut total = 0usize;
        while total < current_buf.len() {
            if !socket.can_recv() {
                break;
            }

            let want = current_buf.len() - total;
            let got = match socket.recv(|data| {
                let take = core::cmp::min(want, data.len());
                if take > 0 {
                    current_buf[total..total + take].copy_from_slice(&data[..take]);
                }
                (take, take)
            }) {
                Ok(n) => n,
                Err(smoltcp::socket::tcp::RecvError::InvalidState) => {
                    return Err(SystemError::ENOTCONN);
                }
                Err(smoltcp::socket::tcp::RecvError::Finished) => {
                    // FIN 已到达。
                    // 如果这次已读到部分数据，先把数据返回；否则返回 0 表示 EOF。
                    return Ok(total);
                }
            };

            if got == 0 {
                break;
            }
            total += got;
        }

        if total == 0 {
            return Err(SystemError::EAGAIN_OR_EWOULDBLOCK);
        }
        Ok(total)
    }

    fn recv_established_to_user(
        established: &inner::Established,
        user_buffer: &mut UserBuffer<'_>,
        offset: usize,
        report_error: bool,
        staging: &mut RecvBuffer,
        progress: &mut ReceiveProgress<'_>,
        boundary: &mut bool,
    ) -> Result<ReceiveAttempt<usize>, SystemError> {
        if offset > user_buffer.len() {
            return Err(SystemError::EINVAL);
        }

        let user_remaining = user_buffer.len() - offset;

        // Avoid allocating the staging buffer for the common nonblocking EAGAIN path.
        let readable = established.with_mut(|socket| {
            progress.ordinary_span(socket, 0, user_remaining, false);
            if socket.can_recv() {
                return Ok(true);
            }
            if socket.may_recv() {
                if socket.pending_error().is_some() {
                    return Self::recv_reset_result(socket, report_error).map(|_| false);
                }
                return if progress.owner.is_recv_shutdown() {
                    Ok(false)
                } else {
                    Err(SystemError::EAGAIN_OR_EWOULDBLOCK)
                };
            }
            match socket.recv(|_data| (0usize, ())) {
                Ok(()) | Err(smoltcp::socket::tcp::RecvError::Finished) => Ok(false),
                Err(smoltcp::socket::tcp::RecvError::InvalidState) => {
                    Self::recv_reset_result(socket, report_error).map(|_| false)
                }
            }
        })?;
        if !readable {
            return Ok(ReceiveAttempt::Ready(0));
        }

        // recv/recvmsg with zero capacity still observe readiness or EOF.
        // read(2)'s zero-length shortcut belongs to the read entry point.
        if user_remaining == 0 {
            return Ok(ReceiveAttempt::Ready(0));
        }

        // User pages may fault and sleep. The call-local storage is admitted
        // outside every socket lock, sized from queued data rather than the
        // user's declared capacity. Keep the existing copy/consume transaction.
        let mut total = 0usize;
        while total < user_remaining {
            let want = user_remaining - total;
            let mut span_boundary = false;
            let staged = established.with_mut(|socket| {
                let span = progress.ordinary_span(socket, 0, want, false);
                if !socket.can_recv() {
                    return ReceiveAttempt::Ready(0);
                }
                let required = span.len.min(USER_RECV_STAGING_SIZE);
                if staging.capacity() < required {
                    return ReceiveAttempt::NeedBuffer(required);
                }
                match socket.peek(required) {
                    Ok(data) => {
                        let size = data.len();
                        span_boundary = span.boundary && size == span.len;
                        staging.bytes_mut(size).copy_from_slice(data);
                        ReceiveAttempt::Ready(size)
                    }
                    Err(_) => ReceiveAttempt::Ready(0),
                }
            });
            let staged = match staged {
                ReceiveAttempt::NeedBuffer(required) if total == 0 => {
                    return Ok(ReceiveAttempt::NeedBuffer(required));
                }
                // Publish completed copies before requesting storage growth.
                // Retrying admission must never replay their user copy/consume.
                ReceiveAttempt::NeedBuffer(_) => break,
                ReceiveAttempt::Ready(size) => size,
            };
            if staged == 0 {
                break;
            }

            if let Err(error) = user_buffer.write_to_user(offset + total, staging.bytes(staged)) {
                if error == SystemError::EFAULT && total > 0 {
                    break;
                }
                return Err(error);
            }

            // Ingress can append bytes while the SocketSet lock is dropped; a terminal state
            // transition can instead clear the queue. recv_lock excludes local consumers, so the
            // head cannot otherwise move. Require the snapshotted contiguous length before
            // consuming; if the queue was cleared, the copied bytes linearize immediately before
            // that terminal transition.
            let committed = established.with_mut(|socket| {
                socket
                    .recv(|data| {
                        if data.len() >= staged {
                            (staged, true)
                        } else {
                            (0, false)
                        }
                    })
                    .unwrap_or_default()
            });

            progress.consumed |= committed;
            total += staged;
            if span_boundary {
                *boundary = true;
                break;
            }
            if !committed {
                break;
            }
        }

        if total == 0 {
            // The stack may have processed FIN/RST after the allocation-time readiness probe.
            // Re-evaluate the terminal state instead of turning EOF into a spurious EAGAIN.
            return established
                .with_mut(|socket| {
                    if socket.can_recv() {
                        return Err(SystemError::EAGAIN_OR_EWOULDBLOCK);
                    }
                    if socket.may_recv() {
                        if socket.pending_error().is_some() {
                            return Self::recv_reset_result(socket, report_error);
                        }
                        return if progress.owner.is_recv_shutdown() {
                            Ok(0)
                        } else {
                            Err(SystemError::EAGAIN_OR_EWOULDBLOCK)
                        };
                    }
                    match socket.recv(|_data| (0usize, ())) {
                        Ok(()) | Err(smoltcp::socket::tcp::RecvError::Finished) => Ok(0),
                        Err(smoltcp::socket::tcp::RecvError::InvalidState) => {
                            Self::recv_reset_result(socket, report_error)
                        }
                    }
                })
                .map(ReceiveAttempt::Ready);
        }
        Ok(ReceiveAttempt::Ready(total))
    }

    /// A read can open a receive window before the stack has published
    /// a new deadline. Otherwise only assist already due protocol work.
    /// An unconditional pass would broadcast unchanged readiness to epoll.
    pub(super) fn poll_recv_progress(&self) {
        let stack = {
            let inner = self.inner.read();
            let Some(state) = inner.as_ref() else { return };
            let Some(stack) = state.stack() else { return };
            if let inner::Inner::Established(established) = state {
                if !stack.poll_due(crate::time::Instant::now().total_micros() as u64)
                    && !established.with(|socket| socket.window_to_update())
                {
                    return;
                }
            }
            stack.clone()
        };
        super::poll_util::poll_stack_batch(&stack);
    }

    pub(super) fn try_recv_target(
        &self,
        target: &mut TcpReceiveTarget<'_, '_>,
        offset: usize,
        flags: PMSG,
        cursor: &mut TcpPeekCursor,
    ) -> Result<ReceiveAttempt<usize>, SystemError> {
        let mut progress = ReceiveProgress {
            owner: self,
            consumed: false,
        };
        let _recv_guard = self.recv_lock.lock();
        let mut total_read = 0;

        loop {
            self.poll_recv_progress();

            self.update_events();
            let iter_result = match self
                .inner
                .read()
                .as_ref()
                .expect("Tcp inner::Inner is None")
            {
                inner::Inner::Established(established) => established.with_mut(|socket| {
                    let remaining = target.len() - offset - total_read;
                    let peek_offset = if flags.contains(PMSG::PEEK) {
                        cursor.sync(socket.recv_head_seq(), offset + total_read)
                    } else {
                        0
                    };
                    let bytes = match target {
                        TcpReceiveTarget::Buffer(bytes) => &mut bytes[offset + total_read..],
                        TcpReceiveTarget::Discard(_) => &mut [],
                        TcpReceiveTarget::Peek { staging, .. } => {
                            let required = remaining
                                .min(socket.recv_queue().saturating_sub(peek_offset))
                                .min(USER_RECV_STAGING_SIZE);
                            if staging.capacity() < required {
                                return Ok(ReceiveAttempt::NeedBuffer(required));
                            }
                            staging.bytes_mut(required)
                        }
                    };
                    Self::recv_established(
                        socket,
                        bytes,
                        remaining,
                        flags,
                        offset + total_read == 0,
                        &mut progress,
                        cursor,
                    )
                    .map(ReceiveAttempt::Ready)
                }),
                inner::Inner::Connecting(connecting) => {
                    if let Some(err) = connecting.take_connect_error() {
                        Err(err)
                    } else if connecting.is_connected() {
                        continue;
                    } else if connecting.is_refused_consumed() {
                        Ok(ReceiveAttempt::Ready(0))
                    } else {
                        Err(SystemError::EAGAIN_OR_EWOULDBLOCK)
                    }
                }
                inner::Inner::Init(_) | inner::Inner::Closed(_) => Err(SystemError::ENOTCONN),
                _ => Err(SystemError::EINVAL),
            };

            // The inner and SocketSet guards are gone before refreshing the
            // cached readiness after a possible error consumption.
            self.update_events();
            match iter_result {
                Ok(ReceiveAttempt::NeedBuffer(required)) => {
                    return Ok(ReceiveAttempt::NeedBuffer(required));
                }
                Ok(ReceiveAttempt::Ready(n)) => {
                    if flags.contains(PMSG::PEEK) {
                        if let TcpReceiveTarget::Peek {
                            user_buffer,
                            staging,
                        } = target
                        {
                            // No inner or SocketSet guard survives user access.
                            // recv_lock protects this one snapshot/copy, never a wait.
                            user_buffer.write_to_user(offset, staging.bytes(n))?;
                        }
                        cursor.advance(n);
                        return Ok(ReceiveAttempt::Ready(n));
                    }

                    total_read += n;

                    if cursor.boundary {
                        break;
                    }
                    if n == 0 {
                        // EOF
                        break;
                    }

                    if offset + total_read == target.len() {
                        // Buffer full
                        break;
                    }

                    // We read some data, but buffer not full.
                    // Loop again to poll and see if more data arrived in NIC queue.
                }
                Err(SystemError::EAGAIN_OR_EWOULDBLOCK) => {
                    if total_read > 0 {
                        break;
                    }
                    return Err(SystemError::EAGAIN_OR_EWOULDBLOCK);
                }
                Err(e) => return Err(e),
            }
        }

        Ok(ReceiveAttempt::Ready(total_read))
    }

    fn try_recv_to_user_buffer(
        &self,
        user_buffer: &mut UserBuffer<'_>,
        offset: usize,
        staging: &mut RecvBuffer,
        boundary: &mut bool,
    ) -> Result<ReceiveAttempt<usize>, SystemError> {
        let mut progress = ReceiveProgress {
            owner: self,
            consumed: false,
        };
        let _recv_guard = self.recv_lock.lock();
        let mut total_read = offset;

        loop {
            self.poll_recv_progress();

            self.update_events();
            let iter_result = match self
                .inner
                .read()
                .as_ref()
                .expect("Tcp inner::Inner is None")
            {
                inner::Inner::Established(established) => Self::recv_established_to_user(
                    established,
                    user_buffer,
                    total_read,
                    total_read == 0,
                    staging,
                    &mut progress,
                    boundary,
                ),
                inner::Inner::Connecting(connecting) => {
                    if let Some(err) = connecting.take_connect_error() {
                        Err(err)
                    } else if connecting.is_connected() {
                        continue;
                    } else if connecting.is_refused_consumed() {
                        Ok(ReceiveAttempt::Ready(0))
                    } else {
                        Err(SystemError::EAGAIN_OR_EWOULDBLOCK)
                    }
                }
                inner::Inner::Init(_) | inner::Inner::Closed(_) => Err(SystemError::ENOTCONN),
                _ => Err(SystemError::EINVAL),
            };

            self.update_events();
            match iter_result {
                Ok(ReceiveAttempt::NeedBuffer(required)) => {
                    if total_read > offset {
                        break;
                    }
                    return Ok(ReceiveAttempt::NeedBuffer(required));
                }
                Ok(ReceiveAttempt::Ready(n)) => {
                    total_read += n;

                    if *boundary || n == 0 || total_read == user_buffer.len() {
                        break;
                    }
                }
                Err(e) => {
                    if total_read > offset {
                        break;
                    }
                    return Err(e);
                }
            }
        }

        Ok(ReceiveAttempt::Ready(total_read - offset))
    }

    pub(super) fn recv_to_user_buffer_impl(
        &self,
        user_buffer: &mut UserBuffer<'_>,
        nonblock: bool,
        waitall: bool,
    ) -> Result<usize, SystemError> {
        let mut timeout = SocketTimeout::new(self.recv_timeout());
        let mut total_read = 0usize;
        let mut staging = RecvBuffer::default();
        let mut boundary = false;
        loop {
            match self.try_recv_to_user_buffer(user_buffer, total_read, &mut staging, &mut boundary)
            {
                Ok(ReceiveAttempt::NeedBuffer(required)) => {
                    // The receive, inner and SocketSet guards have all gone.
                    // Recovery retries only allocation, not a committed read.
                    if let Err(error) = staging.prepare(required) {
                        return if total_read > 0 {
                            Ok(total_read)
                        } else {
                            Err(error)
                        };
                    }
                }
                Ok(ReceiveAttempt::Ready(n)) => {
                    total_read += n;
                    if boundary || n == 0 || total_read == user_buffer.len() || !waitall || nonblock
                    {
                        return Ok(total_read);
                    }
                }
                Err(SystemError::EAGAIN_OR_EWOULDBLOCK) => {
                    if nonblock {
                        return if total_read > 0 {
                            Ok(total_read)
                        } else {
                            Err(SystemError::EAGAIN_OR_EWOULDBLOCK)
                        };
                    }
                    self.poll_recv_progress();
                    let wait_ret = timeout.wait_io(&self.wait_queue, || self.recv_wait_ready());
                    if let Err(error) = wait_ret {
                        if total_read > 0 {
                            return Ok(total_read);
                        }
                        return Err(error);
                    }
                }
                Err(error) => {
                    if total_read > 0 {
                        return Ok(total_read);
                    }
                    return Err(error);
                }
            }
        }
    }

    pub(super) fn read_to_user_buffer_impl(
        &self,
        user_buffer: &mut UserBuffer<'_>,
    ) -> Result<usize, SystemError> {
        self.recv_to_user_buffer_impl(user_buffer, self.is_nonblock(), false)
    }

    pub(super) fn take_pending_error(&self) -> Option<SystemError> {
        match self.inner.read().as_ref() {
            Some(inner::Inner::Connecting(connecting)) => connecting.take_error(),
            Some(inner::Inner::Established(established)) => {
                established.with_mut(|socket| socket.take_error().map(inner::transport_error))
            }
            _ => None,
        }
    }

    pub(super) fn try_send(
        &self,
        buf: &[u8],
        flags: PMSG,
        report_error: bool,
    ) -> Result<usize, SystemError> {
        // Background cork flushes use try_send_direct and must leave the error
        // available to SO_ERROR or a subsequent user I/O operation.
        if report_error {
            if let Some(error) = self.take_pending_error() {
                self.update_events();
                return Err(error);
            }
        }
        let result = self.try_send_inner(buf, flags.contains(PMSG::OOB));
        if let Err(error) = result {
            let error = if report_error {
                self.take_pending_error().unwrap_or(error)
            } else {
                error
            };
            self.update_events();
            return Err(error);
        }
        result
    }

    fn try_send_inner(&self, buf: &[u8], urgent: bool) -> Result<usize, SystemError> {
        if buf.is_empty() {
            // Linux 语义：对 SOCK_STREAM，写入 0 字节应当立刻成功返回 0，且不阻塞。
            return Ok(0);
        }
        if self.is_send_shutdown() {
            return Err(SystemError::EPIPE);
        }

        // Cork enqueue uses the same cork -> inner -> SocketSet order as
        // shutdown. Checking the transport and accepting bytes are atomic with
        // respect to ingress, including a reset whose SO_ERROR was consumed.
        let mut cork_buf = self.cork_buf.lock();
        let cork_enabled = self.cork_enabled();
        if self.is_send_shutdown() {
            return Err(SystemError::EPIPE);
        }
        if !cork_buf.is_empty() || cork_enabled {
            let cap = self
                .send_buf_size()
                .load(core::sync::atomic::Ordering::Relaxed);
            let mut enqueue = |socket: &mut smoltcp::socket::tcp::Socket| {
                if !socket.may_send() {
                    return if matches!(
                        socket.state(),
                        smoltcp::socket::tcp::State::SynSent
                            | smoltcp::socket::tcp::State::SynReceived
                    ) {
                        Err(SystemError::EAGAIN_OR_EWOULDBLOCK)
                    } else {
                        Err(SystemError::EPIPE)
                    };
                }
                let free = cap.saturating_sub(cork_buf.pending().len());
                if free == 0 {
                    return Err(SystemError::EAGAIN_OR_EWOULDBLOCK);
                }
                let n = core::cmp::min(free, buf.len());
                cork_buf.append(&buf[..n], urgent);
                Ok((n, n == free))
            };
            let (accepted, _) = match self.inner.read().as_ref() {
                Some(inner::Inner::Established(established)) => established.with_mut(|socket| {
                    let result = enqueue(socket);
                    if matches!(
                        result,
                        Ok((_, true)) | Err(SystemError::EAGAIN_OR_EWOULDBLOCK)
                    ) {
                        established.arm_write_wakeup();
                    }
                    result
                }),
                Some(inner::Inner::Connecting(connecting)) => connecting.with_mut(&mut enqueue),
                _ => Err(SystemError::EPIPE),
            }?;
            let flush = urgent
                || !cork_enabled
                || cork_buf.pending().len()
                    >= self
                        .tcp_max_seg()
                        .load(core::sync::atomic::Ordering::Relaxed);
            // Keep the push in the enqueue transaction. An intervening
            // re-enable must not let this push consume a later batch.
            let needs_timer = if flush {
                self.push_cork(cork_buf) == Err(SystemError::EAGAIN_OR_EWOULDBLOCK)
            } else {
                drop(cork_buf);
                true
            };
            if needs_timer {
                self.maybe_schedule_cork_timeout();
            }
            // Already accepted bytes take precedence over a later error.
            return Ok(accepted);
        }
        let (accepted, stack) = self.enqueue_direct(buf, urgent.then_some(buf.len()))?;
        drop(cork_buf);
        // Established writes with space can queue data without waiting for a
        // namespace poll. Publish the work after releasing the socket locks.
        if accepted != 0 {
            stack.request_poll();
        }
        Ok(accepted)
    }

    pub(super) fn set_nodelay(&self, enabled: bool) {
        // Serialize the explicit push with writes, using the shutdown lock order.
        let mut cork = self.cork_buf.lock();
        let mut guard = self.inner.write();
        self.options
            .nagle_enabled
            .store(!enabled, core::sync::atomic::Ordering::Relaxed);
        let Some(inner) = guard.as_mut() else { return };
        if matches!(inner, inner::Inner::Listening(_)) {
            inner.for_each_socket_mut(|socket| socket.set_nagle_enabled(!enabled));
            return;
        }
        let pending = inner.with_data_socket_mut(|socket| {
            socket.set_nagle_enabled(!enabled);
            enabled && socket.may_send() && socket.unsent_bytes_if_window_open() != 0
        });
        if !enabled {
            return;
        }
        let stack = if pending == Some(true) {
            inner.stack().cloned()
        } else {
            None
        };
        drop(guard);

        // Each enable pushes already queued bytes, even if TCP_CORK stays set.
        // Leave asynchronous errors for the normal send and SO_ERROR paths.
        let stack = if cork.is_empty() {
            stack
        } else {
            self.flush_cork_locked(&mut cork).1.or(stack)
        };
        drop(cork);
        if let Some(stack) = stack {
            // A subsequent disable must not undo this push before the worker runs.
            stack.poll();
        }
    }

    pub(crate) fn flush_cork_buffer(&self) -> Result<(), SystemError> {
        self.push_cork(self.cork_buf.lock())
    }

    fn push_cork(
        &self,
        mut cork: crate::libs::mutex::MutexGuard<'_, CorkBuffer>,
    ) -> Result<(), SystemError> {
        let (result, progress) = self.flush_cork_locked(&mut cork);
        drop(cork);
        if let Some(stack) = progress {
            stack.request_poll();
        }
        result
    }

    // Keep the enqueue/consume transaction serialized with close, which can
    // transfer remaining bytes to the transport's deferred close queue.
    fn flush_cork_locked(
        &self,
        cork: &mut CorkBuffer,
    ) -> (Result<(), SystemError>, Option<Arc<TcpStack>>) {
        let mut progress = None;
        let result = loop {
            if cork.is_empty() {
                if self.options.tcp_cork.load(Ordering::Relaxed) == CorkMode::Draining {
                    self.options
                        .tcp_cork
                        .store(CorkMode::Off, Ordering::Release);
                }
                progress = self.maybe_complete_shutdown_wr_fin().or(progress);
                break Ok(());
            }
            match self.enqueue_direct(cork.pending(), cork.urgent_end) {
                Ok((0, _)) => break Err(SystemError::EAGAIN_OR_EWOULDBLOCK),
                Ok((sent, stack)) => {
                    cork.consume(sent);
                    progress = Some(stack);
                }
                Err(error) => break Err(error),
            }
        };
        (result, progress)
    }

    fn enqueue_direct(
        &self,
        buf: &[u8],
        urgent_end: Option<usize>,
    ) -> Result<(usize, Arc<TcpStack>), SystemError> {
        {
            let inner = self.inner.read();
            if let Some(inner::Inner::Established(est)) = inner.as_ref() {
                return est
                    .send_slice(buf, urgent_end)
                    .map(|accepted| (accepted, est.stack().clone()));
            }
        }
        self.try_send_after_connect(buf, urgent_end)
    }

    fn try_send_after_connect(
        &self,
        buf: &[u8],
        urgent_end: Option<usize>,
    ) -> Result<(usize, Arc<TcpStack>), SystemError> {
        let mut writer = self.inner.write();
        if matches!(writer.as_ref(), Some(inner::Inner::Connecting(_))) {
            let Some(inner::Inner::Connecting(conn)) = writer.take() else {
                unreachable!();
            };
            // A background cork flush must leave a failed connect result
            // available to the user-facing error boundary.
            if !conn.is_connected() {
                let error = if conn.failure_reason().is_some() || conn.is_refused_consumed() {
                    SystemError::EPIPE
                } else {
                    SystemError::EAGAIN_OR_EWOULDBLOCK
                };
                writer.replace(inner::Inner::Connecting(conn));
                return Err(error);
            }
            let (connected, result) = conn.into_result();
            let established = matches!(connected, inner::Inner::Established(_));
            writer.replace(connected);
            if !established {
                return Err(if result.is_ok() {
                    SystemError::EAGAIN_OR_EWOULDBLOCK
                } else {
                    SystemError::EPIPE
                });
            }
        }

        match writer.as_ref() {
            Some(inner::Inner::Established(est)) => est
                .send_slice(buf, urgent_end)
                .map(|accepted| (accepted, est.stack().clone())),
            Some(_) => Err(SystemError::EPIPE),
            None => Err(SystemError::ENOTCONN),
        }
    }
}

#[derive(Debug)]
struct CorkFlushTimer {
    socket: Weak<TcpSocket>,
}

impl TimerFunction for CorkFlushTimer {
    fn run(&mut self) -> Result<(), SystemError> {
        if let Some(socket) = self.socket.upgrade() {
            let socket = socket.clone();
            schedule_work(Work::new(move || {
                socket.handle_cork_timeout();
            }));
        }
        Ok(())
    }
}
