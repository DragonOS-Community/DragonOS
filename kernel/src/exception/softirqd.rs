//! Per-CPU continuation of work left by the existing bounded softirq executor.
//! Producers keep their atomic-only raise contract. These workers are permanent;
//! CPU hotplug and migration of pending vectors are not implemented here.
use alloc::{format, sync::Arc};
use core::sync::atomic::{AtomicBool, Ordering};
use spin::Once;
use system_error::SystemError;

use crate::{
    arch::CurrentIrqArch,
    exception::{bottom_half, InterruptArch},
    libs::{
        spinlock::SpinLock,
        wait_queue::{Waiter, Waker},
    },
    mm::percpu::PerCpu,
    process::{
        kthread::{KernelThreadClosure, KernelThreadMechanism},
        ProcessControlBlock, ProcessManager,
    },
    sched::{completion::Completion, cond_resched},
    smp::{
        core::smp_get_processor_id,
        cpu::{smp_cpu_manager, ProcessorId},
    },
};

struct Worker {
    owner: Arc<ProcessControlBlock>,
    waker: Arc<Waker>,
}

struct Slot {
    // Identity is visible from the first wake, including a failed startup
    // until the creator has joined the worker.
    starting: SpinLock<Option<Arc<ProcessControlBlock>>>,
    startup: Once<Result<Worker, SystemError>>,
    started: Completion,
    // True only while this bound worker cannot sleep or be scheduled away.
    // Nested IRQ exits may omit a redundant kick during this interval.
    draining: AtomicBool,
}

impl Slot {
    const fn new() -> Self {
        Self {
            starting: SpinLock::new(None),
            startup: Once::new(),
            started: Completion::new(),
            draining: AtomicBool::new(false),
        }
    }

    fn worker(&self) -> Option<&Worker> {
        self.startup.get()?.as_ref().ok()
    }

    fn publish(&self, waker: Arc<Waker>) {
        let mut starting = self.starting.lock_irqsave();
        self.startup.call_once(|| {
            Ok(Worker {
                owner: starting.take().expect("softirqd without a creator"),
                waker,
            })
        });
    }

    fn owns(&self, current: &Arc<ProcessControlBlock>) -> bool {
        if let Some(worker) = self.worker() {
            return Arc::ptr_eq(&worker.owner, current);
        }
        // Publication may have moved the owner while we acquired the lock.
        let starting = self.starting.lock();
        starting
            .as_ref()
            .or_else(|| self.worker().map(|worker| &worker.owner))
            .is_some_and(|owner| Arc::ptr_eq(owner, current))
    }
}

static SLOTS: [Slot; PerCpu::MAX_CPU_NUM as usize] =
    [const { Slot::new() }; PerCpu::MAX_CPU_NUM as usize];
static STARTED: AtomicBool = AtomicBool::new(false);

/// Called once from the initial task, after kthreadd and SMP scheduler startup.
pub(super) fn start() -> Result<(), SystemError> {
    if STARTED.swap(true, Ordering::AcqRel) {
        return Err(SystemError::EBUSY);
    }
    assert!(CurrentIrqArch::is_irq_enabled());
    assert_eq!(ProcessManager::current_pcb().preempt_count(), 0);
    for cpu in smp_cpu_manager().online_cpus().iter_cpu() {
        let index = cpu.data() as usize;
        let slot = &SLOTS[index];
        let closure =
            KernelThreadClosure::StaticUsizeClosure((&(worker as fn(usize) -> i32), index));
        let Some(owner) =
            KernelThreadMechanism::create_on_cpu(closure, format!("softirqd/{}", index), cpu)
        else {
            log::warn!(
                "softirqd/{} creation failed; retaining IRQ/BH service",
                index
            );
            continue;
        };
        *slot.starting.lock_irqsave() = Some(owner.clone());
        // A wake failure is fatal to initialization through the caller's Result;
        // never wait for a startup acknowledgement from an unstarted task.
        ProcessManager::wakeup(&owner)?;
        slot.started.wait_for_completion()?;
        let startup = slot
            .startup
            .get()
            .expect("softirqd acknowledgement without result");
        if let Err(error) = startup {
            // Failed workers publish Err and then return, without a live waker.
            // Join before releasing the owner, and never drop it under the slot.
            KernelThreadMechanism::stop(&owner)?;
            let retired = slot.starting.lock_irqsave().take();
            drop(retired);
            log::warn!(
                "softirqd/{} preparation failed: {:?}; retaining IRQ/BH service",
                index,
                error
            );
        }
    }
    Ok(())
}

fn publish_failure(slot: &Slot, error: SystemError) -> i32 {
    slot.startup.call_once(|| Err(error));
    slot.started.complete_all();
    1
}

fn worker(index: usize) -> i32 {
    let slot = &SLOTS[index];
    let cpu = ProcessorId::new(index as u32);
    if smp_get_processor_id() != cpu
        || !CurrentIrqArch::is_irq_enabled()
        || ProcessManager::current_pcb().preempt_count() != 0
        || bottom_half::is_local_bh_disabled()
        || super::in_softirq()
    {
        return publish_failure(slot, SystemError::EINVAL);
    }
    let (waiter, waker) = match Waiter::try_new_pair() {
        Ok(pair) => pair,
        Err(error) => return publish_failure(slot, error),
    };
    slot.publish(waker);
    slot.started.complete_all();
    // Register before checking pending: early raises need not have a worker yet.
    loop {
        assert_eq!(smp_get_processor_id(), cpu);
        assert!(CurrentIrqArch::is_irq_enabled());
        assert_eq!(ProcessManager::current_pcb().preempt_count(), 0);
        assert!(!bottom_half::is_local_bh_disabled() && !super::in_softirq());
        if super::softirq_vectors()
            .pending_for(cpu)
            .load(Ordering::SeqCst)
            == 0
        {
            waiter.wait(false).expect("permanent softirqd wait failed");
            continue;
        }
        let irq = unsafe { CurrentIrqArch::save_and_disable_irq() };
        slot.draining.store(true, Ordering::Release);
        // SAFETY: the permanent worker is bound to cpu and holds the IRQ guard.
        unsafe { super::do_softirq(cpu, &mut None) };
        // Must precede restoring IRQs, cond_resched, and any wait preparation.
        // A current-but-already-Blocked worker still needs a real Waker kick.
        slot.draining.store(false, Ordering::Release);
        drop(irq);
        cond_resched();
    }
}

/// Only the safe residual exit calls this, with IRQs disabled and no handler,
/// table, timer-owner or scheduler lock retained. Never call from raise_softirq.
pub(super) fn kick_local(cpu: ProcessorId) {
    let slot = &SLOTS[cpu.data() as usize];
    if slot.draining.load(Ordering::Acquire) {
        return;
    }
    // Before publication the worker will check pending itself. Once
    // published the slot permanently owns both the task and its waker.
    if let Some(worker) = slot.worker() {
        worker.waker.wake();
    }
}

/// Compare the running task with its local daemon while IRQs are disabled.
pub(super) fn is_local_worker(cpu: ProcessorId, current: &Arc<ProcessControlBlock>) -> bool {
    SLOTS[cpu.data() as usize].owns(current)
}

#[cfg(test)]
#[test]
fn worker_identity_during_startup() {
    let owner = ProcessManager::current_pcb();
    let waker = Waker::try_new_for(&owner).unwrap();
    let _irq = unsafe { CurrentIrqArch::save_and_disable_irq() };
    let slot = Slot::new();
    assert!(!slot.owns(&owner));
    *slot.starting.lock_irqsave() = Some(owner.clone());
    assert!(slot.owns(&owner));
    slot.publish(waker.clone());
    assert!(slot.starting.lock_irqsave().is_none());
    assert!(slot.owns(&owner));
    assert!(Arc::ptr_eq(&slot.worker().unwrap().waker, &waker));

    let failed = Slot::new();
    *failed.starting.lock_irqsave() = Some(owner.clone());
    publish_failure(&failed, SystemError::EINVAL);
    assert!(failed.worker().is_none());
    assert!(failed.owns(&owner));
    let retired = failed.starting.lock_irqsave().take();
    drop(retired);
    assert!(!failed.owns(&owner));
}
