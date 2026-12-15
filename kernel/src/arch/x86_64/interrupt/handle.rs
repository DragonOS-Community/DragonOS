use crate::{
    arch::driver::apic::{apic_timer, CurrentApic, LocalAPIC},
    exception::{
        interrupt_context::handle_irq,
        irqdesc::{irq_desc_manager, IrqFlow},
        IrqNumber,
    },
};

use super::TrapFrame;

#[inline]
fn dispatch_vector(frame: &mut TrapFrame, irq: IrqNumber, maintenance_due: bool) {
    let desc = irq_desc_manager().lookup_ref(irq);
    let route = desc.map(|desc| (desc, desc.flow()));
    if maintenance_due && !matches!(route, Some((_, IrqFlow::LocalTimer))) {
        crate::time::tick_common::run_global_maintenance();
    }
    if let Some((desc, flow)) = route {
        flow.handle(desc, irq, frame, maintenance_due);
    } else {
        CurrentApic.send_eoi();
    }
}

#[inline(always)]
pub(in crate::arch::x86_64) fn check_fatal_stop(vector: u32) {
    // A terminal stop must work even if the failed allocation retained task,
    // scheduler or IRQ locks. Do not enter RCU, swapgs bookkeeping or irqdesc.
    if vector == super::ipi::IPI_NUM_STOP_CPU.data() && crate::debug::fatal::is_active() {
        crate::debug::fatal::halt_current_cpu();
    }
}

#[no_mangle]
unsafe extern "C" fn x86_64_do_irq(trap_frame: &mut TrapFrame, vector: u32) {
    check_fatal_stop(vector);
    let from_user = trap_frame.is_from_user();
    if from_user {
        x86_64::registers::segmentation::GS::swap();
        crate::rcu::user_exit();
    }
    dispatch_irq(trap_frame, vector);
}

#[cfg(feature = "pvm")]
pub(in crate::arch::x86_64) unsafe fn dispatch_pvm_irq(trap_frame: &mut TrapFrame, vector: u32) {
    dispatch_irq(trap_frame, vector);
}

#[inline(always)]
unsafe fn dispatch_irq(trap_frame: &mut TrapFrame, vector: u32) {
    handle_irq(|irq_outermost| {
        let maintenance_due = irq_outermost && {
            use crate::time::deadline::IdleWake;
            let wake = if vector == apic_timer::APIC_TIMER_IRQ_NUM.data() {
                IdleWake::Timer
            } else if vector == super::ipi::IPI_NUM_CLOCKEVENT.data() {
                IdleWake::ClockeventIpi
            } else {
                IdleWake::Other
            };
            crate::time::deadline::exit_idle(wake)
        };

        dispatch_vector(trap_frame, IrqNumber::new(vector), maintenance_due);
        false
    });
}
