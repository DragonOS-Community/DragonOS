//! Logical TCP listeners outlive their individual smoltcp accept slots.

use alloc::vec::Vec;
use core::{
    hash::BuildHasher,
    ops::Range,
    sync::atomic::{AtomicUsize, Ordering},
};
use hashbrown::hash_map::DefaultHashBuilder;
use smoltcp::{
    phy::PacketMeta,
    wire::{IpEndpoint, IpVersion},
};

use crate::{libs::rwsem::RwSem, net::socket::inet::common::port::TcpBindDomain};

#[derive(Debug, Clone, Copy)]
pub struct TcpListenerOptions {
    pub family: IpVersion,
    pub v6_only: bool,
    pub uid: usize,
    pub reuseport: bool,
}

#[derive(Debug)]
struct Listener {
    id: u64,
    group: u64,
    domain: TcpBindDomain,
    port: u16,
    device: u32,
    options: TcpListenerOptions,
}

impl Listener {
    fn accepts(&self, local: IpEndpoint, device: u32) -> bool {
        self.domain.matches(local.addr) && (self.device == 0 || self.device == device)
    }

    fn lookup_score(&self) -> u8 {
        u8::from(self.device != 0) + u8::from(self.options.family == IpVersion::Ipv4)
    }
}

/// Entries for one port are adjacent and retain Linux listener lookup order.
/// The receive path never takes a socket, interface or port-allocator lock.
#[derive(Debug)]
pub struct TcpListenerRegistry {
    listeners: RwSem<Vec<Listener>>,
    shared_port_count: AtomicUsize,
    flow_hasher: DefaultHashBuilder,
}

impl TcpListenerRegistry {
    pub fn new() -> Self {
        Self {
            listeners: RwSem::new(Vec::new()),
            shared_port_count: AtomicUsize::new(0),
            flow_hasher: DefaultHashBuilder::default(),
        }
    }

    fn port_range(listeners: &[Listener], port: u16) -> Range<usize> {
        let start = listeners.partition_point(|entry| entry.port < port);
        let count = listeners[start..].partition_point(|entry| entry.port == port);
        start..start + count
    }

    pub fn register(
        &self,
        id: u64,
        domain: TcpBindDomain,
        port: u16,
        device: u32,
        options: TcpListenerOptions,
    ) {
        let mut listeners = self.listeners.write();
        let range = Self::port_range(&listeners, port);
        let peers = &mut listeners[range.clone()];
        if let Some(existing) = peers.iter_mut().find(|peer| peer.id == id) {
            // Updating a listening socket's bound interface does not re-listen.
            existing.device = device;
            existing.domain = domain;
            existing.options = options;
            return;
        }
        // A solo listener is its own group. Enabling reuse after listen allows
        // later listeners to join it without rebuilding a membership table.
        let group = if options.reuseport {
            peers
                .iter()
                .find(|peer| {
                    peer.options.reuseport
                        && peer.domain == domain
                        && peer.options.family == options.family
                        && peer.options.v6_only == options.v6_only
                        && peer.device == device
                        && peer.options.uid == options.uid
                })
                .map_or(id, |peer| peer.group)
        } else {
            id
        };
        let entry = Listener {
            id,
            group,
            domain,
            port,
            device,
            options,
        };
        let count = range.len();
        let index = if options.family == IpVersion::Ipv6 && options.reuseport {
            range.end
        } else {
            range.start
        };
        listeners.insert(index, entry);
        if count == 1 {
            self.shared_port_count.fetch_add(1, Ordering::Release);
        }
    }

    pub fn unregister(&self, id: u64) {
        let mut listeners = self.listeners.write();
        if let Some(index) = listeners.iter().position(|entry| entry.id == id) {
            let port = listeners[index].port;
            listeners.remove(index);
            if Self::port_range(&listeners, port).len() == 1 {
                self.shared_port_count.fetch_sub(1, Ordering::Release);
            }
        }
    }

    pub fn set_reuseport(&self, id: u64, value: bool) {
        if let Some(entry) = self
            .listeners
            .write()
            .iter_mut()
            .find(|entry| entry.id == id)
        {
            // Established membership survives a change to SO_REUSEPORT.
            entry.options.reuseport = value;
        }
    }

    pub fn update_owner(&self, id: u64, uid: usize) {
        if let Some(entry) = self
            .listeners
            .write()
            .iter_mut()
            .find(|entry| entry.id == id)
        {
            entry.options.uid = uid;
        }
    }
}

impl smoltcp::iface::TcpListenRegistry for TcpListenerRegistry {
    fn select_listener(
        &self,
        local: IpEndpoint,
        remote: IpEndpoint,
        meta: PacketMeta,
    ) -> Option<u64> {
        if self.shared_port_count.load(Ordering::Acquire) == 0 {
            return None;
        }
        let listeners = self.listeners.read();
        let peers = &listeners[Self::port_range(&listeners, local.port)];
        if peers.len() < 2 {
            return None;
        }
        // Linux searches the exact-address bucket first. Within a bucket,
        // the first eligible reuseport group ends the lookup immediately.
        let primary = [false, true].into_iter().find_map(|wildcard| {
            let mut best: Option<&Listener> = None;
            for peer in peers {
                if peer.domain.addr.is_unspecified() != wildcard
                    || !peer.accepts(local, meta.id)
                    || best.is_some_and(|prev| prev.lookup_score() >= peer.lookup_score())
                {
                    continue;
                }
                if peer.options.reuseport {
                    return Some(peer);
                }
                best = Some(peer);
            }
            best
        })?;
        if primary.options.reuseport {
            let mut members = peers
                .iter()
                .filter(|peer| peer.group == primary.group && peer.accepts(local, meta.id));
            let count = members.clone().count();
            if count > 1 {
                let hash = self.flow_hasher.hash_one((local, remote));
                return members
                    .nth((hash % count as u64) as usize)
                    .map(|peer| peer.id);
            }
        }
        Some(primary.id)
    }

    fn is_listening(&self, local: IpEndpoint, meta: PacketMeta) -> bool {
        let listeners = self.listeners.read();
        listeners[Self::port_range(&listeners, local.port)]
            .iter()
            .any(|entry| entry.accepts(local, meta.id))
    }
}
