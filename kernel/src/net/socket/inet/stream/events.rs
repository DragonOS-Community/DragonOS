use super::inner;
use super::{TcpPoll, TcpSocket};

type EP = crate::filesystem::epoll::EPollEventType;

impl TcpSocket {
    pub(super) fn update_events(&self) {
        self.refresh_events(false);
    }

    pub(super) fn refresh_events(&self, broadcast: bool) -> TcpPoll {
        // If cork was disabled or SHUT_WR was requested while there are still cork-buffered bytes,
        // opportunistically flush them so the data does not become unreachable and FIN can be sent.
        if (!self
            .options
            .tcp_cork
            .load(core::sync::atomic::Ordering::Relaxed)
            || self.is_send_shutdown())
            && !self.cork_buf.lock().is_empty()
        {
            let _ = self.flush_cork_buffer();
        }

        let mut failed = false;
        let mut inner_guard = self.inner.read();
        if let Some(inner::Inner::Connecting(connecting)) = inner_guard.as_ref() {
            failed |= connecting.update_io_events(&self.pollee);
            if connecting.is_connected() {
                // Completion belongs to the socket state machine, not to a
                // subsequent send(). Otherwise a peer's first data/FIN stays
                // hidden behind the Connecting event and receive paths.
                drop(inner_guard);
                {
                    let mut writer = self.inner.write();
                    if matches!(writer.as_ref(), Some(inner::Inner::Connecting(conn)) if conn.is_connected())
                    {
                        let Some(inner::Inner::Connecting(conn)) = writer.take() else {
                            unreachable!();
                        };
                        let (established, _) = conn.into_result();
                        writer.replace(established);
                    }
                }
                inner_guard = self.inner.read();
            }
        }
        if matches!(inner_guard.as_ref(), Some(inner::Inner::Listening(ls)) if ls.has_excess_slots())
        {
            // A pending handshake can return to LISTEN after RST without an
            // accept. Reclaim its surplus slot through the existing event path.
            // Never upgrade while retaining the read lock; close/listen may
            // change the state before the write lock is acquired.
            drop(inner_guard);
            {
                let mut writer = self.inner.write();
                if let Some(inner::Inner::Listening(listening)) = writer.as_mut() {
                    listening.trim_excess();
                }
            }
            inner_guard = self.inner.read();
        }
        if matches!(inner_guard.as_ref(), Some(inner::Inner::Listening(_))) {
            // Rearming an idle slot and requesting task-context refill mutate
            // listener state. Never upgrade while retaining the read guard.
            drop(inner_guard);
            let mut writer = self.inner.write();
            if let Some(inner::Inner::Listening(listening)) = writer.as_mut() {
                listening.update_io_events(&self.pollee);
                // Decide under the listener write lock. A later handshake
                // publishes its own readiness through the next notification.
                return if self.do_poll() == 0 {
                    TcpPoll::IdleListener
                } else {
                    TcpPoll::Notify
                };
            }
            drop(writer);
            // Concurrent close changed the state; use a fresh read rather
            // than recursively retrying a racing event notification.
            inner_guard = self.inner.read();
        }
        let mut action = TcpPoll::Notify;
        match inner_guard.as_ref() {
            None | Some(inner::Inner::Listening(_)) => {}
            Some(inner::Inner::Init(_)) => {
                // TCP_CLOSE is writable and hung up. A failed connect may
                // have returned this socket to Init with stale receive bits.
                let mut events = EP::EPOLLHUP | EP::EPOLLOUT | EP::EPOLLWRNORM;
                if self.is_recv_shutdown() {
                    events |= EP::EPOLLIN | EP::EPOLLRDNORM | EP::EPOLLRDHUP;
                }
                // An error-queue reader can hold the same shared inner lock.
                let queue = self.error_queue.lock();
                if !queue.is_empty() {
                    events |= EP::EPOLLERR;
                }
                self.pollee.store(
                    events.bits() as usize,
                    core::sync::atomic::Ordering::Release,
                );
                return TcpPoll::Notify;
            }
            Some(inner::Inner::Closed(_)) => {
                // 显式关闭态：不再访问 smoltcp handle，只体现“已关闭”的可见事件。
                // 这里采用与 Init 一致的最小语义：设置 HUP，用于唤醒 poll/epoll 等等待者。
                self.pollee.fetch_or(
                    EP::EPOLLHUP.bits() as usize,
                    core::sync::atomic::Ordering::Relaxed,
                );
            }
            Some(inner::Inner::Connecting(connecting)) => {
                failed |= connecting.update_io_events(&self.pollee);
            }
            Some(inner::Inner::Established(established)) => {
                action =
                    established.update_io_events(&self.pollee, self.shutdown_bits(), broadcast);
            }
        };
        if self.error_queue_ready() {
            action = TcpPoll::Notify;
            self.pollee.fetch_or(
                EP::EPOLLERR.bits() as usize,
                core::sync::atomic::Ordering::Release,
            );
        } else if failed && matches!(action, TcpPoll::Notify) {
            action = TcpPoll::ConnectFailed;
        }
        action
    }

    /// Normal receive must not wake repeatedly for an extended error queue:
    /// MSG_ERRQUEUE owns that queue, while transport errors still wake recv.
    pub(super) fn recv_wait_ready(&self) -> bool {
        let events = self.check_io_event();
        if events.intersects(EP::EPOLLIN | EP::EPOLLHUP | EP::EPOLLRDHUP) {
            return true;
        }
        events.contains(EP::EPOLLERR)
            && self.inner.read().as_ref().is_some_and(|inner| {
                inner.with_socket(|socket| socket.pending_error().is_some()) == Some(true)
            })
    }

    #[inline]
    pub fn incoming(&self) -> bool {
        let events = EP::from_bits_truncate(self.do_poll() as u32);
        events.contains(EP::EPOLLIN)
            || events.contains(EP::EPOLLHUP)
            || events.contains(EP::EPOLLERR)
    }

    #[inline]
    pub fn do_poll(&self) -> usize {
        self.pollee.load(core::sync::atomic::Ordering::SeqCst)
    }

    #[allow(dead_code)]
    pub fn can_recv(&self) -> bool {
        self.check_io_event().contains(EP::EPOLLIN)
    }
    #[allow(dead_code)]
    pub fn check_io_event(&self) -> crate::filesystem::epoll::EPollEventType {
        self.update_events();
        EP::from_bits_truncate(self.do_poll() as u32)
    }
}
