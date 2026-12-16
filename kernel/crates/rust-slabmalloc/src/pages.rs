use crate::*;
use alloc::boxed::Box;
use core::mem::MaybeUninit;
use core::sync::atomic::{AtomicU64, Ordering};
/// A trait defining bitfield operations we need for tracking allocated objects within a page.
pub(crate) trait Bitfield {
    fn initialize(&mut self, for_size: usize, capacity: usize);
    fn first_fit(
        &self,
        base_addr: usize,
        layout: Layout,
        page_size: usize,
    ) -> Option<(usize, usize)>;
    fn is_allocated(&self, idx: usize) -> bool;
    fn set_bit(&self, idx: usize);
    fn clear_bit(&self, idx: usize);
    fn is_full(&self) -> bool;
    fn all_free(&self, relevant_bits: usize) -> bool;
}

/// Implementation of bit operations on u64 slices.
///
/// We allow deallocations (i.e. clearning a bit in the field)
/// from any thread. That's why the bitfield is a bunch of AtomicU64.
impl Bitfield for [AtomicU64] {
    /// Initialize the bitfield
    ///
    /// # Arguments
    ///  * `for_size`: Object size we want to allocate
    ///  * `capacity`: Maximum size of the buffer the bitmap maintains.
    ///
    /// Ensures that we only have free slots for what we can allocate
    /// within the page (by marking everything else allocated).
    fn initialize(&mut self, for_size: usize, capacity: usize) {
        // Set everything to allocated
        for bitmap in self.iter_mut() {
            *bitmap = AtomicU64::new(u64::MAX);
        }

        // Mark actual slots as free
        let relevant_bits = core::cmp::min(capacity / for_size, self.len() * 64);
        for idx in 0..relevant_bits {
            self.clear_bit(idx);
        }
    }

    /// Tries to find a free block of memory that satisfies `alignment` requirement.
    ///
    /// # Notes
    /// * We pass size here to be able to calculate the resulting address within `data`.
    #[inline(always)]
    fn first_fit(
        &self,
        base_addr: usize,
        layout: Layout,
        page_size: usize,
    ) -> Option<(usize, usize)> {
        let align_mask = layout.align() - 1;
        for (base_idx, b) in self.iter().enumerate() {
            let mut free = !b.load(Ordering::Relaxed);
            while free != 0 {
                let idx = base_idx * 64 + free.trailing_zeros() as usize;
                let offset = idx * layout.size();
                if offset > page_size - OBJECT_PAGE_METADATA_OVERHEAD - layout.size() {
                    return None;
                }

                let addr = base_addr + offset;
                if addr & align_mask == 0 {
                    return Some((idx, addr));
                }

                // For an aligned base, eligible indices are multiples of
                // alignment / gcd(alignment, stride). A period of at least
                // one word leaves only bit zero as a possible candidate,
                // and the first free bit already failed the alignment check.
                if base_addr & align_mask == 0 {
                    let shift = layout.align().trailing_zeros() - layout.size().trailing_zeros();
                    free &= match shift {
                        1 => 0x5555_5555_5555_5555,
                        2 => 0x1111_1111_1111_1111,
                        3 => 0x0101_0101_0101_0101,
                        4 => 0x0001_0001_0001_0001,
                        5 => 0x0000_0001_0000_0001,
                        _ => 0,
                    };
                } else {
                    free &= free - 1;
                }
            }
        }
        None
    }

    /// Check if the bit `idx` is set.
    #[inline(always)]
    fn is_allocated(&self, idx: usize) -> bool {
        let base_idx = idx / 64;
        let bit_idx = idx % 64;
        (self[base_idx].load(Ordering::Relaxed) & (1 << bit_idx)) > 0
    }

    /// Sets the bit number `idx` in the bit-field.
    #[inline(always)]
    fn set_bit(&self, idx: usize) {
        let base_idx = idx / 64;
        let bit_idx = idx % 64;
        self[base_idx].fetch_or(1 << bit_idx, Ordering::Relaxed);
    }

    /// Clears bit number `idx` in the bit-field.
    #[inline(always)]
    fn clear_bit(&self, idx: usize) {
        let base_idx = idx / 64;
        let bit_idx = idx % 64;
        self[base_idx].fetch_and(!(1 << bit_idx), Ordering::Relaxed);
    }

    /// Checks if we could allocate more objects of a given `alloc_size` within the
    /// `capacity` of the memory allocator.
    ///
    /// # Note
    /// The ObjectPage will make sure to mark the top-most bits as allocated
    /// for large sizes (i.e., a size 512 SCAllocator will only really need 3 bits)
    /// to track allocated objects). That's why this function can be simpler
    /// than it would need to be in practice.
    #[inline(always)]
    fn is_full(&self) -> bool {
        self.iter()
            .filter(|&x| x.load(Ordering::Relaxed) != u64::MAX)
            .count()
            == 0
    }

    /// Checks if the page has currently no allocations.
    ///
    /// This is called `all_free` rather than `is_emtpy` because
    /// we already have an is_empty fn as part of the slice.
    #[inline(always)]
    fn all_free(&self, relevant_bits: usize) -> bool {
        for (idx, bitmap) in self.iter().enumerate() {
            let checking_bit_range = (idx * 64, (idx + 1) * 64);
            if relevant_bits >= checking_bit_range.0 && relevant_bits < checking_bit_range.1 {
                // Last relevant bitmap, here we only have to check that a subset of bitmap is marked free
                // the rest will be marked full
                let bits_that_should_be_free = relevant_bits - checking_bit_range.0;
                let free_mask = (1 << bits_that_should_be_free) - 1;
                return (free_mask & bitmap.load(Ordering::Relaxed)) == 0;
            }

            if bitmap.load(Ordering::Relaxed) == 0 {
                continue;
            } else {
                return false;
            }
        }

        true
    }
}

/// This trait is used to define a page from which objects are allocated
/// in an `SCAllocator`.
///
/// The implementor of this trait needs to provide access to the page meta-data,
/// which consists of:
/// - A bitfield (to track allocations),
/// - `prev` and `next` pointers to insert the page in free lists
pub trait AllocablePage {
    /// The total size (in bytes) of the page.
    ///
    /// # Note
    /// We also assume that the address of the page will be aligned to `SIZE`.
    const SIZE: usize;

    /// Project the allocator-owned tail without borrowing any object storage.
    ///
    /// # Safety
    /// The caller must supply a live page. See SCAllocator::refill for the
    /// layout and lifetime requirements on the returned pointer.
    unsafe fn metadata(page: NonNull<Self>) -> *mut PageMetadata<Self>
    where
        Self: Sized;

    fn bitfield(&self) -> &[AtomicU64; 8];
    fn bitfield_mut(&mut self) -> &mut [AtomicU64; 8];
    fn prev(&mut self) -> &mut Rawlink<Self>
    where
        Self: core::marker::Sized;
    fn next(&mut self) -> &mut Rawlink<Self>
    where
        Self: core::marker::Sized;

    /// Returns the allocator occupancy state of this page.
    fn page_state(&self) -> PageState;
    /// Updates the state (empty/partial lists and the full count must agree).
    fn set_page_state(&mut self, state: PageState);

    /// Tries to find a free block within `data` that satisfies `alignment` requirement.
    fn first_fit(&self, layout: Layout) -> Option<(usize, usize)> {
        let base_addr = (self as *const Self as *const u8) as usize;
        self.bitfield().first_fit(base_addr, layout, Self::SIZE)
    }

    /// Tries to allocate an object within this page.
    ///
    /// Returns null when full. Direct page access requires exclusive
    /// ownership. Finish using the pointer before borrowing the page
    /// again. Use SCAllocator for multiple live objects.
    fn allocate(&mut self, layout: Layout) -> *mut u8 {
        match self.first_fit(layout) {
            Some((idx, addr)) => {
                self.bitfield().set_bit(idx);
                (self as *mut Self as *mut u8).with_addr(addr)
            }
            None => ptr::null_mut(),
        }
    }

    /// Checks if we can still allocate more objects of a given layout within the page.
    fn is_full(&self) -> bool {
        self.bitfield().is_full()
    }

    /// Checks if the page has currently no allocations.
    fn is_empty(&self, relevant_bits: usize) -> bool {
        self.bitfield().all_free(relevant_bits)
    }

    /// Deallocates a memory object within this page.
    fn deallocate(&self, ptr: NonNull<u8>, layout: Layout) -> Result<(), AllocationError> {
        release_slot(self.bitfield(), Self::SIZE, ptr, layout)
    }

    /// 统计page中还可以分配多少个object
    fn free_obj_count(&self) -> usize {
        // 统计page中还可以分配多少个object
        let mut free_obj_count = 0;

        // 遍历page中的bitfield(用来统计内存分配情况的u64数组)
        for b in self.bitfield().iter() {
            let bitval = b.load(Ordering::Relaxed);
            free_obj_count += bitval.count_zeros() as usize;
        }

        free_obj_count
    }
}

/// Allocator occupancy state; full pages are detached from the free-page lists.
#[repr(u8)]
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub enum PageState {
    Empty = 0,
    Partial = 1,
    Full = 2,
}

fn release_slot(
    bits: &[AtomicU64; 8],
    page_size: usize,
    ptr: NonNull<u8>,
    layout: Layout,
) -> Result<(), AllocationError> {
    trace!(
        "AllocablePage deallocating ptr = {:p} with {:?}",
        ptr,
        layout
    );
    let page_offset = (ptr.as_ptr() as usize) & (page_size - 1);
    assert!(page_offset.is_multiple_of(layout.size()));
    let idx = page_offset / layout.size();
    assert!(bits.is_allocated(idx), "{:p} not marked allocated?", ptr);

    bits.clear_bit(idx);
    Ok(())
}

/// Holds allocated data within a 4 KiB page.
///
/// Has a data-section where objects are allocated from
/// and a small amount of meta-data in form of a bitmap
/// to track allocations at the end of the page.
///
/// # Notes
/// An object of this type will be exactly 4 KiB.
/// It is marked `repr(C)` because we rely on a well defined order of struct
/// members (e.g., dealloc does a cast to find the bitfield).
#[repr(C)]
#[repr(align(4096))]
pub struct ObjectPage<'a> {
    /// Holds memory objects.
    #[allow(dead_code)]
    data: MaybeUninit<[u8; OBJECT_PAGE_SIZE - OBJECT_PAGE_METADATA_OVERHEAD]>,

    meta: PageMetadata<Self>,
}

/// Only this tail may be borrowed while objects are live.
#[repr(C)]
pub struct PageMetadata<P> {
    pub next: Rawlink<P>,
    pub prev: Rawlink<P>,
    pub state: PageState,
    _state_pad: [u8; 7],
    pub bitfield: [AtomicU64; 8],
}

impl<P> Default for PageMetadata<P> {
    fn default() -> Self {
        Self {
            next: Rawlink::none(),
            prev: Rawlink::none(),
            state: PageState::Empty,
            _state_pad: [0; 7],
            bitfield: core::array::from_fn(|_| AtomicU64::new(0)),
        }
    }
}

const _: () = {
    assert!(mem::size_of::<ObjectPage>() == OBJECT_PAGE_SIZE);
    assert!(mem::offset_of!(ObjectPage, meta) == OBJECT_PAGE_SIZE - OBJECT_PAGE_METADATA_OVERHEAD);
    assert!(mem::size_of::<PageMetadata<ObjectPage>>() <= OBJECT_PAGE_METADATA_OVERHEAD);
};

impl<P: AllocablePage> PageMetadata<P> {
    pub(crate) fn allocate(&self, page: NonNull<P>, layout: Layout) -> *mut u8 {
        let base = page.as_ptr().cast::<u8>();
        match self.bitfield.first_fit(base.addr(), layout, P::SIZE) {
            Some((idx, addr)) => {
                self.bitfield.set_bit(idx);
                base.with_addr(addr)
            }
            None => ptr::null_mut(),
        }
    }

    pub(crate) fn release(&self, ptr: NonNull<u8>, layout: Layout) -> Result<(), AllocationError> {
        release_slot(&self.bitfield, P::SIZE, ptr, layout)
    }

    #[cfg(test)]
    pub(crate) fn links(&self) -> (usize, usize) {
        (self.prev.p.addr(), self.next.p.addr())
    }
}

impl<'a> ObjectPage<'a> {
    pub fn new() -> Box<ObjectPage<'a>> {
        Self::try_new()
            .unwrap_or_else(|_| alloc::alloc::handle_alloc_error(Layout::new::<ObjectPage<'a>>()))
    }

    /// Allocate a slab page without aborting when its backing allocation fails.
    pub fn try_new() -> Result<Box<ObjectPage<'a>>, alloc::alloc::AllocError> {
        Ok(Self::init_boxed(Box::<ObjectPage<'a>>::try_new_uninit()?))
    }

    /// Initialize already allocated storage without recursively allocating a page.
    pub fn init_boxed(mut page: Box<MaybeUninit<Self>>) -> Box<Self> {
        unsafe {
            // The data area is intentionally uninitialized object storage.  It
            // is wrapped in MaybeUninit so constructing ObjectPage is sound;
            // initialize only the allocator metadata that refill() consumes.
            // Doing this in place avoids both a 4 KiB stack temporary and a
            // redundant full-page clear on the slab refill hot path.
            let raw = page.as_mut_ptr();
            ptr::addr_of_mut!((*raw).meta).write(PageMetadata::default());
            page.assume_init()
        }
    }
}

// These needs some more work to be really safe...
unsafe impl Send for ObjectPage<'_> {}
unsafe impl Sync for ObjectPage<'_> {}

impl AllocablePage for ObjectPage<'_> {
    const SIZE: usize = OBJECT_PAGE_SIZE;

    unsafe fn metadata(page: NonNull<Self>) -> *mut PageMetadata<Self> {
        ptr::addr_of_mut!((*page.as_ptr()).meta)
    }

    fn bitfield(&self) -> &[AtomicU64; 8] {
        &self.meta.bitfield
    }
    fn bitfield_mut(&mut self) -> &mut [AtomicU64; 8] {
        &mut self.meta.bitfield
    }

    fn prev(&mut self) -> &mut Rawlink<Self> {
        &mut self.meta.prev
    }

    fn next(&mut self) -> &mut Rawlink<Self> {
        &mut self.meta.next
    }

    fn page_state(&self) -> PageState {
        self.meta.state
    }

    fn set_page_state(&mut self, state: PageState) {
        self.meta.state = state;
    }
}

impl<'a> Default for ObjectPage<'a> {
    fn default() -> ObjectPage<'a> {
        unsafe { mem::MaybeUninit::zeroed().assume_init() }
    }
}

impl fmt::Debug for ObjectPage<'_> {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        write!(f, "ObjectPage")
    }
}

/// Intrusive list of owned pages. Links retain the original page provenance.
/// Live objects may be accessed concurrently, so only project the metadata.
pub(crate) struct PageList<'a, P: AllocablePage> {
    pub(crate) head: Option<NonNull<P>>,
    pub(crate) elements: usize,
    pages: core::marker::PhantomData<&'a mut P>,
}

// List mutation requires exclusive allocator access, as with the original
// borrow supplied at refill. Shared access never grants mutable page access.
unsafe impl<P: AllocablePage + Send> Send for PageList<'_, P> {}
unsafe impl<P: AllocablePage + Sync> Sync for PageList<'_, P> {}

impl<'a, P: AllocablePage> PageList<'a, P> {
    pub(crate) const fn new() -> Self {
        Self {
            head: None,
            elements: 0,
            pages: core::marker::PhantomData,
        }
    }

    pub(crate) fn iter(&self) -> impl Iterator<Item = NonNull<P>> + '_ {
        core::iter::successors(self.head, |&p| {
            // Every linked node is owned until it is detached.
            unsafe { NonNull::new((*P::metadata(p)).next.p) }
        })
        .take(self.elements)
    }

    /// The caller must own this detached page for the list's lifetime.
    pub(crate) unsafe fn insert_front(&mut self, page: NonNull<P>) {
        let meta = &mut *P::metadata(page);
        meta.prev = Rawlink::none();
        meta.next.p = self.head.map_or(ptr::null_mut(), NonNull::as_ptr);
        if let Some(head) = self.head {
            (*P::metadata(head)).prev.p = page.as_ptr();
        }
        self.head = Some(page);
        self.elements += 1;
    }

    /// The caller must supply a member of this list.
    pub(crate) unsafe fn remove_from_list(&mut self, page: NonNull<P>) {
        let meta = &mut *P::metadata(page);
        let prev = meta.prev.p;
        let next = meta.next.p;
        if let Some(p) = NonNull::new(prev) {
            (*P::metadata(p)).next.p = next;
        } else {
            self.head = NonNull::new(next);
        }
        if let Some(n) = NonNull::new(next) {
            (*P::metadata(n)).prev.p = prev;
        }
        meta.prev = Rawlink::none();
        meta.next = Rawlink::none();
        self.elements -= 1;
    }

    pub(crate) fn pop(&mut self) -> Option<NonNull<P>> {
        let page = self.head?;
        // The head belongs to this list.
        unsafe {
            self.remove_from_list(page);
        }
        Some(page)
    }

    #[cfg(test)]
    pub(crate) fn contains(&self, s: *const P) -> bool {
        self.iter().any(|p| ptr::eq(p.as_ptr(), s))
    }
}

/// A nullable link to another page.
pub struct Rawlink<T> {
    p: *mut T,
}

impl<T> Default for Rawlink<T> {
    fn default() -> Self {
        Self::none()
    }
}

impl<T> Rawlink<T> {
    pub(crate) fn none() -> Self {
        Self { p: ptr::null_mut() }
    }
}
