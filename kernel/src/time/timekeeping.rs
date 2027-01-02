use alloc::sync::Arc;
use core::sync::atomic::{AtomicBool, Ordering};

use log::{info, warn};
use system_error::SystemError;

use crate::{
    arch::CurrentIrqArch,
    exception::InterruptArch,
    libs::rwlock::RwLock,
    time::{
        jiffies::{clocksource_default_clock, jiffies_init},
        timekeep::ktime_get_real_ns,
        PosixTimeSpec,
    },
};

use super::{
    clocksource::{Clocksource, ClocksourceData, ClocksourceFlags, ClocksourceMask, HZ},
    syscall::{set_sys_timezone, PosixTimeZone, PosixTimeval},
    NSEC_PER_SEC,
};

pub static TIMEKEEPING_SUSPENDED: AtomicBool = AtomicBool::new(false);

static mut __TIMEKEEPER: Option<Timekeeper> = None;

#[cfg(all(target_arch = "x86_64", not(feature = "pvm")))]
use core::sync::atomic::{fence, AtomicU64};

/// Mirror only identity-scale nanosecond clocks with a permanent reader.
/// No pointer or reference to the replaceable clock escapes the write lock.
#[cfg(all(target_arch = "x86_64", not(feature = "pvm")))]
#[derive(Debug)]
#[repr(align(64))]
struct ClockSnapshot {
    seq: AtomicU64,
    last: AtomicU64,
    base: AtomicU64,
    limit: AtomicU64,
    epoch: AtomicU64,
    wall_hi: AtomicU64,
    wall_lo: AtomicU64,
    boot: AtomicU64,
}

#[cfg(all(target_arch = "x86_64", not(feature = "pvm")))]
impl ClockSnapshot {
    const fn new() -> Self {
        Self {
            seq: AtomicU64::new(0),
            last: AtomicU64::new(0),
            base: AtomicU64::new(0),
            limit: AtomicU64::new(0),
            epoch: AtomicU64::new(0),
            wall_hi: AtomicU64::new(0),
            wall_lo: AtomicU64::new(0),
            boot: AtomicU64::new(0),
        }
    }

    fn begin(&self) -> u64 {
        // A previous writer may have unwound before publishing. Keep readers
        // on the locked path until the next complete publication.
        let odd = self.seq.load(Ordering::Relaxed) | 1;
        self.seq.store(odd, Ordering::Relaxed);
        // Publish the odd version before sampling the old source.
        fence(Ordering::SeqCst);
        odd.wrapping_add(1)
    }

    fn publish(&self, version: u64, tk: &TimekeeperData) {
        let limit = if let Some(m) = tk.mono.as_ref().filter(|m| {
            m.clock.uses_pvclock()
                && m.mask.bits() == u64::MAX
                && u64::from(m.mult) == 1u64 << m.shift
        }) {
            // The sub-nanosecond remainder cannot change an integer delta.
            self.last.store(m.cycle_last, Ordering::Relaxed);
            self.base.store(m.base_ns, Ordering::Relaxed);
            self.boot.store(tk.boottime_offset_ns, Ordering::Relaxed);
            self.wall_lo
                .store(tk.realtime_offset_ns as u64, Ordering::Relaxed);
            self.wall_hi
                .store((tk.realtime_offset_ns >> 64) as u64, Ordering::Relaxed);
            self.epoch.store(tk.clock_was_set_seq, Ordering::Relaxed);
            m.max_cycles
        } else {
            0
        };
        self.limit.store(limit, Ordering::Relaxed);
        self.seq.store(version, Ordering::Release);
    }

    #[inline]
    fn read_sample(
        &self,
        sample: impl FnOnce() -> Option<crate::arch::pvclock::PvclockSample>,
    ) -> Option<(ClockReading, Option<core::num::NonZeroU64>)> {
        let version = self.seq.load(Ordering::Acquire);
        if version & 1 != 0 {
            return None;
        }
        let limit = self.limit.load(Ordering::Relaxed);
        if limit == 0 {
            return None;
        }
        let last = self.last.load(Ordering::Relaxed);
        let base = self.base.load(Ordering::Relaxed);
        let boot = self.boot.load(Ordering::Relaxed);
        let lo = self.wall_lo.load(Ordering::Relaxed);
        let hi = self.wall_hi.load(Ordering::Relaxed);
        let epoch = self.epoch.load(Ordering::Relaxed);
        let now = sample()?;
        // Observing any new field pairs with the writer's opening fence.
        fence(Ordering::Acquire);
        if self.seq.load(Ordering::Relaxed) != version {
            return None;
        }
        let elapsed = clocksource_delta(now.ns, last, u64::MAX, limit).ok()?;
        // A clamped or backwards cycle delta no longer corresponds to the TSC.
        let anchor = now
            .tsc
            .filter(|_| now.ns.checked_sub(last) == Some(elapsed));
        Some((
            ClockReading {
                monotonic: add_elapsed(base, elapsed).ok()?,
                boottime_offset_ns: boot,
                realtime_offset_ns: ((hi as i128) << 64) | lo as i128,
                clock_was_set_seq: epoch,
            },
            anchor,
        ))
    }
}

const JIFFY_NS: u64 = 1_000_000_000 / HZ;

const TIME_SETTOD_SEC_MAX: i64 = i64::MAX / NSEC_PER_SEC as i64 - 30 * 365 * 24 * 60 * 60;

#[derive(Debug, Clone)]
struct TimekeeperReadBase {
    clock: Arc<dyn Clocksource>,
    mask: ClocksourceMask,
    cycle_last: u64,
    mult: u32,
    shift: u32,
    max_cycles: u64,
    base_ns: u64,
    fraction: u64,
}

// Valid only while the timekeeper lock protects the sampled conversion.
struct TimekeeperSample {
    cycle: u64,
    delta: u64,
    ns: u64,
    fraction: u64,
}

impl TimekeeperReadBase {
    fn new(
        clock: Arc<dyn Clocksource>,
        data: &super::clocksource::ClocksourceData,
        cycle_last: u64,
        base_ns: u64,
    ) -> Option<Self> {
        if data.mask.bits() == 0
            || data.mult == 0
            || data.shift >= u64::BITS
            || data.max_cycles == 0
            || data.max_cycles > data.mask.bits()
            || !mask_is_contiguous(data.mask.bits())
        {
            return None;
        }

        Some(Self {
            clock,
            mask: data.mask,
            cycle_last,
            mult: data.mult,
            shift: data.shift,
            max_cycles: data.max_cycles,
            base_ns,
            fraction: 0,
        })
    }

    #[inline]
    fn delta(&self, cycle_now: u64) -> u64 {
        clocksource_delta(
            cycle_now,
            self.cycle_last,
            self.mask.bits(),
            self.max_cycles,
        )
        .expect("installed timekeeper has invalid clocksource conversion bounds")
    }

    #[inline]
    fn project(&self, delta: u64) -> (u64, u64) {
        let (elapsed, fraction) = scale_delta(delta, self.mult, self.shift, self.fraction)
            .expect("validated timekeeper conversion became invalid");
        (
            add_elapsed(self.base_ns, elapsed).expect("timekeeper read overflow"),
            fraction,
        )
    }

    #[inline]
    fn sample(&self) -> TimekeeperSample {
        let cycle = self.clock.read().data();
        let delta = self.delta(cycle);
        let (ns, fraction) = self.project(delta);
        TimekeeperSample {
            cycle,
            delta,
            ns,
            fraction,
        }
    }
}

#[derive(Debug, Clone)]
pub struct TimekeeperData {
    mono: Option<TimekeeperReadBase>,
    raw: Option<TimekeeperReadBase>,
    realtime_offset_ns: i128,
    boottime_offset_ns: u64,
    clock_was_set_seq: u64,
    clocksource_generation: u64,
    timezone_set: bool,
    // Global jiffy progress, independent of per-CPU clockevent capability.
    next_jiffy_ns: Option<u64>,
}

impl TimekeeperData {
    const fn new() -> Self {
        Self {
            mono: None,
            raw: None,
            realtime_offset_ns: 0,
            boottime_offset_ns: 0,
            clock_was_set_seq: 0,
            clocksource_generation: 0,
            timezone_set: false,
            next_jiffy_ns: None,
        }
    }

    fn forward(&mut self) {
        if let Some(mono) = self.mono.as_ref() {
            self.commit_sample(mono.sample());
        }
    }

    fn commit_sample(&mut self, sample: TimekeeperSample) {
        let mono = self.mono.as_mut().expect("timekeeper not initialized");
        let raw = self.raw.as_mut().expect("raw timekeeper base missing");
        // Both bases track the same counter, with independent conversion
        // factors and fractional remainders.
        debug_assert!(Arc::ptr_eq(&mono.clock, &raw.clock));
        debug_assert_eq!(mono.cycle_last, raw.cycle_last);
        debug_assert_eq!(mono.mask.bits(), raw.mask.bits());
        debug_assert_eq!(mono.max_cycles, raw.max_cycles);
        (raw.base_ns, raw.fraction) = raw.project(sample.delta);
        mono.base_ns = sample.ns;
        mono.fraction = sample.fraction;
        mono.cycle_last = sample.cycle;
        raw.cycle_last = sample.cycle;
    }

    // Caller has forwarded the old base and validated the new conversion.
    fn install_forwarded(&mut self, clock: Arc<dyn Clocksource>, data: &ClocksourceData) {
        let mono_base_ns = self.mono.as_ref().map_or(0, |base| base.base_ns);
        let raw_base_ns = self.raw.as_ref().map_or(0, |base| base.base_ns);
        let old_mono_fraction = self.mono.as_ref().map_or(0, |base| base.fraction);
        let old_raw_fraction = self.raw.as_ref().map_or(0, |base| base.fraction);
        let old_shift = self.mono.as_ref().map(|base| base.shift);

        let cycle_last = clock.read().data();
        let mut mono = TimekeeperReadBase::new(clock.clone(), data, cycle_last, mono_base_ns)
            .expect("validated clocksource became invalid");
        let mut raw = TimekeeperReadBase::new(clock, data, cycle_last, raw_base_ns)
            .expect("validated clocksource became invalid");
        if let Some(old_shift) = old_shift {
            mono.fraction = rescale_fraction(old_mono_fraction, old_shift, mono.shift);
            raw.fraction = rescale_fraction(old_raw_fraction, old_shift, raw.shift);
        }
        self.mono = Some(mono);
        self.raw = Some(raw);
        self.clocksource_generation = self.clocksource_generation.wrapping_add(1);
    }

    fn monotonic_ns(&self) -> u64 {
        let mono = self.mono.as_ref().expect("timekeeper not initialized");
        mono.sample().ns
    }

    fn raw_ns(&self) -> u64 {
        let raw = self.raw.as_ref().expect("raw timekeeper not initialized");
        raw.sample().ns
    }

    fn reading(&self) -> ClockReading {
        ClockReading {
            monotonic: self.monotonic_ns(),
            boottime_offset_ns: self.boottime_offset_ns,
            realtime_offset_ns: self.realtime_offset_ns,
            clock_was_set_seq: self.clock_was_set_seq,
        }
    }
}

struct ClockReading {
    monotonic: u64,
    boottime_offset_ns: u64,
    realtime_offset_ns: i128,
    clock_was_set_seq: u64,
}

impl ClockReading {
    fn boottime_ns(&self) -> u64 {
        self.monotonic
            .checked_add(self.boottime_offset_ns)
            .expect("boottime overflow")
    }

    fn realtime_ns(&self) -> i128 {
        self.monotonic as i128 + self.realtime_offset_ns
    }
}

#[derive(Debug)]
pub struct Timekeeper {
    inner: RwLock<TimekeeperData>,
    #[cfg(all(target_arch = "x86_64", not(feature = "pvm")))]
    snapshot: ClockSnapshot,
}

impl Timekeeper {
    const fn new() -> Self {
        Self {
            inner: RwLock::new(TimekeeperData::new()),
            #[cfg(all(target_arch = "x86_64", not(feature = "pvm")))]
            snapshot: ClockSnapshot::new(),
        }
    }

    // Even a failed wall clock update can advance the monotonic base.
    fn update<R>(&self, change: impl FnOnce(&mut TimekeeperData) -> R) -> R {
        let mut tk = self.inner.write_irqsave();
        #[cfg(all(target_arch = "x86_64", not(feature = "pvm")))]
        let version = self.snapshot.begin();
        let result = change(&mut tk);
        #[cfg(all(target_arch = "x86_64", not(feature = "pvm")))]
        self.snapshot.publish(version, &tk);
        result
    }

    fn read(&self) -> ClockReading {
        self.read_with_anchor().0
    }

    #[inline]
    fn read_with_anchor(&self) -> (ClockReading, Option<core::num::NonZeroU64>) {
        #[cfg(all(target_arch = "x86_64", not(feature = "pvm")))]
        if let Some(sample) = self
            .snapshot
            .read_sample(crate::driver::clocksource::kvm_clock::snapshot_read)
        {
            return sample;
        }
        (self.inner.read_irqsave().reading(), None)
    }

    pub fn timekeeper_setup_internals(
        &self,
        clock: Arc<dyn Clocksource>,
    ) -> Result<(), SystemError> {
        let data = validated_clocksource_data(&clock)?;
        self.update(|tk| {
            if let Some(current) = tk.mono.as_ref() {
                if Arc::ptr_eq(&current.clock, &clock) {
                    return Ok(());
                }
                tk.forward();
            }

            tk.install_forwarded(clock, &data);
            Ok(())
        })
    }

    pub fn current_clocksource(&self) -> Option<Arc<dyn Clocksource>> {
        self.inner
            .read_irqsave()
            .mono
            .as_ref()
            .map(|base| base.clock.clone())
    }
}

fn validated_clocksource_data(
    clock: &Arc<dyn Clocksource>,
) -> Result<ClocksourceData, SystemError> {
    let data = clock.clocksource_data();
    if data.mask.bits() == 0
        || data.mult == 0
        || data.shift >= u64::BITS
        || data.max_cycles == 0
        || data.max_cycles > data.mask.bits()
        || !mask_is_contiguous(data.mask.bits())
    {
        warn!(
            "refusing invalid clocksource {}: mask={:#x} mult={} shift={}",
            data.name,
            data.mask.bits(),
            data.mult,
            data.shift
        );
        return Err(SystemError::EINVAL);
    }

    Ok(data)
}

#[inline]
const fn mask_is_contiguous(mask: u64) -> bool {
    mask != 0 && (mask & mask.wrapping_add(1)) == 0
}

#[inline]
fn clocksource_delta(
    cycle_now: u64,
    cycle_last: u64,
    mask: u64,
    max_cycles: u64,
) -> Result<u64, SystemError> {
    if !mask_is_contiguous(mask) || max_cycles == 0 || max_cycles > mask {
        return Err(SystemError::EINVAL);
    }
    let delta = cycle_now.wrapping_sub(cycle_last) & mask;
    // Linux x86 selects CLOCKSOURCE_VALIDATE_LAST_CYCLE: reject a delta
    // outside the counter's forward half before applying conversion bounds.
    if cfg!(target_arch = "x86_64") && delta & !(mask >> 1) != 0 {
        return Ok(0);
    }
    // Cap accepted forward intervals, as Linux DEBUG_TIMEKEEPING does, to
    // avoid conversion overflow. A writer still advances cycle_last to the
    // current sample, including when the validated delta is zero.
    Ok(delta.min(max_cycles))
}

#[inline]
const fn fraction_mask(shift: u32) -> u128 {
    if shift == 0 {
        0
    } else {
        (1u128 << shift) - 1
    }
}

#[inline]
fn scale_delta(
    delta: u64,
    mult: u32,
    shift: u32,
    fraction: u64,
) -> Result<(u64, u64), SystemError> {
    if mult == 0 || shift >= u64::BITS || fraction as u128 > fraction_mask(shift) {
        return Err(SystemError::EINVAL);
    }
    // A nanosecond counter advances by whole nanoseconds. A fractional
    // remainder inherited across a source switch cannot carry here.
    if u64::from(mult) == (1u64 << shift) {
        return Ok((delta, fraction));
    }
    let scaled = delta as u128 * mult as u128 + fraction as u128;
    let elapsed = (scaled >> shift)
        .try_into()
        .map_err(|_| SystemError::EOVERFLOW)?;
    Ok((elapsed, (scaled & fraction_mask(shift)) as u64))
}

#[inline]
fn add_elapsed(base_ns: u64, elapsed_ns: u64) -> Result<u64, SystemError> {
    base_ns
        .checked_add(elapsed_ns)
        .ok_or(SystemError::EOVERFLOW)
}

#[inline]
fn rescale_fraction(fraction: u64, old_shift: u32, new_shift: u32) -> u64 {
    if new_shift >= old_shift {
        fraction
            .checked_shl(new_shift - old_shift)
            .expect("timekeeper fraction shift overflow")
    } else {
        fraction >> (old_shift - new_shift)
    }
}

#[inline]
fn ns_to_timespec(ns: i128) -> PosixTimeSpec {
    let sec = ns.div_euclid(NSEC_PER_SEC as i128);
    let nsec = ns.rem_euclid(NSEC_PER_SEC as i128);
    PosixTimeSpec {
        tv_sec: sec.try_into().expect("timekeeper seconds overflow"),
        tv_nsec: nsec as i64,
    }
}

#[inline(always)]
pub fn timekeeper() -> &'static Timekeeper {
    unsafe { __TIMEKEEPER.as_ref().unwrap() }
}

/// Only installing the global source may change hardware clockevent mode.
/// Independent Timekeeper instances (including selftests) have no such effect.
pub(crate) fn install_clocksource(clock: Arc<dyn Clocksource>) -> Result<(), SystemError> {
    let data = validated_clocksource_data(&clock)?;
    timekeeper().update(|tk| {
        if !tk
            .mono
            .as_ref()
            .is_some_and(|base| Arc::ptr_eq(&base.clock, &clock))
        {
            // A few Arc/scalar clones on the rare control path, never per tick.
            // Prove the new phase before publishing any counter/base change.
            let mut candidate = tk.clone();
            let old_flags = candidate
                .mono
                .as_ref()
                .map(|base| base.clock.current_flags());
            // As before, switching sources forwards the old base exactly once.
            candidate.forward();
            if let Some(next) = candidate.next_jiffy_ns {
                let now = candidate
                    .mono
                    .as_ref()
                    .expect("tick source missing")
                    .base_ns;
                let flags = old_flags.expect("tick source flags missing");
                let (add, next) = jiffy_handoff(next, now, &flags).expect("jiffy phase overflow");
                // New-source cycle_last must be sampled after this pure commit.
                super::timer::add_timer_jiffies(add);
                candidate.next_jiffy_ns = Some(next);
            }
            candidate.install_forwarded(clock.clone(), &data);
            *tk = candidate;
        }
    });
    let flags = clock.current_flags();
    super::deadline::clocksource_changed(
        flags.contains(super::clocksource::ClocksourceFlags::CLOCK_SOURCE_IS_CONTINUOUS)
            && !flags.contains(super::clocksource::ClocksourceFlags::CLOCK_SOURCE_UNSTABLE),
    );
    Ok(())
}

fn continuous_source(flags: &ClocksourceFlags) -> bool {
    flags.contains(ClocksourceFlags::CLOCK_SOURCE_IS_CONTINUOUS)
        && !flags.contains(ClocksourceFlags::CLOCK_SOURCE_UNSTABLE)
}

// Settle only a reliable old source; a failed source starts a new phase.
fn jiffy_handoff(next: u64, now: u64, flags: &ClocksourceFlags) -> Result<(u64, u64), SystemError> {
    if flags.contains(ClocksourceFlags::CLOCK_SOURCE_UNSTABLE) {
        Ok((0, now.checked_add(JIFFY_NS).ok_or(SystemError::EOVERFLOW)?))
    } else {
        jiffy_advance(next, now, continuous_source(flags), false)
    }
}

// A pure phase calculation: a non-continuous source cannot drive its own ticks.
fn jiffy_advance(
    next: u64,
    now: u64,
    continuous: bool,
    local_tick: bool,
) -> Result<(u64, u64), SystemError> {
    let add = if continuous {
        if now < next {
            0
        } else {
            (now - next) / JIFFY_NS + 1
        }
    } else {
        u64::from(local_tick)
    };
    let next = add
        .checked_mul(JIFFY_NS)
        .and_then(|elapsed| next.checked_add(elapsed))
        .ok_or(SystemError::EOVERFLOW)?;
    Ok((add, next))
}

// CPU0 initializes once, outside the deadline queue lock. AP init is a no-op.
pub(crate) fn init_jiffies_tick() {
    if crate::smp::core::smp_get_processor_id().data() != 0 {
        return;
    }
    let mut tk = timekeeper().inner.write_irqsave();
    if tk.next_jiffy_ns.is_none() {
        tk.next_jiffy_ns = Some(
            tk.monotonic_ns()
                .checked_add(JIFFY_NS)
                .expect("jiffy phase overflow"),
        );
    }
}

/// Project a coarse expiry using the same phase and count that the tick
/// commits together. Zero marks a timer whose jiffy is already published.
#[cfg(target_arch = "x86_64")]
pub(super) fn jiffies_deadline_ns(expire: u64) -> u64 {
    let tk = timekeeper().inner.read_irqsave();
    let remaining = expire.saturating_sub(super::timer::clock());
    if remaining == 0 {
        return 0;
    }
    tk.next_jiffy_ns
        .expect("jiffy tick not initialized")
        .saturating_add((remaining - 1).saturating_mul(JIFFY_NS))
}

// CPU0 is the ordinary update owner. An AP leaving tickless idle may
// catch up before CPU0 gets its wakeup IPI, under the same write lock.
// Classify the local tick using the same monotonic sample. The classifier
// runs under the timekeeper write lock and must only do arithmetic.
pub(super) fn advance_jiffies(classify: impl FnOnce(u64) -> bool) -> bool {
    timekeeper().update(|tk| {
        advance_jiffies_locked(
            tk,
            classify,
            super::timer::add_timer_jiffies,
            &TIMEKEEPING_SUSPENDED,
        )
    })
}

fn advance_jiffies_locked(
    tk: &mut TimekeeperData,
    classify: impl FnOnce(u64) -> bool,
    publish: impl FnOnce(u64),
    suspended: &AtomicBool,
) -> bool {
    let next = tk.next_jiffy_ns.expect("jiffy tick not initialized");
    let mono = tk.mono.as_ref().expect("tick source missing");
    let continuous = continuous_source(&mono.clock.current_flags());
    let sample = mono.sample();
    let local_tick = classify(sample.ns);
    let (add, next) =
        jiffy_advance(next, sample.ns, continuous, local_tick).expect("jiffy phase overflow");
    publish(add);
    tk.next_jiffy_ns = Some(next);
    // Preserve update_wall_time's original suspend guard. In particular a
    // jiffies source must be forwarded after publishing its new count.
    if (add != 0 || local_tick) && !suspended.load(Ordering::Acquire) {
        if continuous {
            tk.commit_sample(sample);
        } else {
            tk.forward();
        }
    }
    add != 0
}

pub fn boottime_seconds() -> i64 {
    let tk = timekeeper().inner.read_irqsave();
    tk.realtime_offset_ns
        .checked_sub(tk.boottime_offset_ns as i128)
        .expect("boot epoch overflow")
        .div_euclid(NSEC_PER_SEC as i128)
        .try_into()
        .expect("boot epoch seconds overflow")
}

pub fn timekeeping_is_initialized() -> bool {
    unsafe { __TIMEKEEPER.is_some() }
}

pub fn timekeeper_init() {
    unsafe { __TIMEKEEPER = Some(Timekeeper::new()) };
}

pub fn realtime_now() -> PosixTimeSpec {
    let tk = timekeeper().read();
    ns_to_timespec(tk.realtime_ns())
}

/// Return realtime and the wall-clock change epoch from one snapshot.
/// Timerfd uses the epoch to distinguish a delayed notification from a clock
/// change that happened before the timer was armed.
pub fn realtime_now_with_clock_set_seq() -> (PosixTimeSpec, u64) {
    let tk = timekeeper().read();
    (ns_to_timespec(tk.realtime_ns()), tk.clock_was_set_seq)
}

/// Try a coherent cross-CPU timestamp without falling back to the timekeeper
/// lock. Callers that cannot wait for a writer must handle a missing sample.
#[inline]
pub(crate) fn monotonic_snapshot_ns() -> Option<u64> {
    #[cfg(all(target_arch = "x86_64", not(feature = "pvm")))]
    {
        // The timekeeper is installed once and lives for the rest of boot.
        let tk = unsafe { __TIMEKEEPER.as_ref()? };
        tk.snapshot
            .read_sample(crate::driver::clocksource::kvm_clock::snapshot_read)
            .map(|(reading, _)| reading.monotonic)
    }
    #[cfg(not(all(target_arch = "x86_64", not(feature = "pvm"))))]
    None
}

pub(super) fn monotonic_ns() -> u64 {
    timekeeper().read().monotonic
}

/// Used only within one IRQ-off selection and rearm on the same CPU.
pub(super) struct ClockeventSample {
    pub monotonic: u64,
    #[cfg(target_arch = "x86_64")]
    pub tsc: Option<core::num::NonZeroU64>,
}

pub(super) fn clockevent_sample() -> ClockeventSample {
    debug_assert!(!CurrentIrqArch::is_irq_enabled());
    let (reading, _tsc) = timekeeper().read_with_anchor();
    ClockeventSample {
        monotonic: reading.monotonic,
        #[cfg(target_arch = "x86_64")]
        tsc: _tsc,
    }
}

pub fn monotonic_now() -> PosixTimeSpec {
    PosixTimeSpec::from_ns(monotonic_ns())
}

pub(super) struct TimerClockSnapshot {
    pub monotonic: u64,
    pub boottime: u64,
    pub realtime: i128,
}

/// Derive all clock values from one instant and one offset snapshot.
pub(super) fn timer_clock_snapshot() -> TimerClockSnapshot {
    let tk = timekeeper().read();
    TimerClockSnapshot {
        monotonic: tk.monotonic,
        boottime: tk.boottime_ns(),
        realtime: tk.realtime_ns(),
    }
}

pub fn monotonic_raw_now() -> PosixTimeSpec {
    let tk = timekeeper().inner.read_irqsave();
    ns_to_timespec(tk.raw_ns() as i128)
}

pub(crate) fn boottime_ns() -> u64 {
    timekeeper().read().boottime_ns()
}

pub fn boottime_now() -> PosixTimeSpec {
    ns_to_timespec(boottime_ns() as i128)
}

pub fn realtime_coarse() -> PosixTimeSpec {
    let tk = timekeeper().inner.read_irqsave();
    let mono = tk.mono.as_ref().expect("timekeeper not initialized");
    ns_to_timespec(mono.base_ns as i128 + tk.realtime_offset_ns)
}

pub fn monotonic_coarse() -> PosixTimeSpec {
    let tk = timekeeper().inner.read_irqsave();
    let mono = tk.mono.as_ref().expect("timekeeper not initialized");
    ns_to_timespec(mono.base_ns as i128)
}

pub fn getnstimeofday() -> PosixTimeSpec {
    realtime_now()
}

pub fn do_gettimeofday() -> PosixTimeval {
    let tp = realtime_now();
    PosixTimeval {
        tv_sec: tp.tv_sec,
        tv_usec: tp.tv_nsec / 1000,
    }
}

pub fn do_settimeofday64(time: PosixTimeSpec) -> Result<(), SystemError> {
    settimeofday_with_timezone(Some(time), None)
}

pub(super) fn settimeofday_with_timezone(
    time: Option<PosixTimeSpec>,
    tz: Option<PosixTimeZone>,
) -> Result<(), SystemError> {
    let requested = time.map(validate_settimeofday).transpose()?;
    if requested.is_none() && tz.is_none() {
        return Ok(());
    }

    let notify = timekeeper().update(|tk| -> Result<bool, SystemError> {
        if let Some(tz) = tz {
            // Linux commits the timezone even if setting the wall clock fails.
            set_sys_timezone(tz);
            let first = !tk.timezone_set;
            tk.timezone_set = true;
            if first && requested.is_none() && tz.tz_minuteswest != 0 {
                // A first timezone-only call identifies a local-time RTC.
                // Apply the offset once, without racing a concurrent clock set.
                tk.forward();
                let offset = tk.realtime_offset_ns
                    + i128::from(tz.tz_minuteswest) * 60 * i128::from(NSEC_PER_SEC);
                let mono = tk.mono.as_ref().expect("timekeeper not initialized");
                let adjusted = i128::from(mono.base_ns) + offset;
                // timekeeping_warp_clock ignores an invalid offset.
                if validate_settimeofday(ns_to_timespec(adjusted)).is_ok() {
                    let _ = set_realtime_offset_locked(tk, offset);
                }
                return Ok(true);
            }
        }
        if let Some(requested) = requested {
            settimeofday_locked(tk, requested)?;
            return Ok(true);
        }
        Ok(false)
    })?;
    if !notify {
        return Ok(());
    }

    // timerfd may read the timekeeper while rebasing its monotonic backend;
    // never call into it while holding the timekeeper write lock.
    crate::filesystem::timerfd::timerfd_clock_was_set();
    super::absolute_timer::clock_was_set();
    Ok(())
}

pub(super) fn validate_settimeofday(time: PosixTimeSpec) -> Result<i128, SystemError> {
    if time.tv_sec < 0
        || time.tv_sec >= TIME_SETTOD_SEC_MAX
        || time.tv_nsec < 0
        || time.tv_nsec >= NSEC_PER_SEC as i64
    {
        return Err(SystemError::EINVAL);
    }

    Ok(time.tv_sec as i128 * NSEC_PER_SEC as i128 + time.tv_nsec as i128)
}

/// Apply a validated wall-clock value while the caller owns the timekeeper
/// write side.  As in Linux, forwarding happens before rejecting a formatted
/// value that would place realtime before monotonic; only the wall offset is
/// transactional on that error path.
fn settimeofday_locked(tk: &mut TimekeeperData, requested: i128) -> Result<(), SystemError> {
    tk.forward();
    let monotonic = tk
        .mono
        .as_ref()
        .expect("timekeeper not initialized")
        .base_ns as i128;
    let realtime_offset = requested
        .checked_sub(monotonic)
        .ok_or(SystemError::EOVERFLOW)?;
    set_realtime_offset_locked(tk, realtime_offset)
}

fn set_realtime_offset_locked(
    tk: &mut TimekeeperData,
    realtime_offset: i128,
) -> Result<(), SystemError> {
    // Linux rejects only wall-clock values earlier than CLOCK_MONOTONIC.
    // CLOCK_BOOTTIME may legitimately be ahead after suspend.
    if realtime_offset < 0 {
        return Err(SystemError::EINVAL);
    }
    // Prove all derived public values are representable before publishing the
    // offset. The target was already bounded by validate_settimeofday().
    let _boot_epoch = realtime_offset
        .checked_sub(tk.boottime_offset_ns as i128)
        .ok_or(SystemError::EOVERFLOW)?;
    if tk.realtime_offset_ns != realtime_offset {
        tk.realtime_offset_ns = realtime_offset;
        tk.clock_was_set_seq = tk.clock_was_set_seq.wrapping_add(1);
    }
    Ok(())
}

#[inline(never)]
pub fn timekeeping_init() {
    info!("Initializing timekeeping module...");
    let irq_guard = unsafe { CurrentIrqArch::save_and_disable_irq() };
    timekeeper_init();

    // Registration computes max_cycles/max_idle_ns.  The default source must
    // be fully registered before its conversion snapshot is installed, so
    // non-KVM/TCG boots never depend on a later source replacing it.
    jiffies_init();

    let clock = clocksource_default_clock();
    clock
        .enable()
        .expect("clocksource_default_clock enable failed");
    install_clocksource(clock).expect("default clocksource has invalid conversion data");

    let initial_realtime = ktime_get_real_ns();
    if initial_realtime > 0 {
        do_settimeofday64(ns_to_timespec(initial_realtime as i128))
            .expect("initial realtime is invalid");
    }

    drop(irq_guard);
    info!("timekeeping_init successfully");
}

#[path = "timekeeping_selftest.rs"]
mod selftest;

pub(crate) use selftest::run_timekeeping_selftests;
