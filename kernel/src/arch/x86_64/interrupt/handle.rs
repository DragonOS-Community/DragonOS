use crate::{
    arch::driver::apic::{CurrentApic, LocalAPIC},
    exception::{
        interrupt_context::{handle_irq, IrqContext, IrqReturn},
        irqdesc::{irq_desc_manager, IrqFlow},
        IrqNumber,
    },
};

use super::TrapFrame;

#[inline]
fn dispatch_vector(frame: &mut TrapFrame, irq: IrqNumber, context: &mut IrqContext) {
    let desc = irq_desc_manager().lookup_ref(irq);
    let route = desc.map(|desc| (desc, desc.flow()));
    if context.outermost() && !matches!(route, Some((_, IrqFlow::LocalTimer))) {
        // Only a live clockevent IPI route will program the device itself.
        let clockevent_ipi =
            irq == super::ipi::IPI_NUM_CLOCKEVENT && matches!(route, Some((_, IrqFlow::Ipi)));
        crate::time::deadline::exit_idle(clockevent_ipi);
    }
    if let Some((desc, flow)) = route {
        flow.handle(desc, irq, frame, context);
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
    dispatch_irq(trap_frame, vector, from_user);
}

#[inline(always)]
pub(in crate::arch::x86_64) unsafe fn dispatch_irq(
    trap_frame: &mut TrapFrame,
    vector: u32,
    from_user: bool,
) {
    handle_irq(|context| {
        dispatch_vector(trap_frame, IrqNumber::new(vector), context);
        if from_user && trap_frame.is_from_user() {
            IrqReturn::User
        } else {
            IrqReturn::Preempt { forced: false }
        }
    });
}
