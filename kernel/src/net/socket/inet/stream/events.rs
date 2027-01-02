use super::inner;
use super::{TcpPoll, TcpSocket};

type EP = crate::filesystem::epoll::EPollEventType;

pub(super) struct Refresh {
    action: TcpPoll,
    urgent: bool,
}

impl Refresh {
    fn plain(action: TcpPoll) -> Self {
        Self {
            action,
            urgent: false,
        }
    }

    pub(super) fn transport(action: TcpPoll, socket: &smoltcp::socket::tcp::Socket) -> Self {
        Self {
            action,
            urgent: socket.has_urgent_notification(),
        }
    }
}

impl TcpSocket {
    pub(super) fn notify_events(&self, broadcast: bool) -> TcpPoll {
        let refresh = self.refresh_events(broadcast);
        // Ordinary polls never consume SIGURG. Recheck under the transport
        // lock only when the readiness snapshot saw a pending notification.
        if refresh.urgent {
            self.notify_urgent_owner();
        }
        refresh.action
    }

    pub(super) fn update_events(&self) {
        self.refresh_events(false);
    }

    /// Publish while both the transport (if any) and the error queue are
    /// stable. A delayed OR after dequeue could resurrect a consumed error.
    pub(super) fn publish_events(&self, mut events: EP) -> EP {
        // Ingress needs the same transport lock. For disconnected sockets
        // the inner read guard excludes a new connection and its first error.
        let queue = self.error_queue.get().map(|queue| queue.lock());
        // A queued handshake error keeps EPOLLERR visible until dequeue.
        // Its edge belongs to the failed connect, even when a local poll
        // observes the queue before the transport broadcast.
        if queue.as_ref().is_some_and(|queue| !queue.is_empty()) {
            events |= EP::EPOLLERR;
        }
        self.pollee.store(
            events.bits() as usize,
            core::sync::atomic::Ordering::Release,
        );
        events
    }

    fn publish_disconnected_events(&self, mut events: EP) {
        if self.disconnected_error.is_pending() {
            events |= EP::EPOLLERR;
        }
        self.publish_events(events);
    }

    fn refresh_events(&self, broadcast: bool) -> Refresh {
        self.retry_cork_flush();

        let mut inner_guard = self.inner.read();
        if let Some(inner::Inner::Connecting(connecting)) = inner_guard.as_ref() {
            let (connected, action) = connecting.update_io_events(self, broadcast);
            if !connected {
                return action;
            }
            // Completion belongs to the socket state machine, not to a
            // subsequent send(). Otherwise a peer's first data/FIN stays
            // hidden behind the Connecting event and receive paths.
            drop(inner_guard);
            {
                let mut writer = self.inner.write();
                if matches!(writer.as_ref(), Some(inner::Inner::Connecting(conn)) if conn.is_connected())
                {
                    inner::Inner::promote_connected(&mut writer);
                }
            }
            inner_guard = self.inner.read();
        }
        if let Some(inner::Inner::Listening(listener)) = inner_guard.as_ref() {
            if broadcast && listener.still_empty() {
                return Refresh::plain(TcpPoll::Idle);
            }
            // Rearming an idle slot and requesting task-context refill mutate
            // listener state. Never upgrade while retaining the read guard.
            drop(inner_guard);
            let mut writer = self.inner.write();
            if let Some(inner::Inner::Listening(listening)) = writer.as_mut() {
                return Refresh::plain(listening.update_io_events(self, broadcast));
            }
            drop(writer);
            // Concurrent close changed the state; use a fresh read rather
            // than recursively retrying a racing event notification.
            inner_guard = self.inner.read();
        }
        match inner_guard.as_ref() {
            None | Some(inner::Inner::Listening(_)) => Refresh::plain(TcpPoll::Notify),
            Some(inner::Inner::Init(_)) => {
                // TCP_CLOSE is writable and hung up. A failed connect may
                // have returned this socket to Init with stale receive bits.
                let mut events = EP::EPOLLHUP | EP::EPOLLOUT | EP::EPOLLWRNORM;
                if self.is_recv_shutdown() {
                    events |= EP::EPOLLIN | EP::EPOLLRDNORM | EP::EPOLLRDHUP;
                }
                // A poll snapshot can outlive a failed attempt. The initial
                // HUP is a level, not a new event on unrelated traffic.
                self.publish_disconnected_events(events);
                Refresh::plain(TcpPoll::WaitersOnly)
            }
            Some(inner::Inner::Closed(_)) => {
                let mut events = EP::from_bits_truncate(self.do_poll() as u32);
                events.remove(EP::EPOLLERR);
                self.publish_disconnected_events(events | EP::EPOLLHUP);
                Refresh::plain(TcpPoll::Notify)
            }
            // Promotion or listener maintenance dropped the original read
            // guard. A new attempt must publish its own result.
            Some(inner::Inner::Connecting(connecting)) => {
                connecting.update_io_events(self, broadcast).1
            }
            Some(inner::Inner::Established(established)) => {
                established.update_io_events(self, self.shutdown_bits(), broadcast)
            }
        }
    }

    // EPOLLERR also describes the extended error queue. Only a pending
    // transport error can stop ordinary stream I/O.
    pub(super) fn stream_error_ready(&self, events: EP) -> bool {
        events.contains(EP::EPOLLERR)
            && self.inner.read().as_ref().is_some_and(|inner| {
                inner.with_socket(|socket| socket.pending_error().is_some()) == Some(true)
            })
    }

    pub(super) fn recv_wait_ready(&self) -> bool {
        let events = self.check_io_event();
        events.intersects(EP::EPOLLIN | EP::EPOLLHUP | EP::EPOLLRDHUP)
            || self.stream_error_ready(events)
    }

    #[inline]
    pub fn incoming(&self) -> bool {
        // An earlier accept may have consumed the last child without a poll.
        let events = self.check_io_event();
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
