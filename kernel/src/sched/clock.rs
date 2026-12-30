//! 这个文件实现的是调度过程中涉及到的时钟
//!
#[cfg(target_arch = "x86_64")]
use core::sync::atomic::{AtomicU64, AtomicU8, Ordering};

use crate::{arch::CurrentTimeArch, smp::cpu::ProcessorId, time::TimeArch};

#[cfg(target_arch = "x86_64")]
const HALF_RANGE: u64 = 1_u64 << 63;
#[cfg(target_arch = "x86_64")]
const CLOCK_UNINITIALIZED: u8 = 0;
#[cfg(target_arch = "x86_64")]
const CLOCK_INITIALIZING: u8 = 1;
#[cfg(target_arch = "x86_64")]
const CLOCK_INITIALIZED: u8 = 2;
#[cfg(target_arch = "x86_64")]
const SOURCE_TSC: u8 = 0;
#[cfg(target_arch = "x86_64")]
const SOURCE_PVCLOCK: u8 = 1;

#[cfg(target_arch = "x86_64")]
#[repr(align(64))]
struct SchedClockData {
    tick_raw: AtomicU64,
    tick_clock: AtomicU64,
    clock: AtomicU64,
    state: AtomicU8,
    source: AtomicU8,
}

#[cfg(target_arch = "x86_64")]
impl SchedClockData {
    const fn new() -> Self {
        Self {
            tick_raw: AtomicU64::new(0),
            tick_clock: AtomicU64::new(0),
            clock: AtomicU64::new(0),
            state: AtomicU8::new(CLOCK_UNINITIALIZED),
            source: AtomicU8::new(SOURCE_TSC),
        }
    }

    #[inline]
    fn reanchor(&self, raw: u64, global: u64) {
        // Publish only the final value. A lagging global tick must not
        // discard local progress accumulated while CPU0 was not ticking.
        let anchor = update_local_clock(self, raw, Some(global));
        self.tick_raw.store(raw, Ordering::Relaxed);
        self.tick_clock.store(anchor, Ordering::Release);
    }

    fn initialize(&self, raw: u64, global: impl FnOnce() -> u64, source: u8) -> bool {
        let state = self.state.load(Ordering::Acquire);
        if state == CLOCK_INITIALIZING {
            return false;
        }
        if state == CLOCK_INITIALIZED && self.source.load(Ordering::Relaxed) == source {
            return true;
        }
        // Local IRQs are disabled. The same handoff also covers an AP that
        // sampled TSC before its pvclock registration; never subtract epochs.
        match self.state.compare_exchange(
            state,
            CLOCK_INITIALIZING,
            Ordering::AcqRel,
            Ordering::Acquire,
        ) {
            Ok(_) => {}
            Err(_) => return false,
        }
        let old = self.clock.load(Ordering::Acquire);
        let anchor = advance_clock(self, later_clock(global(), old));
        self.tick_raw.store(raw, Ordering::Relaxed);
        self.tick_clock.store(anchor, Ordering::Relaxed);
        self.source.store(source, Ordering::Relaxed);
        self.state.store(CLOCK_INITIALIZED, Ordering::Release);
        true
    }
}

#[cfg(target_arch = "x86_64")]
static SCHED_CLOCK_DATA: [SchedClockData; crate::mm::percpu::PerCpu::MAX_CPU_NUM as usize] =
    [const { SchedClockData::new() }; crate::mm::percpu::PerCpu::MAX_CPU_NUM as usize];

#[cfg(target_arch = "x86_64")]
#[inline]
const fn clock_after(candidate: u64, reference: u64) -> bool {
    candidate != reference && candidate.wrapping_sub(reference) < HALF_RANGE
}

#[cfg(target_arch = "x86_64")]
#[inline]
const fn later_clock(candidate: u64, reference: u64) -> u64 {
    if clock_after(candidate, reference) {
        candidate
    } else {
        reference
    }
}

#[cfg(target_arch = "x86_64")]
#[inline]
const fn corrected_clock_value(raw: u64, tick_raw: u64, tick_clock: u64, old: u64) -> u64 {
    let raw_delta = raw.wrapping_sub(tick_raw);
    let delta = if raw_delta < HALF_RANGE { raw_delta } else { 0 };
    let candidate = tick_clock.wrapping_add(delta);
    if clock_after(candidate, old) {
        candidate
    } else {
        old
    }
}

#[cfg(target_arch = "x86_64")]
#[inline]
fn raw_sched_clock(local_cpu: ProcessorId) -> (u64, u8) {
    if let Some(now) = crate::driver::clocksource::kvm_clock::sched_clock_read(local_cpu) {
        return (now, SOURCE_PVCLOCK);
    }
    if crate::arch::driver::tsc::TSCManager::cpu_khz() == 0 {
        (0, SOURCE_TSC)
    } else {
        (
            CurrentTimeArch::cycles2ns(CurrentTimeArch::get_cycles()) as u64,
            SOURCE_TSC,
        )
    }
}

#[cfg(target_arch = "x86_64")]
#[inline]
fn global_tick_clock() -> u64 {
    crate::time::timer::clock().wrapping_mul(crate::time::jiffies::NSEC_PER_JIFFY as u64)
}

pub struct SchedClock;

impl SchedClock {
    /// Couples the current CPU's raw clock to the global tick epoch.
    ///
    /// If CPU0 later stops ticking, the last raw anchor remains in place and
    /// healthy CPUs continue advancing from their local clock source.
    #[inline]
    pub fn tick(cpu: ProcessorId) {
        #[cfg(target_arch = "x86_64")]
        {
            use crate::{arch::CurrentIrqArch, exception::InterruptArch};
            debug_assert!(!CurrentIrqArch::is_irq_enabled());
            debug_assert_eq!(cpu, crate::smp::core::smp_get_processor_id());
            let (raw, source) = raw_sched_clock(cpu);
            if raw == 0 {
                return;
            }
            let global = global_tick_clock();
            let data = &SCHED_CLOCK_DATA[cpu.data() as usize];
            if !data.initialize(raw, || global, source) {
                return;
            }
            data.reanchor(raw, global);
        }

        #[cfg(not(target_arch = "x86_64"))]
        let _ = cpu;
    }

    pub fn reset_cpu(cpu: ProcessorId) {
        #[cfg(target_arch = "x86_64")]
        SCHED_CLOCK_DATA[cpu.data() as usize]
            .state
            .store(CLOCK_UNINITIALIZED, Ordering::Release);

        #[cfg(not(target_arch = "x86_64"))]
        let _ = cpu;
    }

    /// Select the local CPU inside the same IRQ-off region as the raw sample.
    #[inline]
    pub(crate) fn local_clock() -> u64 {
        #[cfg(target_arch = "x86_64")]
        let _irq = unsafe {
            use crate::{arch::CurrentIrqArch, exception::InterruptArch};
            CurrentIrqArch::save_and_disable_irq()
        };
        Self::local_clock_irq_disabled(crate::smp::core::smp_get_processor_id())
    }

    /// The rq lock masks local IRQs, even when updating another CPU's queue.
    #[inline]
    pub(super) fn rq_clock_irq_disabled(target: ProcessorId) -> u64 {
        #[cfg(target_arch = "x86_64")]
        let local = crate::smp::core::smp_get_processor_id();
        #[cfg(not(target_arch = "x86_64"))]
        let local = target;
        Self::read_clock(local, target)
    }

    /// On x86 the caller stays on this CPU with IRQs disabled for the sample.
    #[inline]
    pub(crate) fn local_clock_irq_disabled(cpu: ProcessorId) -> u64 {
        Self::read_clock(cpu, cpu)
    }

    #[inline]
    fn read_clock(current_cpu: ProcessorId, cpu: ProcessorId) -> u64 {
        #[cfg(target_arch = "x86_64")]
        {
            use crate::{arch::CurrentIrqArch, exception::InterruptArch};
            debug_assert!(!CurrentIrqArch::is_irq_enabled());
            debug_assert_eq!(current_cpu, crate::smp::core::smp_get_processor_id());
            let local_data = &SCHED_CLOCK_DATA[current_cpu.data() as usize];
            let (raw, source) = raw_sched_clock(current_cpu);
            if raw == 0 {
                return local_data.clock.load(Ordering::Acquire);
            }
            if !local_data.initialize(raw, global_tick_clock, source) {
                return local_data.clock.load(Ordering::Acquire);
            }
            let local = update_local_clock(local_data, raw, None);
            if cpu == current_cpu {
                return local;
            }

            // A remote CPU's raw counter cannot be sampled here: it may have
            // a different TSC offset. Couple its already-corrected clock to
            // this CPU's comparable local value instead.
            let remote = &SCHED_CLOCK_DATA[cpu.data() as usize];
            if remote.state.load(Ordering::Acquire) != CLOCK_INITIALIZED {
                return local;
            }
            return advance_clock(remote, local);
        }

        #[cfg(any(target_arch = "riscv64", target_arch = "loongarch64"))]
        {
            let _ = (current_cpu, cpu);
            return CurrentTimeArch::cycles2ns(CurrentTimeArch::get_cycles()) as u64;
        }
    }
}

#[cfg(target_arch = "x86_64")]
fn advance_clock(data: &SchedClockData, candidate: u64) -> u64 {
    advance_clock_from(data, data.clock.load(Ordering::Acquire), candidate)
}

#[cfg(target_arch = "x86_64")]
#[inline]
fn advance_clock_from(data: &SchedClockData, mut old: u64, candidate: u64) -> u64 {
    while clock_after(candidate, old) {
        match data
            .clock
            .compare_exchange_weak(old, candidate, Ordering::AcqRel, Ordering::Acquire)
        {
            Ok(_) => return candidate,
            Err(actual) => old = actual,
        }
    }
    old
}

#[cfg(target_arch = "x86_64")]
#[inline]
fn update_local_clock(data: &SchedClockData, raw: u64, global: Option<u64>) -> u64 {
    let tick_clock = data.tick_clock.load(Ordering::Acquire);
    let tick_raw = data.tick_raw.load(Ordering::Relaxed);
    let old = data.clock.load(Ordering::Acquire);
    let local = corrected_clock_value(raw, tick_raw, tick_clock, old);
    let candidate = global.map_or(local, |tick| later_clock(tick, local));
    advance_clock_from(data, old, candidate)
}

pub(crate) fn run_sched_clock_selftests() -> Result<(), &'static str> {
    #[cfg(target_arch = "x86_64")]
    {
        let global = 5_000_000;
        let cpu0 = corrected_clock_value(1_020_000, 1_000_000, global, global);
        let cpu1 = corrected_clock_value(9_020_000, 9_000_000, global, global);
        if cpu0 != global + 20_000 || cpu1 != cpu0 {
            return Err("sched clock did not normalize per-CPU counter offsets");
        }
        if corrected_clock_value(2_020_000, 1_000_000, global, cpu0) != global + 1_020_000 {
            return Err("sched clock stopped without a newer global tick anchor");
        }
        let advanced = global + 1_020_000;
        let ticks = SchedClockData::new();
        ticks.initialize(1_000_000, || global, SOURCE_TSC);
        ticks.reanchor(2_020_000, global + 10_000);
        if update_local_clock(&ticks, 2_030_000, None) != advanced + 10_000 {
            return Err("sched clock froze after a lagging global tick resumed");
        }
        ticks.reanchor(2_040_000, global + 2_000_000);
        if update_local_clock(&ticks, 2_040_010, None) != global + 2_000_010 {
            return Err("sched clock missed a leading global tick");
        }
        advance_clock(&ticks, global + 3_000_000);
        ticks.reanchor(2_040_020, global + 2_500_000);
        if update_local_clock(&ticks, 2_040_030, None) != global + 3_000_010 {
            return Err("sched clock lost remote progress at a tick");
        }
        if corrected_clock_value(999_000, 1_000_000, global, cpu0) != cpu0 {
            return Err("sched clock accepted backward local-counter motion");
        }
        let wrapped = corrected_clock_value(5, u64::MAX - 10, u64::MAX - 20, u64::MAX - 20);
        if wrapped != u64::MAX - 4 {
            return Err("sched clock lost a valid wrapping delta");
        }
        let data = SchedClockData::new();
        if !data.initialize(9_000_000_000, || global, SOURCE_TSC) {
            return Err("sched clock could not initialize a raw source");
        }
        let before = update_local_clock(&data, 9_000_020_000, None);
        if !data.initialize(100, || global, SOURCE_PVCLOCK)
            || update_local_clock(&data, 120, None) != before + 20
        {
            return Err("sched clock mixed TSC and pvclock epochs");
        }
        let forward = SchedClockData::new();
        forward.initialize(100, || global, SOURCE_TSC);
        if !forward.initialize(9_000_000_000, || global, SOURCE_PVCLOCK)
            || update_local_clock(&forward, 9_000_000_020, None) != global + 20
        {
            return Err("sched clock charged a forward source-epoch handoff");
        }
    }
    Ok(())
}

bitflags! {
    pub struct ClockUpdataFlag: u8 {
        /// 请求在下一次调用 __schedule() 时跳过时钟更新
        const RQCF_REQ_SKIP = 0x01;
        /// 表示跳过时钟更新正在生效，update_rq_clock() 的调用将被忽略。
        const RQCF_ACT_SKIP = 0x02;
        /// 调试标志，指示自上次固定 rq::lock 以来是否已调用过
        const RQCF_UPDATE = 0x04;
    }
}
