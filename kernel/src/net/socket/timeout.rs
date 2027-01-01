//! Per-operation remaining wait budget, shared across protocol retries.

use system_error::SystemError;

use crate::libs::wait_queue::WaitQueue;
use crate::time::{Duration, Instant};

/// Match Linux's sock_intr_errno(): only an infinite socket wait may restart.
/// The caller supplies the timeout captured for this operation, rather than a
/// socket option that another thread may have changed while it was waiting.
pub(crate) fn map_wait_error(error: SystemError, finite: bool) -> SystemError {
    match error {
        SystemError::ERESTARTSYS if finite => SystemError::EINTR,
        error => error,
    }
}

/// Snapshot the socket timeout once per operation. Only time spent in the wait
/// primitive is charged, matching Linux's remaining schedule_timeout budget.
/// Protocol owners retain responsibility for trying I/O before waiting and
/// for returning any bytes already transferred before a wait fails.
pub(crate) struct SocketTimeout {
    remaining: Option<Duration>,
    // Only SO_RCVTIMEO/SO_SNDTIMEO disables signal restart, not a batch deadline.
    finite_socket_timeout: bool,
}

impl SocketTimeout {
    pub(crate) fn new(timeout: Option<Duration>) -> Self {
        Self {
            remaining: timeout,
            finite_socket_timeout: timeout.is_some(),
        }
    }

    /// Cap each receive by the time left in the batch. The protocol still
    /// attempts I/O before consulting the budget, even for a zero timeout.
    pub(crate) fn for_receive(timeout: Option<Duration>, deadline: Option<Instant>) -> Self {
        let Some(end) = deadline else {
            return Self::new(timeout);
        };
        let left = end.saturating_sub(Instant::now());
        Self {
            remaining: Some(timeout.map_or(left, |limit| limit.min(left))),
            finite_socket_timeout: timeout.is_some(),
        }
    }

    pub(crate) fn wait<F>(&mut self, queue: &WaitQueue, condition: F) -> Result<(), SystemError>
    where
        F: FnMut() -> bool,
    {
        self.wait_with(|timeout| queue.wait_event_interruptible_timeout(condition, timeout))
    }

    pub(crate) fn wait_io<F>(&mut self, queue: &WaitQueue, condition: F) -> Result<(), SystemError>
    where
        F: FnMut() -> bool,
    {
        self.wait_with(|timeout| queue.wait_event_io_interruptible_timeout(condition, timeout))
    }

    fn wait_with<F>(&mut self, wait: F) -> Result<(), SystemError>
    where
        F: FnOnce(Option<Duration>) -> Result<(), SystemError>,
    {
        let Some(remaining) = self.remaining else {
            return wait(None);
        };
        // The owner has already attempted real I/O. An expired budget must
        // not be extended by a stale poll-readiness hint in the wait predicate.
        if remaining == Duration::ZERO {
            return Err(SystemError::EAGAIN_OR_EWOULDBLOCK);
        }
        let started = Instant::now();
        let result = wait(Some(remaining));
        let elapsed = Instant::now().saturating_sub(started);
        self.remaining = Some(Duration::from_micros(
            remaining
                .total_micros()
                .saturating_sub(elapsed.total_micros()),
        ));
        // Finite socket timeouts interrupt with EINTR even with SA_RESTART.
        // Restarting the syscall would otherwise create a fresh timeout budget.
        result.map_err(|error| map_wait_error(error, self.finite_socket_timeout))
    }
}

/// Packet and netlink waits use scheduler ticks, rounding a partial tick up.
pub(super) fn receive_ticks(timeout: Option<u64>, deadline: Option<Instant>) -> Option<u64> {
    let Some(end) = deadline else { return timeout };
    let us = end.saturating_sub(Instant::now()).total_micros();
    let ticks = (us as u128 * crate::time::clocksource::HZ as u128).div_ceil(1_000_000) as u64;
    Some(timeout.map_or(ticks, |limit| limit.min(ticks)))
}
