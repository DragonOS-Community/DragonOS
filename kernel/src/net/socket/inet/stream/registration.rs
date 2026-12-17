//! A single active open owns its notification slot until failure or close.
use crate::net::tcp_bounds::PublishedBoundSlot;

#[derive(Debug)]
pub(super) struct ConnectingRegistration(pub(super) PublishedBoundSlot);

impl Drop for ConnectingRegistration {
    fn drop(&mut self) {
        self.0.cancel();
    }
}
