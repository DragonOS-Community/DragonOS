//! A ZoneAllocator to allocate arbitrary object sizes (up to `ZoneAllocator::MAX_ALLOC_SIZE`)
//!
//! The ZoneAllocator achieves this by having many `SCAllocator`

use crate::*;

// Keep construction and slot accounting in the same order.
macro_rules! define_classes {
    ($($size:literal),+) => {
        pub(crate) const SIZE_CLASSES: &[usize] = &[$($size),+];

        macro_rules! new_zone {
            () => {
                ZoneAllocator {
                    small_slabs: [$(SCAllocator::new($size)),+],
                }
            };
        }
    };
}

define_classes!(8, 16, 32, 64, 128, 176, 208, 256, 320, 512, 1024, 1280, 2048);

/// A zone allocator for arbitrary sized allocations.
///
/// Has a bunch of `SCAllocator` and through that can serve allocation
/// requests for many different object sizes up to (MAX_SIZE_CLASSES) by selecting
/// the right `SCAllocator` for allocation and deallocation.
///
/// The allocator provides to refill functions `refill` and `refill_large`
/// to provide the underlying `SCAllocator` with more memory in case it runs out.
pub struct ZoneAllocator<'a> {
    small_slabs: [SCAllocator<'a, ObjectPage<'a>>; ZoneAllocator::MAX_BASE_SIZE_CLASSES],
}

impl<'a> Default for ZoneAllocator<'a> {
    fn default() -> ZoneAllocator<'a> {
        new_zone!()
    }
}

enum Slab {
    Base(usize),
    Unsupported,
}

impl<'a> ZoneAllocator<'a> {
    /// Maximum size which is allocated with ObjectPages (4 KiB pages).
    ///
    /// e.g. this is 4 KiB - 80 bytes of meta-data.
    pub const MAX_BASE_ALLOC_SIZE: usize = 1 << 11;

    /// How many allocators of type SCAllocator<ObjectPage> we have.
    pub const MAX_BASE_SIZE_CLASSES: usize = SIZE_CLASSES.len();

    #[cfg(feature = "unstable")]
    pub const fn new() -> ZoneAllocator<'a> {
        new_zone!()
    }

    #[cfg(not(feature = "unstable"))]
    pub fn new() -> ZoneAllocator<'a> {
        new_zone!()
    }

    /// Safe in-place growth limit when the original alignment is unknown.
    pub fn get_max_size(current_size: usize) -> Option<usize> {
        Self::slot_size(current_size, 1)
    }

    /// Slot bytes reserved for a specific allocation, excluding shared page overhead.
    pub fn allocation_size(layout: Layout) -> Option<usize> {
        Self::slot_size(layout.size(), layout.align())
    }

    /// Physical class shared by allocations of the same stride.
    #[inline]
    pub fn class_index(layout: Layout) -> Option<usize> {
        match Self::get_slab(layout.size(), layout.align()) {
            Slab::Base(i) => Some(i),
            Slab::Unsupported => None,
        }
    }

    #[inline]
    pub fn class_layout(index: usize) -> Option<Layout> {
        Layout::from_size_align(*SIZE_CLASSES.get(index)?, 1).ok()
    }

    /// Transfer a live slot to a new layout without changing its allocation bit.
    /// The new layout replaces the old one for all uses, including deallocation.
    /// No contents are initialized by the transfer.
    ///
    /// # Safety
    /// The caller exclusively owns a live slot of this allocator with layout
    /// `old`. All object borrows must have ended. Both layouts must identify
    /// the same supported class and the address must satisfy the new alignment.
    #[inline]
    pub unsafe fn relayout_slot(ptr: NonNull<u8>, old: Layout, new: Layout) -> NonNull<u8> {
        debug_assert!(Self::class_index(old).is_some());
        debug_assert_eq!(Self::class_index(old), Self::class_index(new));
        let addr = ptr.as_ptr().addr();
        debug_assert!(addr.is_multiple_of(new.align()));
        // Only the page exposed by refill covers the complete slot. The
        // incoming pointer can be derived from a narrower object borrow.
        let base = core::ptr::with_exposed_provenance_mut::<u8>(addr & !(ObjectPage::SIZE - 1));
        NonNull::new_unchecked(base.with_addr(addr))
    }

    fn slot_size(size: usize, align: usize) -> Option<usize> {
        match Self::get_slab(size, align) {
            Slab::Base(idx) => Some(SIZE_CLASSES[idx]),
            Slab::Unsupported => None,
        }
    }

    fn get_slab(size: usize, align: usize) -> Slab {
        match size {
            0..=8 => Slab::Base(0),
            9..=16 => Slab::Base(1),
            17..=32 => Slab::Base(2),
            33..=64 => Slab::Base(3),
            65..=128 => Slab::Base(4),
            // Twenty-two slots fit at the compact frame metadata stride.
            129..=176 if align <= 16 => Slab::Base(5),
            // Nineteen slots fit per page at a 16-byte aligned stride.
            177..=208 if align <= 16 => Slab::Base(6),
            129..=256 => Slab::Base(7),
            // Every slot must satisfy the requested alignment at a 320-byte stride.
            257..=320 if align <= 64 => Slab::Base(8),
            257..=512 => Slab::Base(9),
            513..=1024 => Slab::Base(10),
            // Three 1280-byte slots fit in one page and preserve 256-byte alignment.
            1025..=1280 if align <= 256 => Slab::Base(11),
            1025..=2048 => Slab::Base(12),
            _ => Slab::Unsupported,
        }
    }

    /// Reclaims empty pages by calling `dealloc` on it and removing it from the
    /// empty lists in the [`SCAllocator`].
    ///
    /// The `dealloc` function is called at most `reclaim_base_max` times for
    /// base pages, and at most `reclaim_large_max` for large pages.
    pub fn try_reclaim_base_pages<F>(&mut self, mut to_reclaim: usize, mut dealloc: F)
    where
        F: Fn(*mut ObjectPage),
    {
        for i in 0..ZoneAllocator::MAX_BASE_SIZE_CLASSES {
            let slab = &mut self.small_slabs[i];
            // reclaim的page数
            let just_reclaimed = slab.try_reclaim_pages(to_reclaim, &mut dealloc);

            to_reclaim = to_reclaim.saturating_sub(just_reclaimed);
            if to_reclaim == 0 {
                break;
            }
        }
    }

    /// Returns a snapshot of pages currently owned by all size classes.
    pub fn usage(&self) -> SlabUsage {
        let resident_pages: usize = self
            .small_slabs
            .iter()
            .map(SCAllocator::resident_pages)
            .sum();
        SlabUsage::new(resident_pages as u64 * OBJECT_PAGE_SIZE as u64)
    }
}

unsafe impl<'a> crate::Allocator<'a> for ZoneAllocator<'a> {
    /// Allocate a pointer to a block of memory described by `layout`.
    fn allocate(&mut self, layout: Layout) -> Result<NonNull<u8>, AllocationError> {
        match ZoneAllocator::get_slab(layout.size(), layout.align()) {
            Slab::Base(idx) => self.small_slabs[idx].allocate(layout),
            Slab::Unsupported => Err(AllocationError::InvalidLayout),
        }
    }

    /// Deallocates a pointer to a block of memory, which was
    /// previously allocated by `allocate`.
    ///
    /// # Arguments
    ///  * `ptr` - Address of the memory location to free.
    ///  * `layout` - Memory layout of the block pointed to by `ptr`.
    ///  * `slab_callback` - The callback function to free slab_page in buddy.
    unsafe fn deallocate(
        &mut self,
        ptr: NonNull<u8>,
        layout: Layout,
        slab_callback: &'static dyn CallBack,
    ) -> Result<(), AllocationError> {
        match ZoneAllocator::get_slab(layout.size(), layout.align()) {
            Slab::Base(idx) => {
                let r = self.small_slabs[idx].deallocate(ptr, layout);
                if let Ok(true) = r {
                    self.small_slabs[idx].try_reclaim_pages(
                        1,
                        &mut |slab_page: *mut ObjectPage| {
                            // 将slab_page归还buddy
                            slab_callback
                                .free_slab_page(slab_page as *const _ as *mut u8, ObjectPage::SIZE);
                        },
                    );
                }
                r.map(|_| ())
            }
            Slab::Unsupported => Err(AllocationError::InvalidLayout),
        }
    }

    /// Refills the SCAllocator for a given Layout with an ObjectPage.
    ///
    /// # Safety
    /// ObjectPage needs to be emtpy etc.
    unsafe fn refill(
        &mut self,
        layout: Layout,
        new_page: &'a mut ObjectPage<'a>,
    ) -> Result<(), AllocationError> {
        match ZoneAllocator::get_slab(layout.size(), layout.align()) {
            Slab::Base(idx) => {
                self.small_slabs[idx].refill(new_page);
                Ok(())
            }
            Slab::Unsupported => Err(AllocationError::InvalidLayout),
        }
    }
}

/// Resident memory currently owned by the slab allocator.
pub struct SlabUsage {
    total: u64,
}

impl SlabUsage {
    pub fn new(total: u64) -> Self {
        Self { total }
    }

    pub fn total(&self) -> u64 {
        self.total
    }
}
