//! Exercise a real static-key patch across an IRQ-on holder and IRQ-off waiter.
//! The holder releases independently of the patcher's progress. Checking the
//! request before unlocking rejects runs where the patch simply arrived late.

use alloc::{boxed::Box, sync::Arc};
use core::{
    arch::x86_64::_rdtsc,
    sync::atomic::{AtomicBool, AtomicUsize, Ordering},
};

use crate::{
    arch::{driver::tsc::TSCManager, text_patch::stop_requested_for_test, CurrentIrqArch},
    exception::InterruptArch,
    libs::spinlock::SpinLock,
    mm::{tlb, VirtAddr},
    process::{
        kthread::{KernelThreadClosure, KernelThreadMechanism},
        ProcessControlBlock, ProcessManager,
    },
    sched::completion::Completion,
    smp::{core::smp_get_processor_id, cpu::smp_cpu_manager, cpu::ProcessorId},
};

// SAFETY: only this boot test's ordinary kernel thread calls the branch site.
unsafe_define_maskable_static_key_false!(LOCK_TEST_KEY);

#[inline(never)]
fn branch_taken() -> bool {
    static_keys::static_branch_unlikely!(LOCK_TEST_KEY)
}

static LOCK: SpinLock<()> = SpinLock::new(());
static HELD: AtomicBool = AtomicBool::new(false);
static CONTENDED: AtomicBool = AtomicBool::new(false);
static ARMED: AtomicBool = AtomicBool::new(false);
static FINISHED: Completion = Completion::new();

fn holder() -> i32 {
    let _held = LOCK.lock();
    assert!(CurrentIrqArch::is_irq_enabled());
    HELD.store(true, Ordering::Release);
    while !CONTENDED.load(Ordering::Acquire) {
        core::hint::spin_loop();
    }

    let cpu = smp_get_processor_id();
    let start = unsafe { _rdtsc() };
    let hold_cycles = TSCManager::tsc_khz() * 75;
    ARMED.store(true, Ordering::Release);
    let mut observed = false;
    while unsafe { _rdtsc() }.wrapping_sub(start) < hold_cycles {
        observed |= stop_requested_for_test(cpu);
        core::hint::spin_loop();
    }
    i32::from(!observed)
}

fn waiter() -> i32 {
    while !HELD.load(Ordering::Acquire) {
        core::hint::spin_loop();
    }
    let _irq = unsafe { CurrentIrqArch::save_and_disable_irq() };
    assert!(LOCK.try_lock().is_err());
    CONTENDED.store(true, Ordering::Release);
    drop(LOCK.lock());
    0
}

// Only armed around this test's disable transaction, before userspace starts.
static SHOOTDOWN_CPU: AtomicUsize = AtomicUsize::new(usize::MAX);

/// Model an IRQ finishing on the last CPU to disable interrupts. Its synchronous
/// flush must reach both the writer and a peer already waiting with IRQs off.
pub(crate) fn before_irq_off_ack(cpu: ProcessorId, peer_irq_off: impl Fn() -> bool) {
    if SHOOTDOWN_CPU.load(Ordering::Acquire) != cpu.data() as usize {
        return;
    }
    assert!(!CurrentIrqArch::is_irq_enabled());
    while !peer_irq_off() {
        tlb::service_pending_inbound_flush();
        core::hint::spin_loop();
    }
    let _hardirq = crate::exception::enter_hardirq();
    tlb::flush_tlb_kernel_range(VirtAddr::new(0), tlb::TLB_FLUSH_ALL, false);
    SHOOTDOWN_CPU.store(usize::MAX, Ordering::Release);
}

fn patcher(shootdown_cpu: ProcessorId) -> i32 {
    assert!(!branch_taken());
    while !ARMED.load(Ordering::Acquire) {
        core::hint::spin_loop();
    }
    super::enable_maskable_key(&LOCK_TEST_KEY).expect("enable contended static key");
    assert!(branch_taken());
    SHOOTDOWN_CPU.store(shootdown_cpu.data() as usize, Ordering::Release);
    super::disable_maskable_key(&LOCK_TEST_KEY).expect("disable contended static key");
    assert!(!branch_taken());
    assert_eq!(SHOOTDOWN_CPU.load(Ordering::Acquire), usize::MAX);
    FINISHED.complete();
    0
}

fn create(
    cpu: ProcessorId,
    name: &str,
    run: impl Fn() -> i32 + Send + Sync + 'static,
) -> Arc<ProcessControlBlock> {
    KernelThreadMechanism::create_on_cpu(
        KernelThreadClosure::EmptyClosure((Box::new(run), ())),
        name.into(),
        cpu,
    )
    .expect("create static-key lock test thread")
}

pub(super) fn run() {
    let present = smp_cpu_manager().present_cpus();
    let mut online = present
        .iter_cpu()
        .filter(|cpu| smp_cpu_manager().is_online_cpu(*cpu));
    let (Some(a), Some(b), Some(c)) = (online.next(), online.next(), online.next()) else {
        log::info!("static-key lock test skipped: requires three online CPUs");
        return;
    };

    // Create all participants before anyone enters the test critical section.
    let workers = [
        create(a, "patch-writer", move || patcher(b)),
        create(b, "patch-holder", holder),
        create(c, "patch-waiter", waiter),
    ];
    for worker in &workers {
        ProcessManager::wakeup(worker).expect("wake static-key lock test thread");
    }
    FINISHED.wait_for_completion().expect("wait for patcher");
    for worker in &workers {
        assert_eq!(KernelThreadMechanism::stop(worker), Ok(0));
    }
    log::info!(
        "static-key IRQ-off test passed: synchronous kernel TLB shootdown completed during disable"
    );
    log::info!("static-key lock test passed: request observed while held, waiter acquired, branch off/on/off");
}
