//! Actual socket storage, independent of FD and protocol-handle lifetimes.
//! All preparation uses explicit birth accounts outside resource locks; the
//! resulting owner only exposes a slice, never an unaccounted resize API.

pub(crate) mod cache;

use crate::mm::allocator::heap::{self, AllocationCharge};
use alloc::{boxed::Box, sync::Arc};
use core::alloc::Layout;
use system_error::SystemError;

use crate::{
    cgroup::memory::{
        accounting::KernelByteKind,
        object::{ObjectAccount, ObjectCharge},
        owned::OwnedBox,
        socket::{SockAccount, SockCharge},
        MemoryAccount,
    },
    mm::allocation::MemoryAllocationError,
};

/// Socket birth captures task context once; subsequent ingress, interface
/// polls and socket migration only use this explicitly retained provenance.
#[derive(Debug, Clone)]
pub(crate) struct SocketMemory {
    pub sock: Arc<SockAccount>,
    pub creator: Arc<ObjectAccount>,
}

impl SocketMemory {
    pub fn prepare(
        account: &Arc<MemoryAccount>,
        creator: Arc<ObjectAccount>,
    ) -> Result<Self, MemoryAllocationError> {
        let sock = Arc::try_new(SockAccount::prepare(account)?).map_err(|_| SystemError::ENOMEM)?;
        Ok(Self { sock, creator })
    }
}

#[derive(Debug)]
struct SockBufferBody<T> {
    // Declaration order is physical backing first, then its unique receipt.
    storage: Box<[T]>,
    charge: Option<SockCharge>,
}

impl<T> Drop for SockBufferBody<T> {
    fn drop(&mut self) {
        let storage =
            core::mem::replace(&mut self.storage, alloc::vec::Vec::new().into_boxed_slice());
        heap::drop_box(storage, self.charge.take().map(AllocationCharge::Socket));
    }
}

/// The erased trait box only holds this thin identity. The body Box and the
/// potentially large backing allocation have separate actual receipts.
#[derive(Debug)]
struct SockBuffer<T: 'static> {
    body: OwnedBox<SockBufferBody<T>>,
}

impl<T: 'static> Drop for SockBuffer<T> {
    fn drop(&mut self) {
        // Packet metadata has its own initialization and retirement rules.
        if let Some(bytes) =
            (&mut *self.body as &mut dyn core::any::Any).downcast_mut::<SockBufferBody<u8>>()
        {
            cache::offer(bytes);
        }
    }
}

/// Both byte owners expose receipts independently of mutable payload access.
pub(super) fn byte_charge<'a>(
    storage: &'a mut (dyn smoltcp::storage::OwnedBuffer<u8> + '_),
) -> Option<&'a mut SockCharge> {
    let owner = storage.as_any_mut();
    if owner.is::<SockBuffer<u8>>() {
        return owner.downcast_mut::<SockBuffer<u8>>()?.body.charge.as_mut();
    }
    cache::fixed_charge(owner)
}

impl<T> AsRef<[T]> for SockBuffer<T> {
    fn as_ref(&self) -> &[T] {
        &self.body.storage
    }
}

impl<T> AsMut<[T]> for SockBuffer<T> {
    fn as_mut(&mut self) -> &mut [T] {
        &mut self.body.storage
    }
}

fn try_owned_buffer_with<T: Copy + core::fmt::Debug + Send + Sync + 'static>(
    sock: &Arc<SockAccount>,
    creator: &Arc<ObjectAccount>,
    capacity: usize,
    cached: impl FnOnce() -> Option<SockBufferBody<T>>,
    allocate: impl FnOnce(
        heap::HeapPlan,
        usize,
        &mut SockCharge,
    ) -> Result<Box<[T]>, core::alloc::AllocError>,
) -> Result<Box<dyn smoltcp::storage::OwnedBuffer<T>>, MemoryAllocationError> {
    let layout = Layout::array::<T>(capacity).map_err(|_| SystemError::EINVAL)?;
    let body = OwnedBox::<SockBufferBody<T>>::prepare(creator, KernelByteKind::SlabUnreclaimable)?
        .try_allocate()
        .map_err(|_| SystemError::ENOMEM)?;
    let storage = match cached() {
        Some(storage) => storage,
        None => allocate_body(sock, capacity, layout, allocate)?,
    };
    let buffer = SockBuffer {
        body: body.init(storage),
    };
    Ok(Box::try_new(buffer).map_err(|_| SystemError::ENOMEM)?)
}

fn allocate_body<T>(
    sock: &Arc<SockAccount>,
    capacity: usize,
    layout: Layout,
    allocate: impl FnOnce(
        heap::HeapPlan,
        usize,
        &mut SockCharge,
    ) -> Result<Box<[T]>, core::alloc::AllocError>,
) -> Result<SockBufferBody<T>, MemoryAllocationError> {
    let (plan, mut charge) = heap::socket_plan(sock, layout)?;
    let storage = allocate(plan, capacity, &mut charge).map_err(|_| SystemError::ENOMEM)?;
    Ok(SockBufferBody {
        storage,
        charge: Some(charge),
    })
}

pub(crate) fn try_owned_bytes(
    sock: &Arc<SockAccount>,
    creator: &Arc<ObjectAccount>,
    capacity: usize,
) -> Result<Box<dyn smoltcp::storage::OwnedBuffer<u8>>, MemoryAllocationError> {
    if capacity == cache::MAX_BYTES {
        return cache::try_fixed(sock, creator);
    }
    try_owned_buffer_with(
        sock,
        creator,
        capacity,
        || cache::take(sock, capacity),
        heap::zeroed_socket_bytes,
    )
}

/// The two independently allocated packet rings retain their own physical
/// receipts, including metadata and payload padding. No payload-length based
/// refund is performed when a datagram leaves the ring.
pub(crate) fn try_owned_packet_buffer<H: Copy + core::fmt::Debug + Send + Sync + 'static>(
    memory: &SocketMemory,
    metadata_capacity: usize,
    payload_capacity: usize,
) -> Result<smoltcp::storage::PacketBuffer<'static, H>, MemoryAllocationError> {
    let metadata = try_owned_buffer_with(
        &memory.sock,
        &memory.creator,
        metadata_capacity,
        || None,
        |plan, len, charge| {
            let mut storage = heap::uninit_socket_slice(plan, len, charge)?;
            for slot in storage.iter_mut() {
                slot.write(smoltcp::storage::PacketMetadata::EMPTY);
            }
            // All packet descriptors have been initialized with their empty value.
            Ok(unsafe { storage.assume_init() })
        },
    )?;
    let payload = try_owned_bytes(&memory.sock, &memory.creator, payload_capacity)?;
    Ok(smoltcp::storage::PacketBuffer::from_owned(
        metadata, payload,
    ))
}

#[derive(Debug)]
struct SocketSetBufferBody {
    slots: Box<[smoltcp::iface::SocketStorage<'static>]>,
    _backing_charge: Option<ObjectCharge>,
}

impl Drop for SocketSetBufferBody {
    fn drop(&mut self) {
        let storage =
            core::mem::replace(&mut self.slots, alloc::vec::Vec::new().into_boxed_slice());
        heap::drop_box(
            storage,
            self._backing_charge.take().map(AllocationCharge::Object),
        );
    }
}

#[derive(Debug)]
struct SocketSetBuffer {
    body: OwnedBox<SocketSetBufferBody>,
}

impl AsRef<[smoltcp::iface::SocketStorage<'static>]> for SocketSetBuffer {
    fn as_ref(&self) -> &[smoltcp::iface::SocketStorage<'static>] {
        &self.body.slots
    }
}

impl AsMut<[smoltcp::iface::SocketStorage<'static>]> for SocketSetBuffer {
    fn as_mut(&mut self) -> &mut [smoltcp::iface::SocketStorage<'static>] {
        &mut self.body.slots
    }
}

/// Prepare real transport-slot capacity before acquiring a SocketSet guard.
/// Entries contain non-Copy protocol state: initialize EMPTY one by one and
/// later move existing slots at the same index, never clone/zero a socket.
pub(crate) fn try_socket_set_storage(
    creator: &Arc<ObjectAccount>,
    capacity: usize,
) -> Result<smoltcp::iface::SocketSetStorage<'static, 'static>, MemoryAllocationError> {
    type Slot = smoltcp::iface::SocketStorage<'static>;
    let layout = Layout::array::<Slot>(capacity).map_err(|_| SystemError::EINVAL)?;
    let body =
        OwnedBox::<SocketSetBufferBody>::prepare(creator, KernelByteKind::SlabUnreclaimable)?
            .try_allocate()
            .map_err(|_| SystemError::ENOMEM)?;
    let (plan, mut backing_charge) =
        heap::object_plan(creator, KernelByteKind::SlabUnreclaimable, layout)?;
    let mut slots = unsafe { heap::uninit_slice::<Slot>(plan, capacity, backing_charge.bytes()) }
        .map_err(|_| SystemError::ENOMEM)?;
    unsafe {
        heap::finalize_object(
            slots.as_mut_ptr().cast(),
            layout,
            KernelByteKind::SlabUnreclaimable,
            &mut backing_charge,
        )
    };
    for slot in slots.iter_mut() {
        slot.write(Slot::EMPTY);
    }
    // EMPTY construction is infallible, no active protocol state exists yet.
    let slots = unsafe { slots.assume_init() };
    let storage = SocketSetBuffer {
        body: body.init(SocketSetBufferBody {
            slots,
            _backing_charge: Some(backing_charge),
        }),
    };
    Ok(smoltcp::iface::SocketSetStorage::from_owned(
        Box::try_new(storage).map_err(|_| SystemError::ENOMEM)?,
    ))
}
