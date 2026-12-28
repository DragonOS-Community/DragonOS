use log::{debug, warn};
use system_error::SystemError;

use crate::{
    arch::{fpu::FpState, interrupt::trap::arch_trap_init, process::table::TSSManager},
    driver::clocksource::{acpi_pm::init_acpi_pm_clocksource, kvm_clock},
};

use super::driver::{
    hpet::{hpet_init, hpet_instance},
    tsc::TSCManager,
};

#[cfg(not(feature = "pvm"))]
mod boot;
mod multiboot2;
pub(super) mod native_bsp;
pub(super) mod pvh;
mod rsdp;

mod boot_params;

pub use self::boot_params::ArchBootParams;

// Read by the native memory routines. ERMS changes the cost of byte
// repeats, not their semantics, so the boot CPU can select the policy.
#[cfg(not(feature = "pvm"))]
#[no_mangle]
static X86_ERMS: core::sync::atomic::AtomicBool = core::sync::atomic::AtomicBool::new(false);

/// 在内存管理初始化之前的架构相关的早期初始化
#[inline(never)]
pub fn early_setup_arch() -> Result<(), SystemError> {
    // 初始化 XSAVE 支持（必须在任何 FPU 状态保存/恢复之前）
    FpState::init_xsave_support();

    #[cfg(not(feature = "pvm"))]
    X86_ERMS.store(
        raw_cpuid::CpuId::new()
            .get_extended_feature_info()
            .is_some_and(|features| features.has_rep_movsb_stosb()),
        core::sync::atomic::Ordering::Relaxed,
    );

    let stack_start = native_bsp::bsp_stack_top();
    debug!("head_stack_start={:#x}\n", stack_start);
    debug!(
        "GDT_Table={:?}, IDT_Table={:?}\n",
        native_bsp::gdt_vaddr(),
        native_bsp::idt_vaddr()
    );

    set_current_core_tss(stack_start);
    unsafe { TSSManager::load_tr() };
    arch_trap_init().expect("arch_trap_init failed");

    return Ok(());
}

/// 架构相关的初始化
#[inline(never)]
pub fn setup_arch() -> Result<(), SystemError> {
    return Ok(());
}

/// 架构相关的初始化（在IDLE的最后一个阶段）
#[inline(never)]
pub fn setup_arch_post() -> Result<(), SystemError> {
    // ============= 初始化时钟源硬件 =============
    // 1.先尝试初始化 kvm-clock（如果在 KVM 虚拟机中运行且 kvm-clock 可用的话）
    // 2.再尝试初始化 HPET（如果硬件支持的话）
    // 3.独立尝试注册 ACPI PM Timer，保留可用的备用时钟源
    // 4.最后初始化 TSC 管理器 （既可以通过 kvm-clock 提供的 pvclock 确定 TSC 频率，也可以通过其他方法确定 TSC 频率）
    let kvmclock_ok = kvm_clock::kvmclock_init();
    if let Err(error) = crate::arch::kvm_para::steal_time::init_current_cpu() {
        warn!("KVM steal time unavailable: {:?}", error);
    }
    let hpet_ok = match hpet_init() {
        Ok(()) => match hpet_instance().hpet_enable() {
            Ok(_) => true,
            Err(error) => {
                warn!(
                    "HPET enable failed, retaining fallback clocksource: {:?}",
                    error
                );
                false
            }
        },
        Err(error) => {
            warn!(
                "HPET init failed, retaining fallback clocksource: {:?}",
                error
            );
            false
        }
    };
    // Register available fallback devices even when a higher-rated source is
    // already working. The normal clocksource policy still chooses the source.
    if let Err(error) = init_acpi_pm_clocksource() {
        if !kvmclock_ok && !hpet_ok {
            warn!(
                "ACPI PM timer unavailable, continuing with jiffies: {:?}",
                error
            );
        } else {
            debug!("ACPI PM timer unavailable: {:?}", error);
        }
    }
    if let Err(error) = TSCManager::init() {
        if TSCManager::cpu_khz() == 0 {
            // The scheduler clock and APIC timer still require CPU_KHZ even
            // when POSIX timekeeping can remain on jiffies.
            return Err(error);
        }
        warn!(
            "TSC clocksource unavailable, continuing with registered clocksource: {:?}",
            error
        );
    }

    return Ok(());
}

fn set_current_core_tss(stack_start: usize) {
    let current_tss = unsafe { TSSManager::current_tss() };
    let cpu = crate::smp::core::smp_get_processor_id().data();
    let ist_top = crate::arch::x86_64::interrupt::ist::double_fault_stack_top(cpu).unwrap_or(0);
    debug!(
        "set_current_core_tss: stack_start={:#x}, ist1={:#x}\n",
        stack_start, ist_top
    );
    current_tss.set_rsp(x86::Ring::Ring0, stack_start as u64);
    // TSS 的 IST 数组下标 0 对应描述符里的 IST1；#DF 门使用 ist=1。
    if ist_top != 0 {
        current_tss.set_ist(0, ist_top);
        #[cfg(not(feature = "pvm"))]
        current_tss.set_ist(1, crate::arch::interrupt::trap::nmi_stack_top(cpu));
    }
}
