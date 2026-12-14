//! A SCAllocator that can allocate fixed size objects.

use crate::*;

/// A genius(?) const min()
///
/// # What this does
/// * create an array of the two elements you want to choose between
/// * create an arbitrary boolean expression
/// * cast said expresison to a usize
/// * use that value to index into the array created above
///
/// # Source
/// https://stackoverflow.com/questions/53619695/calculating-maximum-value-of-a-set-of-constant-expressions-at-compile-time
#[cfg(feature = "unstable")]
const fn cmin(a: usize, b: usize) -> usize {
    [a, b][(a > b) as usize]
}

/// The boring variant of min (not const).
#[cfg(not(feature = "unstable"))]
fn cmin(a: usize, b: usize) -> usize {
    core::cmp::min(a, b)
}

/// A slab allocator allocates elements of a fixed size.
///
/// It keeps empty and partial pages in lists, and counts full pages.
///
///  * `empty_slabs`: Is a list of pages that the SCAllocator maintains, but
///    has 0 allocations in them, these can be given back to a requestor in case
///    of reclamation.
///  * `slabs`: A list of pages partially allocated and still have room for more.
///  * `full_count`: Full pages have no free objects and need no list membership.
///
/// On allocation we allocate memory from `slabs`, however if the list is empty
/// we try to reclaim a page from `empty_slabs` before we return with an out-of-memory
/// error. A page that becomes full leaves the partial list until its first free.
///
/// On deallocation a full page becomes partial or empty; a partial page may
/// become empty. The object pointer identifies its page without searching a list.
///
/// If an allocation returns `OutOfMemory` a client using SCAllocator can refill
/// it using the `refill` function.
pub struct SCAllocator<'a, P: AllocablePage> {
    /// Maximum possible allocation size for this `SCAllocator`.
    pub(crate) size: usize,
    /// Keeps track of succeeded allocations.
    pub(crate) allocation_count: usize,
    /// max objects per page
    pub(crate) obj_per_page: usize,
    /// List of empty ObjectPages (nothing allocated in these).
    pub(crate) empty_slabs: PageList<'a, P>,
    /// List of partially used ObjectPage (some objects allocated but pages are not full).
    pub(crate) slabs: PageList<'a, P>,
    /// Full pages remain owned, but are absent from the allocation/reclaim lists.
    pub(crate) full_count: usize,
    /// Free objects count
    pub(crate) free_obj_count: usize,
    /// Maximum free objects num for this `SCAllocator`.
    pub(crate) free_limit: usize,
}

/// Creates an instance of a scallocator, we do this in a macro because we
/// re-use the code in const and non-const functions
macro_rules! new_sc_allocator {
    ($size:expr) => {{
        let obj_per_page = cmin((P::SIZE - OBJECT_PAGE_METADATA_OVERHEAD) / $size, 8 * 64);
        SCAllocator {
            size: $size,
            allocation_count: 0,
            obj_per_page,
            empty_slabs: PageList::new(),
            slabs: PageList::new(),
            full_count: 0,
            // TODO: 优化free_limit的计算（当前简单取 2 * obj_per_page）
            free_limit: 2 * obj_per_page,
            free_obj_count: 0,
        }
    }};
}

impl<'a, P: AllocablePage> SCAllocator<'a, P> {
    /// Create a new SCAllocator.
    #[cfg(feature = "unstable")]
    pub const fn new(size: usize) -> SCAllocator<'a, P> {
        new_sc_allocator!(size)
    }

    #[cfg(not(feature = "unstable"))]
    pub fn new(size: usize) -> SCAllocator<'a, P> {
        new_sc_allocator!(size)
    }

    /// Returns the maximum supported object size of this allocator.
    pub fn size(&self) -> usize {
        self.size
    }

    /// Returns the number of backing pages currently owned by this allocator.
    ///
    /// Every page is empty, partial or full, including detached full pages.
    pub(crate) fn resident_pages(&self) -> usize {
        self.empty_slabs.elements + self.slabs.elements + self.full_count
    }

    /// The page is detached and owned by this allocator. Only its tail
    /// participates in a transition, even when other slots are still live.
    unsafe fn attach(&mut self, page: NonNull<P>, state: PageState) {
        (*P::metadata(page)).state = state;
        match state {
            PageState::Partial => self.slabs.insert_front(page),
            PageState::Empty => self.empty_slabs.insert_front(page),
            PageState::Full => self.full_count += 1,
        }
    }

    /// Tries to allocate a block of memory with respect to the `layout`.
    /// Searches within already allocated slab pages, if no suitable spot is found
    /// will try to use a page from the empty page list.
    ///
    /// # Arguments
    ///  * `sc_layout`: This is not the original layout but adjusted for the
    ///    SCAllocator size (>= original).
    fn try_allocate_from_pagelist(&mut self, sc_layout: Layout) -> *mut u8 {
        let found = self.slabs.iter().find_map(|page| {
            // The list remains borrowed for the search. No metadata borrow
            // survives removal of a newly full page.
            let meta = unsafe { &*P::metadata(page) };
            let ptr = meta.allocate(page, sc_layout);
            NonNull::new(ptr).map(|p| (page, p, meta.bitfield.is_full()))
        });
        let Some((page, object, full)) = found else {
            return ptr::null_mut();
        };
        if full {
            // The search above found this page in the partial list.
            unsafe {
                self.slabs.remove_from_list(page);
                self.attach(page, PageState::Full);
            }
        }
        self.allocation_count += 1;
        object.as_ptr()
    }

    pub fn try_reclaim_pages<F>(&mut self, to_reclaim: usize, dealloc: &mut F) -> usize
    where
        F: FnMut(*mut P),
    {
        let mut reclaimed = 0;
        while reclaimed < to_reclaim {
            if let Some(page) = self.empty_slabs.pop() {
                dealloc(page.as_ptr());
                reclaimed += 1;
            } else {
                break;
            }
        }

        self.free_obj_count = self
            .free_obj_count
            .saturating_sub(reclaimed * self.obj_per_page);

        reclaimed
    }

    /// Refill the SCAllocator
    ///
    /// # Safety
    /// Transfer an empty, exclusively owned page until it is reclaimed.
    /// P::SIZE must be its power-of-two size and alignment. P::metadata
    /// must project its initialized, disjoint tail within the reserved
    /// overhead, without borrowing the data region. The projection must
    /// remain valid and stable through all list and bitmap operations.
    pub unsafe fn refill(&mut self, page: &'a mut P) {
        page.bitfield_mut()
            .initialize(self.size, P::SIZE - OBJECT_PAGE_METADATA_OVERHEAD);
        let page = NonNull::from(page);
        // Detached full pages are later located by address. A pointer
        // supplied to deallocate may only cover a single object.
        let address = page.as_ptr().expose_provenance();
        assert_eq!(address % P::SIZE, 0);
        self.attach(page, PageState::Empty);
        self.free_obj_count += self.obj_per_page;
    }

    /// Allocates a block of memory descriped by `layout`.
    ///
    /// Returns a pointer to a valid region of memory or an
    /// AllocationError.
    ///
    /// The function may also move around pages between lists
    /// (empty -> partial or partial -> full).
    pub fn allocate(&mut self, layout: Layout) -> Result<NonNull<u8>, AllocationError> {
        trace!(
            "SCAllocator({}) is trying to allocate {:?}",
            self.size,
            layout
        );
        assert!(layout.size() <= self.size);
        assert!(self.size <= (P::SIZE - OBJECT_PAGE_METADATA_OVERHEAD));
        let new_layout = unsafe { Layout::from_size_align_unchecked(self.size, layout.align()) };
        assert!(new_layout.size() >= layout.size());

        let ptr = {
            // Try to allocate from partial slabs,
            // if we fail check if we have empty pages and allocate from there
            let ptr = self.try_allocate_from_pagelist(new_layout);
            if ptr.is_null() && self.empty_slabs.head.is_some() {
                // Re-try allocation in empty page
                let empty_page = self.empty_slabs.pop().expect("We checked head.is_some()");
                debug_assert!(!self.empty_slabs.contains(empty_page.as_ptr()));
                // pop transfers the detached page to this allocation.
                let meta = unsafe { &*P::metadata(empty_page) };
                let ptr = meta.allocate(empty_page, new_layout);
                debug_assert!(!ptr.is_null(), "Allocation must have succeeded here.");
                let state = if meta.bitfield.is_full() {
                    PageState::Full
                } else {
                    PageState::Partial
                };
                unsafe { self.attach(empty_page, state) };
                self.allocation_count += 1;
                ptr
            } else {
                ptr
            }
        };

        let res = NonNull::new(ptr).ok_or(AllocationError::OutOfMemory);

        if !ptr.is_null() {
            trace!(
                "SCAllocator({}) allocated ptr=0x{:x}",
                self.size,
                ptr as usize
            );
            self.free_obj_count -= 1;
        }

        res
    }

    /// Deallocates a previously allocated `ptr` described by `Layout`.
    ///
    /// May return an error in case an invalid `layout` is provided.
    /// The function may also move internal slab pages between lists partial -> empty
    /// or full -> partial lists.
    /// # Safety
    /// The pointer must identify a live allocation from this allocator
    /// with the supplied layout. All object borrows must have ended.
    pub unsafe fn deallocate(
        &mut self,
        ptr: NonNull<u8>,
        layout: Layout,
    ) -> Result<bool, AllocationError> {
        assert!(layout.size() <= self.size);
        assert!(self.size <= (P::SIZE - OBJECT_PAGE_METADATA_OVERHEAD));
        trace!(
            "SCAllocator({}) is trying to deallocate ptr = {:p} layout={:?} P.size= {}",
            self.size,
            ptr,
            layout,
            P::SIZE
        );

        // Recover the page exposed at refill, independent of the bounds
        // of a caller's object reference.
        let addr = ptr.as_ptr().addr() & !(P::SIZE - 1);
        let page = NonNull::new_unchecked(ptr::with_exposed_provenance_mut::<P>(addr));
        let new_layout = Layout::from_size_align_unchecked(self.size, layout.align());
        let meta = &*P::metadata(page);
        let old_state = meta.state;
        meta.release(ptr, new_layout)?;
        self.free_obj_count += 1;
        let is_empty_after_dealloc = meta.bitfield.all_free(self.obj_per_page);

        match old_state {
            PageState::Full => {
                self.full_count -= 1;
                self.attach(
                    page,
                    if is_empty_after_dealloc {
                        PageState::Empty
                    } else {
                        PageState::Partial
                    },
                );
            }
            PageState::Partial if is_empty_after_dealloc => {
                self.slabs.remove_from_list(page);
                self.attach(page, PageState::Empty);
            }
            PageState::Partial => {}
            PageState::Empty => unreachable!("released object from an empty page"),
        }

        Ok(is_empty_after_dealloc && self.free_obj_count >= self.free_limit)
    }
}
