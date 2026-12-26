use alloc::{string::ToString, sync::Arc};

use system_error::SystemError;
use unified_init::macros::unified_init;

use crate::{
    filesystem::page_cache,
    init::initcall::INITCALL_CORE,
    mm::page::reclaim_wait::{self, ReclaimWait},
    mm::{memory_availability, page_cache_stats},
    process::{kthread::KernelThreadClosure, kthread::KernelThreadMechanism, ProcessControlBlock},
    process::{ProcessFlags, ProcessManager},
    time::Instant,
};

use super::mount::list_unique_mounted_superblocks;
use core::sync::atomic::{AtomicBool, AtomicU64, Ordering};

static mut VFS_WRITEBACK_THREAD: Option<Arc<ProcessControlBlock>> = None;

#[unified_init(INITCALL_CORE)]
fn vfs_writeback_thread_init() -> Result<(), SystemError> {
    let closure =
        KernelThreadClosure::StaticEmptyClosure((&(vfs_writeback_thread as fn() -> i32), ()));
    let pcb = KernelThreadMechanism::create_and_run(closure, "vfs_writeback".to_string())
        .ok_or("")
        .expect("create vfs_writeback thread failed");
    unsafe {
        VFS_WRITEBACK_THREAD = Some(pcb);
    }
    Ok(())
}

const PERIOD_US: i64 = 5_000_000;
static REQUESTED: AtomicBool = AtomicBool::new(false);
static THROTTLES: AtomicU64 = AtomicU64::new(0);

pub(crate) fn throttle_count() -> u64 {
    THROTTLES.load(Ordering::Relaxed)
}

static LIMIT: AtomicU64 = AtomicU64::new(u64::MAX);

/// Match the Linux default ratios against available file-cache capacity,
/// excluding protected reserves and anonymous memory.
pub(crate) fn thresholds() -> (u64, u64) {
    let available = memory_availability::managed_usage_with_available().1.data() as u64;
    let hard = (available / 5).max(2);
    (hard / 2, hard)
}

/// Called under page and mapping locks. Defer both allocator sampling and
/// any scheduler interaction until the writer has left its critical section.
pub(crate) fn note_dirtied() {
    let dirty = page_cache_stats::dirty_pages();
    let background = LIMIT.load(Ordering::Relaxed) / 2;
    if dirty < background {
        if !dirty.is_multiple_of(32) {
            return;
        }
    } else if !REQUESTED.load(Ordering::Relaxed) {
        // The memory notifier defers wakeup out of mapping and page locks.
        request_flush();
    }
    if ProcessManager::initialized() && !crate::exception::in_interrupt() {
        let task = ProcessManager::current_pcb();
        if !task.flags().contains(ProcessFlags::KTHREAD) {
            task.flags().insert(ProcessFlags::NEED_DIRTY_BALANCE);
        }
    }
}

fn request_flush() {
    if !REQUESTED.swap(true, Ordering::AcqRel) {
        reclaim_wait::request_flush();
    }
}

pub(crate) fn balance_dirty_pages() {
    if !ProcessManager::current_pcb()
        .flags()
        .test_and_clear(ProcessFlags::NEED_DIRTY_BALANCE)
    {
        return;
    }
    let (background, limit) = thresholds();
    LIMIT.store(limit, Ordering::Relaxed);
    let stats = page_cache_stats::snapshot();
    let pending = stats.file_dirty + stats.file_writeback;
    if pending >= background && !REQUESTED.load(Ordering::Relaxed) {
        request_flush();
    }
    if pending >= limit {
        THROTTLES.fetch_add(1, Ordering::Relaxed);
        // Pace only producing tasks, outside page and I/O locks. Bound the
        // pause even on a failed device and allow signals to interrupt it.
        let ms = (1 + (pending - limit) * 200 / limit).min(200);
        let _ = crate::cgroup::memory::high::pause_for_pressure(ms * 1_000_000);
    }
}

fn vfs_writeback_thread() -> i32 {
    let waits = ReclaimWait::flusher();
    let mut next = 0;
    let mut active = false;
    let mut periodic = false;
    let mut stalled = 0;
    loop {
        let epoch = waits.epoch();
        let now = Instant::now().total_micros();
        if now >= next {
            for mount in list_unique_mounted_superblocks() {
                if let Err(e) = mount.try_periodic_writeback() {
                    log::warn!("vfs_writeback: sync_fs failed: {:?}", e);
                }
            }
            next = now + PERIOD_US;
            active = true;
            periodic = true;
        }
        // Consume an edge only at idle. During a pass the first new
        // request stays latched, so producers cannot defeat busy backoff.
        if !active {
            active = REQUESTED.swap(false, Ordering::AcqRel);
        }
        if active {
            let (bg, limit) = thresholds();
            LIMIT.store(limit, Ordering::Relaxed);
            let dirty = page_cache_stats::dirty_pages();
            let generation = page_cache::async_writeback_progress_snapshot();
            let (visited, started) =
                page_cache::dispatch_dirty_mappings(32, periodic && dirty < bg);
            active = visited != 0 && dirty > if periodic { 0 } else { bg / 2 };
            if active {
                if started != 0 || page_cache::async_writeback_in_flight() {
                    waits.wait_for_writeback_progress(generation);
                }
                // A released permit can also mean failed I/O. Limit repeated
                // scans if no pages drain across an entire dispatch batch.
                if page_cache_stats::dirty_pages() >= dirty {
                    stalled += 1;
                } else {
                    stalled = 0;
                }
                if stalled >= 32 {
                    waits.pause_us(10_000, epoch);
                    stalled = 0;
                    periodic = false;
                } else if started == 0 && !page_cache::async_writeback_in_flight() {
                    waits.pause_us(1_000, epoch);
                }
                continue;
            }
        }
        periodic = false;
        if REQUESTED.load(Ordering::Acquire) {
            continue;
        }
        let remaining = next.saturating_sub(Instant::now().total_micros());
        if remaining > 0 {
            waits.pause_us(remaining as u64, epoch);
        }
    }
}
