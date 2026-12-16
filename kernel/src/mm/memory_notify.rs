//! Deferred memory-progress notifications, never reclaim or OOM policy.
//!
//! A release can occur under an arbitrary resource lock. Its interrupt-side
//! notification must not upgrade and retire a user task's last PCB reference.
//! Only the permanently pinned bootstrap worker is woken in softirq context;
//! ordinary recovery waiters are broadcast from its resource-lock-free loop.

use alloc::{string::ToString, sync::Arc};
use core::sync::atomic::{fence, AtomicU8, Ordering};
use spin::Once;
use system_error::SystemError;
use unified_init::macros::unified_init;

use crate::{
    exception::softirq::{softirq_vectors, SoftirqNumber, SoftirqVec, StaticAction},
    init::initcall::INITCALL_CORE,
    libs::wait_queue::{Waiter, Waker},
    process::{
        kthread::{KernelThreadClosure, KernelThreadMechanism},
        ProcessControlBlock, ProcessManager,
    },
    sched::completion::Completion,
};

use super::oom_wait::OomWaitQueue;

pub(crate) mod weak_registry;

pub(crate) static RECOVERY_WAITERS: OomWaitQueue = OomWaitQueue::new();

const PROGRESS: u8 = 1;
const BALLOON: u8 = 1 << 1;
const RECLAIM: u8 = 1 << 2;
#[cfg(target_arch = "x86_64")]
const COMPACTION: u8 = 1 << 3;
const HIGH: u8 = 1 << 4;
const FILE_EVENTS: u8 = 1 << 5;

static PENDING: AtomicU8 = AtomicU8::new(0);
static STARTED: Completion = Completion::new();
// Both pins outlive every softirq. Publishing the waker also marks the
// worker ready, so an interrupt can borrow it without a slot lock or clone.
static WORKER: Once<Arc<ProcessControlBlock>> = Once::new();
static WORKER_WAKER: Once<Arc<Waker>> = Once::new();

pub(crate) fn is_ready() -> bool {
    WORKER_WAKER.get().is_some()
}

fn request(reason: u8) {
    // The first worker swap either collects early work or publishes the
    // initialized waker to this RMW before we check readiness. Keep raising
    // locally even when another CPU has already posted the same reason.
    PENDING.fetch_or(reason, Ordering::AcqRel);
    if is_ready() {
        softirq_vectors().raise_softirq(SoftirqNumber::MemoryNotify);
    }
}

/// Call after publishing actual admission/MM progress. No allocation, task
/// lookup, resource locking or direct scheduler callback occurs here.
pub(crate) fn request_oom_progress() {
    if !is_ready() {
        return;
    }
    // Paired with register's full barrier before its caller checks the actual
    // predicate. Like Linux waitqueue_active(), a lockless empty check must
    // not pass a preceding progress store (Release/Acquire alone is not enough).
    fence(Ordering::SeqCst);
    if !RECOVERY_WAITERS.has_registrations()
        && !crate::libs::resource_wait::has_oom_waiters()
        && !crate::filesystem::cgroup2::events::has_memory_watchers()
    {
        return;
    }
    request(PROGRESS);
}

/// Deferred MM/CPU-buffer retirement is work without OOM/event waiters. Keep pending
/// before bootstrap readiness so the first worker round drains early owners.
pub(crate) fn request_deferred_drop() {
    request(PROGRESS);
}

/// Deadline IRQ callbacks only wake the pinned infrastructure worker. User
/// task ownership and the high waiter registry are touched in task context.
pub(crate) fn request_high_deadline() {
    if !is_ready() {
        return;
    }
    request(HIGH);
}

/// The one permanent reclaimer uses a reusable waiter and a tick deadline.
/// Retain an early deadline until bootstrap, just like lazy-MM retirement.
pub(crate) fn request_reclaim_deadline() {
    request(RECLAIM);
}

/// Preserve early work before readiness, as with reclaim deadlines.
#[cfg(target_arch = "x86_64")]
pub(crate) fn request_compaction() {
    request(COMPACTION);
}

/// Balloon timer/IRQ callbacks defer all scheduler work to this task.
pub(crate) fn request_balloon_deadline() {
    request(BALLOON);
}

/// Real file-source changes only. Ordinary page release must not scan inode
/// subscriptions when there is no new file event to deliver.
pub(crate) fn request_file_events() {
    if !is_ready() {
        return;
    }
    fence(Ordering::SeqCst);
    if !crate::filesystem::cgroup2::event_notify::has_watchers()
        && !crate::filesystem::cgroup2::events::has_watchers()
    {
        return;
    }
    request(FILE_EVENTS);
}

#[derive(Debug)]
struct MemoryNotifySoftirq;

impl SoftirqVec for MemoryNotifySoftirq {
    fn run(&self) {
        if PENDING.load(Ordering::Acquire) != 0 {
            if let Some(waker) = WORKER_WAKER.get() {
                waker.wake();
            }
        }
    }
}

#[unified_init(INITCALL_CORE)]
fn init_memory_notifier() -> Result<(), SystemError> {
    // unified-init logs initializer errors and continues; this executor is
    // mandatory bootstrap infrastructure, so failure must be explicitly fatal.
    start_memory_notifier().expect("memory notifier bootstrap failed");
    Ok(())
}

fn start_memory_notifier() -> Result<(), SystemError> {
    static ACTION: StaticAction = StaticAction(&MemoryNotifySoftirq);
    let closure =
        KernelThreadClosure::StaticEmptyClosure((&(notification_loop as fn() -> i32), ()));
    // The existing per-CPU kthread contract also forbids cgroup migration.
    // Otherwise a privileged writer could place this progress executor into
    // the very constrained domain whose waiters it must wake.
    let worker = KernelThreadMechanism::create_on_cpu(
        closure,
        "memory_notify".to_string(),
        crate::smp::core::smp_get_processor_id(),
    )
    .ok_or(SystemError::ENOMEM)?;
    WORKER.call_once(|| worker.clone());
    softirq_vectors().register_static(SoftirqNumber::MemoryNotify, &ACTION)?;
    ProcessManager::wakeup(&worker)?;
    STARTED.wait_for_completion()?;
    assert!(
        is_ready(),
        "memory notifier bootstrap did not publish readiness"
    );
    Ok(())
}

fn notification_loop() -> i32 {
    let (waiter, waker) =
        Waiter::try_new_pair().expect("memory notifier bootstrap waiter allocation failed");
    WORKER_WAKER.call_once(|| waker);
    STARTED.complete();
    loop {
        let pending = PENDING.swap(0, Ordering::AcqRel);
        if pending != 0 {
            if pending & BALLOON != 0 {
                crate::driver::virtio::virtio_balloon::notify_deadline();
            }
            if pending & RECLAIM != 0 {
                crate::mm::page::reclaim_wait::notify_deadline();
            }
            if pending & HIGH != 0 {
                crate::cgroup::memory::high::notify_deadlines();
            }
            #[cfg(target_arch = "x86_64")]
            if pending & COMPACTION != 0 {
                crate::mm::compaction::background::notify();
            }
            RECOVERY_WAITERS.wake_all();
            crate::libs::resource_wait::wake_all();
            crate::filesystem::cgroup2::events::notify();
            if pending & FILE_EVENTS != 0 {
                crate::filesystem::cgroup2::event_notify::notify();
            }
            // Retire mapped owners only after progress/event waiters have had
            // their wakeups. Finite batches cannot starve recovery delivery.
            crate::mm::lazy_mm_drop::drain();
            if crate::mm::cpu_buffer::drain_retired() {
                PENDING.fetch_or(PROGRESS, Ordering::Release);
            }
            #[cfg(any(target_arch = "x86_64", target_arch = "riscv64"))]
            if crate::mm::vmalloc::drain_retired() {
                PENDING.fetch_or(PROGRESS, Ordering::Release);
            }
        }
        // Producers store pending before notifying this permanent waiter.
        // The existing consume/prepare/block/recheck handshake closes both
        // the check-to-sleep race and notifications received while processing.
        if PENDING.load(Ordering::Acquire) == 0 {
            waiter
                .wait_idle()
                .expect("permanent memory notifier wait failed");
        }
    }
}
