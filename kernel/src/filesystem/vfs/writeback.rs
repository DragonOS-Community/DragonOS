use alloc::{
    string::ToString,
    sync::{Arc, Weak},
};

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

#[derive(Debug)]
pub(crate) struct DirtyProducer {
    domain: Arc<page_cache::DirtyPressure>,
    mapping: Weak<page_cache::PageCache>,
}

/// Called under page and mapping locks. Defer both allocator sampling and
/// any scheduler interaction until the writer has left its critical section.
pub(crate) fn note_dirtied(
    domain: Option<&Arc<page_cache::DirtyPressure>>,
    mapping: &Weak<page_cache::PageCache>,
) {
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
        if !task.flags().contains(ProcessFlags::KTHREAD)
            && !task.flags().contains(ProcessFlags::NEED_DIRTY_BALANCE)
        {
            *task.dirty_producer.lock_irqsave() = domain.map(|domain| DirtyProducer {
                domain: domain.clone(),
                mapping: mapping.clone(),
            });
            task.flags().insert(ProcessFlags::NEED_DIRTY_BALANCE);
        }
    }
}

fn request_flush() {
    if !REQUESTED.swap(true, Ordering::AcqRel) {
        reclaim_wait::request_flush();
    }
}

// Leave one copy chunk per executor slot to start writeback on a
// lightly loaded domain when another device fills the global budget.
const DOMAIN_HEADROOM: usize = page_cache::DOMAIN_WRITEBACK_WINDOW * super::USER_WRITE_CHUNK
    / <crate::arch::MMArch as crate::mm::MemoryManagementArch>::PAGE_SIZE;

/// Return true when a signal or terminal filesystem failure stops a write.
/// Elapsed time alone must never truncate a blocking write.
pub(crate) fn balance_dirty_pages() -> bool {
    let task = ProcessManager::current_pcb();
    if !task
        .flags()
        .test_and_clear(ProcessFlags::NEED_DIRTY_BALANCE)
    {
        return false;
    }
    let producer = task.dirty_producer.lock_irqsave().take();
    let mut pause_ms = 1u64;
    loop {
        let (background, limit) = thresholds();
        LIMIT.store(limit, Ordering::Relaxed);
        let stats = page_cache_stats::snapshot();
        let pending = stats.file_dirty + stats.file_writeback;
        if pending >= background && !REQUESTED.load(Ordering::Relaxed) {
            request_flush();
        }
        if pending < limit {
            return false;
        }
        if let Some(DirtyProducer { domain, mapping }) = &producer {
            // An aborted journal cannot drain even if the device recovers.
            // Preserve the written prefix and let the filesystem report errors.
            if domain.terminal.load(Ordering::Acquire) {
                return true;
            }
            if domain.pages.load(Ordering::Relaxed) <= DOMAIN_HEADROOM {
                return false;
            }
            // Periodic metadata I/O on another device can stall the flusher.
            // After a real wait, offer one range to our own async executor.
            if pause_ms > 1 {
                if let Some(cache) = mapping.upgrade() {
                    cache.assist_writeback();
                }
            }
        }
        THROTTLES.fetch_add(1, Ordering::Relaxed);
        if let Err(error) = crate::cgroup::memory::high::pause_for_pressure(pause_ms * 1_000_000) {
            return error == system_error::SystemError::EINTR;
        }
        // Without a mounted writeback domain there is no local progress
        // signal. Do not wait indefinitely for an unrelated filesystem.
        if producer.is_none() {
            return false;
        }
        pause_ms = (pause_ms * 2).min(200);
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
