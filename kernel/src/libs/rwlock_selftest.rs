use alloc::{boxed::Box, format, string::String, sync::Arc, vec::Vec};
use core::sync::atomic::{AtomicBool, AtomicU32, AtomicUsize, Ordering};

use crate::{
    arch::CurrentIrqArch,
    exception::{enter_hardirq, in_hardirq, in_interrupt, InterruptArch},
    process::{
        kthread::{KernelThreadClosure, KernelThreadMechanism},
        ProcessManager,
    },
    sched::{completion::Completion, schedule, SchedMode},
};

use super::*;

// Keep optional IRQ state and the lock reference within two words.
const _: () = {
    use crate::libs::spinlock::SpinLockGuard;
    use core::mem::size_of;

    const LIMIT: usize = 2 * size_of::<usize>();
    assert!(size_of::<SpinLockGuard<'_, ()>>() <= LIMIT);
    assert!(size_of::<RwLockReadGuard<'_, ()>>() <= LIMIT);
    assert!(size_of::<RwLockWriteGuard<'_, ()>>() <= LIMIT);
    assert!(size_of::<RwLockUpgradableGuard<'_, ()>>() <= LIMIT);
};

struct Report {
    text: String,
    passed: usize,
    failed: usize,
}

impl Report {
    fn new() -> Self {
        Self {
            text: String::new(),
            passed: 0,
            failed: 0,
        }
    }

    fn case(&mut self, name: &str, ok: bool) {
        if ok {
            self.passed += 1;
            self.text.push_str(&format!("rwlock.{name}=ok\n"));
        } else {
            self.failed += 1;
            self.text.push_str(&format!("rwlock.{name}=fail\n"));
        }
    }
}

/// Acquire a writer that has already registered its ticket.
///
/// This mirrors the preemption ownership contract of the public try-lock
/// helpers: a successful guard owns the disable and restores it on drop,
/// while a failed attempt must restore preemption before returning.
fn try_write_registered<T>(lock: &RwLock<T>) -> Option<RwLockWriteGuard<'_, T>> {
    ProcessManager::preempt_disable();
    let writer = lock.inner_try_write_registered();
    if writer.is_none() {
        ProcessManager::preempt_enable();
    }
    writer
}

fn concurrent_reader_flood_writer_progress() -> bool {
    const READER_THREADS: usize = 2;
    const READS_PER_THREAD: usize = 16_384;

    let lock = Arc::new(RwLock::new(0usize));
    let ready = Arc::new(Completion::new());
    let registered = Arc::new(Completion::new());
    let observed = Arc::new(Completion::new());
    let cancelled = Arc::new(AtomicBool::new(false));
    let pending_rejections = Arc::new(AtomicUsize::new(0));
    let writer_acquired = Arc::new(AtomicBool::new(false));
    let invalid_read = Arc::new(AtomicBool::new(false));
    let read_count = Arc::new(AtomicUsize::new(0));
    let mut readers = Vec::new();

    for _ in 0..READER_THREADS {
        let lock = lock.clone();
        let ready = ready.clone();
        let reader_registered = registered.clone();
        let observed = observed.clone();
        let reader_cancelled = cancelled.clone();
        let pending_rejections = pending_rejections.clone();
        let writer_acquired = writer_acquired.clone();
        let invalid_read = invalid_read.clone();
        let read_count = read_count.clone();
        let closure = KernelThreadClosure::EmptyClosure((
            Box::new(move || {
                // Establish a real reader before announcing readiness. No
                // guard may survive a completion wait or scheduler call.
                let initial = *lock.read();
                if initial != 0 {
                    invalid_read.store(true, Ordering::Release);
                }
                read_count.fetch_add(1, Ordering::Relaxed);
                ready.complete();
                let registration_ok = reader_registered.wait_for_completion().is_ok();
                if reader_cancelled.load(Ordering::Acquire) {
                    return 1;
                }
                let rejected = lock.try_read().is_none();
                if registration_ok && rejected {
                    pending_rejections.fetch_add(1, Ordering::Relaxed);
                } else {
                    invalid_read.store(true, Ordering::Release);
                }
                observed.complete();

                // Keep failed admission observable and yield explicitly while
                // the registered writer is waiting for the reader observations.
                // No read guard may be carried across that scheduler call.
                for iteration in 0..READS_PER_THREAD {
                    if let Some(guard) = lock.try_read() {
                        if *guard > 1 {
                            invalid_read.store(true, Ordering::Release);
                        }
                        read_count.fetch_add(1, Ordering::Relaxed);
                    }
                    if writer_acquired.load(Ordering::Acquire) {
                        break;
                    }
                    if iteration % 64 == 63 {
                        schedule(SchedMode::SM_NONE);
                    }
                }
                i32::from(!registration_ok)
            }),
            (),
        ));
        let Some(reader) =
            KernelThreadMechanism::create_and_run(closure, "rwlock-reader-flood-selftest".into())
        else {
            cancelled.store(true, Ordering::Release);
            registered.complete_all();
            for reader in &readers {
                let _ = KernelThreadMechanism::stop(reader);
            }
            return false;
        };
        readers.push(reader);
    }

    let writer_lock = lock.clone();
    let writer_ready = ready.clone();
    let writer_registered = registered.clone();
    let writer_observed = observed.clone();
    let writer_cancelled = cancelled.clone();
    let writer_done = writer_acquired.clone();
    let writer_closure = KernelThreadClosure::EmptyClosure((
        Box::new(move || {
            let mut stages_ok = true;
            for _ in 0..READER_THREADS {
                stages_ok &= writer_ready.wait_for_completion().is_ok();
            }
            if !stages_ok || writer_cancelled.load(Ordering::Acquire) {
                writer_cancelled.store(true, Ordering::Release);
                writer_registered.complete_all();
                return 1;
            }
            let Ok(ticket) = writer_lock.register_waiting_writer() else {
                writer_cancelled.store(true, Ordering::Release);
                writer_registered.complete_all();
                return 1;
            };
            writer_registered.complete_all();
            for _ in 0..READER_THREADS {
                stages_ok &= writer_observed.wait_for_completion().is_ok();
            }
            // Once registered, every exit must consume and finish this turn.
            // Failed try-locks restore preemption before yielding.
            loop {
                if writer_lock.writer_turn(ticket) {
                    if let Some(mut guard) = try_write_registered(&writer_lock) {
                        writer_lock.finish_writer_turn(ticket);
                        *guard = 1;
                        writer_done.store(true, Ordering::Release);
                        break;
                    }
                }
                schedule(SchedMode::SM_NONE);
            }
            i32::from(!stages_ok)
        }),
        (),
    ));
    let Some(writer) = KernelThreadMechanism::create_and_run(
        writer_closure,
        "rwlock-writer-progress-selftest".into(),
    ) else {
        cancelled.store(true, Ordering::Release);
        registered.complete_all();
        for reader in &readers {
            let _ = KernelThreadMechanism::stop(reader);
        }
        return false;
    };

    // stop() may prevent a not-yet-started closure from running. Wait until
    // the writer has started and published registration (or cancellation).
    let registration_published = registered.wait_for_completion().is_ok();
    if !registration_published {
        cancelled.store(true, Ordering::Release);
        ready.complete_all();
        registered.complete_all();
        observed.complete_all();
    }
    let writer_stopped = matches!(KernelThreadMechanism::stop(&writer), Ok(0));
    let mut readers_stopped = true;
    for reader in &readers {
        readers_stopped &= matches!(KernelThreadMechanism::stop(reader), Ok(0));
    }
    let final_value = *lock.read();

    registration_published
        && !cancelled.load(Ordering::Acquire)
        && writer_stopped
        && readers_stopped
        && pending_rejections.load(Ordering::Acquire) == READER_THREADS
        && writer_acquired.load(Ordering::Acquire)
        && read_count.load(Ordering::Acquire) >= READER_THREADS
        && !invalid_read.load(Ordering::Acquire)
        && lock.lock.load(Ordering::Acquire) == 0
        && lock.writer_tickets.next.load(Ordering::Acquire)
            == lock.writer_tickets.serving.load(Ordering::Acquire)
        && final_value == 1
}

pub(crate) fn run_rwlock_selftests() -> (usize, usize, String) {
    let mut report = Report::new();

    let task = ProcessManager::current_pcb();
    let initial = task.preempt_count();
    let irq_enabled = CurrentIrqArch::is_irq_enabled();
    let spin = crate::libs::spinlock::SpinLock::new(());
    let rw = RwLock::new(());
    // Explicit pins and lock admission must update the same task counter.
    let mixed = {
        let pin = crate::process::preempt::PreemptGuard::new();
        let pinned = task.preempt_count() == initial + 1;
        let guard = spin.lock();
        let nested = task.preempt_count() == initial + 2;
        drop(pin);
        let locked = task.preempt_count() == initial + 1;
        drop(guard);
        pinned && nested && locked && task.preempt_count() == initial
    };
    report.case("mixed_preempt_balance", mixed);
    let ordinary = {
        let _outer = spin.lock();
        let ok = spin.try_lock().is_err() && task.preempt_count() == initial + 1;
        let reader = rw.read();
        let reading = rw.try_write().is_none() && task.preempt_count() == initial + 2;
        drop(reader);
        let writer = rw.write();
        let writing = rw.try_read().is_none()
            && rw.try_upgradeable_read().is_none()
            && task.preempt_count() == initial + 2;
        drop(writer);
        let upgradeable = rw.upgradeable_read();
        let nested = spin.try_lock_irqsave().is_err()
            && task.preempt_count() == initial + 2
            && CurrentIrqArch::is_irq_enabled() == irq_enabled;
        drop(upgradeable);
        ok && reading && writing && nested && task.preempt_count() == initial + 1
    };
    report.case(
        "lock_preempt_balance",
        ordinary
            && task.preempt_count() == initial
            && CurrentIrqArch::is_irq_enabled() == irq_enabled,
    );

    let balanced = {
        let _outer = spin.lock_irqsave();
        let ok = spin.try_lock_irqsave().is_err() && task.preempt_count() == initial + 1;
        let reader = rw.read_irqsave();
        let nested = rw.try_write_irqsave().is_none()
            && task.preempt_count() == initial + 2
            && !CurrentIrqArch::is_irq_enabled();
        drop(reader);
        let writer = rw.write_irqsave();
        let writing = rw.try_read_irqsave().is_none()
            && rw.try_upgradeable_read_irqsave().is_none()
            && !CurrentIrqArch::is_irq_enabled()
            && task.preempt_count() == initial + 2;
        drop(writer);
        let upgradeable = rw.upgradeable_read_irqsave();
        let upgrading = task.preempt_count() == initial + 2;
        drop(upgradeable);
        ok && nested && writing && upgrading && task.preempt_count() == initial + 1
    };
    report.case(
        "irq_lock_preempt_balance",
        balanced
            && task.preempt_count() == initial
            && CurrentIrqArch::is_irq_enabled() == irq_enabled,
    );

    let value = RwLock::new(1usize);
    let mut writer = value.upgradeable_read_irqsave().upgrade();
    *writer += 1;
    let reader = writer.downgrade_to_upgradeable().downgrade();
    let transferred =
        *reader == 2 && !CurrentIrqArch::is_irq_enabled() && task.preempt_count() == initial + 1;
    drop(reader);
    report.case(
        "irq_guard_transfer",
        transferred
            && CurrentIrqArch::is_irq_enabled() == irq_enabled
            && task.preempt_count() == initial,
    );

    let fifo = WriterTickets::new();
    let first = fifo.issue();
    let second = fifo.issue();
    let first_turn = fifo.is_turn(first) && !fifo.is_turn(second);
    fifo.finish(first);
    let second_turn = fifo.is_turn(second);
    fifo.finish(second);
    report.case(
        "ticket_fifo",
        first == 0 && second == 1 && first_turn && second_turn,
    );

    let wrapping = WriterTickets {
        next: AtomicU32::new(u32::MAX),
        serving: AtomicU32::new(u32::MAX),
    };
    let last = wrapping.issue();
    let wrap_pending = wrapping.is_turn(last);
    wrapping.finish(last);
    let zero = wrapping.issue();
    let zero_turn = wrapping.is_turn(zero);
    wrapping.finish(zero);
    report.case(
        "ticket_wrap",
        last == u32::MAX
            && zero == 0
            && wrap_pending
            && zero_turn
            && wrapping.next.load(Ordering::SeqCst) == 1
            && wrapping.serving.load(Ordering::SeqCst) == 1,
    );

    let overflow = RwLock::new(());
    let full = PENDING_WRITER_MASK | READER;
    overflow
        .lock
        .store(full - PENDING_WRITER_ONE, Ordering::Relaxed);
    let last = overflow.register_waiting_writer();
    let pending_overflow_rejected = last == Ok(0)
        && overflow.lock.load(Ordering::Relaxed) == full
        && overflow.register_waiting_writer() == Err(SystemError::EOVERFLOW)
        && overflow.lock.load(Ordering::Relaxed) == full
        && overflow.writer_tickets.next.load(Ordering::Relaxed) == 1
        && overflow.writer_turn(0);
    overflow.lock.store(0, Ordering::Relaxed);
    if let Ok(ticket) = last {
        overflow.finish_writer_turn(ticket);
    }
    report.case("pending_overflow", pending_overflow_rejected);

    let reader_limit = RwLock::new(());
    let full_reader_state = MAX_READERS * READER;
    reader_limit
        .lock
        .store(full_reader_state, Ordering::Relaxed);
    let upgrader_at_limit_rejected = reader_limit.try_upgradeable_read().is_none()
        && reader_limit.lock.load(Ordering::Relaxed) == full_reader_state;
    reader_limit.lock.store(0, Ordering::Relaxed);
    report.case("upgrader_reader_limit", upgrader_at_limit_rejected);

    let bh_balance = {
        use crate::exception::bottom_half::is_local_bh_disabled;

        let _irq = unsafe { CurrentIrqArch::save_and_disable_irq() };
        let task = ProcessManager::current_pcb();
        let initial = task.preempt_count();
        let outer = local_bh_disable();
        let lock = RwLock::new(());
        let inner = lock.read_bh();
        let nested = is_local_bh_disabled() && task.preempt_count() == initial + 3;
        drop(inner);
        let pinned = is_local_bh_disabled() && task.preempt_count() == initial + 1;
        drop(outer);
        nested
            && pinned
            && !is_local_bh_disabled()
            && !CurrentIrqArch::is_irq_enabled()
            && task.preempt_count() == initial
    };
    report.case("bh_preempt_balance", bh_balance);

    let outside_interrupt = !in_hardirq() && !in_interrupt();
    ProcessManager::preempt_disable();
    let hardirq_outer = enter_hardirq();
    let first_depth = in_hardirq() && in_interrupt();
    let hardirq_inner = enter_hardirq();
    let nested_depth = in_hardirq();
    drop(hardirq_inner);
    let outer_restored = in_hardirq();
    drop(hardirq_outer);
    ProcessManager::preempt_enable();
    report.case(
        "hardirq_context_depth",
        outside_interrupt && first_depth && nested_depth && outer_restored && !in_hardirq(),
    );

    let lock = RwLock::new(7u32);
    let first_writer = lock.write();
    let ticket = lock.register_waiting_writer().unwrap();
    drop(first_writer);
    report.case(
        "uncontended_writers_skip_tickets",
        rw.writer_tickets.next.load(Ordering::Relaxed) == 0
            && ticket == 0
            && lock.writer_turn(ticket)
            && lock.lock.load(Ordering::Relaxed) == PENDING_WRITER_ONE,
    );
    let preempt_before = ProcessManager::current_pcb().preempt_count();
    let irq_before = CurrentIrqArch::is_irq_enabled();
    // A writer queued after the reader sampled an empty lock. The failed
    // CAS must recheck admission against the newly published pending count.
    let stale_reader_blocked = !admit_reader_slow(&lock.lock, 0, false)
        && lock.lock.load(Ordering::Relaxed) == PENDING_WRITER_ONE;
    let reader_blocked = lock.try_read().is_none();
    let upgradeable_blocked = lock.try_upgradeable_read().is_none();
    let writer_barge_blocked = lock.try_write().is_none();
    let irq_reader_blocked = lock.try_read_irqsave().is_none();
    let state_restored = ProcessManager::current_pcb().preempt_count() == preempt_before
        && CurrentIrqArch::is_irq_enabled() == irq_before;

    let no_pending_writer = RwLock::new(());
    let failed_registered_writer = try_write_registered(&no_pending_writer);
    let registered_failure_restored = failed_registered_writer.is_none()
        && ProcessManager::current_pcb().preempt_count() == preempt_before;
    drop(failed_registered_writer);
    report.case(
        "registered_writer_failure_restores_preempt",
        registered_failure_restored,
    );

    // Merely disabling preemption must not masquerade as interrupt context.
    ProcessManager::preempt_disable();
    let nested_preempt = ProcessManager::current_pcb().preempt_count();
    let nested_reader = lock.try_read();
    let nested_reader_blocked = nested_reader.is_none();
    drop(nested_reader);
    let nested_state_restored = ProcessManager::current_pcb().preempt_count() == nested_preempt;
    ProcessManager::preempt_enable();

    // A real interrupt reader bypasses pending writers to avoid deadlocking
    // against an interrupted outer reader.
    ProcessManager::preempt_disable();
    let hardirq = enter_hardirq();
    let interrupt_reader = lock.try_read();
    let interrupt_reader_ok = interrupt_reader.as_ref().is_some_and(|guard| **guard == 7);
    drop(interrupt_reader);
    let irq_reader_ok = lock
        .try_read_irqsave()
        .is_some_and(|reader| !CurrentIrqArch::is_irq_enabled() && *reader == 7);
    let limits = RwLock::new(());
    let irq_rejects_owners = [WRITER, UPGRADED, READER_MASK].into_iter().all(|blocked| {
        let state = blocked | PENDING_WRITER_ONE;
        limits.lock.store(state, Ordering::Relaxed);
        limits.try_read_irqsave().is_none() && limits.lock.load(Ordering::Relaxed) == state
    });
    limits.lock.store(0, Ordering::Relaxed);
    drop(hardirq);
    ProcessManager::preempt_enable();

    let writer = try_write_registered(&lock);
    let writer_acquired = writer.is_some();
    lock.finish_writer_turn(ticket);
    drop(writer);
    report.case(
        "pending_blocks_new_owners",
        stale_reader_blocked
            && reader_blocked
            && upgradeable_blocked
            && writer_barge_blocked
            && irq_reader_blocked
            && state_restored
            && nested_reader_blocked
            && nested_state_restored
            && interrupt_reader_ok
            && irq_reader_ok
            && irq_rejects_owners
            && CurrentIrqArch::is_irq_enabled() == irq_before
            && writer_acquired
            && ProcessManager::current_pcb().preempt_count() == preempt_before
            && !lock.has_waiting_writer(),
    );

    let transitions = RwLock::new(1u32);
    let read_ok = transitions.try_read().is_some_and(|guard| *guard == 1);
    let (upgrade_ok, downgrade_ok, pending_preserved) = match transitions.try_upgradeable_read() {
        Some(upgradeable) => {
            let queued = transitions.register_waiting_writer().unwrap();
            match upgradeable.try_upgrade() {
                Ok(mut writer) => {
                    *writer = 2;
                    let reader = writer.downgrade();
                    let preserved = transitions.has_waiting_writer();
                    let ok = *reader == 2 && transitions.writer_count() == 0;
                    drop(reader);
                    let queued_writer = try_write_registered(&transitions);
                    let acquired = queued_writer.is_some();
                    transitions.finish_writer_turn(queued);
                    drop(queued_writer);
                    (true, ok, preserved && acquired)
                }
                Err(upgradeable) => {
                    drop(upgradeable);
                    (false, false, false)
                }
            }
        }
        None => (false, false, false),
    };
    let downgrade_upgradeable_ok = match transitions.try_write() {
        Some(writer) => {
            let upgradeable = writer.downgrade_to_upgradeable();
            let ok = *upgradeable == 2;
            drop(upgradeable);
            ok
        }
        None => false,
    };
    let downgrade_with_pending = RwLock::new(());
    let downgrade_pending_ok = match downgrade_with_pending.try_write() {
        Some(writer) => {
            let queued = downgrade_with_pending.register_waiting_writer().unwrap();
            let upgradeable = writer.downgrade_to_upgradeable();
            let preserved = downgrade_with_pending.has_waiting_writer();
            drop(upgradeable);
            let queued_writer = try_write_registered(&downgrade_with_pending);
            let acquired = queued_writer.is_some();
            downgrade_with_pending.finish_writer_turn(queued);
            drop(queued_writer);
            preserved && acquired && !downgrade_with_pending.has_waiting_writer()
        }
        None => false,
    };
    report.case(
        "guard_transitions",
        read_ok
            && upgrade_ok
            && downgrade_ok
            && pending_preserved
            && downgrade_upgradeable_ok
            && downgrade_pending_ok
            && transitions.reader_count() == 0
            && transitions.writer_count() == 0,
    );

    report.case(
        "concurrent_reader_flood_writer_progress",
        concurrent_reader_flood_writer_progress(),
    );

    (report.passed, report.failed, report.text)
}
