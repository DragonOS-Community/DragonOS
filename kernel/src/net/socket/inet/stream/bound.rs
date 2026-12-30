//! TCP protocol handles belong to a namespace, not an address-owning device.

use alloc::sync::Arc;
use smoltcp::{iface::SocketHandle, socket::tcp, wire::IpAddress};
use system_error::SystemError;

use crate::net::{socket::inet::common, tcp_stack::TcpStack};
use crate::process::namespace::net_namespace::NetNamespace;

#[derive(Debug)]
pub(crate) struct TcpBound {
    handle: SocketHandle,
    poll_on_drop: bool,
    pub(super) accept_notified: bool,
    netns: Arc<NetNamespace>,
    /// Passive-open option snapshot, transferred with the accepted handle.
    pub(super) pmtu_policies: [u8; 2],
}

impl Drop for TcpBound {
    fn drop(&mut self) {
        // A deferred close can only reap its handle after the last user
        // leaves. A synchronously removed handle may already be reused.
        if self.poll_on_drop {
            self.netns.wakeup_tcp_poll();
        }
    }
}

impl TcpBound {
    /// Used for already validated endpoints and replacement listener slots.
    #[expect(
        clippy::result_large_err,
        reason = "Return the original TCP owner on failed attachment without allocation"
    )]
    pub fn new(
        socket: tcp::Socket<'static>,
        netns: Arc<NetNamespace>,
    ) -> Result<Self, (tcp::Socket<'static>, SystemError)> {
        let mut sockets = netns.tcp_stack().sockets().lock();
        let handle = match sockets.try_add_no_grow(socket) {
            Ok(handle) => handle,
            Err(socket) => {
                drop(sockets);
                return Err((socket, SystemError::ENOBUFS));
            }
        };
        drop(sockets);
        Ok(Self {
            handle,
            poll_on_drop: true,
            accept_notified: false,
            netns,
            pmtu_policies: [1; 2],
        })
    }

    #[expect(
        clippy::result_large_err,
        reason = "Recoverable bind retains the original socket inventory on failure"
    )]
    pub fn bind_recoverable(
        socket: tcp::Socket<'static>,
        address: &IpAddress,
        netns: Arc<NetNamespace>,
    ) -> Result<Self, (tcp::Socket<'static>, SystemError)> {
        if !address.is_unspecified() && common::get_iface_for_local_bind(address, &netns).is_none()
        {
            let error = common::bind_addr_not_found_error(address, &netns);
            return Err((socket, error));
        }
        Self::new(socket, netns)
    }

    /// Observe and conditionally change the transport under one lock. A
    /// read-only pass leaves the cached protocol deadline intact.
    pub(super) fn update_if<R>(
        &self,
        test: impl FnOnce(&tcp::Socket<'static>) -> bool,
        update: impl FnOnce(&mut tcp::Socket<'static>) -> R,
    ) -> Option<R> {
        let mut sockets = self.stack().sockets().lock();
        test(sockets.get(self.handle)).then(|| update(sockets.get_mut(self.handle)))
    }

    pub fn with_mut<T: smoltcp::socket::AnySocket<'static>, R, F: FnMut(&mut T) -> R>(
        &self,
        mut f: F,
    ) -> R {
        f(self.stack().sockets().lock().get_mut::<T>(self.handle))
    }

    pub fn with<T: smoltcp::socket::AnySocket<'static>, R, F: Fn(&T) -> R>(&self, f: F) -> R {
        f(self.stack().sockets().lock().get::<T>(self.handle))
    }

    pub fn stack(&self) -> &Arc<TcpStack> {
        self.netns.tcp_stack()
    }

    pub fn netns(&self) -> Arc<NetNamespace> {
        self.netns.clone()
    }

    /// Unaccepted children have no descriptor that can observe their handle.
    /// Keep their transport until normal egress sends the reset or it expires.
    pub(super) fn stop_listener(mut self) {
        let stack = self.stack().clone();
        let mut sockets = stack.sockets().lock();
        let socket = sockets.get_mut::<tcp::Socket>(self.handle);
        socket.abort();
        self.poll_on_drop = false;
        if socket
            .local_endpoint()
            .is_some_and(|local| stack.retire_listener(self.handle, local.port))
        {
            let buffers = socket.take_aborted_buffers();
            drop(sockets);
            drop(buffers);
        } else {
            let retired = sockets.remove(self.handle);
            drop(sockets);
            drop(retired);
        }
    }

    fn fresh_transport(socket: &mut tcp::Socket<'static>) -> tcp::Socket<'static> {
        let rx_limit = socket.receive_buffer_limit();
        let tx_limit = socket.send_buffer_limit();
        let (rx, tx) = socket.take_aborted_buffers();
        super::inner::PreparedBuffers::from_existing(rx, tx, rx_limit, tx_limit).into_socket()
    }

    /// An automatic binding returns the rings directly to the unbound file.
    #[inline(never)]
    pub(super) fn stop_unbound(mut self) -> tcp::Socket<'static> {
        let stack = self.stack().clone();
        let mut sockets = stack.sockets().lock();
        let socket = sockets.get_mut::<tcp::Socket>(self.handle);
        socket.abort();
        self.poll_on_drop = false;
        if socket
            .local_endpoint()
            .is_some_and(|local| stack.retire_listener(self.handle, local.port))
        {
            return Self::fresh_transport(socket);
        }
        let smoltcp::socket::Socket::Tcp(mut socket) = sockets.remove(self.handle) else {
            unreachable!("TCP listener contains TCP")
        };
        socket.set_lifecycle_observer(None);
        socket
    }

    /// Explicit bindings keep an attached handle for subsequent connect/listen.
    #[inline(never)]
    pub(super) fn stop_bound(&self, spare: Option<SocketHandle>) {
        let stack = self.stack().clone();
        let mut sockets = stack.sockets().lock();
        let socket = sockets.get_mut::<tcp::Socket>(self.handle);
        socket.abort();
        if let Some(spare) = spare {
            if socket
                .local_endpoint()
                .is_some_and(|local| stack.retire_listener(spare, local.port))
            {
                let clean = Self::fresh_transport(socket);
                let pending = core::mem::replace(socket, clean);
                sockets.add_reserved(spare, pending);
            } else {
                sockets.cancel_reserved(spare);
            }
        }
    }

    pub fn handle(&self) -> SocketHandle {
        self.handle
    }

    // Keep the large transport return slot out of listener maintenance frames.
    #[inline(never)]
    pub fn release(self) {
        drop(self.into_socket());
    }

    pub fn into_socket(mut self) -> smoltcp::socket::Socket<'static> {
        self.poll_on_drop = false;
        self.stack().sockets().lock().remove(self.handle)
    }
}
