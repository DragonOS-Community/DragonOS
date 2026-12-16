use env_logger;
use rand;
use std::alloc;
use std::alloc::Layout;
use std::boxed::Box;
use std::collections::HashSet;
use std::mem::size_of;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::vec::Vec;

use crate::*;
use test::Bencher;

/// A simple page allocator based on GlobalAlloc (for testing purposes).
struct Pager {
    base_pages: HashSet<*mut u8>, // probably should be hash-tables
}

unsafe impl Send for Pager {}
unsafe impl Sync for Pager {}

impl Pager {
    pub fn new() -> Pager {
        Pager {
            base_pages: HashSet::with_capacity(1024),
        }
    }
}

impl Pager {
    fn reclaim_zone(self, zone: &mut ZoneAllocator) {
        let pager = core::cell::RefCell::new(self);
        zone.try_reclaim_base_pages(usize::MAX, |page| unsafe {
            pager.borrow_mut().release_page(page);
        });
        assert_eq!(pager.into_inner().currently_allocated(), 0);
        assert_eq!(zone.usage().total(), 0);
    }

    fn reclaim_sc(&mut self, sa: &mut SCAllocator<ObjectPage>) {
        sa.try_reclaim_pages(usize::MAX, &mut |page| unsafe { self.release_page(page) });
        assert_eq!(self.currently_allocated(), 0);
    }

    pub fn currently_allocated(&self) -> usize {
        self.base_pages.len()
    }
}

trait PageProvider<'a>: Send {
    fn allocate_page(&mut self) -> Option<&'a mut ObjectPage<'a>>;
    unsafe fn release_page(&mut self, raw: *mut ObjectPage<'a>);
}

impl<'a> PageProvider<'a> for Pager {
    fn allocate_page(&mut self) -> Option<&'a mut ObjectPage<'a>> {
        let page = Box::leak(ObjectPage::try_new().ok()?);
        assert!(self.base_pages.insert((page as *mut ObjectPage).cast()));
        Some(page)
    }

    unsafe fn release_page(&mut self, raw: *mut ObjectPage<'a>) {
        assert!(self.base_pages.remove(&raw.cast()));
        // The allocator has returned exclusive ownership of this leaked Box.
        unsafe { drop(Box::from_raw(raw)) };
    }
}

#[test]
fn size_classes_match_layout_boundaries() {
    // Include alignments larger than the slot and larger than a page.
    // These layouts still use the original power-of-two class and search
    // for an aligned address within it.
    let strides = [
        8usize, 16, 32, 64, 128, 176, 208, 256, 320, 512, 1024, 1280, 2048,
    ];
    for shift in 0..usize::BITS {
        let align = 1usize << shift;
        for size in (0..=2049).chain([isize::MAX as usize]) {
            let Ok(layout) = Layout::from_size_align(size, align) else {
                continue;
            };
            let expected = strides.iter().position(|&stride| {
                stride >= size && (stride.is_power_of_two() || stride.is_multiple_of(align))
            });
            assert_eq!(ZoneAllocator::class_index(layout), expected, "{layout:?}");
            assert_eq!(
                ZoneAllocator::allocation_size(layout),
                expected.map(|i| strides[i])
            );
        }
    }
}

#[test]
fn check_size() {
    assert_eq!(
        OBJECT_PAGE_SIZE as usize,
        size_of::<ObjectPage>(),
        "ObjectPage should be exactly the size of a single page."
    );
}

#[test]
fn test_mmap_allocator() {
    let mut mmap = Pager::new();

    match mmap.allocate_page() {
        Some(sp) => {
            sp.bitfield_mut()
                .initialize(8, OBJECT_PAGE_SIZE - OBJECT_PAGE_METADATA_OVERHEAD);
            assert!(!sp.is_full(), "Got empty slab");
            assert!(sp.is_empty(6 * 64), "Got empty slab");
            unsafe { mmap.release_page(sp) }
        }
        None => panic!("failed to allocate ObjectPage"),
    }
}

#[test]
fn aligned_slots_do_not_require_a_refill() {
    for (stride, alignment) in [
        (8, 16),
        (8, 64),
        (8, 128),
        (8, 256),
        (8, 512),
        (8, 2048),
        (24, 32),
    ] {
        let mut pager = Pager::new();
        let mut sa: SCAllocator<ObjectPage> = SCAllocator::new(stride);
        let page = pager.allocate_page().unwrap();
        let base = page as *mut _ as usize;
        unsafe { sa.refill(page) };

        let layout = Layout::from_size_align(stride, alignment).unwrap();
        let mut objects = Vec::new();
        let capacity = (OBJECT_PAGE_SIZE - OBJECT_PAGE_METADATA_OVERHEAD) / stride;
        for offset in (0..capacity).map(|i| i * stride) {
            if offset.is_multiple_of(alignment) {
                let object = sa.allocate(layout).unwrap();
                assert_eq!(object.as_ptr() as usize, base + offset);
                objects.push(object);
            }
        }
        assert!(matches!(
            sa.allocate(layout),
            Err(AllocationError::OutOfMemory)
        ));

        // A rejected slot must still be available with a smaller alignment.
        let small = Layout::from_size_align(stride, 8).unwrap();
        let skipped = sa.allocate(small).unwrap();
        assert_eq!(skipped.as_ptr() as usize, base + stride);
        unsafe { sa.deallocate(skipped, small).unwrap() };
        for object in objects {
            unsafe { sa.deallocate(object, layout).unwrap() };
        }
        pager.reclaim_sc(&mut sa);
    }
}

#[test]
fn page_list_state_migration_full_partial_empty() {
    let _ = env_logger::try_init();
    let mut pager = Pager::new();
    let mut sa: SCAllocator<ObjectPage> = SCAllocator::new(8);
    let layout = Layout::from_size_align(8, 1).unwrap();

    // Provide exactly one page to the allocator.
    let page = pager.allocate_page().expect("Can't allocate a page");
    unsafe { sa.refill(page) };

    // Allocate until we run out of memory: with a single page, this should end in Full.
    let mut objs: Vec<NonNull<u8>> = Vec::new();
    loop {
        match sa.allocate(layout) {
            Ok(p) => objs.push(p),
            Err(AllocationError::OutOfMemory) => break,
            Err(AllocationError::InvalidLayout) => unreachable!("Unexpected error"),
        }
    }

    assert_eq!(sa.full_count, 1, "single page should be counted as full");
    assert_eq!(sa.slabs.elements, 0);
    assert_eq!(sa.empty_slabs.elements, 0);

    // Free one object: Full -> Partial.
    let one = objs.pop().expect("must have at least one allocation");
    unsafe { sa.deallocate(one, layout).expect("Can't deallocate") };
    assert_eq!(sa.full_count, 0, "full -> partial on first free");
    assert_eq!(sa.slabs.elements, 1);
    assert_eq!(sa.empty_slabs.elements, 0);

    // Free all remaining objects: Partial -> Empty.
    for p in objs.drain(..) {
        unsafe { sa.deallocate(p, layout).expect("Can't deallocate") };
    }

    assert_eq!(sa.full_count, 0);
    assert_eq!(sa.slabs.elements, 0);
    assert_eq!(
        sa.empty_slabs.elements, 1,
        "page should become empty after last free"
    );

    // Reclaim and ensure pager sees it returned.
    pager.reclaim_sc(&mut sa);
}

#[test]
fn first_free_does_not_write_other_full_pages() {
    // Copy initialized metadata only: ObjectPage's unused data is MaybeUninit.
    // No borrowed page/link survives an allocator mutation or the reclaim callback.
    unsafe fn metadata(addr: usize) -> (usize, usize, PageState, [u64; 8]) {
        let page = ptr::with_exposed_provenance_mut(addr);
        let meta = &*ObjectPage::metadata(NonNull::new(page).unwrap());
        let (prev, next) = meta.links();
        (
            prev,
            next,
            meta.state,
            core::array::from_fn(|i| meta.bitfield[i].load(Ordering::Relaxed)),
        )
    }

    let mut pager = Pager::new();
    let mut sa: SCAllocator<ObjectPage> = SCAllocator::new(512);
    let layout = Layout::from_size_align(512, 1).unwrap();
    let mut pages = Vec::new();
    for _ in 0..3 {
        let page = pager.allocate_page().expect("page allocation failed");
        pages.push((page as *mut ObjectPage).addr());
        unsafe { sa.refill(page) };
    }
    let mut objects = Vec::new();
    for _ in 0..3 * sa.obj_per_page {
        let object = sa.allocate(layout).expect("refilled capacity disappeared");
        unsafe { object.as_ptr().write_bytes(0xa7, layout.size()) };
        objects.push(object);
    }
    assert!(sa.allocate(layout).is_err());
    let full_detached = pages.iter().all(|page| {
        let (prev, next, state, _) = unsafe { metadata(*page) };
        state == PageState::Full && prev == 0 && next == 0
    });
    let before = unsafe { [metadata(pages[0]), metadata(pages[2])] };
    let index = objects
        .iter()
        .position(|object| object.as_ptr() as usize & !(OBJECT_PAGE_SIZE - 1) == pages[1])
        .expect("middle page has no object");
    let object = objects.swap_remove(index);
    unsafe { sa.deallocate(object, layout).expect("first free failed") };
    let after = unsafe { [metadata(pages[0]), metadata(pages[2])] };
    let unchanged = before == after;
    let neighbors_still_full = before.iter().all(|row| row.2 == PageState::Full)
        && after.iter().all(|row| row.2 == PageState::Full);

    // Complete ownership cleanup before the expected old-implementation failure.
    let mut data_intact = true;
    for object in objects {
        data_intact &= unsafe {
            core::slice::from_raw_parts(object.as_ptr(), layout.size())
                .iter()
                .all(|byte| *byte == 0xa7)
        };
        unsafe { sa.deallocate(object, layout).expect("cleanup free failed") };
    }
    pager.reclaim_sc(&mut sa);
    assert!(neighbors_still_full && data_intact);
    assert!(full_detached, "Full pages retained list links");
    assert!(unchanged, "first free changed another Full page's metadata");
}

macro_rules! test_sc_allocation {
    ($test:ident, $size:expr, $alignment:expr, $allocations:expr, $type:ty) => {
        #[test]
        fn $test() {
            let _ = env_logger::try_init();
            let mut mmap = Pager::new();
            let mut sa: SCAllocator<$type> = SCAllocator::new($size);
            let layout = Layout::from_size_align($size, $alignment).unwrap();
            let mut objects = Vec::with_capacity($allocations);
            let mut pages = 0;
            for round in 0..2 {
                for _ in 0..$allocations {
                    let ptr = loop {
                        match sa.allocate(layout) {
                            Ok(ptr) => break ptr,
                            Err(AllocationError::OutOfMemory) => {
                                let page = mmap.allocate_page().unwrap();
                                unsafe { sa.refill(page) };
                            }
                            Err(AllocationError::InvalidLayout) => unreachable!("Unexpected error"),
                        }
                    };
                    assert_eq!(ptr.as_ptr() as usize % layout.align(), 0);
                    // Some slots only guarantee byte alignment. Initialize every byte
                    // before reading it and end each borrow before returning the slot.
                    let mut pattern = [0u8; $size];
                    rand::RngCore::fill_bytes(&mut rand::thread_rng(), &mut pattern);
                    unsafe {
                        ptr.as_ptr()
                            .copy_from_nonoverlapping(pattern.as_ptr(), $size)
                    };
                    objects.push((ptr, pattern));
                }
                if round == 0 {
                    pages = mmap.currently_allocated();
                } else {
                    assert_eq!(mmap.currently_allocated(), pages, "second pass added pages");
                }
                for (ptr, pattern) in objects.drain(..) {
                    let bytes = unsafe { core::slice::from_raw_parts(ptr.as_ptr(), $size) };
                    assert_eq!(bytes, &pattern[..]);
                    unsafe { sa.deallocate(ptr, layout).expect("Can't deallocate") };
                }
            }
            mmap.reclaim_sc(&mut sa);
        }
    };
}

test_sc_allocation!(op_512_size8_alignment1, 8, 1, 512, ObjectPage);
test_sc_allocation!(op_4096_size8_alignment8, 8, 8, 4096, ObjectPage);
test_sc_allocation!(op_500_size8_alignment64, 8, 64, 500, ObjectPage);
test_sc_allocation!(op_4096_size12_alignment1, 12, 1, 4096, ObjectPage);
test_sc_allocation!(op_4096_size13_alignment1, 13, 1, 4096, ObjectPage);
test_sc_allocation!(op_2000_size14_alignment1, 14, 1, 2000, ObjectPage);
test_sc_allocation!(op_4096_size15_alignment1, 15, 1, 4096, ObjectPage);
test_sc_allocation!(op_8000_size16_alignment1, 16, 1, 8000, ObjectPage);
test_sc_allocation!(op_1024_size24_alignment1, 24, 1, 1024, ObjectPage);
test_sc_allocation!(op_3090_size32_alignment1, 32, 1, 3090, ObjectPage);
test_sc_allocation!(op_4096_size64_alignment1, 64, 1, 4096, ObjectPage);
test_sc_allocation!(op_1000_size512_alignment1, 512, 1, 1000, ObjectPage);
test_sc_allocation!(op_4096_size1024_alignment1, 1024, 1, 4096, ObjectPage);
test_sc_allocation!(op_10_size2048_alignment1, 2048, 1, 10, ObjectPage);
test_sc_allocation!(op_10000_size512_alignment1, 512, 1, 10000, ObjectPage);

#[test]
#[should_panic]
fn invalid_alignment() {
    let _layout = Layout::from_size_align(10, 3).unwrap();
}

#[test]
fn test_readme() -> Result<(), AllocationError> {
    let object_size = 12;
    let alignment = 4;
    let layout = Layout::from_size_align(object_size, alignment).unwrap();

    // We need something that can provide backing memory
    // (4 KiB and 2 MiB pages) to our ZoneAllocator
    // (see tests.rs for a dummy implementation).
    let mut pager = Pager::new();
    let page = pager.allocate_page().expect("Can't allocate a page");

    let mut zone: ZoneAllocator = Default::default();
    // Prematurely fill the ZoneAllocator with memory.
    // Alternatively, the allocate call would return an
    // error which we can capture to refill on-demand.
    unsafe { zone.refill(layout, page)? };

    let allocated = zone.allocate(layout)?;
    unsafe { zone.deallocate(allocated, layout, &SlabCallback) }?;
    pager.reclaim_zone(&mut zone);

    Ok(())
}

#[test]
fn zone_dense_slots_preserve_alignment_and_contents() -> Result<(), AllocationError> {
    let mut pager = Pager::new();
    let mut zone = ZoneAllocator::new();
    let layout = |size, align| Layout::from_size_align(size, align).unwrap();
    let compact = layout(176, 16);
    let dense = layout(208, 16);
    let aligned = layout(208, 32);
    assert_eq!(ZoneAllocator::get_max_size(128), Some(128));
    assert_eq!(ZoneAllocator::get_max_size(129), Some(176));
    assert_eq!(ZoneAllocator::get_max_size(176), Some(176));
    assert_eq!(ZoneAllocator::get_max_size(177), Some(208));
    assert_eq!(ZoneAllocator::allocation_size(layout(176, 32)), Some(256));
    assert_eq!(ZoneAllocator::get_max_size(208), Some(208));
    assert_eq!(ZoneAllocator::get_max_size(209), Some(256));
    unsafe {
        zone.refill(compact, pager.allocate_page().unwrap())?;
        zone.refill(dense, pager.allocate_page().unwrap())?;
        zone.refill(aligned, pager.allocate_page().unwrap())?;
    }
    let over_aligned = layout(208, 512);
    assert_eq!(ZoneAllocator::allocation_size(over_aligned), Some(256));
    let ptr = zone.allocate(over_aligned)?;
    assert_eq!(ptr.as_ptr() as usize % over_aligned.align(), 0);
    unsafe { zone.deallocate(ptr, over_aligned, &SlabCallback)? };
    for _ in 0..2 {
        let mut live = Vec::new();
        for (count, stride, layouts) in [
            (22, 176, [layout(129, 8), compact, layout(171, 16)]),
            (19, 208, [layout(177, 8), dense, layout(201, 16)]),
            (15, 256, [aligned, layout(129, 256), layout(209, 8)]),
        ] {
            for i in 0..count {
                let request = layouts[i % layouts.len()];
                assert_eq!(ZoneAllocator::allocation_size(request), Some(stride));
                let ptr = zone.allocate(request)?;
                assert_eq!(ptr.as_ptr() as usize % request.align(), 0);
                let marker = live.len() as u8;
                unsafe { ptr.as_ptr().write_bytes(marker, request.size()) };
                live.push((ptr, request, marker));
            }
            assert!(matches!(
                zone.allocate(layouts[0]),
                Err(AllocationError::OutOfMemory)
            ));
        }
        for (ptr, request, marker) in live.into_iter().rev() {
            unsafe {
                let data = core::slice::from_raw_parts(ptr.as_ptr(), request.size());
                assert!(data.iter().all(|byte| *byte == marker));
                zone.deallocate(ptr, request, &SlabCallback)?;
            }
        }
    }
    pager.reclaim_zone(&mut zone);
    Ok(())
}

#[test]
fn zone_middle_class_respects_alignment_and_reuses_slots() -> Result<(), AllocationError> {
    let mut pager = Pager::new();
    let mut zone = ZoneAllocator::new();
    let compact = Layout::from_size_align(304, 8).unwrap();
    let aligned = Layout::from_size_align(304, 128).unwrap();
    assert_eq!(ZoneAllocator::get_max_size(304), Some(320));
    assert_eq!(ZoneAllocator::get_max_size(321), Some(512));
    unsafe {
        zone.refill(compact, pager.allocate_page().unwrap())?;
        zone.refill(aligned, pager.allocate_page().unwrap())?;
    }

    for _ in 0..2 {
        let mut live = Vec::new();
        for i in 0..12 {
            let layout = Layout::from_size_align([257, 304, 320][i % 3], 64).unwrap();
            assert_eq!(ZoneAllocator::allocation_size(layout), Some(320));
            let ptr = zone.allocate(layout)?;
            assert_eq!(ptr.as_ptr() as usize % OBJECT_PAGE_SIZE, i * 320);
            live.push((ptr, layout));
            if i < 7 {
                let layout = [
                    aligned,
                    Layout::from_size_align(320, 512).unwrap(),
                    Layout::from_size_align(321, 8).unwrap(),
                ][i % 3];
                assert_eq!(ZoneAllocator::allocation_size(layout), Some(512));
                let ptr = zone.allocate(layout)?;
                assert_eq!(ptr.as_ptr() as usize % OBJECT_PAGE_SIZE, i * 512);
                live.push((ptr, layout));
            }
        }
        for layout in [compact, aligned] {
            assert!(matches!(
                zone.allocate(layout),
                Err(AllocationError::OutOfMemory)
            ));
        }
        for (ptr, layout) in live.into_iter().rev() {
            unsafe { zone.deallocate(ptr, layout, &SlabCallback)? };
        }
    }
    assert_eq!(zone.usage().total(), (2 * OBJECT_PAGE_SIZE) as u64);
    pager.reclaim_zone(&mut zone);
    Ok(())
}

#[test]
fn zone_three_slot_pages_preserve_alignment_and_contents() -> Result<(), AllocationError> {
    let mut pager = Pager::new();
    let mut zone = ZoneAllocator::new();
    let layout = |size, align| Layout::from_size_align(size, align).unwrap();
    let compact = layout(1104, 8);
    let large = layout(1112, 512);
    assert_eq!(ZoneAllocator::get_max_size(1024), Some(1024));
    assert_eq!(ZoneAllocator::get_max_size(1025), Some(1280));
    assert_eq!(ZoneAllocator::get_max_size(1280), Some(1280));
    assert_eq!(ZoneAllocator::get_max_size(1281), Some(2048));
    unsafe {
        zone.refill(compact, pager.allocate_page().unwrap())?;
        zone.refill(large, pager.allocate_page().unwrap())?;
    }
    for fallback in [
        large,
        layout(1280, 1024),
        layout(1025, 2048),
        layout(1281, 8),
    ] {
        let mut live = Vec::new();
        for (i, request) in [layout(1025, 256), compact, layout(1280, 256)]
            .iter()
            .copied()
            .enumerate()
        {
            assert_eq!(ZoneAllocator::allocation_size(request), Some(1280));
            let ptr = zone.allocate(request)?;
            assert_eq!(ptr.as_ptr() as usize % OBJECT_PAGE_SIZE, i * 1280);
            unsafe { ptr.as_ptr().write_bytes(i as u8 + 1, request.size()) };
            live.push((ptr, request));
        }
        assert_eq!(ZoneAllocator::allocation_size(fallback), Some(2048));
        let other = zone.allocate(fallback)?;
        assert_eq!(other.as_ptr() as usize % fallback.align(), 0);
        for request in [compact, fallback] {
            assert!(matches!(
                zone.allocate(request),
                Err(AllocationError::OutOfMemory)
            ));
        }
        // Move the middle allocation to the larger class before reusing its slot.
        let (middle, old) = live[1];
        unsafe {
            core::ptr::copy_nonoverlapping(
                middle.as_ptr(),
                other.as_ptr(),
                old.size().min(fallback.size()),
            );
            zone.deallocate(middle, old, &SlabCallback)?;
        }
        let replacement = layout(1112, 256);
        let ptr = zone.allocate(replacement)?;
        assert_eq!(ptr, middle);
        unsafe {
            ptr.as_ptr().write_bytes(0x5a, replacement.size());
            assert!(
                core::slice::from_raw_parts(other.as_ptr(), old.size().min(fallback.size()))
                    .iter()
                    .all(|&b| b == 2)
            );
            zone.deallocate(other, fallback, &SlabCallback)?;
        }
        live[1] = (ptr, replacement);
        for (i, (ptr, request)) in live.into_iter().enumerate() {
            let expected = if i == 1 { 0x5a } else { i as u8 + 1 };
            unsafe {
                assert!(core::slice::from_raw_parts(ptr.as_ptr(), request.size())
                    .iter()
                    .all(|&b| b == expected));
                zone.deallocate(ptr, request, &SlabCallback)?;
            }
        }
    }
    assert_eq!(zone.usage().total(), (2 * OBJECT_PAGE_SIZE) as u64);
    pager.reclaim_zone(&mut zone);
    Ok(())
}

static RECLAIMED_RESIDENT_PAGES: AtomicUsize = AtomicUsize::new(0);

struct ReclaimingSlabCallback;

impl CallBack for ReclaimingSlabCallback {
    unsafe fn free_slab_page(&self, base_addr: *mut u8, size: usize) {
        assert_eq!(size, OBJECT_PAGE_SIZE);
        RECLAIMED_RESIDENT_PAGES.fetch_add(1, Ordering::SeqCst);
        drop(Box::from_raw(base_addr.cast::<ObjectPage>()));
    }
}

static RECLAIMING_SLAB_CALLBACK: ReclaimingSlabCallback = ReclaimingSlabCallback;

#[test]
fn zone_usage_tracks_resident_pages_across_reclaim_paths() -> Result<(), AllocationError> {
    let mut zone: ZoneAllocator = Default::default();
    let layout = Layout::from_size_align(2048, 1).unwrap();

    let first_page = Box::leak(ObjectPage::new());
    let second_page = Box::leak(ObjectPage::new());
    unsafe {
        zone.refill(layout, first_page)?;
        zone.refill(layout, second_page)?;
    }
    assert_eq!(zone.usage().total(), (2 * OBJECT_PAGE_SIZE) as u64);

    let first = zone.allocate(layout)?;
    let second = zone.allocate(layout)?;
    assert_eq!(zone.usage().total(), (2 * OBJECT_PAGE_SIZE) as u64);

    let reclaimed_before = RECLAIMED_RESIDENT_PAGES.load(Ordering::SeqCst);
    unsafe { zone.deallocate(first, layout, &RECLAIMING_SLAB_CALLBACK) }?;
    assert_eq!(zone.usage().total(), (2 * OBJECT_PAGE_SIZE) as u64);

    unsafe { zone.deallocate(second, layout, &RECLAIMING_SLAB_CALLBACK) }?;
    assert_eq!(zone.usage().total(), OBJECT_PAGE_SIZE as u64);
    assert_eq!(
        RECLAIMED_RESIDENT_PAGES.load(Ordering::SeqCst) - reclaimed_before,
        1
    );

    zone.try_reclaim_base_pages(usize::MAX, |page| unsafe {
        drop(Box::from_raw(page.cast::<ObjectPage>()));
    });
    assert_eq!(zone.usage().total(), 0);

    Ok(())
}

#[test]
fn test_readme2() -> Result<(), AllocationError> {
    let object_size = 10;
    let alignment = 8;
    let layout = Layout::from_size_align(object_size, alignment).unwrap();

    // We need something that can provide backing memory
    // (4 KiB and 2 MiB pages) to our ZoneAllocator
    // (see tests.rs for a dummy implementation).
    let mut pager = Pager::new();
    let page = pager.allocate_page().expect("Can't allocate a page");

    let mut sa: SCAllocator<ObjectPage> = SCAllocator::new(object_size);
    // Prematurely fill the SCAllocator with memory.
    // Alternatively, the allocate call would return an
    // error which we can capture to refill on-demand.
    unsafe { sa.refill(page) };

    let ptr = sa.allocate(layout)?;
    unsafe { sa.deallocate(ptr, layout)? };
    pager.reclaim_sc(&mut sa);
    Ok(())
}

#[test]
fn test_bug1() -> Result<(), AllocationError> {
    let _ = env_logger::try_init();

    let mut mmap = Pager::new();
    let page = mmap.allocate_page();

    let mut sa: SCAllocator<ObjectPage> = SCAllocator::new(8);
    unsafe {
        sa.refill(page.unwrap());
    }

    let ptr1 = sa.allocate(Layout::from_size_align(1, 1).unwrap())?;
    let ptr2 = sa.allocate(Layout::from_size_align(2, 1).unwrap())?;
    unsafe { sa.deallocate(ptr1, Layout::from_size_align(1, 1).unwrap()) }?;
    let ptr3 = sa.allocate(Layout::from_size_align(4, 1).unwrap())?;
    unsafe {
        sa.deallocate(ptr2, Layout::from_size_align(2, 1).unwrap())?;
        sa.deallocate(ptr3, Layout::from_size_align(4, 1).unwrap())?;
    }
    mmap.reclaim_sc(&mut sa);
    Ok(())
}

#[bench]
fn slabmalloc_allocate_deallocate(b: &mut Bencher) {
    let _ = env_logger::try_init();

    let mut mmap = Pager::new();
    let mut sa: SCAllocator<ObjectPage> = SCAllocator::new(8);
    let layout = Layout::from_size_align(8, 1).unwrap();

    let page = mmap.allocate_page();
    unsafe {
        sa.refill(page.unwrap());
    }

    let ptr = sa.allocate(layout).expect("Can't allocate");
    test::black_box(ptr);
    b.iter(|| {
        let ptr = sa.allocate(layout).expect("Can't allocate");
        test::black_box(ptr);
        unsafe { sa.deallocate(ptr, layout).expect("Can't deallocate") };
    });
    unsafe { sa.deallocate(ptr, layout).unwrap() };
    mmap.reclaim_sc(&mut sa);
}

#[bench]
fn slabmalloc_allocate_deallocate_big(b: &mut Bencher) {
    let _ = env_logger::try_init();

    let mut mmap = Pager::new();
    let mut sa: SCAllocator<ObjectPage> = SCAllocator::new(512);

    let page = mmap.allocate_page();
    unsafe {
        sa.refill(page.unwrap());
    }

    let layout = Layout::from_size_align(512, 1).unwrap();
    let ptr = sa.allocate(layout).expect("Can't allocate");
    test::black_box(ptr);

    b.iter(|| {
        let ptr = sa.allocate(layout).expect("Can't allocate");
        test::black_box(ptr);
        unsafe { sa.deallocate(ptr, layout).expect("Can't deallocate") };
    });
    unsafe { sa.deallocate(ptr, layout).unwrap() };
    mmap.reclaim_sc(&mut sa);
}

#[bench]
fn jemalloc_allocate_deallocate(b: &mut Bencher) {
    let layout = Layout::from_size_align(8, 1).unwrap();
    let ptr = unsafe { alloc::alloc(layout) };
    assert!(!ptr.is_null());
    test::black_box(ptr);

    b.iter(|| unsafe {
        let ptr = alloc::alloc(layout);
        assert!(!ptr.is_null());
        test::black_box(ptr);
        alloc::dealloc(ptr, layout);
    });
    unsafe { alloc::dealloc(ptr, layout) };
}

#[bench]
fn jemalloc_allocate_deallocate_big(b: &mut Bencher) {
    let layout = Layout::from_size_align(512, 1).unwrap();
    let ptr = unsafe { alloc::alloc(layout) };
    assert!(!ptr.is_null());
    test::black_box(ptr);

    b.iter(|| unsafe {
        let ptr = alloc::alloc(layout);
        assert!(!ptr.is_null());
        test::black_box(ptr);
        alloc::dealloc(ptr, layout);
    });
    unsafe { alloc::dealloc(ptr, layout) };
}

#[test]
pub fn check_first_fit() {
    let op: ObjectPage = Default::default();
    let layout = Layout::from_size_align(8, 8).unwrap();
    println!("{:?}", op.first_fit(layout));
}

#[test]
fn list_pop() {
    let mut op1: ObjectPage = Default::default();
    let op1_ptr = &raw mut op1;
    let mut op2: ObjectPage = Default::default();
    let op2_ptr = &raw mut op2;
    let mut op3: ObjectPage = Default::default();
    let op3_ptr = &raw mut op3;
    let mut op4: ObjectPage = Default::default();
    let op4_ptr = &raw mut op4;

    let mut list: PageList<ObjectPage> = PageList::new();
    unsafe { list.insert_front(NonNull::new(op1_ptr).unwrap()) };
    unsafe { list.insert_front(NonNull::new(op2_ptr).unwrap()) };
    unsafe { list.insert_front(NonNull::new(op3_ptr).unwrap()) };

    assert!(list.contains(op1_ptr));
    assert!(list.contains(op2_ptr));
    assert!(list.contains(op3_ptr));
    assert!(!list.contains(op4_ptr));

    let popped = list.pop();
    assert_eq!(popped.unwrap().as_ptr(), op3_ptr);
    assert!(!list.contains(op3_ptr));

    let popped = list.pop();
    assert_eq!(popped.unwrap().as_ptr(), op2_ptr);
    assert!(!list.contains(op2_ptr));

    unsafe { list.insert_front(NonNull::new(op4_ptr).unwrap()) };
    assert!(list.contains(op4_ptr));
    let popped = list.pop();
    assert_eq!(popped.unwrap().as_ptr(), op4_ptr);
    assert!(!list.contains(op4_ptr));

    let popped = list.pop();
    assert_eq!(popped.unwrap().as_ptr(), op1_ptr);
    assert!(!list.contains(op1_ptr));

    let popped = list.pop();
    assert!(popped.is_none());

    assert!(!list.contains(op1_ptr));
    assert!(!list.contains(op2_ptr));
    assert!(!list.contains(op3_ptr));
    assert!(!list.contains(op4_ptr));
}

#[test]
pub fn iter_empty_list() {
    let mut new_head1: ObjectPage = Default::default();
    let mut l = PageList::new();
    unsafe {
        l.insert_front(NonNull::from(&mut new_head1));
    }
    for _p in l.iter() {}
}

#[test]
pub fn check_is_full_8() {
    let _r = env_logger::try_init();
    let layout = Layout::from_size_align(8, 1).unwrap();

    let mut page: ObjectPage = Default::default();
    page.bitfield_mut()
        .initialize(8, OBJECT_PAGE_SIZE - OBJECT_PAGE_METADATA_OVERHEAD);
    let obj_per_page = core::cmp::min(
        (OBJECT_PAGE_SIZE - OBJECT_PAGE_METADATA_OVERHEAD) / 8,
        8 * 64,
    );

    let mut allocs = 0;
    loop {
        if page.allocate(layout).is_null() {
            break;
        }
        allocs += 1;

        if allocs < obj_per_page {
            assert!(
                !page.is_full(),
                "Page mistakenly considered full after {} allocs",
                allocs
            );
            assert!(!page.is_empty(obj_per_page));
        }
    }

    assert_eq!(allocs, obj_per_page, "Can use all bitmap space");
    assert!(page.is_full());
}

// Test for bug that reports pages not as full when
// the entire bitfield wasn't allocated.
#[test]
pub fn check_is_full_512() {
    let _r = env_logger::try_init();
    let mut page: ObjectPage = Default::default();
    page.bitfield_mut()
        .initialize(512, OBJECT_PAGE_SIZE - OBJECT_PAGE_METADATA_OVERHEAD);
    let layout = Layout::from_size_align(512, 1).unwrap();
    let obj_per_page = core::cmp::min(
        (OBJECT_PAGE_SIZE - OBJECT_PAGE_METADATA_OVERHEAD) / 512,
        6 * 64,
    );

    let mut allocs = 0;
    loop {
        if page.allocate(layout).is_null() {
            break;
        }

        allocs += 1;

        if allocs < (OBJECT_PAGE_SIZE - OBJECT_PAGE_METADATA_OVERHEAD) / 512 {
            assert!(!page.is_full());
            assert!(!page.is_empty(obj_per_page));
        }
    }
    assert!(page.is_full());
}

#[test]
pub fn issue_9() -> Result<(), AllocationError> {
    let mut pager = Pager::new();
    let mut zone: ZoneAllocator = Default::default();

    // size: 256 align: 1 | my pager gets called
    let l1 = Layout::from_size_align(256, 1).unwrap();
    assert!(zone.allocate(l1).is_err(), "my pager gets called");
    let page = pager.allocate_page().expect("Can't allocate a page");
    unsafe { zone.refill(l1, page)? };
    let p1 = zone.allocate(l1)?;

    // size: 48 align: 8 | my pager gets called
    let l2 = Layout::from_size_align(48, 8).unwrap();
    assert!(zone.allocate(l2).is_err(), "my pager gets called");
    let page = pager.allocate_page().expect("Can't allocate a page");
    unsafe { zone.refill(l2, page)? };
    let p2 = zone.allocate(l2)?;
    assert_eq!(p2.as_ptr() as usize % l2.align(), 0);
    assert_ne!(p2, p1);

    // size: 6 align: 1 | my pager gets called and returns the properly aligned address X
    let l3 = Layout::from_size_align(6, 1).unwrap();
    assert!(
        zone.allocate(l3).is_err(),
        "my pager gets called and returns the properly aligned address X"
    );
    let page = pager.allocate_page().expect("Can't allocate a page");
    unsafe { zone.refill(l3, page)? };
    let p3 = zone.allocate(l3)?;
    assert_eq!(p3.as_ptr() as usize % l3.align(), 0);
    assert_ne!(p3, p2);
    assert_ne!(p3, p1);

    //size: 8 align: 1 | my pager doesn't get called
    let l4 = Layout::from_size_align(8, 1).unwrap();
    // my pager doesn't get called
    let p4 = zone.allocate(l4)?;
    assert_eq!(p4.as_ptr() as usize % l4.align(), 0);
    assert_ne!(p4, p3);
    assert_ne!(p4, p2);
    assert_ne!(p4, p1);

    // size: 16 align: 1 | my pager gets called
    let l5 = Layout::from_size_align(16, 1).unwrap();
    assert!(zone.allocate(l5).is_err(), "my pager gets called");
    let page = pager.allocate_page().expect("Can't allocate a page");
    unsafe { zone.refill(l5, page)? };
    let p5 = zone.allocate(l5)?;
    assert_eq!(p5.as_ptr() as usize % l5.align(), 0);
    assert_ne!(p5, p1);
    assert_ne!(p5, p2);
    assert_ne!(p5, p3);
    assert_ne!(p5, p4);

    for (ptr, layout) in [(p1, l1), (p2, l2), (p3, l3), (p4, l4), (p5, l5)] {
        unsafe { zone.deallocate(ptr, layout, &SlabCallback)? };
    }
    pager.reclaim_zone(&mut zone);

    Ok(())
}

/// 归还slab_page给buddy的回调
struct SlabCallback;
impl CallBack for SlabCallback {
    unsafe fn free_slab_page(&self, base_addr: *mut u8, size: usize) {
        assert_eq!(base_addr as usize & (OBJECT_PAGE_SIZE - 1), 0); // 确认地址4k对齐
        assert_eq!(size, OBJECT_PAGE_SIZE); // 确认释放的slab_page大小
    }
}

#[test]
fn allocation_searches_past_misaligned_empty_page() {
    #[repr(C, align(8192))]
    struct Pair([ObjectPage<'static>; 2]);

    let mut pair = Box::new(Pair([*ObjectPage::new(), *ObjectPage::new()]));
    let [aligned, other] = &mut pair.0;
    let base = core::ptr::from_mut(aligned).addr();
    let mut sa = SCAllocator::new(8);
    unsafe {
        sa.refill(aligned);
        sa.refill(other);
    }

    let large = Layout::from_size_align(8, 8192).unwrap();
    let object = sa.allocate(large).unwrap();
    assert_eq!(object.as_ptr().addr(), base);
    // Another request cannot use either page. No list or counter changes.
    assert!(matches!(
        sa.allocate(large),
        Err(AllocationError::OutOfMemory)
    ));
    assert_eq!(sa.empty_slabs.elements, 1);
    assert_eq!(sa.slabs.elements, 1);
    assert_eq!(sa.allocation_count, 1);
    assert_eq!(sa.free_obj_count, 2 * sa.obj_per_page - 1);
    assert_eq!(
        sa.try_reclaim_pages(2, &mut |page| {
            assert_eq!(page.addr(), base + OBJECT_PAGE_SIZE);
        }),
        1
    );
    unsafe { sa.deallocate(object, large).unwrap() };
    assert_eq!(
        sa.try_reclaim_pages(2, &mut |page| assert_eq!(page.addr(), base)),
        1
    );
}

#[test]
fn relayout_preserves_live_slot_until_final_release() -> Result<(), AllocationError> {
    for (bytes, align, width) in [
        (129, 16, 176),
        (177, 16, 208),
        (129, 32, 256),
        (257, 64, 320),
        (257, 128, 512),
    ] {
        let mut pager = Pager::new();
        let mut zone = ZoneAllocator::new();
        let narrow = Layout::from_size_align(bytes, align).unwrap();
        let index = ZoneAllocator::class_index(narrow).unwrap();
        let slot = ZoneAllocator::class_layout(index).unwrap();
        assert_eq!(slot.size(), width);
        assert_eq!(ZoneAllocator::class_index(slot), Some(index));
        unsafe { zone.refill(narrow, pager.allocate_page().unwrap())? };
        let object = zone.allocate(narrow)?;
        let neighbor = zone.allocate(narrow)?;
        unsafe {
            neighbor.as_ptr().write_bytes(0xab, bytes);
            let slice = core::slice::from_raw_parts_mut(object.as_ptr(), bytes);
            let parked =
                ZoneAllocator::relayout_slot(core::ptr::NonNull::from(slice).cast(), narrow, slot);
            assert_eq!(parked, object);
            let wide = Layout::from_size_align(width, align).unwrap();
            let reused = ZoneAllocator::relayout_slot(parked, slot, wide);
            assert_eq!(reused.as_ptr().addr() % align, 0);
            reused.as_ptr().write_bytes(0x5a, width);
            assert!(core::slice::from_raw_parts(neighbor.as_ptr(), bytes)
                .iter()
                .all(|&v| v == 0xab));
            zone.deallocate(neighbor, narrow, &SlabCallback)?;
            zone.try_reclaim_base_pages(usize::MAX, |_| panic!("live slot reclaimed"));
            assert_eq!(*reused.as_ptr().add(width - 1), 0x5a);
            zone.deallocate(reused, wide, &SlabCallback)?;
        }
        pager.reclaim_zone(&mut zone);
    }
    Ok(())
}
