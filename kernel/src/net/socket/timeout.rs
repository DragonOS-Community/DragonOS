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
pub(crate) enum SocketTimeout {
    Infinite,
    /// SO_RCVTIMEO or SO_SNDTIMEO disables automatic signal restart.
    Socket(Duration),
    /// A batch deadline alone still allows automatic restart.
    Batch(Duration),
}

impl SocketTimeout {
    pub(crate) fn new(timeout: Option<Duration>) -> Self {
        timeout.map_or(Self::Infinite, Self::Socket)
    }

    /// The protocol tries I/O before waiting, even with a zero budget.
    pub(crate) fn for_receive(timeout: Option<Duration>, deadline: Option<Instant>) -> Self {
        let Some(end) = deadline else {
            return Self::new(timeout);
        };
        let left = end.saturating_sub(Instant::now());
        match timeout {
            Some(limit) => Self::Socket(limit.min(left)),
            None => Self::Batch(left),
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
        let (remaining, finite_socket_timeout) = match self {
            Self::Infinite => return wait(None),
            Self::Socket(left) => (left, true),
            Self::Batch(left) => (left, false),
        };
        // The owner has already attempted real I/O. An expired budget must
        // not be extended by a stale poll-readiness hint in the wait predicate.
        if *remaining == Duration::ZERO {
            return Err(SystemError::EAGAIN_OR_EWOULDBLOCK);
        }
        let started = Instant::now();
        let result = wait(Some(*remaining));
        let elapsed = Instant::now().saturating_sub(started);
        *remaining = Duration::from_micros(
            remaining
                .total_micros()
                .saturating_sub(elapsed.total_micros()),
        );
        // Finite socket timeouts interrupt with EINTR even with SA_RESTART.
        // Restarting the syscall would otherwise create a fresh timeout budget.
        result.map_err(|error| map_wait_error(error, finite_socket_timeout))
    }
}

/// Packet and netlink waits use scheduler ticks, rounding a partial tick up.
pub(super) fn receive_ticks(timeout: Option<u64>, deadline: Option<Instant>) -> Option<u64> {
    let Some(end) = deadline else { return timeout };
    let us = end.saturating_sub(Instant::now()).total_micros();
    let ticks = (us as u128 * crate::time::clocksource::HZ as u128).div_ceil(1_000_000) as u64;
    Some(timeout.map_or(ticks, |limit| limit.min(ticks)))
}
