use core::{
    mem::MaybeUninit,
    ops::Range,
    ptr::{addr_of_mut, null_mut},
    sync::atomic::{AtomicBool, AtomicPtr, Ordering},
};

pub(super) use super::boot_memory::BootMemory;
use super::layout::RuntimeLayout;

static PREPARE_STARTED: AtomicBool = AtomicBool::new(false);
static PUBLISHED: AtomicPtr<BootMemory> = AtomicPtr::new(null_mut());
static mut MEMORY: MaybeUninit<BootMemory> = MaybeUninit::uninit();

pub(super) fn prepare(
    layout: RuntimeLayout,
    ranges: impl Iterator<Item = Range<u64>>,
) -> Option<&'static BootMemory> {
    if PREPARE_STARTED.swap(true, Ordering::AcqRel) {
        return None;
    }
    let storage = addr_of_mut!(MEMORY).cast::<BootMemory>();
    unsafe {
        BootMemory::init_in_place(storage, layout, ranges)?;
        Some(&*storage)
    }
}

pub(super) fn publish(memory: &'static BootMemory) -> bool {
    PUBLISHED
        .compare_exchange(
            null_mut(),
            core::ptr::from_ref(memory).cast_mut(),
            Ordering::Release,
            Ordering::Relaxed,
        )
        .is_ok()
}

fn published() -> Option<&'static BootMemory> {
    unsafe { PUBLISHED.load(Ordering::Acquire).as_ref() }
}

pub(in crate::arch::x86_64) fn phys_to_virt(gpa: u64) -> Option<u64> {
    published()?.phys_to_virt(gpa)
}

pub(in crate::arch::x86_64) fn virt_to_phys(address: u64) -> Option<u64> {
    published()?.virt_to_phys(address)
}

pub(in crate::arch::x86_64) fn device_extent_is_external(extent: Range<u64>) -> bool {
    !extent.is_empty()
        && super::super::init::pvh::pvm_boot_extent_is_external(&extent)
        && published().is_some_and(|memory| !memory.overlaps_ram_or_image(&extent))
}

pub(in crate::arch::x86_64) fn vmalloc_range() -> Option<Range<u64>> {
    Some(published()?.layout.vmalloc.clone())
}

pub(in crate::arch::x86_64) fn mmio_range() -> Option<Range<u64>> {
    Some(published()?.layout.mmio.clone())
}

pub(in crate::arch::x86_64) fn fixmap_range() -> Option<Range<u64>> {
    Some(published()?.layout.fixmap.clone())
}
