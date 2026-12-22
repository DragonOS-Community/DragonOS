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

    fn insert(slots: &mut [SocketStorage<'_>], i: u32, bucket: u32) {
        slots[i as usize].links.bucket = bucket;
        if bucket != END {
            slots[i as usize].links.next = slots[bucket as usize].links.head;
            slots[bucket as usize].links.head = i;
        }
    }

    // Charge all predecessor searches to one budget. A batch of removals
    // from the tail of a long chain must not turn one refresh quadratic.
    fn apply_pending(slots: &mut [SocketStorage<'_>], mut i: u32) -> bool {
        let mut budget = slots.len();
        while i != END {
            let old = slots[i as usize].links;
            slots[i as usize].links.dirty_next = CLEAN;
            let new = key(&slots[i as usize], slots.len()).unwrap_or(END);
            // Removal and immediate reuse may coalesce into a single dirty
            // entry. Unlink by the recorded bucket, not the current tuple.
            if old.bucket != new {
                if old.bucket != END {
                    let mut link = &mut slots[old.bucket as usize].links.head;
                    while *link != i {
                        if budget == 0 {
                            return false;
                        }
                        budget -= 1;
                        let prev = *link as usize;
                        link = &mut slots[prev].links.next;
                    }
                    *link = old.next;
                }
                Self::insert(slots, i, new);
            }
            i = old.dirty_next;
        }
        true
    }

    pub(super) fn refresh(&mut self, slots: &mut [SocketStorage<'_>]) {
        if !Self::supported(slots.len()) {
            return;
        }
        if !self
            .pending
            .is_some_and(|head| Self::apply_pending(slots, head))
        {
            // Drop even partially updated links. Current socket state is
            // authoritative, so rebuilding needs only one insertion per slot.
            for slot in slots.iter_mut() {
                slot.links = Links::EMPTY;
            }
            for i in 0..slots.len() {
                if let Some(bucket) = key(&slots[i], slots.len()) {
                    Self::insert(slots, i as u32, bucket);
                }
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn predecessor_budget_is_shared_across_removals() {
        let mut slots: alloc::vec::Vec<_> = (0..32).map(|_| SocketStorage::EMPTY).collect();
        // Model an indexed bucket after its three oldest sockets were removed.
        // Each individual walk fits the budget, but their sum does not.
        for i in 0..32 {
            Index::insert(&mut slots, i, 0);
        }
        let mut index = Index { pending: Some(END) };
        for i in (0..3).rev() {
            index.dirty(&mut slots, SocketHandle(i));
        }
        assert!(!Index::apply_pending(&mut slots, index.pending.unwrap()));
        assert_eq!(slots[0].links.bucket, END);
        assert_eq!(slots[1].links.bucket, 0);
    }
}
