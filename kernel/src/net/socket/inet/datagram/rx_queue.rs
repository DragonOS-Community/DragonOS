//! Socket-wide UDP receive queue.
//!
//! Linux demultiplexes packets from every netdevice into one `sk_receive_queue`.
//! Keeping this queue above DragonOS's per-interface smoltcp instances gives a
//! wildcard UDP socket the same ownership and buffer-accounting semantics.

use alloc::{collections::VecDeque, vec::Vec};

use smoltcp::wire::{IpAddress, IpEndpoint};

use crate::{libs::mutex::Mutex, net::socket::recv_buffer::ReceiveAttempt};

use super::inner::UdpReceived;

#[derive(Clone, Copy, Debug)]
struct ConnectedPeer {
    remote: IpEndpoint,
    local: Option<IpAddress>,
}

#[derive(Debug)]
pub(super) struct UdpRxDatagram {
    pub source: IpEndpoint,
    pub destination: IpEndpoint,
    pub ifindex: i32,
    pub payload: Vec<u8>,
    accounted_bytes: usize,
}

#[derive(Debug)]
struct QueueState {
    packets: VecDeque<UdpRxDatagram>,
    bytes: usize,
    capacity: usize,
    connected: Option<ConnectedPeer>,
    accepting: bool,
    binding_generation: u64,
}

impl QueueState {
    // Allow one datagram even when its charge exceeds SO_RCVBUF. Once
    // queued, its full charge blocks further admission until it is drained.
    fn can_charge(&self, cost: usize) -> bool {
        self.packets.is_empty() || cost <= self.capacity.saturating_sub(self.bytes)
    }
}

#[derive(Debug)]
pub(super) struct UdpReceiveQueue {
    state: Mutex<QueueState>,
}

impl UdpReceiveQueue {
    pub fn new(capacity: usize) -> Self {
        Self {
            state: Mutex::new(QueueState {
                packets: VecDeque::new(),
                bytes: 0,
                capacity,
                connected: None,
                accepting: true,
                binding_generation: 0,
            }),
        }
    }

    pub fn set_capacity(&self, capacity: usize) {
        self.state.lock().capacity = capacity;
    }

    pub fn capacity(&self) -> usize {
        self.state.lock().capacity
    }

    pub fn begin_binding(&self) -> u64 {
        let mut state = self.state.lock();
        state.accepting = true;
        state.binding_generation = state.binding_generation.wrapping_add(1);
        state.binding_generation
    }

    pub fn invalidate_binding(&self) {
        let mut state = self.state.lock();
        state.binding_generation = state.binding_generation.wrapping_add(1);
    }

    pub fn connect(&self, remote: IpEndpoint, local: Option<IpAddress>) {
        self.state.lock().connected = Some(ConnectedPeer { remote, local });
    }

    pub fn disconnect(&self) {
        self.state.lock().connected = None;
    }

    pub fn close(&self) {
        let mut state = self.state.lock();
        state.accepting = false;
        state.binding_generation = state.binding_generation.wrapping_add(1);
        state.connected = None;
        state.packets.clear();
        state.bytes = 0;
    }

    /// Returns whether this binding accepts the flow and whether the socket is
    /// connected. The latter is part of Linux UDP's unicast lookup score.
    pub fn ingress_match(
        &self,
        generation: u64,
        source: IpEndpoint,
        destination: IpAddress,
    ) -> Option<bool> {
        let state = self.state.lock();
        if !state.accepting
            || state.binding_generation != generation
            || !peer_accepts(state.connected, source, destination)
        {
            return None;
        }
        Some(state.connected.is_some())
    }

    /// Return true only for a committed datagram, including an empty payload.
    pub fn enqueue(
        &self,
        generation: u64,
        source: IpEndpoint,
        destination: IpEndpoint,
        ifindex: i32,
        payload: &[u8],
    ) -> bool {
        let accounted_bytes = payload
            .len()
            .saturating_add(core::mem::size_of::<UdpRxDatagram>());
        {
            let state = self.state.lock();
            if !state.accepting
                || state.binding_generation != generation
                || !peer_accepts(state.connected, source, destination.addr)
                || !state.can_charge(accounted_bytes)
            {
                return false;
            }
        }
        // Perform the payload allocation before taking the queue lock. The
        // callback runs in the interface poll path, so the serialized commit
        // below must stay short and must revalidate all mutable admission state.
        let mut owned = Vec::new();
        if owned.try_reserve_exact(payload.len()).is_err() {
            return false;
        }
        owned.extend_from_slice(payload);

        let mut state = self.state.lock();
        if !state.accepting || !peer_accepts(state.connected, source, destination.addr) {
            return false;
        }
        if state.binding_generation != generation {
            return false;
        }
        // Linux charges receive-queue metadata as well as payload. Accounting
        // a fixed per-datagram cost also bounds a flood of zero-length UDP.
        if !state.can_charge(accounted_bytes) {
            return false;
        }
        if state.packets.try_reserve(1).is_err() {
            return false;
        }
        state.bytes += accounted_bytes;
        state.packets.push_back(UdpRxDatagram {
            source,
            destination,
            ifindex,
            payload: owned,
            accounted_bytes,
        });
        true
    }

    pub fn is_empty(&self) -> bool {
        self.state.lock().packets.is_empty()
    }

    pub fn first_len(&self) -> Option<usize> {
        self.state
            .lock()
            .packets
            .front()
            .map(|packet| packet.payload.len())
    }

    pub fn recv(
        &self,
        buf: &mut [u8],
        peek: bool,
        capacity: usize,
    ) -> Option<ReceiveAttempt<UdpReceived>> {
        let mut state = self.state.lock();
        let packet = state.packets.front()?;
        let copy_len = core::cmp::min(capacity, packet.payload.len());
        let mut received = UdpReceived {
            owned: None,
            copied: copy_len,
            original_len: packet.payload.len(),
            source: packet.source,
            destination: packet.destination,
            ifindex: packet.ifindex,
        };
        if peek {
            if buf.len() < copy_len {
                return Some(ReceiveAttempt::NeedBuffer(copy_len));
            }
            buf[..copy_len].copy_from_slice(&packet.payload[..copy_len]);
        } else {
            let packet = state.packets.pop_front().unwrap();
            state.bytes -= packet.accounted_bytes;
            received.owned = Some(packet.payload);
        }
        Some(ReceiveAttempt::Ready(received))
    }
}

#[inline]
fn peer_accepts(peer: Option<ConnectedPeer>, source: IpEndpoint, destination: IpAddress) -> bool {
    peer.is_none_or(|peer| {
        peer.remote.addr == source.addr
            && (peer.remote.port == 0 || peer.remote.port == source.port)
            && peer.local.is_none_or(|local| local == destination)
    })
}
