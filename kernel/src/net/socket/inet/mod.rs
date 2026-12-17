use smoltcp;

pub mod raw;
// pub mod icmp;
pub mod common;
pub mod datagram;
pub mod stream;
pub mod syscall;

pub use datagram::UdpSocket;
pub use raw::RawSocket;

use smoltcp::wire::IpAddress;
use smoltcp::wire::IpEndpoint;
use smoltcp::wire::Ipv4Address;
use smoltcp::wire::Ipv6Address;

pub use stream::TcpSocket;
// pub use syscall::Inet;

use crate::filesystem::epoll::event_poll::EventPoll;

use super::Socket;

/// A local endpoint, which indicates that the local endpoint is unspecified.
///
/// According to the Linux man pages and the Linux implementation, `getsockname()` will _not_ fail
/// even if the socket is unbound. Instead, it will return an unspecified socket address. This
/// unspecified endpoint helps with that.
pub const UNSPECIFIED_LOCAL_ENDPOINT_V4: IpEndpoint =
    IpEndpoint::new(IpAddress::Ipv4(Ipv4Address::UNSPECIFIED), 0);
pub const UNSPECIFIED_LOCAL_ENDPOINT_V6: IpEndpoint =
    IpEndpoint::new(IpAddress::Ipv6(Ipv6Address::UNSPECIFIED), 0);

pub enum TcpPoll {
    /// No new event for direct waiters or epoll subscribers.
    Idle,
    WaitersOnly,
    /// Deliver only the new input events to interested epoll registrations.
    Input(crate::filesystem::epoll::EPollEventType),
    ConnectFailed,
    Notify,
}

pub trait InetSocket: Socket {
    /// Control feedback is delivered without holding the registry or TCP store.
    /// Only TCP owners participate; UDP and RAW keep their native registries.
    fn handle_tcp_icmp(&self, _feedback: &crate::net::icmp_error::IcmpErrorFeedback) {}
    /// Prepare bounded passive-open capacity before the transport store is locked.
    fn prepare_tcp_syn(&self, _local: smoltcp::wire::IpEndpoint, _device: u32) {}
    /// Only the existing namespace task poller calls this outside poll locks.
    fn refill_tcp_listener(&self) {}

    /// Refresh protocol state before an explicit notification.
    fn on_iface_events(&self) {}

    /// Called after an interface poll, outside protocol and registry locks.
    fn notify_iface_poll(&self) {
        self.notify();
    }

    /// Refresh state before a namespace TCP broadcast. A socket may suppress
    /// this broadcast only when it can prove there is no event to deliver.
    fn on_tcp_poll(&self) -> TcpPoll {
        self.on_iface_events();
        TcpPoll::Notify
    }

    fn notify(&self) {
        self.on_iface_events();
        self.notify_waiters();
    }

    fn notify_waiters(&self) {
        self.notify_waiters_with_hint(false);
    }

    fn notify_waiters_with_hint(&self, sync: bool) {
        // Wake threads blocked on this socket (send/recv/connect/accept).
        // Without this, only epoll waiters are woken and blocking syscalls can hang.
        let woken = self.wait_queue().wake_all();

        self.notify_epoll(self.check_io_event(), sync && woken == 0);
    }

    fn notify_epoll(&self, events: crate::filesystem::epoll::EPollEventType, sync: bool) {
        if let Err(e) = EventPoll::wakeup_epoll_with_hint(
            self.epoll_items().as_ref(),
            events,
            sync && events.contains(crate::filesystem::epoll::EPollEventType::EPOLLERR),
        ) {
            log::warn!(
                "InetSocket::notify: wakeup_epoll failed: {:?}, events={:?}",
                e,
                events
            );
        }
    }
}
