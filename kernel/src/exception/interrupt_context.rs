use alloc::sync::Arc;
use core::{
    marker::PhantomData,
    sync::atomic::{AtomicU32, AtomicU64, Ordering},
};

use crate::{
    mm::percpu::PerCpu,
    process::{ProcessControlBlock, ProcessFlags, ProcessManager},
    rcu::{irq_enter_hardirq, irq_exit, RcuIrqDisposition},
    sched::{SchedMode, __schedule_with_current},
    smp::{core::smp_get_processor_id, cpu::ProcessorId},
};

/// Keep independently updated CPU counters on separate cache lines. Hardirq
/// entry/exit is a hot path, so sharing one line would bounce it between CPUs.
#[repr(align(64))]
struct IrqState {
    depth: AtomicU32,
    interrupts: AtomicU64,
    softirqs: [AtomicU64; super::softirq::NR_SOFTIRQS],
}

static IRQ_STATE: [IrqState; PerCpu::MAX_CPU_NUM as usize] = [const {
    IrqState {
        depth: AtomicU32::new(0),
        interrupts: AtomicU64::new(0),
        softirqs: [const { AtomicU64::new(0) }; super::softirq::NR_SOFTIRQS],
    }
}; PerCpu::MAX_CPU_NUM as usize];

pub(crate) fn irq_counts(cpu: ProcessorId) -> (u64, [u64; super::softirq::NR_SOFTIRQS]) {
    let state = &IRQ_STATE[cpu.data() as usize];
    (
        state.interrupts.load(Ordering::Relaxed),
        state
            .softirqs
            .each_ref()
            .map(|count| count.load(Ordering::Relaxed)),
    )
}

// Each counter has one writer. Hard IRQs enter with interrupts masked,
// and the per-CPU softirq executor cannot be reentered by a nested IRQ.
#[inline]
fn increment(counter: &AtomicU64) {
    counter.store(
        counter.load(Ordering::Relaxed).wrapping_add(1),
        Ordering::Relaxed,
    );
}

#[inline]
pub(super) fn count_softirq(cpu: ProcessorId, vector: usize) {
    increment(&IRQ_STATE[cpu.data() as usize].softirqs[vector]);
}

/// Marks the current CPU as executing a hard interrupt handler.
///
/// This accounting is deliberately lock-free: interrupt-context predicates
/// must remain usable from lock slow paths and from nested IRQ handlers.
#[must_use]
pub struct HardirqContextGuard {
    cpu_id: ProcessorId,
    _not_send: PhantomData<*mut ()>,
}

#[inline]
fn depth(cpu_id: ProcessorId) -> &'static AtomicU32 {
    &IRQ_STATE[cpu_id.data() as usize].depth
}

/// Stay on this CPU until the guard is dropped. Only the local CPU writes
/// its slot. An interrupt between a load and store must finish and restore
/// the previous depth before the interrupted operation can resume.
#[inline]
pub(crate) fn enter_hardirq() -> HardirqContextGuard {
    let cpu_id = smp_get_processor_id();
    let slot = depth(cpu_id);
    let previous = slot.load(Ordering::Relaxed);
    assert_ne!(previous, u32::MAX, "hardirq nesting depth overflow");
    slot.store(previous + 1, Ordering::Relaxed);
    HardirqContextGuard {
        cpu_id,
        _not_send: PhantomData,
    }
}

#[inline]
pub fn in_hardirq() -> bool {
    depth(smp_get_processor_id()).load(Ordering::Relaxed) != 0
}

#[inline]
pub fn in_interrupt() -> bool {
    in_hardirq() || super::softirq::in_softirq()
}

impl HardirqContextGuard {
    #[inline]
    pub(crate) fn cpu(&self) -> ProcessorId {
        self.cpu_id
    }
}

impl Drop for HardirqContextGuard {
    fn drop(&mut self) {
        assert_eq!(smp_get_processor_id(), self.cpu_id);
        let slot = depth(self.cpu_id);
        let previous = slot.load(Ordering::Relaxed);
        assert_ne!(previous, 0, "unbalanced hardirq context exit");
        slot.store(previous - 1, Ordering::Relaxed);
    }
}

pub(crate) enum IrqReturn {
    /// The architecture has already left user RCU context and will run
    /// exit_to_user_mode_prepare before restoring user registers.
    User,
    Preempt {
        forced: bool,
    },
}

/// One stack-local context per interrupt. Nested handlers never share a
/// slot. A tick, pending softirqs and preemption can use the same task
/// because no switch is possible before the hardirq guard is released.
pub(crate) struct IrqContext {
    cpu: ProcessorId,
    outermost: bool,
    task: Option<Arc<ProcessControlBlock>>,
}

impl IrqContext {
    pub(crate) fn cpu(&self) -> ProcessorId {
        self.cpu
    }

    #[cfg(target_arch = "x86_64")]
    pub(crate) fn outermost(&self) -> bool {
        self.outermost
    }

    pub(crate) fn current(&mut self) -> &Arc<ProcessControlBlock> {
        self.task.get_or_insert_with(ProcessManager::current_pcb)
    }
}

/// Run a hardware interrupt with local IRQs disabled.
#[inline]
pub(crate) fn handle_irq(dispatch: impl FnOnce(&mut IrqContext) -> IrqReturn) {
    let hardirq = enter_hardirq();
    increment(&IRQ_STATE[hardirq.cpu().data() as usize].interrupts);
    let token = irq_enter_hardirq(&hardirq);
    let mut context = IrqContext {
        cpu: hardirq.cpu(),
        outermost: token.is_outermost(),
        task: None,
    };
    let target = dispatch(&mut context);
    // User return checks NEED_SCHEDULE before signals and other work.
    // Only the outermost interrupt may drain softirqs or preempt here.
    let interrupted = if context.outermost {
        // SAFETY: dispatch returns IRQ-off on the interrupted CPU.
        unsafe { super::softirq::do_softirq(context.cpu, &mut context.task) };
        match target {
            IrqReturn::Preempt { forced } if ProcessManager::initialized() => {
                let task = context
                    .task
                    .take()
                    .unwrap_or_else(ProcessManager::current_pcb);
                (forced || task.flags().contains(ProcessFlags::NEED_SCHEDULE)).then_some(task)
            }
            _ => None,
        }
    } else {
        None
    };
    drop(context);
    let disposition = if interrupted.is_some() {
        RcuIrqDisposition::ToKernel
    } else {
        RcuIrqDisposition::ResumeInterrupted
    };
    // RCU can still wake waiters while reporting a quiescent state.
    irq_exit(token, disposition);
    drop(hardirq);
    if let Some(current) = interrupted {
        __schedule_with_current(SchedMode::SM_PREEMPT, current);
    }
}
