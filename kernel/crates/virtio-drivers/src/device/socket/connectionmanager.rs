use super::{
    protocol::VsockAddr, vsock::ConnectionInfo, DisconnectReason, ShutdownFlags, SocketError,
    VirtIOSocket, VsockEvent, VsockEventType,
};
use crate::{transport::Transport, Hal, Result};
use alloc::{boxed::Box, vec::Vec};
use core::cmp::min;
use core::convert::TryInto;
use core::hint::spin_loop;
use core::sync::atomic::{AtomicU64, Ordering};
use log::trace;
use zerocopy::FromZeroes;

const PER_CONNECTION_BUFFER_CAPACITY: usize = 1024;

/// Local identity of one connection attempt. It is never transmitted to the peer.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Ord, PartialOrd, Hash)]
pub struct ConnectionToken(u64);

impl ConnectionToken {
    /// Reserve an identity before publishing a pending connection.
    pub fn allocate() -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        Self(NEXT.fetch_add(1, Ordering::Relaxed))
    }
}

/// A higher level interface for VirtIO socket (vsock) devices.
///
/// This keeps track of multiple vsock connections.
///
/// # Example
///
/// ```
/// # use virtio_drivers::{Error, Hal};
/// # use virtio_drivers::transport::Transport;
/// use virtio_drivers::device::socket::{VirtIOSocket, VsockAddr, VsockConnectionManager, ShutdownFlags};
///
/// # fn example<HalImpl: Hal, T: Transport>(transport: T) -> Result<(), Error> {
/// let mut socket = VsockConnectionManager::new(VirtIOSocket::<HalImpl, _>::new(transport)?);
///
/// // Start a thread to call `socket.poll()` and handle events.
///
/// let remote_address = VsockAddr { cid: 2, port: 42 };
/// let local_port = 1234;
/// socket.connect(remote_address, local_port)?;
///
/// // Wait until `socket.poll()` returns an event indicating that the socket is connected.
///
/// socket.send(remote_address, local_port, "Hello world".as_bytes())?;
///
/// socket.shutdown(remote_address, local_port, ShutdownFlags::all())?;
/// # Ok(())
/// # }
/// ```
pub struct VsockConnectionManager<H: Hal, T: Transport> {
    driver: VirtIOSocket<H, T>,
    connections: Vec<Connection>,
    listening_ports: Vec<u32>,
}

#[derive(Debug)]
struct Connection {
    token: ConnectionToken,
    info: ConnectionInfo,
    buffer: RingBuffer,
    local_shutdown: ShutdownFlags,
    peer_shutdown: ShutdownFlags,
    close_after_read: Option<CloseAction>,
}

#[derive(Clone, Copy, Debug)]
enum CloseAction {
    Remove,
    AcknowledgeShutdown,
}

impl Connection {
    fn new(peer: VsockAddr, local_port: u32, token: ConnectionToken) -> Self {
        let mut info = ConnectionInfo::new(peer, local_port);
        info.buf_alloc = PER_CONNECTION_BUFFER_CAPACITY.try_into().unwrap();
        Self {
            token,
            info,
            buffer: RingBuffer::new(PER_CONNECTION_BUFFER_CAPACITY),
            local_shutdown: ShutdownFlags::empty(),
            peer_shutdown: ShutdownFlags::empty(),
            close_after_read: None,
        }
    }
}

impl<H: Hal, T: Transport> VsockConnectionManager<H, T> {
    /// Construct a new connection manager wrapping the given low-level VirtIO socket driver.
    pub fn new(driver: VirtIOSocket<H, T>) -> Self {
        Self {
            driver,
            connections: Vec::new(),
            listening_ports: Vec::new(),
        }
    }

    /// Returns the CID which has been assigned to this guest.
    pub fn guest_cid(&self) -> u64 {
        self.driver.guest_cid()
    }

    /// Allows incoming connections on the given port number.
    pub fn listen(&mut self, port: u32) {
        if !self.listening_ports.contains(&port) {
            self.listening_ports.push(port);
        }
    }

    /// Stops allowing incoming connections on the given port number.
    pub fn unlisten(&mut self, port: u32) {
        self.listening_ports.retain(|p| *p != port);
    }

    /// Sends a request to connect to the given destination.
    ///
    /// This returns as soon as the request is sent; you should wait until `poll` returns a
    /// `VsockEventType::Connected` event indicating that the peer has accepted the connection
    /// before sending data.
    pub fn connect(&mut self, destination: VsockAddr, src_port: u32) -> Result {
        self.connect_with_token(destination, src_port, ConnectionToken::allocate())
    }

    /// Connect on behalf of a caller which has already reserved its local identity.
    pub fn connect_with_token(
        &mut self,
        destination: VsockAddr,
        src_port: u32,
        token: ConnectionToken,
    ) -> Result {
        if self.connections.iter().any(|connection| {
            connection.token == token
                || (connection.info.dst == destination && connection.info.src_port == src_port)
        }) {
            return Err(SocketError::ConnectionExists.into());
        }

        let new_connection = Connection::new(destination, src_port, token);

        self.driver.connect(&new_connection.info)?;
        trace!("Connection requested: {:?}", new_connection.info);
        self.connections.push(new_connection);
        Ok(())
    }

    /// Sends the buffer to the destination.
    pub fn send(&mut self, destination: VsockAddr, src_port: u32, buffer: &[u8]) -> Result {
        let (_, connection) = get_connection(&mut self.connections, destination, src_port)?;
        self.driver.send(buffer, &mut connection.info)
    }

    /// Sends on the connection owned by the caller.
    pub fn send_owned(&mut self, token: ConnectionToken, buffer: &[u8]) -> Result {
        let index = self.owned_index(token)?;
        self.driver.send(buffer, &mut self.connections[index].info)
    }

    fn owned_index(&self, token: ConnectionToken) -> Result<usize> {
        self.connections
            .iter()
            .position(|c| c.token == token)
            .ok_or(SocketError::NotConnected.into())
    }

    /// Polls the vsock device to receive data or other updates.
    ///
    /// Handles internal control packets until an event is available or the RX queue is empty.
    /// `None` means the queue is empty; errors are returned without further polling.
    pub fn poll(&mut self) -> Result<Option<VsockEvent>> {
        Ok(self.poll_with_token()?.map(|(_, event)| event))
    }

    /// Return the identity even when processing this event retires the connection.
    pub fn poll_with_token(&mut self) -> Result<Option<(ConnectionToken, VsockEvent)>> {
        loop {
            let guest_cid = self.driver.guest_cid();
            let connections = &mut self.connections;

            let mut consumed = false;
            let result = self.driver.poll(|event, body| {
                consumed = true;
                let connection = get_connection_for_event(connections, &event, guest_cid);

                // Skip events which don't match any connection we know about, unless they are a
                // connection request.
                let connection = if let Some((_, connection)) = connection {
                    if let VsockEventType::ConnectionRequest = event.event_type {
                        return Ok(None);
                    }
                    connection
                } else if let VsockEventType::ConnectionRequest = event.event_type {
                    // If the requested connection already exists or the CID isn't ours, ignore it.
                    if event.destination.cid != guest_cid {
                        return Ok(None);
                    }
                    // Add the new connection to our list, at least for now. It will be removed again
                    // below if we weren't listening on the port.
                    connections.push(Connection::new(
                        event.source,
                        event.destination.port,
                        ConnectionToken::allocate(),
                    ));
                    connections.last_mut().unwrap()
                } else {
                    return Ok(None);
                };

                // Update stored connection info.
                connection.info.update_for_event(&event);

                if let VsockEventType::Received { length } = event.event_type {
                    // Copy to buffer
                    if !connection.buffer.add(body) {
                        return Err(SocketError::OutputBufferTooShort(length).into());
                    }
                }

                Ok(Some(event))
            })?;

            let Some(mut event) = result else {
                if consumed {
                    // Ignoring a packet does not mean that the RX queue is empty.
                    continue;
                }
                return Ok(None);
            };

            // The connection must exist because we found it above in the callback.
            let (connection_index, connection) =
                get_connection_for_event(connections, &event, guest_cid).unwrap();

            let token = connection.token;
            let close = match event.event_type {
                VsockEventType::ConnectionRequest => {
                    if self.listening_ports.contains(&event.destination.port) {
                        self.driver.accept(&connection.info)?;
                    } else {
                        // Reject the connection request and remove it from our list.
                        self.driver.force_close(&connection.info)?;
                        self.connections.swap_remove(connection_index);

                        // No need to pass the request on to the client, as we've already rejected it.
                        continue;
                    }
                    None
                }
                VsockEventType::Connected => None,
                VsockEventType::Shutdown(directions) => {
                    if directions.is_empty() {
                        continue;
                    }
                    connection.peer_shutdown |= directions;
                    event.event_type = VsockEventType::Shutdown(connection.peer_shutdown);
                    connection
                        .peer_shutdown
                        .is_all()
                        .then_some(CloseAction::AcknowledgeShutdown)
                }
                VsockEventType::Disconnected { .. } => {
                    if connection.local_shutdown.is_all() {
                        event.event_type = VsockEventType::Disconnected {
                            reason: DisconnectReason::ShutdownComplete,
                        };
                    }
                    Some(CloseAction::Remove)
                }
                VsockEventType::Received { .. } => {
                    // Already copied the buffer in the callback above.
                    None
                }
                VsockEventType::CreditRequest => {
                    // If the peer requested credit, send an update.
                    self.driver.credit_update(&connection.info)?;
                    // No need to pass the request on to the client, we've already handled it.
                    continue;
                }
                VsockEventType::CreditUpdate => None,
            };
            if let Some(action) = close {
                if connection.buffer.is_empty() {
                    if let CloseAction::AcknowledgeShutdown = action {
                        self.driver.force_close(&connection.info)?;
                    }
                    self.connections.swap_remove(connection_index);
                } else {
                    connection.close_after_read = Some(action);
                }
            }

            return Ok(Some((token, event)));
        }
    }

    /// Reads data received from the given connection.
    pub fn recv(&mut self, peer: VsockAddr, src_port: u32, buffer: &mut [u8]) -> Result<usize> {
        let (connection_index, connection) = get_connection(&mut self.connections, peer, src_port)?;

        // Copy from ring buffer
        let bytes_read = connection.buffer.drain(buffer);

        connection.info.done_forwarding(bytes_read);

        if connection.buffer.is_empty() {
            if let Some(action) = connection.close_after_read {
                if let CloseAction::AcknowledgeShutdown = action {
                    self.driver.force_close(&connection.info)?;
                }
                self.connections.swap_remove(connection_index);
            }
        }

        Ok(bytes_read)
    }

    /// Returns the number of bytes in the receive buffer available to be read by `recv`.
    ///
    /// When the available bytes is 0, it indicates that the receive buffer is empty and does not
    /// contain any data.
    pub fn recv_buffer_available_bytes(&mut self, peer: VsockAddr, src_port: u32) -> Result<usize> {
        let (_, connection) = get_connection(&mut self.connections, peer, src_port)?;
        Ok(connection.buffer.used())
    }

    /// Sends a credit update to the given peer.
    pub fn update_credit(&mut self, peer: VsockAddr, src_port: u32) -> Result {
        let (_, connection) = get_connection(&mut self.connections, peer, src_port)?;
        self.driver.credit_update(&connection.info)
    }

    /// Publish cumulative credit unless a subsequent packet retired this connection.
    pub fn flush_credit(&mut self, token: ConnectionToken) -> Result {
        let Some(connection) = self.connections.iter().find(|c| c.token == token) else {
            return Ok(());
        };
        self.driver.credit_update(&connection.info)
    }

    /// Blocks until we get some event from the vsock device.
    pub fn wait_for_event(&mut self) -> Result<VsockEvent> {
        loop {
            if let Some(event) = self.poll()? {
                return Ok(event);
            } else {
                spin_loop();
            }
        }
    }

    /// Requests to shut down the connection cleanly.
    ///
    /// This returns as soon as the request is sent; you should wait until `poll` returns a
    /// `VsockEventType::Disconnected` event if you want to know that the peer has acknowledged the
    /// shutdown.
    pub fn shutdown(
        &mut self,
        destination: VsockAddr,
        src_port: u32,
        directions: ShutdownFlags,
    ) -> Result {
        let (_, connection) = get_connection(&mut self.connections, destination, src_port)?;
        Self::shutdown_connection(&mut self.driver, connection, directions)
    }

    /// Shuts down only the connection owned by the caller.
    pub fn shutdown_owned(&mut self, token: ConnectionToken, directions: ShutdownFlags) -> Result {
        let index = self.owned_index(token)?;
        Self::shutdown_connection(&mut self.driver, &mut self.connections[index], directions)
    }

    fn shutdown_connection(
        driver: &mut VirtIOSocket<H, T>,
        connection: &mut Connection,
        directions: ShutdownFlags,
    ) -> Result {
        driver.shutdown(&connection.info, directions)?;
        connection.local_shutdown |= directions;
        Ok(())
    }

    /// Forcibly closes the connection without waiting for the peer.
    pub fn force_close(&mut self, destination: VsockAddr, src_port: u32) -> Result {
        let (index, _) = get_connection(&mut self.connections, destination, src_port)?;
        self.force_close_at(index)
    }

    /// Resets only the connection owned by the caller.
    pub fn force_close_owned(&mut self, token: ConnectionToken) -> Result {
        let index = self.owned_index(token)?;
        self.force_close_at(index)
    }

    fn force_close_at(&mut self, index: usize) -> Result {
        self.driver.force_close(&self.connections[index].info)?;

        self.connections.swap_remove(index);
        Ok(())
    }
}

/// Returns the connection from the given list matching the given peer address and local port, and
/// its index.
///
/// Returns `Err(SocketError::NotConnected)` if there is no matching connection in the list.
fn get_connection(
    connections: &mut [Connection],
    peer: VsockAddr,
    local_port: u32,
) -> core::result::Result<(usize, &mut Connection), SocketError> {
    connections
        .iter_mut()
        .enumerate()
        .find(|(_, connection)| {
            connection.info.dst == peer && connection.info.src_port == local_port
        })
        .ok_or(SocketError::NotConnected)
}

/// Returns the connection from the given list matching the event, if any, and its index.
fn get_connection_for_event<'a>(
    connections: &'a mut [Connection],
    event: &VsockEvent,
    local_cid: u64,
) -> Option<(usize, &'a mut Connection)> {
    connections
        .iter_mut()
        .enumerate()
        .find(|(_, connection)| event.matches_connection(&connection.info, local_cid))
}

#[derive(Debug)]
struct RingBuffer {
    buffer: Box<[u8]>,
    /// The number of bytes currently in the buffer.
    used: usize,
    /// The index of the first used byte in the buffer.
    start: usize,
}

impl RingBuffer {
    pub fn new(capacity: usize) -> Self {
        Self {
            buffer: FromZeroes::new_box_slice_zeroed(capacity),
            used: 0,
            start: 0,
        }
    }

    /// Returns the number of bytes currently used in the buffer.
    pub fn used(&self) -> usize {
        self.used
    }

    /// Returns true iff there are currently no bytes in the buffer.
    pub fn is_empty(&self) -> bool {
        self.used == 0
    }

    /// Returns the number of bytes currently free in the buffer.
    pub fn free(&self) -> usize {
        self.buffer.len() - self.used
    }

    /// Adds the given bytes to the buffer if there is enough capacity for them all.
    ///
    /// Returns true if they were added, or false if they were not.
    pub fn add(&mut self, bytes: &[u8]) -> bool {
        if bytes.len() > self.free() {
            return false;
        }

        // The index of the first available position in the buffer.
        let first_available = (self.start + self.used) % self.buffer.len();
        // The number of bytes to copy from `bytes` to `buffer` between `first_available` and
        // `buffer.len()`.
        let copy_length_before_wraparound = min(bytes.len(), self.buffer.len() - first_available);
        self.buffer[first_available..first_available + copy_length_before_wraparound]
            .copy_from_slice(&bytes[0..copy_length_before_wraparound]);
        if let Some(bytes_after_wraparound) = bytes.get(copy_length_before_wraparound..) {
            self.buffer[0..bytes_after_wraparound.len()].copy_from_slice(bytes_after_wraparound);
        }
        self.used += bytes.len();

        true
    }

    /// Reads and removes as many bytes as possible from the buffer, up to the length of the given
    /// buffer.
    pub fn drain(&mut self, out: &mut [u8]) -> usize {
        let bytes_read = min(self.used, out.len());

        // The number of bytes to copy out between `start` and the end of the buffer.
        let read_before_wraparound = min(bytes_read, self.buffer.len() - self.start);
        // The number of bytes to copy out from the beginning of the buffer after wrapping around.
        let read_after_wraparound = bytes_read
            .checked_sub(read_before_wraparound)
            .unwrap_or_default();

        out[0..read_before_wraparound]
            .copy_from_slice(&self.buffer[self.start..self.start + read_before_wraparound]);
        out[read_before_wraparound..bytes_read]
            .copy_from_slice(&self.buffer[0..read_after_wraparound]);

        self.used -= bytes_read;
        self.start = (self.start + bytes_read) % self.buffer.len();

        bytes_read
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        device::socket::{
            protocol::{SocketType, VirtioVsockConfig, VirtioVsockHdr, VirtioVsockOp},
            vsock::{VsockBufferStatus, QUEUE_SIZE, RX_QUEUE_IDX, TX_QUEUE_IDX},
        },
        hal::fake::FakeHal,
        transport::{
            fake::{FakeTransport, QueueStatus, State},
            DeviceType,
        },
        volatile::ReadOnly,
    };
    use alloc::{sync::Arc, vec};
    use core::{mem::size_of, ptr::NonNull};
    use std::{sync::Mutex, thread};
    use zerocopy::{AsBytes, FromBytes};

    #[test]
    fn internal_packets_do_not_hide_queued_data() {
        for op in [
            VirtioVsockOp::Rst,
            VirtioVsockOp::CreditRequest,
            VirtioVsockOp::Shutdown,
            VirtioVsockOp::Request,
        ] {
            queued_data_after_internal_packet(op, true);
            queued_data_after_internal_packet(op, false);
        }
    }

    fn connected_socket(
        config: &mut VirtioVsockConfig,
        peer: VsockAddr,
        guest_port: u32,
    ) -> (
        VsockConnectionManager<FakeHal, FakeTransport<VirtioVsockConfig>>,
        Arc<Mutex<State>>,
    ) {
        let state = Arc::new(Mutex::new(State {
            queues: vec![
                QueueStatus::default(),
                QueueStatus::default(),
                QueueStatus::default(),
            ],
            ..Default::default()
        }));
        let transport = FakeTransport {
            device_type: DeviceType::Socket,
            max_queue_size: 32,
            device_features: 0,
            config_space: NonNull::from(config),
            state: state.clone(),
        };
        let mut socket =
            VsockConnectionManager::new(VirtIOSocket::<FakeHal, _>::new(transport).unwrap());
        socket.connections.push(Connection::new(
            peer,
            guest_port,
            ConnectionToken::allocate(),
        ));
        (socket, state)
    }

    #[test]
    fn cumulative_credit_is_bound_to_the_original_connection() {
        let peer = VsockAddr { cid: 2, port: 1234 };
        let guest_port = 4321;
        let mut config_space = VirtioVsockConfig {
            guest_cid_low: ReadOnly::new(66),
            guest_cid_high: ReadOnly::new(0),
        };
        let (mut socket, state) = connected_socket(&mut config_space, peer, guest_port);
        let owner = socket.connections[0].token;
        for size in [468, 468, 88] {
            assert!(socket.connections[0].buffer.add(&[7; 468][..size]));
            let mut data = [0; 468];
            assert_eq!(socket.recv(peer, guest_port, &mut data).unwrap(), size);
        }

        let device = state.clone();
        let ack = thread::spawn(move || {
            State::wait_until_queue_notified(&device, TX_QUEUE_IDX);
            let bytes = device
                .lock()
                .unwrap()
                .read_from_queue::<QUEUE_SIZE>(TX_QUEUE_IDX);
            VirtioVsockHdr::read_from(bytes.as_slice()).unwrap()
        });
        socket.flush_credit(owner).unwrap();
        let ack = ack.join().unwrap();
        assert_eq!(ack.op.get(), VirtioVsockOp::CreditUpdate as u16);
        assert_eq!(ack.fwd_cnt.get(), 1024);

        // Reusing both endpoints must not publish the new connection's credit.
        socket.connections[0] = Connection::new(peer, guest_port, ConnectionToken::allocate());
        socket.flush_credit(owner).unwrap();
        assert!(!state.lock().unwrap().queues[TX_QUEUE_IDX as usize]
            .notified
            .load(Ordering::Acquire));
    }

    fn queued_data_after_internal_packet(op: VirtioVsockOp, with_data: bool) {
        let peer = VsockAddr { cid: 2, port: 1234 };
        let guest_port = 4321;
        let mut config_space = VirtioVsockConfig {
            guest_cid_low: ReadOnly::new(66),
            guest_cid_high: ReadOnly::new(0),
        };
        let (mut socket, state) = connected_socket(&mut config_space, peer, guest_port);
        let header = VirtioVsockHdr {
            op: op.into(),
            src_cid: peer.cid.into(),
            dst_cid: 66.into(),
            src_port: if matches!(op, VirtioVsockOp::CreditRequest | VirtioVsockOp::Shutdown) {
                peer.port
            } else {
                peer.port + 1
            }
            .into(),
            dst_port: if op == VirtioVsockOp::Request {
                guest_port + 1
            } else {
                guest_port
            }
            .into(),
            len: 0.into(),
            socket_type: SocketType::Stream.into(),
            flags: 0.into(),
            buf_alloc: 1024.into(),
            fwd_cnt: 0.into(),
        };
        let payload = b"queued data";
        let mut data = VirtioVsockHdr {
            op: VirtioVsockOp::Rw.into(),
            src_port: peer.port.into(),
            dst_port: guest_port.into(),
            len: (payload.len() as u32).into(),
            ..header
        }
        .as_bytes()
        .to_vec();
        data.extend_from_slice(payload);
        {
            let mut device = state.lock().unwrap();
            // Publish both packets together; no further RX notification is needed.
            device.write_to_queue::<QUEUE_SIZE>(RX_QUEUE_IDX, header.as_bytes());
            if with_data {
                device.write_to_queue::<QUEUE_SIZE>(RX_QUEUE_IDX, &data);
            }
        }
        let response = if matches!(op, VirtioVsockOp::Rst | VirtioVsockOp::Shutdown) {
            None
        } else {
            let device_state = state.clone();
            Some(thread::spawn(move || {
                State::wait_until_queue_notified(&device_state, TX_QUEUE_IDX);
                let bytes = device_state
                    .lock()
                    .unwrap()
                    .read_from_queue::<QUEUE_SIZE>(TX_QUEUE_IDX);
                let reply = VirtioVsockHdr::read_from(bytes.as_slice()).unwrap();
                let expected = if op == VirtioVsockOp::CreditRequest {
                    VirtioVsockOp::CreditUpdate
                } else {
                    VirtioVsockOp::Rst
                };
                assert_eq!(reply.op.get(), expected as u16);
            }))
        };
        let event = socket.poll().unwrap();
        if let Some(response) = response {
            response.join().unwrap();
        }
        if !with_data {
            assert!(event.is_none());
            assert_eq!(socket.connections.len(), 1);
            return;
        }
        assert!(matches!(event.unwrap().event_type,
            VsockEventType::Received { length } if length == payload.len()));
        let mut received = [0; 32];
        let count = socket.recv(peer, guest_port, &mut received).unwrap();
        assert_eq!(&received[..count], payload);
        assert!(socket.poll().unwrap().is_none());
    }

    #[test]
    fn send_recv() {
        let host_cid = 2;
        let guest_cid = 66;
        let host_port = 1234;
        let guest_port = 4321;
        let host_address = VsockAddr {
            cid: host_cid,
            port: host_port,
        };
        let hello_from_guest = "Hello from guest";
        let hello_from_host = "Hello from host";

        let mut config_space = VirtioVsockConfig {
            guest_cid_low: ReadOnly::new(66),
            guest_cid_high: ReadOnly::new(0),
        };
        let state = Arc::new(Mutex::new(State {
            queues: vec![
                QueueStatus::default(),
                QueueStatus::default(),
                QueueStatus::default(),
            ],
            ..Default::default()
        }));
        let transport = FakeTransport {
            device_type: DeviceType::Socket,
            max_queue_size: 32,
            device_features: 0,
            config_space: NonNull::from(&mut config_space),
            state: state.clone(),
        };
        let mut socket = VsockConnectionManager::new(
            VirtIOSocket::<FakeHal, FakeTransport<VirtioVsockConfig>>::new(transport).unwrap(),
        );

        // Start a thread to simulate the device.
        let handle = thread::spawn(move || {
            // Wait for connection request.
            State::wait_until_queue_notified(&state, TX_QUEUE_IDX);
            assert_eq!(
                VirtioVsockHdr::read_from(
                    state
                        .lock()
                        .unwrap()
                        .read_from_queue::<QUEUE_SIZE>(TX_QUEUE_IDX)
                        .as_slice()
                )
                .unwrap(),
                VirtioVsockHdr {
                    op: VirtioVsockOp::Request.into(),
                    src_cid: guest_cid.into(),
                    dst_cid: host_cid.into(),
                    src_port: guest_port.into(),
                    dst_port: host_port.into(),
                    len: 0.into(),
                    socket_type: SocketType::Stream.into(),
                    flags: 0.into(),
                    buf_alloc: 1024.into(),
                    fwd_cnt: 0.into(),
                }
            );

            // Accept connection and give the peer enough credit to send the message.
            state.lock().unwrap().write_to_queue::<QUEUE_SIZE>(
                RX_QUEUE_IDX,
                VirtioVsockHdr {
                    op: VirtioVsockOp::Response.into(),
                    src_cid: host_cid.into(),
                    dst_cid: guest_cid.into(),
                    src_port: host_port.into(),
                    dst_port: guest_port.into(),
                    len: 0.into(),
                    socket_type: SocketType::Stream.into(),
                    flags: 0.into(),
                    buf_alloc: 50.into(),
                    fwd_cnt: 0.into(),
                }
                .as_bytes(),
            );

            // Expect the guest to send some data.
            State::wait_until_queue_notified(&state, TX_QUEUE_IDX);
            let request = state
                .lock()
                .unwrap()
                .read_from_queue::<QUEUE_SIZE>(TX_QUEUE_IDX);
            assert_eq!(
                request.len(),
                size_of::<VirtioVsockHdr>() + hello_from_guest.len()
            );
            assert_eq!(
                VirtioVsockHdr::read_from_prefix(request.as_slice()).unwrap(),
                VirtioVsockHdr {
                    op: VirtioVsockOp::Rw.into(),
                    src_cid: guest_cid.into(),
                    dst_cid: host_cid.into(),
                    src_port: guest_port.into(),
                    dst_port: host_port.into(),
                    len: (hello_from_guest.len() as u32).into(),
                    socket_type: SocketType::Stream.into(),
                    flags: 0.into(),
                    buf_alloc: 1024.into(),
                    fwd_cnt: 0.into(),
                }
            );
            assert_eq!(
                &request[size_of::<VirtioVsockHdr>()..],
                hello_from_guest.as_bytes()
            );

            println!("Host sending");

            let control = VirtioVsockHdr {
                op: VirtioVsockOp::Shutdown.into(),
                src_cid: host_cid.into(),
                dst_cid: guest_cid.into(),
                src_port: host_port.into(),
                dst_port: guest_port.into(),
                flags: ShutdownFlags::RECEIVE.bits().into(),
                buf_alloc: 50.into(),
                fwd_cnt: (hello_from_guest.len() as u32).into(),
                ..Default::default()
            };
            state
                .lock()
                .unwrap()
                .write_to_queue::<QUEUE_SIZE>(RX_QUEUE_IDX, control.as_bytes());

            // Send a response.
            let mut response = vec![0; size_of::<VirtioVsockHdr>() + hello_from_host.len()];
            VirtioVsockHdr {
                op: VirtioVsockOp::Rw.into(),
                src_cid: host_cid.into(),
                dst_cid: guest_cid.into(),
                src_port: host_port.into(),
                dst_port: guest_port.into(),
                len: (hello_from_host.len() as u32).into(),
                socket_type: SocketType::Stream.into(),
                flags: 0.into(),
                buf_alloc: 50.into(),
                fwd_cnt: (hello_from_guest.len() as u32).into(),
            }
            .write_to_prefix(response.as_mut_slice());
            response[size_of::<VirtioVsockHdr>()..].copy_from_slice(hello_from_host.as_bytes());
            state
                .lock()
                .unwrap()
                .write_to_queue::<QUEUE_SIZE>(RX_QUEUE_IDX, &response);

            // Expect two calls to close different directions.
            for direction in [ShutdownFlags::SEND, ShutdownFlags::RECEIVE] {
                State::wait_until_queue_notified(&state, TX_QUEUE_IDX);
                assert_eq!(
                    VirtioVsockHdr::read_from(
                        state
                            .lock()
                            .unwrap()
                            .read_from_queue::<QUEUE_SIZE>(TX_QUEUE_IDX)
                            .as_slice()
                    )
                    .unwrap(),
                    VirtioVsockHdr {
                        op: VirtioVsockOp::Shutdown.into(),
                        src_cid: guest_cid.into(),
                        dst_cid: host_cid.into(),
                        src_port: guest_port.into(),
                        dst_port: host_port.into(),
                        len: 0.into(),
                        socket_type: SocketType::Stream.into(),
                        flags: direction.bits().into(),
                        buf_alloc: 1024.into(),
                        fwd_cnt: (hello_from_host.len() as u32).into(),
                    }
                );
            }
            let acknowledgement = VirtioVsockHdr {
                op: VirtioVsockOp::Rst.into(),
                flags: 0.into(),
                ..control
            };
            state
                .lock()
                .unwrap()
                .write_to_queue::<QUEUE_SIZE>(RX_QUEUE_IDX, acknowledgement.as_bytes());
        });

        let token = ConnectionToken::allocate();
        socket
            .connect_with_token(host_address, guest_port, token)
            .unwrap();
        assert_eq!(
            socket.wait_for_event().unwrap(),
            VsockEvent {
                source: host_address,
                destination: VsockAddr {
                    cid: guest_cid,
                    port: guest_port,
                },
                event_type: VsockEventType::Connected,
                buffer_status: VsockBufferStatus {
                    buffer_allocation: 50,
                    forward_count: 0,
                },
            }
        );
        println!("Guest sending");
        socket
            .send_owned(token, "Hello from guest".as_bytes())
            .unwrap();
        assert_eq!(
            socket.wait_for_event().unwrap().event_type,
            VsockEventType::Shutdown(ShutdownFlags::RECEIVE)
        );
        println!("Guest waiting to receive.");
        assert_eq!(
            socket.wait_for_event().unwrap(),
            VsockEvent {
                source: host_address,
                destination: VsockAddr {
                    cid: guest_cid,
                    port: guest_port,
                },
                event_type: VsockEventType::Received {
                    length: hello_from_host.len()
                },
                buffer_status: VsockBufferStatus {
                    buffer_allocation: 50,
                    forward_count: hello_from_guest.len() as u32,
                },
            }
        );
        println!("Guest getting received data.");
        let mut buffer = [0u8; 64];
        assert_eq!(
            socket.recv(host_address, guest_port, &mut buffer).unwrap(),
            hello_from_host.len()
        );
        assert_eq!(
            &buffer[0..hello_from_host.len()],
            hello_from_host.as_bytes()
        );
        for direction in [ShutdownFlags::SEND, ShutdownFlags::RECEIVE] {
            socket.shutdown_owned(token, direction).unwrap();
        }

        assert_eq!(
            socket.wait_for_event().unwrap().event_type,
            VsockEventType::Disconnected {
                reason: DisconnectReason::ShutdownComplete,
            }
        );
        assert!(socket.connections.is_empty());

        let successor = ConnectionToken::allocate();
        socket
            .connections
            .push(Connection::new(host_address, guest_port, successor));
        for result in [
            socket.send_owned(token, b"data"),
            socket.shutdown_owned(token, ShutdownFlags::all()),
            socket.force_close_owned(token),
        ] {
            assert!(matches!(
                result,
                Err(crate::Error::SocketDeviceError(SocketError::NotConnected))
            ));
        }
        let index = socket.owned_index(successor).unwrap();
        assert!(socket.connections[index].local_shutdown.is_empty());
        assert!(socket.connections[index].buffer.is_empty());

        handle.join().unwrap();
    }

    #[test]
    fn incoming_connection() {
        let host_cid = 2;
        let guest_cid = 66;
        let host_port = 1234;
        let guest_port = 4321;
        let wrong_guest_port = 4444;
        let host_address = VsockAddr {
            cid: host_cid,
            port: host_port,
        };

        let mut config_space = VirtioVsockConfig {
            guest_cid_low: ReadOnly::new(66),
            guest_cid_high: ReadOnly::new(0),
        };
        let state = Arc::new(Mutex::new(State {
            queues: vec![
                QueueStatus::default(),
                QueueStatus::default(),
                QueueStatus::default(),
            ],
            ..Default::default()
        }));
        let transport = FakeTransport {
            device_type: DeviceType::Socket,
            max_queue_size: 32,
            device_features: 0,
            config_space: NonNull::from(&mut config_space),
            state: state.clone(),
        };
        let mut socket = VsockConnectionManager::new(
            VirtIOSocket::<FakeHal, FakeTransport<VirtioVsockConfig>>::new(transport).unwrap(),
        );

        socket.listen(guest_port);

        // Start a thread to simulate the device.
        let handle = thread::spawn(move || {
            // Send a connection request for a port the guest isn't listening on.
            println!("Host sending connection request to wrong port");
            state.lock().unwrap().write_to_queue::<QUEUE_SIZE>(
                RX_QUEUE_IDX,
                VirtioVsockHdr {
                    op: VirtioVsockOp::Request.into(),
                    src_cid: host_cid.into(),
                    dst_cid: guest_cid.into(),
                    src_port: host_port.into(),
                    dst_port: wrong_guest_port.into(),
                    len: 0.into(),
                    socket_type: SocketType::Stream.into(),
                    flags: 0.into(),
                    buf_alloc: 50.into(),
                    fwd_cnt: 0.into(),
                }
                .as_bytes(),
            );

            // Expect a rejection.
            println!("Host waiting for rejection");
            State::wait_until_queue_notified(&state, TX_QUEUE_IDX);
            assert_eq!(
                VirtioVsockHdr::read_from(
                    state
                        .lock()
                        .unwrap()
                        .read_from_queue::<QUEUE_SIZE>(TX_QUEUE_IDX)
                        .as_slice()
                )
                .unwrap(),
                VirtioVsockHdr {
                    op: VirtioVsockOp::Rst.into(),
                    src_cid: guest_cid.into(),
                    dst_cid: host_cid.into(),
                    src_port: wrong_guest_port.into(),
                    dst_port: host_port.into(),
                    len: 0.into(),
                    socket_type: SocketType::Stream.into(),
                    flags: 0.into(),
                    buf_alloc: 1024.into(),
                    fwd_cnt: 0.into(),
                }
            );

            // Send a connection request for a port the guest is listening on.
            println!("Host sending connection request to right port");
            state.lock().unwrap().write_to_queue::<QUEUE_SIZE>(
                RX_QUEUE_IDX,
                VirtioVsockHdr {
                    op: VirtioVsockOp::Request.into(),
                    src_cid: host_cid.into(),
                    dst_cid: guest_cid.into(),
                    src_port: host_port.into(),
                    dst_port: guest_port.into(),
                    len: 0.into(),
                    socket_type: SocketType::Stream.into(),
                    flags: 0.into(),
                    buf_alloc: 50.into(),
                    fwd_cnt: 0.into(),
                }
                .as_bytes(),
            );

            // Expect a response.
            println!("Host waiting for response");
            State::wait_until_queue_notified(&state, TX_QUEUE_IDX);
            assert_eq!(
                VirtioVsockHdr::read_from(
                    state
                        .lock()
                        .unwrap()
                        .read_from_queue::<QUEUE_SIZE>(TX_QUEUE_IDX)
                        .as_slice()
                )
                .unwrap(),
                VirtioVsockHdr {
                    op: VirtioVsockOp::Response.into(),
                    src_cid: guest_cid.into(),
                    dst_cid: host_cid.into(),
                    src_port: guest_port.into(),
                    dst_port: host_port.into(),
                    len: 0.into(),
                    socket_type: SocketType::Stream.into(),
                    flags: 0.into(),
                    buf_alloc: 1024.into(),
                    fwd_cnt: 0.into(),
                }
            );

            println!("Host finished");
        });

        // Expect an incoming connection.
        println!("Guest expecting incoming connection.");
        assert_eq!(
            socket.wait_for_event().unwrap(),
            VsockEvent {
                source: host_address,
                destination: VsockAddr {
                    cid: guest_cid,
                    port: guest_port,
                },
                event_type: VsockEventType::ConnectionRequest,
                buffer_status: VsockBufferStatus {
                    buffer_allocation: 50,
                    forward_count: 0,
                },
            }
        );

        handle.join().unwrap();
    }
}
