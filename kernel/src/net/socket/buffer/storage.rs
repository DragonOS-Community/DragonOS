//! Keep initialization state with the backing throughout pool transfers.
use super::{heap, Box, SockCharge};

#[derive(Debug)]
pub(super) struct Storage<T> {
    data: Box<[T]>,
    known_zero: bool,
}

impl<T> Storage<T> {
    pub(super) fn initialized(data: Box<[T]>) -> Self {
        Self {
            data,
            known_zero: false,
        }
    }

    pub(super) fn take(&mut self) -> Self {
        core::mem::replace(self, Self::initialized(Box::default()))
    }

    pub(super) fn into_box(self) -> Box<[T]> {
        self.data
    }
}

impl<T> AsRef<[T]> for Storage<T> {
    fn as_ref(&self) -> &[T] {
        &self.data
    }
}

impl<T> AsMut<[T]> for Storage<T> {
    fn as_mut(&mut self) -> &mut [T] {
        // A ring can write outside its logical length, including during reassembly.
        self.known_zero = false;
        &mut self.data
    }
}

impl Storage<u8> {
    pub(super) fn zeroed(
        plan: heap::HeapPlan,
        len: usize,
        charge: &mut SockCharge,
    ) -> Result<Self, core::alloc::AllocError> {
        Ok(Self {
            data: heap::zeroed_socket_bytes(plan, len, charge)?,
            known_zero: true,
        })
    }

    pub(super) fn is_known_zero(&self) -> bool {
        self.known_zero
    }

    pub(super) fn clear_for_reuse(&mut self) {
        if self.is_known_zero() {
            return;
        }
        self.data.fill(0);
        self.known_zero = true;
    }
}
