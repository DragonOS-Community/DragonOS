//! Ingress buckets live in the existing socket allocation. A slot's head
//! belongs to the bucket at that physical index, independent of its socket.
use super::{AnySocket, IpEndpoint, SocketHandle, SocketStorage};
use crate::socket::tcp;
use crate::wire::IpAddress;

// Slot numbers below CLEAN are valid. END terminates both linked lists.
const END: u32 = u32::MAX;
const CLEAN: u32 = END - 1;

#[derive(Debug, Clone, Copy)]
pub(super) struct Links {
    head: u32,
    next: u32,
    bucket: u32,
    // CLEAN means no refresh is pending, including for vacant slots.
    dirty_next: u32,
}

impl Default for Links {
    fn default() -> Self {
        Self::EMPTY
    }
}

impl Links {
    pub(super) const EMPTY: Self = Self {
        head: END,
        next: END,
        bucket: END,
        dirty_next: CLEAN,
    };
}

#[derive(Default, Debug)]
pub(super) struct Index {
    // None means that a resize or bulk mutable access requires a rebuild.
    pending: Option<u32>,
}

fn fold(addr: IpAddress) -> u32 {
    match addr {
        #[cfg(feature = "proto-ipv4")]
        IpAddress::Ipv4(a) => u32::from_be_bytes(a.octets()),
        #[cfg(feature = "proto-ipv6")]
        IpAddress::Ipv6(a) => a
            .segments()
            .into_iter()
            .fold(0u32, |h, x| h.rotate_left(5) ^ u32::from(x)),
    }
}

fn bucket(local: IpEndpoint, remote: IpEndpoint, n: usize) -> u32 {
    let ports = (u32::from(local.port) << 16) | u32::from(remote.port);
    let key = ports ^ fold(local.addr).rotate_left(11) ^ fold(remote.addr);
    ((u64::from(key.wrapping_mul(0x9e3779b1)) * n as u64) >> 32) as u32
}

fn key(slot: &SocketStorage<'_>, n: usize) -> Option<u32> {
    let socket = tcp::Socket::downcast(&slot.inner.as_ref()?.socket)?;
    Some(bucket(
        socket.local_endpoint()?,
        socket.remote_endpoint()?,
        n,
    ))
}

impl Index {
    pub(super) fn invalidate(&mut self) {
        self.pending = None;
    }

    pub(super) fn dirty(&mut self, slots: &mut [SocketStorage<'_>], handle: SocketHandle) {
        let Some(head) = self.pending.as_mut() else {
            return;
        };
        let links = &mut slots[handle.0].links;
        if links.dirty_next == CLEAN {
            links.dirty_next = *head;
            *head = handle.0 as u32;
        }
    }

    // Leave bucket order alone for ordinary I/O. Removal and immediate
    // reuse may coalesce into one dirty entry, so use the recorded bucket
    // rather than the tuple currently in the slot to unlink the old entry.
    fn update(slots: &mut [SocketStorage<'_>], i: u32) {
        let old = slots[i as usize].links;
        let new = key(&slots[i as usize], slots.len()).unwrap_or(END);
        if old.bucket == new {
            return;
        }
        if old.bucket != END {
            let mut prev = old.bucket;
            if slots[prev as usize].links.head == i {
                slots[prev as usize].links.head = old.next;
            } else {
                prev = slots[prev as usize].links.head;
                while slots[prev as usize].links.next != i {
                    prev = slots[prev as usize].links.next;
                }
                slots[prev as usize].links.next = old.next;
            }
        }
        slots[i as usize].links.bucket = new;
        if new != END {
            slots[i as usize].links.next = slots[new as usize].links.head;
            slots[new as usize].links.head = i;
        }
    }

    pub(super) fn refresh(&mut self, slots: &mut [SocketStorage<'_>]) {
        if !Self::supported(slots.len()) {
            return;
        }
        if let Some(mut i) = self.pending {
            while i != END {
                let next = slots[i as usize].links.dirty_next;
                slots[i as usize].links.dirty_next = CLEAN;
                Self::update(slots, i);
                i = next;
            }
        } else {
            for slot in slots.iter_mut() {
                slot.links = Links::EMPTY;
            }
            for i in 0..slots.len() {
                Self::update(slots, i as u32);
            }
        }
        self.pending = Some(END);
    }

    pub(super) fn supported(n: usize) -> bool {
        n >= 16 && n < CLEAN as usize
    }

    pub(super) fn find<'a>(
        slots: &[SocketStorage<'a>],
        local: IpEndpoint,
        remote: IpEndpoint,
        mut accepts: impl FnMut(&tcp::Socket<'a>) -> bool,
    ) -> Option<SocketHandle> {
        let mut i = slots[bucket(local, remote, slots.len()) as usize]
            .links
            .head;
        // Wildcard and device-bound sockets may share a tuple. Preserve
        // physical slot priority independently of insertion order.
        let mut best = END;
        while i != END {
            let slot = &slots[i as usize];
            if i < best {
                let socket = tcp::Socket::downcast(&slot.inner.as_ref().unwrap().socket).unwrap();
                if accepts(socket) {
                    best = i;
                }
            }
            i = slot.links.next;
        }
        (best != END).then_some(SocketHandle(best as usize))
    }
}
