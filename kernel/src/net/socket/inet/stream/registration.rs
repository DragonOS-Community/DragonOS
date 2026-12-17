//! An active open retains its descriptor state and registration across promotion.
use crate::net::tcp_bounds::PublishedBoundSlot;

#[derive(Debug, Eq, PartialEq)]
pub(super) enum OpenState {
    Pending,
    Confirmed,
    Disconnecting,
    Aborted,
}

#[derive(Debug)]
pub(super) struct ActiveOpen {
    slot: PublishedBoundSlot,
    pub(super) state: OpenState,
}

impl ActiveOpen {
    pub(super) fn new(slot: PublishedBoundSlot) -> Self {
        Self {
            slot,
            state: OpenState::Pending,
        }
    }

    pub(super) fn id(&self) -> u64 {
        self.slot.id()
    }
}

impl Drop for ActiveOpen {
    fn drop(&mut self) {
        self.slot.cancel();
    }
}
