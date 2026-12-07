use log::info;

use crate::smp::core::smp_get_processor_id;
#[cfg(not(all(target_arch = "x86_64", feature = "pvm")))]
use crate::{
    arch::{CurrentIrqArch, CurrentSchedArch},
    exception::InterruptArch,
    process::ProcessManager,
    sched::SchedArch,
    smp::cpu::smp_cpu_manager,
};

#[cfg(not(all(target_arch = "x86_64", feature = "pvm")))]
#[inline(never)]
pub fn smp_ap_start_stage2() -> ! {
    assert!(!CurrentIrqArch::is_irq_enabled());
    let cpu = smp_get_processor_id();

    // Match Linux's rcu_cpu_starting() placement: the AP is executing with
    // interrupts disabled, and RCU admission precedes startup code that may
    // use ordinary RCU. An already-active GP keeps its earlier snapshot.
    crate::rcu::cpu_starting(cpu);

    if let Err(error) = do_ap_start_stage2() {
        // Withdraw GP responsibility before publishing completion and
        // entering the terminal park where this AP can no longer report.
        crate::rcu::cpu_dying(cpu);
        #[cfg(target_arch = "x86_64")]
        crate::arch::kvm_para::shutdown_time();
        smp_cpu_manager().complete_ap_thread(true, Err(error));
        park_failed_ap();
    }

    // Register only this AP's actual root before scheduling/Online publication.
    unsafe { crate::mm::tlb::initialize_idle_root() };
    CurrentSchedArch::initial_setup_sched_local();
    CurrentSchedArch::enable_sched_local();

    // Publish Online only after every mandatory per-CPU facility, including
    // the local scheduler, is ready to accept remote enqueue/wakeup work.
    smp_cpu_manager().complete_ap_thread(true, Ok(()));
    ProcessManager::arch_idle_func();
}

/// Keep a failed AP offline without consuming a host CPU. Interrupts are
/// still disabled here, so these instructions form a terminal park until a
/// future hotplug protocol explicitly resets the CPU.
#[cfg(not(all(target_arch = "x86_64", feature = "pvm")))]
fn park_failed_ap() -> ! {
    #[cfg(target_arch = "x86_64")]
    loop {
        unsafe { x86::halt() };
    }

    #[cfg(target_arch = "riscv64")]
    loop {
        riscv::asm::wfi();
    }

    #[cfg(target_arch = "loongarch64")]
    loop {
        core::hint::spin_loop();
    }
}

#[inline(never)]
pub(crate) fn do_ap_start_stage2() -> Result<(), system_error::SystemError> {
    info!("Successfully started AP {}", smp_get_processor_id().data());
    #[cfg(target_arch = "x86_64")]
    {
        crate::arch::x86_64::mm::X86_64MMArch::init_current_cpu_nxe();
        crate::driver::clocksource::kvm_clock::kvmclock_init_secondary()?;
        crate::arch::kvm_para::steal_time::init_current_cpu()?;
    }
    #[cfg(not(all(target_arch = "x86_64", feature = "pvm")))]
    crate::arch::syscall::arch_syscall_init()?;
    Ok(())
}
