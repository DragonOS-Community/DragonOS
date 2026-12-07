//! Structural visibility only: synthetic PFNs are never dereferenced or DMA targets.
use super::*;
use crate::{
    arch::mm::{LockedFrameAllocator, PageMapper},
    mm::{vmalloc::VmAllocation, PageTableKind},
    process::{
        kthread::{KernelThreadClosure, KernelThreadMechanism},
        ProcessManager,
    },
    sched::completion::Completion,
    smp::{core::smp_get_processor_id, cpu::smp_cpu_manager},
    time::clocksource::HZ,
};
use alloc::{boxed::Box, string::ToString, sync::Arc};
use core::alloc::Layout;
use core::sync::atomic::{AtomicBool, Ordering};

fn range_guards() -> bool {
    let page = MMArch::PAGE_SIZE;
    for (physical, length) in [(0, 0), (1, page), (0, page - 1)] {
        if validate_range(PhysAddr::new(physical), length) != Err(SystemError::EINVAL) {
            return false;
        }
    }
    for (start, length) in [
        (MMArch::MMIO_BASE.data(), MMArch::MMIO_SIZE),
        (MMArch::FIXMAP_START_VADDR.data(), MMArch::FIXMAP_SIZE),
    ] {
        let Some(physical) = start.checked_sub(MMArch::PHYS_OFFSET + page) else {
            return false;
        };
        if validate_range(PhysAddr::new(physical), length + 2 * page) != Err(SystemError::ERANGE) {
            return false;
        }
        // Adjacent half-open ranges are legal; do not reject a whole PGD slot.
        for adjacent in [start - page, start + length] {
            if validate_range(PhysAddr::new(adjacent - MMArch::PHYS_OFFSET), page).is_err() {
                return false;
            }
        }
    }
    let Ok(allocation) = VmAllocation::try_new_zeroed(Layout::from_size_align(page, page).unwrap())
    else {
        return false;
    };
    let physical = allocation.address().data() - MMArch::PHYS_OFFSET;
    if validate_range(PhysAddr::new(physical), page) != Err(SystemError::ERANGE) {
        return false;
    }
    // Span the entire reserved window with both endpoints outside it. Derive
    // its geometry from a real allocation and capacity, not a copied BASE.
    let capacity = crate::mm::vmalloc::capacity_bytes() as usize;
    let start = allocation.address().data() - capacity;
    let end = allocation.address().data() + capacity;
    if crate::mm::vmalloc::contains(VirtAddr::new(start))
        || crate::mm::vmalloc::contains(VirtAddr::new(end - 1))
        || validate_range(PhysAddr::new(start - MMArch::PHYS_OFFSET), end - start)
            != Err(SystemError::ERANGE)
    {
        return false;
    }
    validate_range(PhysAddr::new(usize::MAX & !(page - 1)), 2 * page) == Err(SystemError::EOVERFLOW)
}

pub(crate) fn run() -> bool {
    if !range_guards() {
        return false;
    }
    // These are real architecture-created user roots, born before the new leaf.
    let Ok(first) = MMArch::setup_new_usermapper(None) else {
        return false;
    };
    let Ok(second) = MMArch::setup_new_usermapper(None) else {
        return false;
    };
    let initial = unsafe {
        PageMapper::new(
            PageTableKind::Kernel,
            MMArch::initial_page_table(),
            LockedFrameAllocator,
        )
    };
    let candidate = {
        let kernel = KernelMapper::lock();
        let top_shift = MMArch::PAGE_SHIFT + (MMArch::PAGE_LEVELS - 1) * MMArch::PAGE_ENTRY_SHIFT;
        (1..MMArch::PAGE_ENTRY_NUM - MMArch::PAGE_KERNEL_INDEX).find_map(|slot| {
            let physical = slot.checked_shl(top_shift as u32)?;
            let (address, _) = validate_range(PhysAddr::new(physical), MMArch::PAGE_SIZE).ok()?;
            let table = kernel.get_table(address, MMArch::PAGE_LEVELS - 2)?;
            let empty = (0..MMArch::PAGE_ENTRY_NUM)
                .all(|index| unsafe { table.entry(index) }.is_some_and(|entry| entry.empty()));
            empty.then_some((PhysAddr::new(physical), address))
        })
    };
    let Some((physical, address)) = candidate else {
        return false;
    };
    let adjacent_phys = PhysAddr::new(physical.data() + MMArch::PAGE_SIZE);
    let adjacent_addr = VirtAddr::new(address.data() + MMArch::PAGE_SIZE);
    let parent = {
        let kernel = KernelMapper::lock();
        let Some(entry) = kernel.get_entry(address, MMArch::PAGE_LEVELS - 1) else {
            return false;
        };
        if !entry.present() || entry.flags().has_user() {
            return false;
        }
        let Ok(parent) = entry.address() else {
            return false;
        };
        for mapper in [&first.utable, &second.utable, &initial] {
            if mapper
                .get_entry(address, MMArch::PAGE_LEVELS - 1)
                .and_then(|entry| entry.address().ok())
                != Some(parent)
                || mapper.translate(address).is_some()
            {
                return false;
            }
        }
        parent
    };
    // Repeat at the same VA after real teardown, reusing the permanent parent.
    for _ in 0..2 {
        let flags = EntryFlags::new()
            .set_user(false)
            .set_write(true)
            .set_execute(false)
            .set_page_global(false);
        // No access through address or physical follows: only page-table reads.
        let Ok(mapping) = DeviceLinearMapping::new(physical, MMArch::PAGE_SIZE, flags) else {
            return false;
        };
        let Ok(mut adjacent) = DeviceLinearMapping::new(adjacent_phys, MMArch::PAGE_SIZE, flags)
        else {
            return false;
        };
        if mapping.created_tables.is_empty() || !adjacent.created_tables.is_empty() {
            return false;
        }
        let installed = {
            let kernel = KernelMapper::lock();
            let stable = !(MMArch::ENTRY_FLAG_ACCESSED | MMArch::ENTRY_FLAG_DIRTY);
            [&first.utable, &second.utable, &initial, kernel.as_ref()]
                .iter()
                .all(|mapper| {
                    mapper.translate(address).is_some_and(|(frame, actual)| {
                        frame == physical && actual.data() & stable == flags.data() & stable
                    }) && mapper
                        .get_entry(address, MMArch::PAGE_LEVELS - 1)
                        .and_then(|entry| entry.address().ok())
                        == Some(parent)
                })
        };
        // Real teardown performs the kernel shootdown and frees only owned tables.
        drop(mapping);
        let deferred = {
            let kernel = KernelMapper::lock();
            kernel.translate(address).is_none()
                && kernel.translate(adjacent_addr).map(|(frame, _)| frame) == Some(adjacent_phys)
                && kernel.get_table(address, 0).is_some()
        };
        let mut detached_before_flush = false;
        adjacent.reset_with_flush(|start, end, freed_tables| {
            detached_before_flush = {
                let kernel = KernelMapper::lock();
                freed_tables
                    && start == adjacent_addr
                    && end == adjacent_addr + MMArch::PAGE_SIZE
                    && (0..MMArch::PAGE_LEVELS - 2)
                        .all(|level| kernel.get_table(adjacent_addr, level).is_none())
                    && kernel
                        .get_entry(adjacent_addr, MMArch::PAGE_LEVELS - 1)
                        .and_then(|entry| entry.address().ok())
                        == Some(parent)
            };
            flush_tlb_kernel_range(start, end, freed_tables);
        });
        let removed = {
            let kernel = KernelMapper::lock();
            [&first.utable, &second.utable, &initial, kernel.as_ref()]
                .iter()
                .all(|mapper| {
                    mapper.translate(address).is_none()
                        && mapper.translate(adjacent_addr).is_none()
                        && mapper.get_table(address, 0).is_none()
                        && mapper
                            .get_entry(address, MMArch::PAGE_LEVELS - 1)
                            .and_then(|entry| entry.address().ok())
                            == Some(parent)
                })
        };
        if !installed || !deferred || !detached_before_flush || !removed {
            return false;
        }
    }
    creation_waits_for_retirement(physical)
}

fn creation_waits_for_retirement(physical: PhysAddr) -> bool {
    let current = smp_get_processor_id();
    let Some(other) = smp_cpu_manager()
        .online_cpus()
        .iter_cpu()
        .find(|cpu| *cpu != current)
    else {
        log::info!("device_linear_retirement_race=skipped (single online CPU)");
        return true;
    };
    let page = MMArch::PAGE_SIZE;
    let flags = EntryFlags::new().set_user(false).set_page_global(false);
    let Ok(mut old) = DeviceLinearMapping::new(physical, page, flags) else {
        return false;
    };
    let contended = Arc::new(Completion::new());
    let finished = Arc::new(Completion::new());
    let mapped = Arc::new(AtomicBool::new(false));
    let worker_contended = contended.clone();
    let worker_finished = finished.clone();
    let worker_mapped = mapped.clone();
    let closure = KernelThreadClosure::EmptyClosure((
        Box::new(move || {
            let result =
                DeviceLinearMapping::new_with_contention(physical + page, page, flags, || {
                    worker_contended.complete();
                });
            let succeeded = result.is_ok();
            drop(result);
            worker_mapped.store(succeeded, Ordering::Release);
            worker_finished.complete();
            i32::from(!succeeded)
        }),
        (),
    ));
    let Some(worker) = KernelThreadMechanism::create_on_cpu(
        closure,
        "device-map-retirement-test".to_string(),
        other,
    ) else {
        return false;
    };
    let mut observed = false;
    let mut started = false;
    old.reset_with_flush(|start, end, freed_tables| {
        started = freed_tables && ProcessManager::wakeup(&worker).is_ok();
        observed = started
            && contended
                .wait_for_completion_timeout(HZ as i64)
                .is_ok_and(|left| left > 0);
        flush_tlb_kernel_range(start, end, freed_tables);
    });
    if !started {
        let _ = KernelThreadMechanism::request_stop(&worker);
        return false;
    }
    let completed = finished
        .wait_for_completion_timeout(HZ as i64)
        .is_ok_and(|left| left > 0);
    let passed = observed && completed && mapped.load(Ordering::Acquire);
    log::info!(
        "device_linear_retirement_race={}",
        if passed { "ok" } else { "failed" }
    );
    passed
}
