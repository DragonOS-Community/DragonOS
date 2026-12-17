use super::*;
use crate::{
    process::{
        kthread::{KernelThreadClosure, KernelThreadMechanism},
        ProcessManager,
    },
    smp::{core::smp_get_processor_id, cpu::smp_cpu_manager},
    time::{clocksource::HZ, timer::clock},
};
use alloc::{boxed::Box, string::ToString, sync::Arc, vec::Vec};

/// Hold the selected waiter off CPU while another owner acquires and
/// releases the lock. Both queued tasks must get separate notifications.
fn wake_order() -> Result<bool, SystemError> {
    use crate::libs::wait_queue::Waiter;

    let mutex = Mutex::new(0usize);
    // A probe without a slow caller must never be consumed by unlock.
    let (_observer, probe) = Waiter::new_pair();
    mutex.wait_queue.register_waker(probe.clone())?;
    drop(mutex.lock());
    mutex.wait_queue.remove_waker(&probe);
    if !probe.wake() {
        return Ok(false);
    }

    let mut owner = mutex.lock();
    *owner = 1;
    if mutex.try_lock().is_ok() || mutex.state.0.load(Ordering::Relaxed) != LOCKED {
        return Ok(false);
    }

    // Model two registered slow calls without depending on CPU placement.
    let (_first, first) = Waiter::new_pair();
    let (_second, second) = Waiter::new_pair();
    mutex.state.0.fetch_add(2 * WAITER, Ordering::Relaxed);
    mutex.wait_queue.register_waker(first.clone())?;
    mutex.wait_queue.register_waker(second.clone())?;
    drop(owner);
    if mutex.wait_queue.len() != 1 || first.wake() {
        return Ok(false);
    }
    let mut barging = mutex.try_lock()?;
    *barging += 1;
    drop(barging);
    if !mutex.wait_queue.is_empty() || second.wake() {
        return Ok(false);
    }
    let balanced = mutex.state.0.fetch_sub(2 * WAITER, Ordering::Relaxed) == 2 * WAITER;

    // Also cover the unlock between a failed fast attempt and the retry.
    let retry = mutex.lock_slow();
    let ok = *retry == 2 && mutex.state.0.load(Ordering::Relaxed) == LOCKED;
    drop(retry);
    Ok(balanced && ok && mutex.state.0.load(Ordering::Relaxed) == 0)
}

fn bounded_poll(mut ready: impl FnMut() -> bool) -> bool {
    let start = clock();
    while clock().wrapping_sub(start) < 5 * HZ {
        if ready() {
            return true;
        }
        core::hint::spin_loop();
    }
    false
}

pub(crate) fn mutex_wake_selftest() -> Result<bool, SystemError> {
    if !wake_order()? {
        return Ok(false);
    }
    let current = smp_get_processor_id();
    let mut others = smp_cpu_manager()
        .present_cpus()
        .iter_cpu()
        .filter(|id| *id != current && smp_cpu_manager().is_online_cpu(*id));
    let Some(first) = others.next() else {
        return Err(SystemError::EOPNOTSUPP_OR_ENOTSUP);
    };

    const ROUNDS: usize = 256;
    let lock = Arc::new(Mutex::new(0usize));
    let done = Arc::new(AtomicU32::new(0));
    let mut workers = Vec::new();
    for cpu in [first, others.next().unwrap_or(first)] {
        let mutex = lock.clone();
        let finished = done.clone();
        let run = KernelThreadClosure::EmptyClosure((
            Box::new(move || {
                for _ in 0..ROUNDS {
                    *mutex.lock() += 1;
                }
                finished.fetch_add(1, Ordering::Release);
                0
            }),
            (),
        ));
        let Some(worker) = KernelThreadMechanism::create_on_cpu(run, "mutex-wake".to_string(), cpu)
        else {
            for worker in workers {
                let _ = KernelThreadMechanism::stop(&worker);
            }
            return Err(SystemError::ENOMEM);
        };
        workers.push(worker);
    }

    let held = lock.try_lock()?;
    for worker in &workers {
        let _ = ProcessManager::wakeup(worker);
    }
    let queued = bounded_poll(|| {
        lock.wait_queue.len() == 2 && workers.iter().all(|w| w.sched_info().state().is_blocked())
    }) && lock.state.0.load(Ordering::Relaxed) == LOCKED + 2 * WAITER;
    drop(held);
    let completed = bounded_poll(|| done.load(Ordering::Acquire) == 2);
    if !completed {
        // Preserve the failure even when a broadcast rescues the workers.
        if !bounded_poll(|| {
            lock.wait_queue.wake_all();
            done.load(Ordering::Acquire) == 2
        }) {
            for worker in workers {
                let _ = KernelThreadMechanism::request_stop(&worker);
            }
            return Ok(false);
        }
    }
    let mut joined = true;
    for worker in workers {
        joined &= matches!(KernelThreadMechanism::stop(&worker), Ok(0));
    }
    Ok(queued
        && completed
        && joined
        && lock.state.0.load(Ordering::Relaxed) == 0
        && lock.wait_queue.is_empty()
        && *lock.try_lock()? == 2 * ROUNDS)
}
