use core::cell::UnsafeCell;
use core::sync::atomic::{fence, AtomicU64, AtomicU8, Ordering};
use x86::time::rdtsc;

pub const PVCLOCK_TSC_STABLE_BIT: u8 = 1 << 0;
#[allow(dead_code)]
pub const PVCLOCK_GUEST_STOPPED: u8 = 1 << 1;

#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct PvclockVcpuTimeInfo {
    pub version: u32,
    pub pad0: u32,
    pub tsc_timestamp: u64,
    pub system_time: u64,
    pub tsc_to_system_mul: u32,
    pub tsc_shift: i8,
    pub flags: u8,
    pub pad: [u8; 2],
}

#[allow(dead_code)]
#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct PvclockWallClock {
    pub version: u32,
    pub sec: u32,
    pub nsec: u32,
}

/// The hypervisor updates this record while the guest is reading it.
/// Only the outer cell may be borrowed, never its contents.
#[repr(C, align(64))]
pub(crate) struct PvclockVsyscallTimeInfo {
    pvti: UnsafeCell<PvclockVcpuTimeInfo>,
}

const _: () = {
    assert!(core::mem::size_of::<PvclockVcpuTimeInfo>() == 32);
    assert!(core::mem::offset_of!(PvclockVsyscallTimeInfo, pvti) == 0);
    assert!(core::mem::size_of::<PvclockVsyscallTimeInfo>() == 64);
    assert!(core::mem::align_of::<PvclockVsyscallTimeInfo>() == 64);
};

impl PvclockVsyscallTimeInfo {
    #[inline]
    fn try_read<T>(&self, read: impl FnOnce(*const PvclockVcpuTimeInfo) -> T) -> Option<T> {
        let src = self.pvti.get().cast_const();
        // SAFETY: the caller holds a live, aligned page for this attempt.
        // Keep both volatile version loads outside the field reads.
        let version = unsafe { &raw const (*src).version };
        let before = unsafe { version.read_volatile() };
        if before & 1 != 0 {
            return None;
        }
        fence(Ordering::Acquire);
        let sample = read(src);
        fence(Ordering::Acquire);
        (unsafe { version.read_volatile() } == before).then_some(sample)
    }
}

static VALID_FLAGS: AtomicU8 = AtomicU8::new(0);
static LAST_VALUE: AtomicU64 = AtomicU64::new(0);

pub fn pvclock_set_flags(flags: u8) {
    VALID_FLAGS.store(flags, Ordering::Relaxed);
}

pub fn pvclock_scale_delta(mut delta: u64, mul_frac: u32, shift: i8) -> u64 {
    if shift < 0 {
        delta >>= (-shift) as u32;
    } else {
        delta <<= shift as u32;
    }

    let product = (delta as u128 * mul_frac as u128) >> 32;
    product as u64
}

#[inline]
fn pvclock_read_cycles(
    tsc: u64,
    tsc_timestamp: u64,
    system_time: u64,
    tsc_to_system_mul: u32,
    tsc_shift: i8,
) -> u64 {
    // A PVM TSC below the page's reference contributes no elapsed time.
    // Wrapping here can turn a small backward step into a large forward jump.
    #[cfg(feature = "pvm")]
    let delta = tsc.saturating_sub(tsc_timestamp);
    #[cfg(not(feature = "pvm"))]
    let delta = tsc.wrapping_sub(tsc_timestamp);
    let offset = pvclock_scale_delta(delta, tsc_to_system_mul, tsc_shift);
    system_time.wrapping_add(offset)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cycles(page: &PvclockVcpuTimeInfo, tsc: u64) -> u64 {
        pvclock_read_cycles(
            tsc,
            page.tsc_timestamp,
            page.system_time,
            page.tsc_to_system_mul,
            page.tsc_shift,
        )
    }

    fn sample_page() -> PvclockVcpuTimeInfo {
        PvclockVcpuTimeInfo {
            version: 2,
            pad0: 0,
            tsc_timestamp: 1_000,
            system_time: 1_000_000,
            tsc_to_system_mul: 0x8000_0000,
            tsc_shift: -1,
            flags: 0,
            pad: [0; 2],
        }
    }

    #[test]
    fn odd_and_changed_versions_discard_the_sample() {
        let mut page = PvclockVsyscallTimeInfo {
            pvti: UnsafeCell::new(sample_page()),
        };
        page.pvti.get_mut().version = 3;
        assert_eq!(page.try_read(|_| panic!("read during update")), None::<()>);
        assert_eq!(pvclock_tsc_khz(&page), None);
        page.pvti.get_mut().version = 4;
        let result = page.try_read(|_| {
            // Simulate a host update between the two version reads.
            unsafe { (&raw mut (*page.pvti.get()).version).write_volatile(6) };
            42
        });
        assert_eq!(result, None);
        assert_eq!(pvclock_tsc_khz(&page), Some(4_000_000));
        page.pvti.get_mut().tsc_to_system_mul = 0;
        assert_eq!(pvclock_tsc_khz(&page), None);
    }

    #[test]
    fn pvclock_scales_tsc_relative_to_page_reference() {
        let mut page = sample_page();
        #[cfg(feature = "pvm")]
        let early = page.system_time;
        #[cfg(not(feature = "pvm"))]
        let early = page.system_time + (u64::MAX >> 2);
        assert_eq!(cycles(&page, 999), early);
        assert_eq!(cycles(&page, 1_000), page.system_time);
        assert_eq!(cycles(&page, 1_003), page.system_time);
        assert_eq!(cycles(&page, 1_008), page.system_time + 2);

        page.tsc_shift = 1;
        assert_eq!(cycles(&page, 1_004), page.system_time + 4);
    }
}

#[inline]
fn rdtsc_ordered(use_lfence: bool) -> u64 {
    if use_lfence {
        // Order the sample after the initial version load and before the
        // page fields and final version check. Keep compiler memory ordering.
        let (lo, hi): (u32, u32);
        unsafe {
            core::arch::asm!(
                "lfence",
                "rdtsc",
                "lfence",
                out("eax") lo, out("edx") hi,
                options(nostack, preserves_flags),
            );
        }
        return (u64::from(hi) << 32) | u64::from(lo);
    }
    fence(Ordering::SeqCst);
    unsafe { rdtsc() }
}

/// Only an unadjusted, stable reading can anchor a local TSC deadline.
pub(crate) struct PvclockSample {
    pub ns: u64,
    pub tsc: Option<core::num::NonZeroU64>,
}

// KVM preserves GUEST_STOPPED until a watchdog consumes it. A past pause
// does not invalidate the TSC paired with this version-checked reading.
#[inline]
fn stable_sample(
    valid: u8,
    flags: u8,
    ns: u64,
    tsc: u64,
    can_anchor: bool,
) -> Option<PvclockSample> {
    if valid & flags & PVCLOCK_TSC_STABLE_BIT == 0 {
        return None;
    }
    Some(PvclockSample {
        ns,
        tsc: core::num::NonZeroU64::new(if can_anchor { tsc } else { 0 }),
    })
}

pub(crate) fn resume_anchor_selftest() -> bool {
    let stable = PVCLOCK_TSC_STABLE_BIT;
    let resumed = stable | PVCLOCK_GUEST_STOPPED;
    [stable, resumed].into_iter().all(|flags| {
        stable_sample(stable, flags, 100, 900, true)
            .is_some_and(|s| s.ns == 100 && s.tsc == core::num::NonZeroU64::new(900))
    }) && stable_sample(stable, resumed, 100, 900, false).is_some_and(|s| s.tsc.is_none())
        && stable_sample(stable, PVCLOCK_GUEST_STOPPED, 100, 900, true).is_none()
        && stable_sample(0, resumed, 100, 900, true).is_none()
}

pub(crate) fn pvclock_clocksource_read_nowd(
    src: &PvclockVsyscallTimeInfo,
    use_lfence: bool,
) -> PvclockSample {
    let (tsc, stamp, system, mul, shift, flags) = loop {
        let sample = src.try_read(|p| {
            let tsc = rdtsc_ordered(use_lfence);
            // SAFETY: read only ABI fields within this version attempt.
            unsafe {
                (
                    tsc,
                    (&raw const (*p).tsc_timestamp).read_volatile(),
                    (&raw const (*p).system_time).read_volatile(),
                    (&raw const (*p).tsc_to_system_mul).read_volatile(),
                    (&raw const (*p).tsc_shift).read_volatile(),
                    (&raw const (*p).flags).read_volatile(),
                )
            }
        });
        if let Some(sample) = sample {
            break sample;
        }
        core::hint::spin_loop();
    };
    let ret = pvclock_read_cycles(tsc, stamp, system, mul, shift);

    let valid = VALID_FLAGS.load(Ordering::Relaxed);
    if let Some(sample) = stable_sample(
        valid,
        flags,
        ret,
        tsc,
        use_lfence && tsc >= stamp && mul != 0,
    ) {
        return sample;
    }

    loop {
        let last = LAST_VALUE.load(Ordering::Relaxed);
        if ret <= last {
            return PvclockSample {
                ns: last,
                tsc: None,
            };
        }
        if LAST_VALUE
            .compare_exchange(last, ret, Ordering::AcqRel, Ordering::Relaxed)
            .is_ok()
        {
            return PvclockSample { ns: ret, tsc: None };
        }
    }
}

pub(crate) fn pvclock_tsc_khz(src: &PvclockVsyscallTimeInfo) -> Option<u64> {
    for _ in 0..64 {
        // SAFETY: the page is live throughout the bounded version attempt.
        let sample = src.try_read(|p| unsafe {
            (
                (&raw const (*p).tsc_to_system_mul).read_volatile(),
                (&raw const (*p).tsc_shift).read_volatile(),
            )
        });
        if let Some((multiplier, shift)) = sample.filter(|(mul, _)| *mul != 0) {
            let scale = 1u64.checked_shl(u32::from(shift.unsigned_abs()))?;
            let khz = (1_000_000u64 << 32) / u64::from(multiplier);
            return if shift < 0 {
                khz.checked_mul(scale)
            } else {
                let khz = khz / scale;
                (khz != 0).then_some(khz)
            };
        }
        core::hint::spin_loop();
    }
    None
}
