use core::intrinsics::likely;

use crate::{
    arch::driver::apic::{CurrentApic, LocalAPIC},
    exception::{irqdesc::irq_desc_manager, softirq::do_softirq, IrqNumber},
    process::{utils::current_pcb_flags, ProcessFlags},
    sched::{SchedMode, __schedule},
};

use super::TrapFrame;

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
    if irq_outermost {
        // The IRQ may arm timers or schedule another task before HLT returns.
        use crate::time::deadline::IdleWake;
        let wake = if vector == crate::arch::driver::apic::apic_timer::APIC_TIMER_IRQ_NUM.data() {
            IdleWake::Timer
        } else if vector == super::ipi::IPI_NUM_CLOCKEVENT.data() {
            IdleWake::ClockeventIpi
        } else {
            IdleWake::Other
        };
        crate::time::deadline::exit_idle(wake);
    }

    // 由于x86上面，虚拟中断号与物理中断号是一一对应的，所以这里直接使用vector作为中断号来查询irqdesc

    let desc = irq_desc_manager().lookup_ref(IrqNumber::new(vector));

    if likely(desc.is_some()) {
        let desc = desc.unwrap();
        let handler = desc.handler();
        if likely(handler.is_some()) {
            handler.unwrap().handle(desc, trap_frame);
        } else {
            CurrentApic.send_eoi();
        }
    } else {
        CurrentApic.send_eoi();
    }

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
