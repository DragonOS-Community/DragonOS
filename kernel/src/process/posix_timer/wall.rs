//! Wall timers keep their deadlines in the clock domain selected at settime.
use super::{PosixIntervalTimer, State};
use crate::time::{
    absolute_timer::{AbsoluteClock, ExpiredTimer, Rearmable},
    jiffies::NSEC_PER_JIFFY,
};
use alloc::sync::Arc;

impl State {
    pub(super) fn wall_now(&self) -> u64 {
        if self.realtime {
            AbsoluteClock::Realtime.now_ns()
        } else {
            AbsoluteClock::Monotonic.now_ns()
        }
    }

    pub(super) fn wall_remaining(&mut self, silent: bool) -> u64 {
        let Some(deadline) = self.deadline else {
            return 0;
        };
        let now = self.wall_now();
        if deadline > now {
            return deadline - now;
        }
        if self.interval != 0 && (silent || self.deferred.is_some()) {
            // Preserve phase across later clock steps. Once a period has
            // been accounted for it must not be consumed a second time.
            PosixIntervalTimer::advance(self, now);
            return self.deadline.expect("periodic timer remains armed") - now;
        }
        // An expired silent one-shot has no pending delivery to wait for.
        u64::from(!silent)
    }
}

impl Rearmable for PosixIntervalTimer {
    fn expired(self: Arc<Self>, mut event: ExpiredTimer) {
        let ignored = self.notify.ignored();
        let mut state = self.state.lock_irqsave();
        // A simultaneous rearm or deletion can retire this setting after
        // selection by the timer queue, before the callback acquires state.
        if !state
            .wall_event
            .as_ref()
            .is_some_and(|timer| event.matches(timer))
        {
            return;
        }
        state.deferred = Some(event);
        let ignored_at = ignored.then(|| {
            let now = state.wall_now();
            // Linux throttles ignored sub-tick periods without changing
            // their phase or losing the missed-expiration count.
            if state.interval < NSEC_PER_JIFFY as u64 {
                now.saturating_add(NSEC_PER_JIFFY as u64)
            } else {
                now
            }
        });
        self.deliver(&mut state, ignored_at);
    }
}
