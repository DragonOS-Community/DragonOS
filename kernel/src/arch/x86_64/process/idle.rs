use core::hint::spin_loop;

use log::error;

use crate::{
    arch::CurrentIrqArch,
    exception::{softirq, InterruptArch},
    process::{CurrentTask, ProcessFlags, ProcessManager},
    sched::{SchedMode, __schedule_with_current},
    time::deadline,
};

impl ProcessManager {
    pub fn arch_idle_func() -> ! {
        loop {
            #[cfg(all(feature = "panic_selftest", not(feature = "pvm")))]
            if crate::debug::panic::PANIC_IN_IDLE.load(core::sync::atomic::Ordering::Acquire) {
                // One idle peer cannot take a maskable STOP or poll a TLB request.
                // The other idle CPUs still race to publish the terminal panic.
                use core::sync::atomic::{AtomicBool, Ordering};
                static PARKED: AtomicBool = AtomicBool::new(false);
                // Leave room for both the init thread and a panic initiator.
                let manager = crate::smp::cpu::smp_cpu_manager();
                if manager.present_cpus_count() > 2
                    && manager
                        .present_cpus()
                        .iter_cpu()
                        .all(|cpu| manager.is_online_cpu(cpu))
                {
                    let _irq = unsafe { CurrentIrqArch::save_and_disable_irq() };
                    if !PARKED.swap(true, Ordering::AcqRel) {
                        loop {
                            spin_loop();
                        }
                    }
                }
                panic!("idle panic selftest");
            }
            if !CurrentIrqArch::is_irq_enabled() {
                error!("Idle process should not be scheduled with IRQs disabled.");
                spin_loop();
                continue;
            }

            let _irq = unsafe { CurrentIrqArch::save_and_disable_irq() };
            let idle = CurrentTask::capture();
            let reschedule = || idle.pcb().flags().contains(ProcessFlags::NEED_SCHEDULE);
            let scheduling = reschedule();
            // Retiring a borrowed root can post deferred work. Do this
            // before prepare_idle drains local pending notifications.
            unsafe { crate::mm::tlb::retire_idle_mm(scheduling) };
            if scheduling {
                __schedule_with_current(SchedMode::SM_NONE, idle.into_pcb());
                continue;
            }

            // A task may have raised work after the last IRQ exit. Run one
            // bounded pass while RCU is watching and no owner lock is held.
            let pending = unsafe { softirq::prepare_idle(&idle) };
            if reschedule() {
                continue;
            }
            if pending.can_stop_tick() {
                deadline::enter_idle();
            }
            let rcu_idle = crate::rcu::idle_enter_for(&idle);
            // Idle preparation can wake a worker or post new local work.
            // Residual work already has the regular tick as a fallback,
            // even if this CPU has no daemon. Never loop on a spent budget.
            if !reschedule() && pending.can_halt() {
                #[cfg(feature = "pvm")]
                unsafe {
                    crate::arch::x86_64::pvm::idle_halt();
                }
                #[cfg(not(feature = "pvm"))]
                {
                    x86_64::instructions::interrupts::enable_and_hlt();
                    unsafe { CurrentIrqArch::interrupt_disable() };
                }
            }
            crate::rcu::idle_exit_for(rcu_idle, &idle);
            deadline::exit_idle(crate::smp::core::smp_get_processor_id());
        }
    }
}
