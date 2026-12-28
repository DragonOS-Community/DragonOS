//! Thread-group owned POSIX timers, with stable objects across async delivery.
mod cpu;
mod notification;
mod wall;

use crate::{
    ipc::signal_types::{SigInfo, TimerSignalToken},
    libs::spinlock::SpinLock,
    process::ProcessControlBlock,
    time::{
        absolute_timer::{AbsoluteClock, AbsoluteTimer, ExpiredTimer},
        syscall::PosixClockID,
        PosixTimeSpec,
    },
};
use alloc::sync::{Arc, Weak};
use core::mem::size_of;
use hashbrown::HashMap;
use notification::Notification;
use system_error::SystemError;

#[repr(C)]
#[derive(Default, Debug, Copy, Clone)]
pub struct PosixItimerspec {
    pub it_interval: PosixTimeSpec,
    pub it_value: PosixTimeSpec,
}
#[repr(C)]
#[derive(Debug, Copy, Clone)]
pub struct PosixSigevent {
    pub sigev_value: u64,
    pub sigev_signo: i32,
    pub sigev_notify: i32,
    pub sigev_notify_thread_id: i32,
    pub _pad: [u8; 44],
}
const _: [(); 64] = [(); size_of::<PosixSigevent>()];
pub const SIGEV_SIGNAL: i32 = 0;
pub const SIGEV_NONE: i32 = 1;
pub const SIGEV_THREAD: i32 = 2;
pub const SIGEV_THREAD_ID: i32 = 4;

#[derive(Debug, Default)]
pub struct ProcessPosixTimers {
    next_id: i32,
    next_serial: u64,
    timers: HashMap<i32, Arc<PosixIntervalTimer>>,
}
impl ProcessPosixTimers {
    fn allocate(&mut self) -> Result<(i32, u64), SystemError> {
        let id = self.next_id.max(0);
        self.next_id = id
            .checked_add(1)
            .ok_or(SystemError::EAGAIN_OR_EWOULDBLOCK)?;
        self.next_serial = self
            .next_serial
            .checked_add(1)
            .ok_or(SystemError::EAGAIN_OR_EWOULDBLOCK)?;
        Ok((id, self.next_serial))
    }
    pub fn get_timer(&self, id: i32) -> Result<Arc<PosixIntervalTimer>, SystemError> {
        self.timers.get(&id).cloned().ok_or(SystemError::EINVAL)
    }
    pub fn remove(&mut self, id: i32) -> Result<Arc<PosixIntervalTimer>, SystemError> {
        self.timers.remove(&id).ok_or(SystemError::EINVAL)
    }
    pub fn take_all(&mut self) -> HashMap<i32, Arc<PosixIntervalTimer>> {
        core::mem::take(&mut self.timers)
    }
    /// Only the ID reservation and final publication take the registry lock.
    /// A copied ID cannot be used until clock-specific initialization succeeds.
    pub fn create(
        pcb: &Arc<ProcessControlBlock>,
        clock: PosixClockID,
        event: Option<PosixSigevent>,
        write_id: impl FnOnce(i32) -> Result<(), SystemError>,
    ) -> Result<(), SystemError> {
        // Linux rejects clocks without timer operations before quota admission.
        if matches!(
            clock,
            PosixClockID::MonotonicRaw
                | PosixClockID::RealtimeCoarse
                | PosixClockID::MonotonicCoarse
        ) {
            return Err(SystemError::EOPNOTSUPP_OR_ENOTSUP);
        }
        let group = pcb.process_signal();
        let (id, serial) = group.posix_timers().lock_irqsave().allocate()?;
        let notify = Notification::create(pcb, id, event)?;
        // A failed copy drops the unpublished notification and its signal charge.
        write_id(id)?;
        let timer = PosixIntervalTimer::create(pcb, id, serial, clock, notify)?;
        let mut registry = group.posix_timers().lock_irqsave();
        if registry.timers.try_reserve(1).is_err() {
            drop(registry);
            timer.delete();
            return Err(SystemError::ENOMEM);
        }
        registry.timers.insert(id, timer);
        Ok(())
    }
}

enum Backend {
    Cpu(cpu::CpuBackend),
    Wall(AbsoluteClock),
}
impl core::fmt::Debug for Backend {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.write_str(if matches!(self, Self::Cpu(_)) {
            "Cpu"
        } else {
            "Wall"
        })
    }
}

#[derive(Debug, Default)]
struct State {
    deleted: bool,
    generation: u64,
    deadline: Option<u64>,
    interval: u64,
    pending: Option<u64>,
    next_delivery: u64,
    last_overrun: i32,
    expirations: u64,
    wall_clock: AbsoluteClock,
    wall_event: Option<AbsoluteTimer>,
    deferred: Option<ExpiredTimer>,
}
#[derive(Debug)]
pub struct PosixIntervalTimer {
    pub id: i32,
    incarnation: u64,
    notify: Notification,
    backend: Backend,
    state: SpinLock<State>,
}
impl PosixIntervalTimer {
    fn create(
        pcb: &Arc<ProcessControlBlock>,
        id: i32,
        serial: u64,
        clock: PosixClockID,
        notify: Notification,
    ) -> Result<Arc<Self>, SystemError> {
        let (backend, callback) = match clock {
            PosixClockID::Realtime => (Backend::Wall(AbsoluteClock::Realtime), None),
            PosixClockID::Monotonic => (Backend::Wall(AbsoluteClock::Monotonic), None),
            PosixClockID::Boottime => (Backend::Wall(AbsoluteClock::Boottime), None),
            PosixClockID::ProcessCPUTimeID
            | PosixClockID::ThreadCPUTimeID
            | PosixClockID::DynamicCpuClock(_) => {
                let callback = Arc::try_new(Callback {
                    timer: SpinLock::new(Weak::new()),
                })
                .map_err(|_| SystemError::ENOMEM)?;
                (
                    Backend::Cpu(cpu::CpuBackend::create(pcb, clock, callback.clone())?),
                    Some(callback),
                )
            }
            // Alarm clocks require a wake-capable RTC at this stage.
            _ => return Err(SystemError::EOPNOTSUPP_OR_ENOTSUP),
        };
        let timer = Arc::try_new(Self {
            id,
            incarnation: serial,
            notify,
            backend,
            state: SpinLock::new(State::default()),
        })
        .map_err(|_| SystemError::ENOMEM)?;
        if let Some(callback) = callback {
            *callback.timer.lock_irqsave() = Arc::downgrade(&timer);
        }
        Ok(timer)
    }
    fn sample_cpu(&self) -> Option<u64> {
        match &self.backend {
            Backend::Cpu(cpu) => cpu.sample(),
            Backend::Wall(_) => None,
        }
    }
    fn cancel(&self, state: &mut State) {
        match &self.backend {
            Backend::Cpu(cpu) => cpu.cancel(),
            Backend::Wall(_) => {
                state.deferred = None;
                if let Some(timer) = state.wall_event.take() {
                    timer.cancel();
                }
            }
        }
    }
    fn rearm(&self, state: &mut State) {
        let Some(deadline) = state.deadline else {
            return;
        };
        match &self.backend {
            Backend::Cpu(cpu) => {
                let _ = cpu.arm(deadline, state.generation);
            }
            Backend::Wall(_) => {
                if let Some(event) = state.deferred.take() {
                    event.rearm(deadline);
                }
            }
        }
    }
    fn current(&self, state: &mut State, cpu_now: Option<u64>) -> PosixItimerspec {
        let value = match &self.backend {
            Backend::Wall(_) => state.wall_remaining(self.notify.is_none()),
            Backend::Cpu(_) => {
                let Some(now) = cpu_now else {
                    return PosixItimerspec::default();
                };
                state
                    .deadline
                    .map_or(0, |deadline| deadline.saturating_sub(now).max(1))
            }
        };
        PosixItimerspec {
            it_value: PosixTimeSpec::from_ns(value),
            it_interval: PosixTimeSpec::from_ns(state.interval),
        }
    }
    pub fn gettime(&self) -> Result<PosixItimerspec, SystemError> {
        // SCHED sampling can acquire an rq lock. Never do it under timer state.
        let now = self.sample_cpu();
        let mut state = self.state.lock_irqsave();
        if state.deleted {
            return Err(SystemError::EINVAL);
        }
        Ok(self.current(&mut state, now))
    }
    pub fn getoverrun(&self) -> Result<i32, SystemError> {
        let state = self.state.lock_irqsave();
        if state.deleted {
            return Err(SystemError::EINVAL);
        }
        Ok(state.last_overrun)
    }
    pub fn settime(
        self: &Arc<Self>,
        flags: i32,
        new: PosixItimerspec,
        return_old: bool,
    ) -> Result<Option<PosixItimerspec>, SystemError> {
        let value = validate_ns(new.it_value)?;
        let interval = validate_ns(new.it_interval)?;
        // Linux common_timer_set only interprets TIMER_ABSTIME. Relative
        // CLOCK_REALTIME settings count elapsed time, even after clock steps.
        let absolute = flags & 1 != 0;
        let clock = match self.backend {
            Backend::Wall(AbsoluteClock::Realtime) if !absolute => AbsoluteClock::Monotonic,
            Backend::Wall(clock) => clock,
            Backend::Cpu(_) => AbsoluteClock::Monotonic,
        };
        let now = match &self.backend {
            Backend::Cpu(cpu) => {
                let now = cpu.sample().ok_or(SystemError::ESRCH)?;
                cpu.validate_set()?;
                now
            }
            Backend::Wall(_) => clock.now_ns(),
        };
        let deadline = match value {
            0 => None,
            _ if absolute => Some(value),
            _ => Some(now.saturating_add(value).min(i64::MAX as u64)),
        };
        // Reserve all storage before replacing the previous setting. Silent
        // timers need no event, even for periodic absolute deadlines.
        let event = match (&self.backend, deadline) {
            (Backend::Wall(_), Some(due)) if !self.notify.is_none() => {
                let owner = Arc::downgrade(self);
                Some(AbsoluteTimer::try_prepare_rearmable(clock, due, owner)?)
            }
            _ => None,
        };
        let mut state = self.state.lock_irqsave();
        if state.deleted {
            return Err(SystemError::EINVAL);
        }
        // Reading an overdue wall timer advances its period and accounts
        // overruns. Linux only does this when old_setting was requested.
        let old = return_old.then(|| {
            let mut old = self.current(&mut state, Some(now));
            // Unlike gettime's due-but-not-yet-fired 1ns, settime reports
            // the old CPU timer with its next reload already projected.
            if matches!(self.backend, Backend::Cpu(_)) && state.interval != 0 {
                if let Some(deadline) = state.deadline.filter(|deadline| *deadline <= now) {
                    let remaining = state.interval - (now - deadline) % state.interval;
                    old.it_value = PosixTimeSpec::from_ns(remaining);
                }
            }
            old
        });
        self.cancel(&mut state);
        state.generation = state.generation.wrapping_add(1);
        // posix_cpu_timer_set retains the requested reload on disarm,
        // unlike common_timer_set for wall clocks.
        state.interval = match self.backend {
            Backend::Wall(_) if value == 0 => 0,
            _ => interval,
        };
        state.deadline = deadline;
        state.wall_clock = clock;
        // Only CPU timers reset the running overrun count on settime.
        // A pending signal retains its own coalesced count until dequeue.
        if matches!(self.backend, Backend::Cpu(_)) {
            state.expirations = 0;
        }
        state.last_overrun = 0;
        match (&self.backend, deadline) {
            (Backend::Wall(_), _) => state.wall_event = event.map(|event| event.activate()),
            (Backend::Cpu(_), Some(due)) if due <= now => {
                let generation = state.generation;
                drop(state);
                self.expire_cpu(generation);
            }
            (Backend::Cpu(cpu), Some(due)) => cpu.arm(due, state.generation)?,
            (_, None) => {}
        }
        Ok(old)
    }
    pub fn delete(&self) {
        let mut state = self.state.lock_irqsave();
        if state.deleted {
            return;
        }
        state.deleted = true;
        state.generation = state.generation.wrapping_add(1);
        self.cancel(&mut state);
        state.deadline = None;
        self.notify.release();
    }
    fn advance(state: &mut State, now: u64) {
        let Some(deadline) = state.deadline else {
            return;
        };
        if state.interval == 0 {
            state.deadline = None;
            return;
        }
        // Realtime can move backwards between expiry and signal delivery.
        let Some(elapsed) = now.checked_sub(deadline) else {
            return;
        };
        let periods = elapsed / state.interval + 1;
        state.expirations = state.expirations.saturating_add(periods);
        state.deadline = Some(
            deadline
                .saturating_add(periods.saturating_mul(state.interval))
                .min(i64::MAX as u64),
        );
    }
    fn expire_cpu(self: &Arc<Self>, generation: u64) {
        let Backend::Cpu(cpu) = &self.backend else {
            return;
        };
        let now = cpu.domain.sample(cpu.target.kind);
        let ignored = self.notify.ignored();
        let mut state = self.state.lock_irqsave();
        if state.deleted || state.generation != generation || state.deadline.is_none() {
            return;
        }
        if cpu.target.task().is_none() || self.notify.is_none() {
            state.deadline = None;
            return;
        }
        self.deliver(&mut state, ignored.then_some(now));
    }
    fn deliver(&self, state: &mut State, ignored_at: Option<u64>) {
        if let Some(now) = ignored_at {
            Self::advance(state, now);
            self.rearm(state);
        } else {
            let token = TimerSignalToken {
                incarnation: self.incarnation,
                generation: state.generation,
                delivery: state.next_delivery.wrapping_add(1),
            };
            if let Some(delivery) = self.notify.deliver(self.id, token) {
                state.pending = Some(delivery);
                state.next_delivery = delivery;
            } else {
                state.deadline = None;
            }
            if state.interval == 0 {
                state.deadline = None;
            }
        }
        if state.deadline.is_none() {
            state.deferred = None;
            state.wall_event = None;
        }
    }
    pub(crate) fn signal_dequeued(self: &Arc<Self>, token: TimerSignalToken, info: &mut SigInfo) {
        let now = match &self.backend {
            Backend::Cpu(cpu) => Some(cpu.domain.sample(cpu.target.kind)),
            Backend::Wall(_) => None,
        };
        let mut state = self.state.lock_irqsave();
        if token.incarnation != self.incarnation || state.pending != Some(token.delivery) {
            return;
        }
        state.pending = None;
        if state.deleted || token.generation != state.generation {
            return;
        }
        if state.interval > 0 && state.deadline.is_some() {
            let now = now.unwrap_or_else(|| state.wall_clock.now_ns());
            Self::advance(&mut state, now);
            // The first expiration produced the signal. Its independently
            // coalesced count belongs only in si_overrun.
            state.last_overrun = state.expirations.saturating_sub(1).min(i32::MAX as u64) as i32;
            info.bump_posix_timer_overrun(self.id, state.last_overrun);
            state.expirations = 0;
            self.rearm(&mut state);
        }
    }
}
impl Drop for PosixIntervalTimer {
    fn drop(&mut self) {
        self.delete();
    }
}
fn validate_ns(value: PosixTimeSpec) -> Result<u64, SystemError> {
    if !value.is_valid_timeout() {
        return Err(SystemError::EINVAL);
    }
    Ok(value.to_ktime_ns())
}
struct Callback {
    timer: SpinLock<Weak<PosixIntervalTimer>>,
}
impl crate::time::cpu_events::CpuEventCallback for Callback {
    fn expired(&self, generation: u64) {
        let timer = self.timer.lock_irqsave().upgrade();
        if let Some(timer) = timer {
            timer.expire_cpu(generation);
        }
    }
}
