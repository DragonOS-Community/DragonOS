use slabmalloc::{ObjectPage, SCAllocator};
use std::alloc::Layout;
use std::ptr::NonNull;

#[test]
fn live_object_survives_list_transitions() {
    fn check_traits<T: Send + Sync>() {}
    check_traits::<SCAllocator<ObjectPage>>();
    let layout = Layout::from_size_align(1024, 8).unwrap();
    let mut slabs = SCAllocator::new(layout.size());
    for _ in 0..2 {
        unsafe { slabs.refill(Box::leak(ObjectPage::new())) };
    }

    let first = slabs.allocate(layout).unwrap();
    // Keep an exclusive slice alive across mutations of both page lists.
    unsafe { first.as_ptr().write_bytes(0xa5, layout.size()) };
    let live = unsafe { std::slice::from_raw_parts_mut(first.as_ptr(), layout.size()) };
    let second = slabs.allocate(layout).unwrap();
    let third = slabs.allocate(layout).unwrap();
    let neighbor = slabs.allocate(layout).unwrap();

    // Reinsert the full page, then unlink its neighbor and reclaim it.
    unsafe {
        slabs.deallocate(second, layout).unwrap();
        slabs.deallocate(neighbor, layout).unwrap();
    }
    assert_eq!(
        slabs.try_reclaim_pages(2, &mut |page| unsafe {
            drop(Box::from_raw(page));
        }),
        1
    );

    live[0] = 0x5a;
    let replacement = slabs.allocate(layout).unwrap();
    assert_eq!(replacement, second);
    unsafe {
        replacement.as_ptr().write_bytes(0xff, layout.size());
        slabs.deallocate(third, layout).unwrap();
        slabs.deallocate(replacement, layout).unwrap();
    }
    assert_eq!(live[0], 0x5a);
    assert!(live[1..].iter().all(|&b| b == 0xa5));

    // Free through a pointer derived from the object borrow.
    let narrow = NonNull::from(live).cast::<u8>();
    unsafe { slabs.deallocate(narrow, layout).unwrap() };
    assert_eq!(
        slabs.try_reclaim_pages(2, &mut |page| unsafe {
            drop(Box::from_raw(page));
        }),
        1
    );
}

#[test]
fn direct_page_returns_writable_storage() {
    use slabmalloc::AllocablePage;
    let mut page = ObjectPage::new();
    let object = page.allocate(Layout::new::<u64>());
    assert!(!object.is_null());
    unsafe {
        object.cast::<u64>().write(123);
        assert_eq!(object.cast::<u64>().read(), 123);
    }
}
