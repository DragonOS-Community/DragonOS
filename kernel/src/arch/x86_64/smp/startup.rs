use core::{
    hint::spin_loop,
    sync::atomic::{fence, Ordering},
};

use raw_cpuid::CpuId;
use system_error::SystemError;
use x86::apic::Level;

use crate::{
    arch::{
        x86_64::interrupt::ipi::{send_ap_init, send_ap_startup},
        CurrentTimeArch,
    },
    smp::cpu::ProcessorId,
    time::TimeArch,
};

const AP_INIT_ASSERT_DELAY_NS_LEGACY: usize = 10_000_000;
const AP_STARTUP_RETRY_DELAY_NS_MODERN: usize = 20_000;
const AP_STARTUP_RETRY_DELAY_NS_LEGACY: usize = 500_000;

pub(in crate::arch::x86_64) fn send_startup(
    cpu_id: ProcessorId,
    vector: u8,
) -> Result<(), SystemError> {
    let init_assert_delay_ns = ap_init_assert_delay_ns();

    fence(Ordering::SeqCst);
    send_ap_init(cpu_id, Level::Assert)?;
    busy_wait_ns(init_assert_delay_ns);
    fence(Ordering::SeqCst);
    send_ap_init(cpu_id, Level::Deassert)?;
    fence(Ordering::SeqCst);
    send_ap_startup(cpu_id, vector)?;

    busy_wait_ns(startup_retry_delay_ns(init_assert_delay_ns));
    fence(Ordering::SeqCst);
    send_ap_startup(cpu_id, vector)?;

    fence(Ordering::SeqCst);

    return Ok(());
}

#[inline(always)]
fn ap_init_assert_delay_ns() -> usize {
    #[cfg(not(feature = "pvm"))]
    let cpuid = CpuId::new();
    #[cfg(feature = "pvm")]
    let cpuid = CpuId::with_cpuid_fn(|leaf, subleaf| {
        let result = crate::arch::x86_64::pvm::cpuid(leaf, subleaf);
        raw_cpuid::CpuIdResult {
            eax: result.eax,
            ebx: result.ebx,
            ecx: result.ecx,
            edx: result.edx,
        }
    });
    let Some(feature_info) = cpuid.get_feature_info() else {
        return AP_INIT_ASSERT_DELAY_NS_LEGACY;
    };
    let Some(vendor_info) = cpuid.get_vendor_info() else {
        return AP_INIT_ASSERT_DELAY_NS_LEGACY;
    };

    let family_id = feature_info.family_id() as u32;
    let display_family = if family_id == 0x0f {
        family_id + feature_info.extended_family_id() as u32
    } else {
        family_id
    };

    match vendor_info.as_str() {
        "GenuineIntel" if display_family == 0x06 => 0,
        "AuthenticAMD" if display_family >= 0x0f => 0,
        "HygonGenuine" if display_family >= 0x18 => 0,
        _ => AP_INIT_ASSERT_DELAY_NS_LEGACY,
    }
}

#[inline(always)]
fn startup_retry_delay_ns(init_assert_delay_ns: usize) -> usize {
    if init_assert_delay_ns == 0 {
        AP_STARTUP_RETRY_DELAY_NS_MODERN
    } else {
        AP_STARTUP_RETRY_DELAY_NS_LEGACY
    }
}

#[inline(always)]
fn busy_wait_ns(ns: usize) {
    let expire = CurrentTimeArch::cal_expire_cycles(ns);
    while CurrentTimeArch::get_cycles() < expire {
        spin_loop();
    }
}
