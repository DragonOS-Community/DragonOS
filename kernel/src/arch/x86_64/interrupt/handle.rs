use crate::{
    arch::driver::apic::{apic_timer, CurrentApic, LocalAPIC},
    exception::{
        irqdesc::{irq_desc_manager, IrqFlowHandler},
        softirq::do_softirq,
        IrqNumber,
    },
    process::{utils::current_pcb_flags, ProcessFlags},
    sched::{SchedMode, __schedule},
};

use super::{
    ipi::{X86_64IpiIrqFlowHandler, LOCAL_IPI_IRQS},
    TrapFrame,
};
use core::any::TypeId;

#[atomic_enum]
pub(crate) enum SystemFlow {
    Generic,
    Timer,
    Ipi,
}

impl SystemFlow {
    pub(crate) fn classify(handler: &dyn IrqFlowHandler) -> Self {
        if apic_timer::is_timer_handler(handler) {
            Self::Timer
        } else if handler.type_id() == TypeId::of::<X86_64IpiIrqFlowHandler>() {
            Self::Ipi
        } else {
            Self::Generic
        }
    }
}

#[inline]
fn dispatch_vector(frame: &mut TrapFrame, irq: IrqNumber, maintenance_due: bool) {
    let desc = irq_desc_manager().lookup_ref(irq);
    if let Some(desc) = desc {
        if irq == apic_timer::APIC_TIMER_IRQ_NUM {
            if matches!(desc.system_flow(), SystemFlow::Timer) {
                return apic_timer::dispatch_timer(frame, maintenance_due);
            }
        } else if LOCAL_IPI_IRQS.contains(&irq) && matches!(desc.system_flow(), SystemFlow::Ipi) {
            return super::ipi::dispatch_ipi(irq);
        }
    }

    if maintenance_due {
        crate::time::tick_common::run_global_maintenance();
    }
    if let Some((desc, handler)) = desc.and_then(|d| d.handler().map(|h| (d, h))) {
        handler.handle(desc, frame);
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
    let hardirq_guard = crate::exception::enter_hardirq();
    let rcu_irq = crate::rcu::irq_enter();
    let irq_outermost = rcu_irq.is_outermost();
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

    if irq_outermost {
        do_softirq();
    }

    // 检测当前进程是否可被调度
    let should_schedule = current_pcb_flags().contains(ProcessFlags::NEED_SCHEDULE);
    let disposition = if should_schedule && irq_outermost {
        crate::rcu::RcuIrqDisposition::ToKernel
    } else {
        crate::rcu::RcuIrqDisposition::ResumeInterrupted
    };
    crate::rcu::irq_exit(rcu_irq, disposition);
    drop(hardirq_guard);

    if should_schedule && irq_outermost {
        __schedule(SchedMode::SM_PREEMPT);
    }
}
