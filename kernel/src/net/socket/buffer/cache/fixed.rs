//! The largest pool class has a fixed capacity. The thin array pointer
//! leaves room to track mutable exposure without growing the charged body.
use super::super::{
    allocate_body, heap, KernelByteKind, MemoryAllocationError, ObjectAccount, OwnedBox,
    SockAccount, SockCharge,
};
use super::{Buffer, Pool, CACHE, MAX_BYTES};
use alloc::{boxed::Box, sync::Arc};
use core::{alloc::Layout, any::Any, fmt, mem::size_of};
use smoltcp::storage::OwnedBuffer;
use system_error::SystemError;

struct FixedBytes {
    data: Option<Box<[u8; MAX_BYTES]>>,
    charge: Option<SockCharge>,
    exposed: bool,
}

const _: () = assert!(size_of::<FixedBytes>() == size_of::<Buffer>());
const _: () =
    assert!(size_of::<OwnedBox<FixedBytes>>() == size_of::<super::super::SockBuffer<u8>>());

impl fmt::Debug for FixedBytes {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("FixedBytes")
            .field("exposed", &self.exposed)
            .finish_non_exhaustive()
    }
}

impl FixedBytes {
    fn prepare(pool: &Pool, sock: &Arc<SockAccount>) -> Result<Self, MemoryAllocationError> {
        let buffer = match pool.take(sock, MAX_BYTES) {
            Some(buffer) => buffer,
            None => allocate_body(
                sock,
                MAX_BYTES,
                Layout::new::<[u8; MAX_BYTES]>(),
                heap::zeroed_socket_bytes,
            )?,
        };
        Self::from_zeroed(buffer)
    }

    // Only a fresh zeroed allocation or a cleared pool entry may enter here.
    fn from_zeroed(mut buffer: Buffer) -> Result<Self, MemoryAllocationError> {
        let data = match core::mem::take(&mut buffer.storage).try_into() {
            Ok(data) => data,
            Err(storage) => {
                buffer.storage = storage;
                return Err(SystemError::EINVAL.into());
            }
        };
        Ok(Self {
            data: Some(data),
            charge: buffer.charge.take(),
            exposed: false,
        })
    }

    fn release(&mut self, pool: &Pool, headroom: impl FnOnce() -> bool) {
        let Some(storage) = self.data.take() else {
            return;
        };
        let mut buffer = Buffer {
            storage,
            charge: self.charge.take(),
        };
        pool.offer_inner(&mut buffer, !self.exposed, headroom);
    }
}

impl Drop for FixedBytes {
    fn drop(&mut self) {
        self.release(&CACHE, super::has_headroom);
    }
}

impl AsRef<[u8]> for OwnedBox<FixedBytes> {
    fn as_ref(&self) -> &[u8] {
        self.data.as_deref().expect("live byte buffer")
    }
}

impl AsMut<[u8]> for OwnedBox<FixedBytes> {
    fn as_mut(&mut self) -> &mut [u8] {
        // Reassembly can write outside the logical ring length.
        self.exposed = true;
        self.data.as_deref_mut().expect("live byte buffer")
    }
}

pub(in crate::net::socket::buffer) fn fixed_charge(owner: &mut dyn Any) -> Option<&mut SockCharge> {
    owner
        .downcast_mut::<OwnedBox<FixedBytes>>()?
        .charge
        .as_mut()
}

pub(in crate::net::socket::buffer) fn try_fixed(
    sock: &Arc<SockAccount>,
    creator: &Arc<ObjectAccount>,
) -> Result<Box<dyn OwnedBuffer<u8>>, MemoryAllocationError> {
    let body = OwnedBox::<FixedBytes>::prepare(creator, KernelByteKind::SlabUnreclaimable)?
        .try_allocate()
        .map_err(|_| SystemError::ENOMEM)?;
    let owner = body.init(FixedBytes::prepare(&CACHE, sock)?);
    Ok(Box::try_new(owner).map_err(|_| SystemError::ENOMEM)?)
}

#[cfg(all(
    feature = "mm_selftest",
    any(target_arch = "x86_64", target_arch = "riscv64")
))]
pub(super) fn selftest(
    pool: &Pool,
    stock: &Arc<SockAccount>,
    peer: &Arc<SockAccount>,
    creator: &Arc<ObjectAccount>,
) -> Option<bool> {
    use smoltcp::socket::tcp::{Socket, SocketBuffer};
    type Owner = OwnedBox<FixedBytes>;
    let prepare = |account| {
        let body = Owner::prepare(creator, KernelByteKind::SlabUnreclaimable)
            .ok()?
            .try_allocate()
            .ok()?;
        let owner = body.init(FixedBytes::prepare(pool, account).ok()?);
        Some(Box::try_new(owner).ok()? as Box<dyn OwnedBuffer<u8>>)
    };
    let cached = |zero| {
        let cache = pool.0.lock_irqsave();
        let mut entries = cache.buffers.iter().flatten();
        entries.next().is_some_and(|e| e.known_zero == zero) && entries.next().is_none()
    };

    // A failed conversion must still retire its storage with the original charge.
    let small = allocate_body(
        stock,
        17,
        Layout::new::<[u8; 17]>(),
        heap::zeroed_socket_bytes,
    )
    .ok()?;
    if FixedBytes::from_zeroed(small).is_ok() {
        return Some(false);
    }

    let mut owner = prepare(stock)?;
    let addr = owner.as_ref().as_ref().as_ptr();
    super::super::byte_charge(owner.as_mut())?;
    owner
        .as_mut()
        .as_any_mut()
        .downcast_mut::<Owner>()?
        .release(pool, || true);
    drop(owner);
    if !cached(true) {
        return Some(false);
    }

    let mut owner = prepare(peer)?;
    if owner.as_ref().as_ref().as_ptr() != addr {
        return Some(false);
    }
    let _empty = &mut owner.as_mut().as_mut()[..0];
    owner
        .as_mut()
        .as_any_mut()
        .downcast_mut::<Owner>()?
        .release(pool, || true);
    drop(owner);
    if !cached(false) {
        return Some(false);
    }

    let mut rx = [0u8; 16];
    let mut tx = [0u8; 16];
    let mut src = SocketBuffer::new(&mut tx[..]);
    if src.enqueue_slice(&[1, 2, 3]) != 3 {
        return Some(false);
    }
    let mut socket = Socket::new(SocketBuffer::new(&mut rx[..]), src);
    let replacement = SocketBuffer::from_owned(prepare(stock)?);
    drop(socket.replace_prepared_send_buffer(replacement).ok()?);
    let (_, tx) = socket.owned_buffer_storage_mut();
    let live = tx?;
    if live.as_ref()[..3] != [1, 2, 3] {
        return Some(false);
    }
    let body = live.as_any_mut().downcast_mut::<Owner>()?;
    if !body.exposed {
        return Some(false);
    }
    let data = body.as_mut();
    data[MAX_BYTES / 2] = 0x56;
    data[MAX_BYTES - 1] = 0x78;
    body.release(pool, || true);
    drop(socket);
    if !cached(false) {
        return Some(false);
    }
    let verified = pool.take(peer, MAX_BYTES)?;
    Some(verified.storage.as_ptr() == addr && verified.storage.iter().all(|byte| *byte == 0))
}
