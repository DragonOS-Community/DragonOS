use core::{
    ops::Range,
    ptr::{addr_of, addr_of_mut},
};

use crate::{libs::once::Once, mm::memblock::INITIAL_MEMORY_REGIONS_NUM};

pub(super) type BootMemory = super::layout::RuntimeMemory<INITIAL_MEMORY_REGIONS_NUM>;

static PUBLISHED: Once = Once::new();
static mut MEMORY: Option<BootMemory> = None;

pub(super) fn publish(memory: BootMemory) -> bool {
    let mut installed = false;
    PUBLISHED.call_once(|| {
        unsafe { addr_of_mut!(MEMORY).write(Some(memory)) };
        installed = true;
    });
    installed
}

fn published() -> Option<&'static BootMemory> {
    if !PUBLISHED.is_completed() {
        return None;
    }
    unsafe { (&*addr_of!(MEMORY)).as_ref() }
}

pub(in crate::arch::x86_64) fn phys_to_virt(gpa: u64) -> Option<u64> {
    published()?.phys_to_virt(gpa)
}

pub(in crate::arch::x86_64) fn virt_to_phys(address: u64) -> Option<u64> {
    published()?.virt_to_phys(address)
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
