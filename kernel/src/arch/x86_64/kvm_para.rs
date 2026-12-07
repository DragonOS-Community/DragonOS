#[cfg(not(feature = "pvm"))]
use x86::cpuid::cpuid;
use x86::cpuid::{CpuId, Hypervisor, HypervisorInfo};

pub(crate) mod steal_time;

/// Revoke host writes before publishing a terminal CPU state or reusing RAM.
/// This is not a suspend hook: the CPU must not resume normal scheduling.
pub(crate) fn shutdown_time() {
    use crate::{arch::CurrentIrqArch, exception::InterruptArch};

    debug_assert!(!CurrentIrqArch::is_irq_enabled());
    crate::driver::clocksource::kvm_clock::shutdown_current_cpu();
    steal_time::shutdown_current_cpu();
}

#[inline]
pub(crate) unsafe fn try_write_pv_msr(index: u32, value: u64) -> bool {
    super::asm::msr::try_write(index, value)
}

#[inline]
pub(crate) unsafe fn clear_pv_msr(index: u32) {
    super::asm::msr::write(index, 0);
}

pub const KVM_CPUID_FEATURES: u32 = 0x4000_0001;

pub const KVM_FEATURE_CLOCKSOURCE: u32 = 0;
pub const KVM_FEATURE_CLOCKSOURCE2: u32 = 3;
pub const KVM_FEATURE_STEAL_TIME: u32 = 5;
pub const KVM_FEATURE_CLOCKSOURCE_STABLE_BIT: u32 = 24;

pub const MSR_KVM_WALL_CLOCK: u32 = 0x11;
pub const MSR_KVM_SYSTEM_TIME: u32 = 0x12;
pub const MSR_KVM_WALL_CLOCK_NEW: u32 = 0x4b56_4d00;
pub const MSR_KVM_SYSTEM_TIME_NEW: u32 = 0x4b56_4d01;
pub const MSR_KVM_STEAL_TIME: u32 = 0x4b56_4d03;

pub fn kvm_para_get_hypervisor_info() -> Option<HypervisorInfo> {
    #[cfg(not(feature = "pvm"))]
    let c = CpuId::new().get_hypervisor_info()?;
    #[cfg(feature = "pvm")]
    let c = CpuId::with_cpuid_fn(super::pvm::cpuid).get_hypervisor_info()?;

    if c.identify() != Hypervisor::KVM {
        return None;
    }
    Some(c)
}

pub fn kvm_para_available() -> bool {
    kvm_para_get_hypervisor_info().is_some()
}

pub fn kvm_para_has_feature(bit: u32) -> bool {
    if !kvm_para_available() {
        return false;
    }

    #[cfg(not(feature = "pvm"))]
    let res = cpuid!(KVM_CPUID_FEATURES);
    #[cfg(feature = "pvm")]
    let res = {
        if super::pvm::cpuid(0x4000_0000, 0).eax < KVM_CPUID_FEATURES {
            return false;
        }
        super::pvm::cpuid(KVM_CPUID_FEATURES, 0)
    };
    (res.eax & (1u32 << bit)) != 0
}

pub fn kvm_clock_msrs() -> Option<(u32, u32)> {
    if kvm_para_has_feature(KVM_FEATURE_CLOCKSOURCE2) {
        return Some((MSR_KVM_SYSTEM_TIME_NEW, MSR_KVM_WALL_CLOCK_NEW));
    }
    if kvm_para_has_feature(KVM_FEATURE_CLOCKSOURCE) {
        return Some((MSR_KVM_SYSTEM_TIME, MSR_KVM_WALL_CLOCK));
    }

    None
}
