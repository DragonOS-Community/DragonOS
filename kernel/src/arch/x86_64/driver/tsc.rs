use crate::{
    arch::{mm::barrier::lfence, CurrentIrqArch, CurrentTimeArch},
    driver::{
        acpi::pmtmr::{ACPI_PM_MASK, PMTMR_TICKS_PER_SEC},
        clocksource::acpi_pm::{try_read_pmtmr, PMTMR_IO_PORT},
    },
    exception::InterruptArch,
    time::TimeArch,
};
use core::sync::atomic::Ordering;
use log::{error, info, warn};
use raw_cpuid::CpuId;
use system_error::SystemError;

use super::hpet::{hpet_instance, is_hpet_enabled};
use crate::driver::clocksource::tsc::init_tsc_clocksource;

#[derive(Debug)]
pub struct TSCManager;

static mut TSC_KHZ: u64 = 0;
static mut CPU_KHZ: u64 = 0;

impl TSCManager {
    /// 初始化 tsc 硬件计数器，包括测量 tsc 的频率和 cpu 的频率，初始化 tsc_clocksource
    ///
    /// ### 副作用
    /// - 可能会修改全局变量 `TSC_KHZ` 和 `CPU_KHZ`
    /// - 可能会初始化并注册 TSC 作为系统的时钟源
    ///
    /// 参考 https://code.dragonos.org.cn/xref/linux-6.1.9/arch/x86/kernel/tsc.c#1511
    pub fn init() -> Result<(), SystemError> {
        let cpuid = CpuId::new();
        let feat = cpuid.get_feature_info().ok_or(SystemError::ENODEV)?;
        if !feat.has_tsc() {
            error!("TSC is not available");
            return Err(SystemError::ENODEV);
        }

        // KVM can supply the frequency before reference timers are ready.
        if Self::tsc_khz() == 0 {
            let khz = Self::calibrate().ok_or(SystemError::ENODEV)?;
            Self::set_cpu_khz(khz);
            Self::set_tsc_khz(khz);
            info!("Calibrated TSC at {khz} kHz");
        }

        if !Self::has_invariant_tsc() {
            warn!("TSC is not invariant, skip TSC clocksource registration");
            // TODO: 添加静态变量 TSC_UNSTABLE 标志到该文件中。
            // TODO: 标记 TSC_UNSTABLE == true，然后“初始化”并标记 tsc_clocksource 为不稳定
            return Ok(());
        }

        init_tsc_clocksource().map_err(|e| {
            error!("Failed to register TSC clocksource: {:?}", e);
            e
        })?;

        return Ok(());
    }

    /// 检查平台是否支持不受频率与电源状态影响的稳定 TSC
    fn has_invariant_tsc() -> bool {
        CpuId::new()
            .get_advanced_power_mgmt_info()
            .is_some_and(|apm| apm.has_invariant_tsc())
    }

    fn calibrate() -> Option<u64> {
        if is_hpet_enabled() {
            let hpet = hpet_instance();
            if let Some(hz) = 1_000_000_000_000_000u64.checked_div(hpet.period()) {
                if let Some(khz) = measure(hz, u32::MAX.into(), || Some(hpet.main_counter_value()))
                {
                    return Some(khz);
                }
            }
        }
        if PMTMR_IO_PORT.load(Ordering::SeqCst) == 0 {
            return None;
        }
        measure(PMTMR_TICKS_PER_SEC, ACPI_PM_MASK, || {
            try_read_pmtmr().map(u64::from)
        })
    }

    pub fn tsc_khz() -> u64 {
        unsafe { TSC_KHZ }
    }

    pub fn cpu_khz() -> u64 {
        unsafe { CPU_KHZ }
    }

    fn set_cpu_khz(khz: u64) {
        unsafe {
            CPU_KHZ = khz;
        }
    }

    fn set_tsc_khz(khz: u64) {
        unsafe {
            TSC_KHZ = khz;
        }
    }

    pub(crate) fn set_khz_from_kvm(khz: u64) {
        if khz == 0 {
            return;
        }
        Self::set_cpu_khz(khz);
        Self::set_tsc_khz(khz);
    }
}

// Linux brackets a PIT calibration with reference reads. Without a PIT,
// let the reference itself define the window. Do not use a TSC deadline
// before the TSC rate is known.
fn measure(hz: u64, mask: u64, mut read: impl FnMut() -> Option<u64>) -> Option<u64> {
    let _irq = unsafe { CurrentIrqArch::save_and_disable_irq() };
    sample_khz(hz, mask, || {
        lfence();
        let before = CurrentTimeArch::get_cycles() as u64;
        lfence();
        let reference = read()?;
        lfence();
        let after = CurrentTimeArch::get_cycles() as u64;
        // As in tsc_read_refs, discard a read interrupted by a long stall.
        let cost = after.checked_sub(before)?;
        (cost < 0x20000).then_some((before + cost / 2, reference, cost))
    })
}

fn sample_khz(
    hz: u64,
    mask: u64,
    mut sample: impl FnMut() -> Option<(u64, u64, u64)>,
) -> Option<u64> {
    // One millisecond spans over 3500 PM ticks. Bound polling independently
    // of either clock so a broken or absent counter cannot hang boot.
    let window = hz.div_ceil(1000);
    let (mut start, mut first, mut start_cost) = (0..8).find_map(|_| sample())?;
    for _ in 0..65_536 {
        let Some((end, last, cost)) = sample() else {
            continue;
        };
        let ticks = last.wrapping_sub(first) & mask;
        if ticks < window {
            continue;
        }
        // A backward jump looks like a large modular advance. Restart
        // after an interrupted window without replenishing the poll budget.
        let cycles = end.saturating_sub(start);
        if ticks > 10 * window || cycles == 0 {
            (start, first, start_cost) = (end, last, cost);
            continue;
        }
        // A slow but consistent reference may need more than 1 ms to
        // bound endpoint uncertainty to 1%. Extend up to Linux's normal
        // 10 ms calibration interval rather than discarding that progress.
        if start_cost.max(cost) > cycles / 100 {
            continue;
        }
        let khz = u128::from(cycles) * u128::from(hz) / (u128::from(ticks) * 1000);
        return u64::try_from(khz).ok().filter(|&rate| rate != 0);
    }
    None
}

pub(crate) fn calibration_selftest() -> bool {
    // Repeat a tick, reject a read, wrap at 24 bits, and use the actual
    // five ticks elapsed even though the minimum window is four.
    let mut samples = [
        Some((10, ACPI_PM_MASK - 1, 2)),
        Some((20, ACPI_PM_MASK - 1, 2)),
        None,
        Some((3010, 1, 2)),
        Some((5010, 3, 2)),
    ]
    .into_iter();
    // A preempted first window and a slow endpoint must not poison the next sample.
    let mut disturbed = [(0, 0, 2), (50000, 50, 2), (54500, 54, 500), (55000, 55, 2)].into_iter();
    // At 3 GHz, a 12 us read needs a 1.2 ms window.
    let mut slow = [
        (0, 0, 36_000),
        (3_000_000, 1000, 36_000),
        (3_600_000, 1200, 36_000),
    ]
    .into_iter();
    sample_khz(1_000_000, ACPI_PM_MASK, || slow.next()) == Some(3_000_000)
        && sample_khz(4000, ACPI_PM_MASK, || samples.next().flatten()) == Some(4000)
        && sample_khz(4000, ACPI_PM_MASK, || disturbed.next()) == Some(4000)
        && sample_khz(4000, ACPI_PM_MASK, || Some((1, 1, 0))).is_none()
        && sample_khz(4000, ACPI_PM_MASK, || None).is_none()
}
