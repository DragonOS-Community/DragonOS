use alloc::{boxed::Box, string::ToString, vec::Vec};
use core::{
    fmt::{self, Debug, Error, Formatter},
    hash::{Hash, Hasher},
    marker::PhantomData,
    mem,
    ops::{Add, ControlFlow},
    sync::atomic::{compiler_fence, AtomicUsize, Ordering},
};
use system_error::SystemError;
use unified_init::macros::unified_init;

use super::allocation::MemoryAllocationError;
use super::page_lru::{PageLru, PreparedPageLruCapacity};
pub(crate) use super::page_rmap::PageMapping;
use super::page_rmap::PageVmaSet;
use crate::libs::resource_wait::{ResourceMutex, ResourceMutexGuard};
use alloc::sync::{Arc, Weak};
use hashbrown::{HashMap, HashSet};
use log::{error, info};

use crate::{
    arch::{mm::LockedFrameAllocator, MMArch},
    cgroup::memory::{
        accounting::KernelByteKind,
        object::{ObjectAccount, ObjectCharge},
        protection::{NoioContention, ProtectionSnapshot},
        ChargeFailure, MemoryAccount, MemoryCharge, MemoryKind, MemoryStat,
    },
    filesystem::{
        page_cache::{
            async_writeback_progress_snapshot, list_page_caches, PageCache,
            PageCacheReclaimMapOutcome,
        },
        vfs::FilePrivateData,
    },
    init::initcall::INITCALL_CORE,
    libs::{
        mutex::Mutex,
        rwsem::{
            ResourceReadGuard, ResourceRwSem, ResourceUpgradeableGuard, ResourceWriteGuard, RwSem,
        },
    },
    mm::page_cache_stats as pc_stats,
    process::{ProcessControlBlock, ProcessManager},
};

use super::{
    allocator::page_frame::{
        deallocate_page_frames, FrameAllocationRequest, FrameAllocator, FramePlacement,
        PageFrameCount, PhysPageFrame,
    },
    syscall::ProtFlags,
    ucontext::LockedVMA,
    MemoryManagementArch, PageTableKind, PhysAddr, VirtAddr,
};

pub(crate) mod access;
#[cfg(all(feature = "mm_selftest", target_arch = "x86_64"))]
pub(crate) mod compaction_selftest;
#[cfg(all(feature = "mm_selftest", target_arch = "x86_64"))]
pub(crate) mod placement_selftest;
pub(crate) mod reclaim_wait;
pub(crate) mod retirement;
pub(crate) use retirement::retire_unmapped_page;
#[cfg(target_arch = "x86_64")]
pub(crate) mod migration;

pub const PAGE_4K_SHIFT: usize = 12;
#[allow(dead_code)]
pub const PAGE_2M_SHIFT: usize = 21;
pub const PAGE_1G_SHIFT: usize = 30;

pub const PAGE_4K_SIZE: usize = 1 << PAGE_4K_SHIFT;

/// 全局物理页信息管理器
pub static mut PAGE_MANAGER: Option<ResourceMutex<PageManager>> = None;

// PageManager retains the intrinsically unevictable frame for the kernel lifetime.
// The physical address is published only after zeroing and registration.
#[cfg(target_arch = "x86_64")]
static ZERO_PAGE: AtomicUsize = AtomicUsize::new(usize::MAX);

#[cfg(target_arch = "x86_64")]
pub(crate) fn init_zero_page() {
    if let Ok(batch) = allocate_registered_intrinsic_unevictable_pages_exact(PageFrameCount::ONE) {
        let address = batch.start_paddr();
        batch.commit();
        ZERO_PAGE.store(address.data(), Ordering::Release);
    }
}

#[inline]
pub(super) fn zero_page() -> Option<PhysAddr> {
    #[cfg(target_arch = "x86_64")]
    {
        let address = ZERO_PAGE.load(Ordering::Acquire);
        (address != usize::MAX).then(|| PhysAddr::new(address))
    }
    #[cfg(not(target_arch = "x86_64"))]
    None
}

#[inline]
pub(crate) fn is_zero_page(address: PhysAddr) -> bool {
    zero_page() == Some(address)
}

/// 初始化PAGE_MANAGER
pub fn page_manager_init() {
    info!("page_manager_init");
    let page_manager = ResourceMutex::new(PageManager::new());

    compiler_fence(Ordering::SeqCst);
    unsafe { PAGE_MANAGER = Some(page_manager) };
    compiler_fence(Ordering::SeqCst);

    info!("page_manager_init done");
}

pub fn page_manager_lock() -> ResourceMutexGuard<'static, PageManager> {
    unsafe { ResourceMutexGuard::lock(PAGE_MANAGER.as_ref().unwrap()) }
}

pub(crate) fn try_page_manager_lock() -> Option<ResourceMutexGuard<'static, PageManager>> {
    unsafe { ResourceMutexGuard::try_lock(PAGE_MANAGER.as_ref()?) }
}

/// Maximum number of page identities changed while holding a global page
/// registry lock. This bounds work by element count; HashMap growth itself is
/// not a hard real-time operation.
const PAGE_MANAGER_BULK_BATCH: usize = 64;

/// Release an allocator-owned physical range as aligned buddy blocks.
///
/// The range may be a non-power-of-two suffix of a larger allocation. Splitting
/// it into the largest aligned blocks avoids both invalid buddy frees and an
/// O(n) one-frame-at-a-time teardown.
unsafe fn free_aligned_frame_range_with_allocator(
    allocator: &mut dyn FrameAllocator,
    mut start: PhysAddr,
    mut pages: usize,
) {
    while pages != 0 {
        let pfn = start.data() / MMArch::PAGE_SIZE;
        let alignment_pages = if pfn == 0 {
            usize::MAX
        } else {
            1usize << pfn.trailing_zeros()
        };
        let length_pages = 1usize << (usize::BITS - 1 - pages.leading_zeros());
        let block_pages = alignment_pages.min(length_pages);
        allocator.free(start, PageFrameCount::new(block_pages));
        start = PhysAddr::new(start.data() + block_pages * MMArch::PAGE_SIZE);
        pages -= block_pages;
    }
}

unsafe fn free_aligned_frame_range(start: PhysAddr, pages: usize) {
    free_aligned_frame_range_with_allocator(&mut LockedFrameAllocator, start, pages);
}

/// Owns the part of a raw buddy allocation not yet transferred to `Page`.
#[derive(Debug)]
struct RawFrameExtent {
    next: PhysAddr,
    remaining: usize,
}

impl RawFrameExtent {
    fn trim_to(&mut self, requested: usize) {
        debug_assert!(requested <= self.remaining);
        let tail = self.remaining - requested;
        if tail != 0 {
            let tail_start = PhysAddr::new(self.next.data() + requested * MMArch::PAGE_SIZE);
            unsafe { free_aligned_frame_range(tail_start, tail) };
            self.remaining = requested;
        }
    }
}

impl Drop for RawFrameExtent {
    fn drop(&mut self) {
        if self.remaining != 0 {
            unsafe { free_aligned_frame_range(self.next, self.remaining) };
        }
    }
}

/// An ordinary allocation is transferred one frame at a time into InnerPage.
/// Until transfer, every error returns the untouched suffix to its allocator.
struct PendingPageFrames<'a> {
    allocator: &'a mut dyn FrameAllocator,
    next: PhysAddr,
    remaining: usize,
}

impl PendingPageFrames<'_> {
    fn transfer_one(&mut self) -> PhysAddr {
        debug_assert!(self.remaining != 0);
        let frame = self.next;
        self.next = PhysAddr::new(frame.data() + MMArch::PAGE_SIZE);
        self.remaining -= 1;
        frame
    }
}

impl Drop for PendingPageFrames<'_> {
    fn drop(&mut self) {
        if self.remaining != 0 {
            unsafe {
                free_aligned_frame_range_with_allocator(self.allocator, self.next, self.remaining)
            };
        }
    }
}

/// Owns one exact physically-contiguous allocation after raw construction.
///
/// Every `Page` created from the run pins this object. The final pin returns
/// the run as aligned buddy blocks, avoiding one global allocator lock per
/// 4-KiB page while still delaying reuse until all transient page references
/// have disappeared.
#[derive(Debug)]
struct ContiguousFrameOwner {
    // Field order is significant: free the physical run before uncharging.
    _frames: RawFrameExtent,
    memory_charge: Option<MemoryCharge>,
}

/// Registered, zeroed, intrinsically unevictable pages awaiting adoption by a
/// private PageCache. Until `commit`, this guard owns PageManager membership
/// and rolls it back by page identity on every failure path.
pub struct ManagedPageBatch {
    start_paddr: PhysAddr,
    pages: Vec<Arc<Page>>,
    registered: usize,
    committed: bool,
}

impl ManagedPageBatch {
    pub fn start_paddr(&self) -> PhysAddr {
        self.start_paddr
    }

    pub fn pages(&self) -> &[Arc<Page>] {
        &self.pages
    }

    pub(crate) fn commit(mut self) {
        self.committed = true;
    }
}

impl Drop for ManagedPageBatch {
    fn drop(&mut self) {
        if !self.committed && self.registered != 0 {
            detach_pages_from_manager_batched(self.pages[..self.registered].iter());
            self.registered = 0;
        }
    }
}

/// Allocate an exact user-visible run of zeroed Normal/PG_UNEVICTABLE pages.
/// Slow allocation, zeroing, and `Arc<Page>` construction happen outside the
/// global PageManager lock; only identity registration is performed there in
/// bounded batches.
pub fn allocate_registered_intrinsic_unevictable_pages_exact(
    requested: PageFrameCount,
) -> Result<ManagedPageBatch, SystemError> {
    allocate_registered_intrinsic_unevictable_pages_exact_inner(requested, None)
}

#[cfg(all(feature = "mm_selftest", target_arch = "x86_64"))]
/// Consume a reservation made before taking any page/cache publication locks.
/// The entire exact run stays charged until its last physical owner disappears.
pub(crate) fn allocate_charged_intrinsic_unevictable_pages_exact(
    requested: PageFrameCount,
    kind: MemoryKind,
    charge: MemoryCharge,
) -> Result<ManagedPageBatch, SystemError> {
    if charge.kind() != kind || !PageType::Normal.accepts_memory_kind(kind) {
        return Err(SystemError::EINVAL);
    }
    allocate_registered_intrinsic_unevictable_pages_exact_inner(requested, Some(charge))
}

fn allocate_registered_intrinsic_unevictable_pages_exact_inner(
    requested: PageFrameCount,
    mut charge: Option<MemoryCharge>,
) -> Result<ManagedPageBatch, SystemError> {
    let requested_pages = requested.data();
    if requested_pages == 0 {
        return Err(SystemError::EINVAL);
    }
    let allocator_pages = requested_pages
        .checked_next_power_of_two()
        .ok_or(SystemError::ENOMEM)?;
    if charge
        .as_ref()
        .is_some_and(|charge| charge.pages() < allocator_pages as u64)
    {
        return Err(SystemError::EINVAL);
    }

    let (start_paddr, actual) = unsafe {
        LockedFrameAllocator
            .allocate_request(data_frame_request(
                PageFrameCount::new(allocator_pages),
                charge.as_ref(),
            ))
            .ok_or(SystemError::ENOMEM)?
    };
    let mut raw = RawFrameExtent {
        next: start_paddr,
        remaining: actual.data(),
    };
    // FrameAllocator does not promise that an implementation returns at least
    // the requested extent. Validate before zeroing or trimming so a short
    // allocation cannot become an out-of-bounds write or arithmetic underflow.
    if raw.remaining < requested_pages {
        return Err(SystemError::ENOMEM);
    }
    if charge
        .as_ref()
        .is_some_and(|charge| charge.pages() < raw.remaining as u64)
    {
        return Err(SystemError::ENOMEM);
    }
    let mut pages = Vec::new();
    pages
        .try_reserve_exact(requested_pages)
        .map_err(|_| SystemError::ENOMEM)?;
    let bytes = requested_pages
        .checked_mul(MMArch::PAGE_SIZE)
        .ok_or(SystemError::ENOMEM)?;
    let vaddr = unsafe { MMArch::phys_2_virt(start_paddr) }.ok_or(SystemError::EFAULT)?;

    // Zero before PageManager/PageCache publication so recycled kernel data is
    // never observable through a userspace mapping.
    unsafe { MMArch::write_bytes(vaddr, 0, bytes) };
    raw.trim_to(requested_pages);

    if let Some(charge) = charge.as_mut() {
        // Only exact user-visible frames remain physically allocated now.
        drop(charge.split_off(charge.pages() - requested_pages as u64)?);
    }

    let extent_owner = Arc::try_new(ContiguousFrameOwner {
        _frames: raw,
        memory_charge: charge,
    })
    .map_err(|_| SystemError::ENOMEM)?;

    for index in 0..requested_pages {
        let paddr = PhysAddr::new(start_paddr.data() + index * MMArch::PAGE_SIZE);
        pages.push(Page::try_new_with_contiguous_owner(
            paddr,
            PageType::Normal,
            PageFlags::PG_UNEVICTABLE,
            extent_owner.clone(),
        )?);
    }

    let mut batch = ManagedPageBatch {
        start_paddr,
        pages,
        registered: 0,
        committed: false,
    };
    while batch.registered < batch.pages.len() {
        let end = (batch.registered + PAGE_MANAGER_BULK_BATCH).min(batch.pages.len());
        let chunk = &batch.pages[batch.registered..end];
        {
            let mut manager = page_manager_lock();
            manager
                .phys2page
                .try_reserve(chunk.len())
                .map_err(|_| SystemError::ENOMEM)?;
            if chunk
                .iter()
                .any(|page| manager.phys2page.contains(&page.phys_address()))
            {
                return Err(SystemError::EEXIST);
            }
            for page in chunk {
                assert!(manager.phys2page.insert(RegisteredPage(page.clone())));
            }
        }
        batch.registered = end;
    }
    Ok(batch)
}

/// Remove pinned pages from PageManager only when the registered identity is
/// the expected `Arc<Page>`. Removed manager references are released after the
/// global lock; callers retain their own page references for the whole call.
pub fn detach_pages_from_manager_batched<'a>(pages: impl IntoIterator<Item = &'a Arc<Page>>) {
    let mut pages = pages.into_iter();
    let mut removed: [Option<Arc<Page>>; PAGE_MANAGER_BULK_BATCH] = core::array::from_fn(|_| None);
    loop {
        let mut count = 0;
        let mut exhausted = false;
        {
            let mut manager = page_manager_lock();
            while count < PAGE_MANAGER_BULK_BATCH {
                let Some(page) = pages.next() else {
                    exhausted = true;
                    break;
                };
                removed[count] = manager.remove_page_if_same(page);
                count += 1;
            }
        }
        for slot in &mut removed[..count] {
            drop(slot.take());
        }
        if exhausted {
            break;
        }
    }
}

/// Identity-safe, bounded counterpart for the global page reclaimer registry.
pub fn detach_pages_from_reclaimer_batched<'a>(pages: impl IntoIterator<Item = &'a Arc<Page>>) {
    let mut pages = pages.into_iter();
    let mut removed: [Option<Arc<Page>>; PAGE_MANAGER_BULK_BATCH] = core::array::from_fn(|_| None);
    loop {
        let mut count = 0;
        let mut exhausted = false;
        {
            let mut reclaimer = page_reclaimer_lock();
            while count < PAGE_MANAGER_BULK_BATCH {
                let Some(page) = pages.next() else {
                    exhausted = true;
                    break;
                };
                // This is terminal retirement, not temporary unevictable
                // reclassification. Even a previously off-list page must lose
                // its reclaim eligibility before releasing the terminal owner.
                removed[count] = Some(
                    reclaimer
                        .remove_page_if_same(page)
                        .unwrap_or_else(|| page.clone()),
                );
                count += 1;
            }
        }
        for slot in &mut removed[..count] {
            if let Some(page) = slot.take() {
                finish_lru_retirement(page);
            }
        }
        if exhausted {
            break;
        }
    }
}

/// No reclaimer/manager/cache guard may be held here: the page lock sleeps.
/// Retirement detaches statistics immediately even when an external Arc pins
/// the physical frame until later. Temporary unevictable classification keeps
/// the original node and never uses this terminal helper.
fn finish_lru_retirement(page: Arc<Page>) {
    page.write().remove_flags(PageFlags::PG_LRU);
    drop(page);
}

// 物理页管理器
/// Allocate and publish one ordinary data page with no allocation or physical
/// OOM retry under either registry mutex. Cache membership is a later commit.
fn data_frame_request(
    count: PageFrameCount,
    charge: Option<&MemoryCharge>,
) -> FrameAllocationRequest {
    if charge.is_some_and(|receipt| {
        matches!(
            receipt.kind(),
            MemoryKind::Anon | MemoryKind::File | MemoryKind::Shmem
        )
    }) {
        FrameAllocationRequest::user(count, PhysAddr::new(usize::MAX))
    } else {
        FrameAllocationRequest::kernel(count, PhysAddr::new(usize::MAX))
    }
}

pub(crate) fn allocate_registered_data_page(
    page_type: PageType,
    flags: PageFlags,
    charge: Option<MemoryCharge>,
) -> Result<Arc<Page>, SystemError> {
    allocate_registered_data_page_typed(page_type, flags, charge)
        .map_err(MemoryAllocationError::into_errno)
}

/// Preserve physical pressure until the cache caller reaches its lock-free
/// recovery boundary. Legacy fault callers retain their original errno API.
pub(crate) fn allocate_registered_data_page_typed(
    page_type: PageType,
    flags: PageFlags,
    charge: Option<MemoryCharge>,
) -> Result<Arc<Page>, MemoryAllocationError> {
    let request = data_frame_request(PageFrameCount::ONE, charge.as_ref());
    allocate_registered_data_page_initialized_with_request(
        page_type,
        flags,
        charge,
        |_| Ok(()),
        request,
    )
}

/// Copy before publication: the source Arc pins its frame without a registry
/// guard, and no observer can obtain a half-initialized destination page.
pub(crate) fn copy_registered_normal_page(
    source: &Arc<Page>,
    charge: MemoryCharge,
) -> Result<Arc<Page>, SystemError> {
    copy_registered_normal_page_typed(source, charge, PageFlags::empty())
        .map_err(MemoryAllocationError::into_errno)
}

pub(crate) fn copy_registered_normal_page_typed(
    source: &Arc<Page>,
    charge: MemoryCharge,
    flags: PageFlags,
) -> Result<Arc<Page>, MemoryAllocationError> {
    allocate_registered_data_page_initialized_typed(
        PageType::Normal,
        flags,
        Some(charge),
        #[cfg(all(feature = "mm_frame_stats", target_arch = "x86_64"))]
        crate::mm::allocator::frame_stats::Source::Cow,
        |destination| {
            let source_guard = source.read();
            let src = unsafe { MMArch::phys_2_virt(source_guard.phys_address()) }
                .ok_or(SystemError::EFAULT)?;
            let dst = unsafe { MMArch::phys_2_virt(destination) }.ok_or(SystemError::EFAULT)?;
            unsafe {
                (dst.data() as *mut u8)
                    .copy_from_nonoverlapping(src.data() as *const u8, MMArch::PAGE_SIZE);
            }
            Ok(())
        },
    )
}

pub(crate) fn allocate_registered_data_page_initialized(
    page_type: PageType,
    flags: PageFlags,
    charge: Option<MemoryCharge>,
    #[cfg(all(feature = "mm_frame_stats", target_arch = "x86_64"))]
    source: crate::mm::allocator::frame_stats::Source,
    initialize: impl FnOnce(PhysAddr) -> Result<(), SystemError>,
) -> Result<Arc<Page>, SystemError> {
    allocate_registered_data_page_initialized_typed(
        page_type,
        flags,
        charge,
        #[cfg(all(feature = "mm_frame_stats", target_arch = "x86_64"))]
        source,
        initialize,
    )
    .map_err(MemoryAllocationError::into_errno)
}

pub(crate) fn allocate_registered_data_page_initialized_typed(
    page_type: PageType,
    flags: PageFlags,
    charge: Option<MemoryCharge>,
    #[cfg(all(feature = "mm_frame_stats", target_arch = "x86_64"))]
    source: crate::mm::allocator::frame_stats::Source,
    initialize: impl FnOnce(PhysAddr) -> Result<(), SystemError>,
) -> Result<Arc<Page>, MemoryAllocationError> {
    let request = data_frame_request(PageFrameCount::ONE, charge.as_ref());
    #[cfg(all(feature = "mm_frame_stats", target_arch = "x86_64"))]
    let request = request.with_source(source);
    allocate_registered_data_page_initialized_with_request(
        page_type, flags, charge, initialize, request,
    )
}

fn reclaim_io_backing(
    kind: MemoryKind,
    noio: bool,
    level: super::allocator::reserve::ReserveLevel,
) -> bool {
    kind == MemoryKind::File
        && noio
        && matches!(
            level,
            super::allocator::reserve::ReserveLevel::Reclaim
                | super::allocator::reserve::ReserveLevel::Writeback
        )
}

#[cfg(feature = "mm_selftest")]
pub(crate) fn reclaim_io_admission_selftest() -> bool {
    use super::allocator::reserve::{kernel_level, with_reclaim_reserve, ReserveLevel};
    let initial = kernel_level();
    let noio_only = {
        let _noio = crate::cgroup::memory::io::MemoryIoScope::enter_noio();
        !reclaim_io_backing(
            MemoryKind::File,
            crate::cgroup::memory::io::noio_active(),
            kernel_level(),
        )
    };
    let scoped = with_reclaim_reserve(|| {
        let without_io = !reclaim_io_backing(MemoryKind::File, false, kernel_level());
        let _noio = crate::cgroup::memory::io::MemoryIoScope::enter_noio();
        without_io
            && reclaim_io_backing(
                MemoryKind::File,
                crate::cgroup::memory::io::noio_active(),
                kernel_level(),
            )
            && !reclaim_io_backing(MemoryKind::Anon, true, kernel_level())
            && !reclaim_io_backing(MemoryKind::Shmem, true, kernel_level())
    });
    matches!(initial, ReserveLevel::Kernel)
        && noio_only
        && scoped
        && matches!(kernel_level(), ReserveLevel::Kernel)
        && !reclaim_io_backing(MemoryKind::File, true, ReserveLevel::OomExit)
        && scan_visit_budget_selftest()
        && crate::mm::fault_recovery::budget_selftest()
        && crate::mm::allocation::recovery_selftest()
}

/// Only PageCache's File path may identify a necessary stacked-I/O backing
/// page. Ordinary data births (including nested anonymous faults) never use
/// this exception; charging and the physical publication transaction are shared.
pub(crate) fn allocate_registered_file_cache_page(
    page_type: PageType,
    flags: PageFlags,
    charge: MemoryCharge,
) -> Result<Arc<Page>, MemoryAllocationError> {
    if !matches!(&page_type, PageType::File(_)) || charge.kind() != MemoryKind::File {
        return Err(SystemError::EINVAL.into());
    }
    let request = if reclaim_io_backing(
        charge.kind(),
        crate::cgroup::memory::io::noio_active(),
        super::allocator::reserve::kernel_level(),
    ) {
        FrameAllocationRequest::kernel(PageFrameCount::ONE, PhysAddr::new(usize::MAX))
    } else {
        FrameAllocationRequest::user(PageFrameCount::ONE, PhysAddr::new(usize::MAX))
    };
    #[cfg(all(feature = "mm_frame_stats", target_arch = "x86_64"))]
    let request = request.with_source(crate::mm::allocator::frame_stats::Source::File);
    allocate_registered_data_page_initialized_with_request(
        page_type,
        flags,
        Some(charge),
        |_| Ok(()),
        request,
    )
}

fn registered_data_placement(
    page_type: &PageType,
    flags: PageFlags,
    charged: bool,
) -> FramePlacement {
    if cfg!(target_arch = "x86_64")
        && charged
        && !flags.contains(PageFlags::PG_UNEVICTABLE)
        && matches!(page_type, PageType::Normal | PageType::File(_))
    {
        FramePlacement::Movable
    } else {
        FramePlacement::Unmovable
    }
}

fn allocate_registered_data_page_initialized_with_request(
    page_type: PageType,
    flags: PageFlags,
    charge: Option<MemoryCharge>,
    initialize: impl FnOnce(PhysAddr) -> Result<(), SystemError>,
    request: FrameAllocationRequest,
) -> Result<Arc<Page>, MemoryAllocationError> {
    if charge
        .as_ref()
        .is_some_and(|charge| charge.pages() != 1 || !page_type.accepts_memory_kind(charge.kind()))
    {
        return Err(SystemError::EINVAL.into());
    }
    // Only this registered single-page path has the audited data lifecycle.
    // Raw/contiguous/legacy-manager callers keep their original default. This
    // preference never substitutes for migration's live pin/rmap/cache checks.
    let request = request.with_placement(registered_data_placement(
        &page_type,
        flags,
        charge.is_some(),
    ));
    // Production anonymous/COW/uprobe-private and file/shmem cache births
    // carry their data receipt. Uncharged permanent/selftest pages and kernel
    // backing keep Kernel admission; reserve authority never upgrades User.
    let paddr = unsafe {
        LockedFrameAllocator
            .allocate_request(request)
            .map(|(paddr, _)| paddr)
            .ok_or(MemoryAllocationError::Physical)?
    };
    let mut raw = RawFrameExtent {
        next: paddr,
        remaining: 1,
    };
    let vaddr = unsafe { MMArch::phys_2_virt(paddr) }.ok_or(SystemError::EFAULT)?;
    unsafe { MMArch::write_bytes(vaddr, 0, MMArch::PAGE_SIZE) };
    initialize(paddr)?;
    // The constructor takes ownership on success AND Arc allocation failure.
    raw.remaining = 0;
    let page = Page::try_new_with_charge_typed(paddr, page_type, flags, charge)?;
    // Check spare capacity in the publication transaction. Only a full
    // index needs capacity prepared after dropping the publication guards.
    let mut manager_capacity: Option<HashSet<RegisteredPage>> = None;
    let mut lru_capacity: Option<PreparedPageLruCapacity> = None;
    loop {
        let mut retired_manager = None;
        let mut retired_lru = None;
        let result = {
            let mut manager = page_manager_lock();
            let mut reclaimer = if flags.contains(PageFlags::PG_LRU) {
                Some(page_reclaimer_lock())
            } else {
                None
            };
            if manager.phys2page.contains(&paddr)
                || reclaimer
                    .as_ref()
                    .is_some_and(|reclaimer| reclaimer.lru.peek(&paddr).is_some())
            {
                Some(Err(SystemError::EEXIST))
            } else {
                retired_manager = manager.install_capacity(&mut manager_capacity);
                if let Some(reclaimer) = reclaimer.as_mut() {
                    if reclaimer.lru.len() == reclaimer.lru.capacity()
                        && lru_capacity
                            .as_ref()
                            .is_some_and(|table| table.capacity() > reclaimer.lru.len())
                    {
                        retired_lru =
                            Some(reclaimer.lru.install_capacity(lru_capacity.take().unwrap()));
                    }
                }
                if manager.phys2page.len() == manager.phys2page.capacity()
                    || reclaimer
                        .as_ref()
                        .is_some_and(|reclaimer| reclaimer.lru.len() == reclaimer.lru.capacity())
                {
                    None // Prepare capacity outside the registry locks.
                } else {
                    assert!(manager.phys2page.insert(RegisteredPage(page.clone())));
                    if let Some(reclaimer) = reclaimer.as_mut() {
                        reclaimer
                            .lru
                            .insert_prepared(paddr, &page)
                            .expect("preflighted page LRU insertion failed");
                    }
                    Some(Ok(()))
                }
            }
        };
        // Empty retired backing tables and unused proposals are real heap
        // owners. Never release them while either registry guard is live.
        drop(retired_lru);
        drop(retired_manager);
        drop(lru_capacity.take());
        drop(manager_capacity.take());
        match result {
            Some(Ok(())) => return Ok(page),
            Some(Err(error)) => return Err(error.into()),
            None => {
                manager_capacity = prepare_manager_capacity()?;
                if flags.contains(PageFlags::PG_LRU) {
                    lru_capacity = prepare_lru_capacity()?;
                }
            }
        }
    }
}

fn prepare_manager_capacity() -> Result<Option<HashSet<RegisteredPage>>, SystemError> {
    let len = {
        let manager = page_manager_lock();
        if manager.phys2page.len() < manager.phys2page.capacity() {
            return Ok(None);
        }
        manager.phys2page.len()
    };
    let target = len
        .checked_mul(2)
        .and_then(|doubled| len.checked_add(1).map(|needed| doubled.max(needed)))
        .ok_or(SystemError::ENOMEM)?;
    let mut prepared = HashSet::new();
    if prepared.try_reserve(target).is_err() {
        // A competing creator may have supplied capacity during preparation.
        let manager = page_manager_lock();
        if manager.phys2page.len() < manager.phys2page.capacity() {
            return Ok(None);
        }
        return Err(SystemError::ENOMEM);
    }
    Ok(Some(prepared))
}

fn prepare_lru_capacity() -> Result<Option<PreparedPageLruCapacity>, SystemError> {
    let len = {
        let reclaimer = page_reclaimer_lock();
        if reclaimer.lru.len() < reclaimer.lru.capacity() {
            return Ok(None);
        }
        reclaimer.lru.len()
    };
    match PreparedPageLruCapacity::new(len, 1) {
        Ok(prepared) => Ok(Some(prepared)),
        Err(error) => {
            let reclaimer = page_reclaimer_lock();
            if reclaimer.lru.len() < reclaimer.lru.capacity() {
                Ok(None)
            } else {
                Err(error)
            }
        }
    }
}

#[cfg(target_arch = "x86_64")]
const COMPACTION_DISCOVERY_BUCKETS: usize = 256;

/// Bounded candidate discovery for the explicit DMA recovery service.
/// Only physical identities leave this short registry/Page observation; a
/// later migration must obtain its own single source Arc and revalidate it.
#[cfg(target_arch = "x86_64")]
pub(crate) fn compaction_candidate(
    cursor: &mut usize,
    min: PhysAddr,
    max: PhysAddr,
) -> Result<Option<PhysAddr>, SystemError> {
    let manager = try_page_manager_lock().ok_or(SystemError::EAGAIN_OR_EWOULDBLOCK)?;
    let table = manager.phys2page.raw_table();
    let buckets = table.buckets();
    if buckets == 0 {
        *cursor = 0;
        return Ok(None);
    }
    *cursor %= buckets;
    for _ in 0..buckets.min(COMPACTION_DISCOVERY_BUCKETS) {
        let index = *cursor;
        *cursor = (index + 1) % buckets;
        // The registry mutex keeps both occupancy and the borrowed bucket
        // stable. No raw pointer or table borrow is retained after it drops.
        let (RegisteredPage(page), ()) = unsafe {
            if !table.is_bucket_full(index) {
                continue;
            }
            table.bucket(index).as_ref()
        };
        // Off-domain pages do not consume this call's single returned identity.
        let physical = page.phys_address();
        if physical < min || physical > max {
            continue;
        }
        // A fixed-frame access owner already prevents isolation. This is only
        // a discovery hint; migration must still win its atomic admission CAS.
        if page.access_state.load(Ordering::Acquire) != 0 {
            continue;
        }
        let Some(data) = page.try_read() else {
            continue;
        };
        if !data.individually_owns_frame()
            || data.backing_lifetime_pins != 0
            || data.intrinsic_unevictable
            || data.flags.intersects(
                PageFlags::PG_RESERVED
                    | PageFlags::PG_SLAB
                    | PageFlags::PG_HEAD
                    | PageFlags::PG_PRIVATE
                    | PageFlags::PG_UNEVICTABLE
                    | PageFlags::PG_WRITEBACK,
            )
            || !matches!(data.page_type, PageType::Normal | PageType::File(_))
            || (data.map_count() == 0 && matches!(data.page_type, PageType::Normal))
        {
            continue;
        }
        return Ok(Some(physical));
    }
    Ok(None)
}

/// A registered page keeps its physical identity for its entire lifetime.
/// Migration transfers the contents to a different Page after unregistering
/// the source. Hashing and borrowed lookups never acquire the inner page lock.
struct RegisteredPage(Arc<Page>);

impl core::borrow::Borrow<PhysAddr> for RegisteredPage {
    fn borrow(&self) -> &PhysAddr {
        &self.0.phys_addr
    }
}

impl Hash for RegisteredPage {
    fn hash<H: Hasher>(&self, state: &mut H) {
        self.0.phys_addr.hash(state);
    }
}

impl PartialEq for RegisteredPage {
    fn eq(&self, other: &Self) -> bool {
        self.0.phys_addr == other.0.phys_addr
    }
}

impl Eq for RegisteredPage {}

pub struct PageManager {
    phys2page: HashSet<RegisteredPage>,
}

impl PageManager {
    pub fn new() -> Self {
        Self {
            phys2page: HashSet::new(),
        }
    }

    /// Leave stale proposals with the caller and return retired storage so
    /// both can be dropped after releasing the registry guards.
    fn install_capacity(
        &mut self,
        proposal: &mut Option<HashSet<RegisteredPage>>,
    ) -> Option<HashSet<RegisteredPage>> {
        let len = self.phys2page.len();
        if len < self.phys2page.capacity() || proposal.as_ref()?.capacity() <= len {
            return None;
        }
        let mut table = proposal.take().unwrap();
        assert!(table.is_empty());
        // Rehashing reads scattered Page objects. Give each prefetch a
        // small head start without duplicating ownership or allocating.
        const WINDOW: usize = 16;
        let mut pending = [const { None }; WINDOW];
        for (index, entry) in self.phys2page.drain().enumerate() {
            #[cfg(target_arch = "x86_64")]
            crate::arch::mm::cache::prefetch_read(&entry.0.phys_addr);
            #[cfg(not(target_arch = "x86_64"))]
            core::intrinsics::prefetch_read_data::<_, 3>(&entry.0.phys_addr);
            // All entries come from one set and the destination was empty.
            if let Some(ready) = pending[index % WINDOW].replace(entry) {
                table.insert_unique_unchecked(ready);
            }
        }
        for entry in pending.into_iter().flatten() {
            table.insert_unique_unchecked(entry);
        }
        assert_eq!(table.len(), len);
        Some(mem::replace(&mut self.phys2page, table))
    }

    #[allow(dead_code)]
    pub fn contains(&self, paddr: &PhysAddr) -> bool {
        self.phys2page.contains(paddr)
    }

    /// The caller holds the page-table edit lock and must retain this
    /// registry guard through the PTE update. Pins and pending TLB gathers
    /// own additional references, so a single rmap alone is insufficient.
    pub(crate) fn exclusive_cow_copy(
        &self,
        phys: PhysAddr,
        vma: &Arc<LockedVMA>,
        addr: VirtAddr,
    ) -> bool {
        let Some(registered) = self.phys2page.get(&phys) else {
            return false;
        };
        let page = &registered.0;
        if !Arc::is_unique(page) || page.access_state.load(Ordering::Acquire) != 0 {
            return false;
        }
        let Some(data) = page.try_read() else {
            return false;
        };
        let unique = matches!(data.page_type(), PageType::Normal)
            && data.flags.contains(PageFlags::PG_COW_COPY)
            && data.backing_lifetime_pins == 0
            && data.map_count() == 1
            && data
                .mappings()
                .any(|m| Arc::ptr_eq(&m.vma, vma) && m.page_address() == addr);
        unique
    }

    /// Unlike get(), this does not lock or promote the LRU under pressure.
    pub(crate) fn get_registered(&self, paddr: &PhysAddr) -> Option<Arc<Page>> {
        self.phys2page.get(paddr).map(|entry| entry.0.clone())
    }

    pub fn get(&mut self, paddr: &PhysAddr) -> Option<Arc<Page>> {
        if let Some(p) = page_reclaimer_lock().get(paddr) {
            return Some(p);
        }
        self.get_registered(paddr)
    }

    pub fn get_unwrap(&mut self, paddr: &PhysAddr) -> Arc<Page> {
        if let Some(p) = page_reclaimer_lock().get(paddr) {
            return p;
        }
        self.get_registered(paddr)
            .unwrap_or_else(|| panic!("Phys Page not found, {:?}", paddr))
    }

    fn insert(&mut self, page: &Arc<Page>) -> Result<Arc<Page>, SystemError> {
        let phys = page.phys_address();
        if !self.phys2page.contains(&phys) {
            assert!(self.phys2page.insert(RegisteredPage(page.clone())));
            Ok(page.clone())
        } else {
            log::error!("phys page: {phys:?} already exists.");
            Err(SystemError::EINVAL)
        }
    }

    pub fn remove_page(&mut self, paddr: &PhysAddr) -> Option<Arc<Page>> {
        self.phys2page.take(paddr).map(|entry| entry.0)
    }

    pub(crate) fn remove_page_if_same(&mut self, expected: &Arc<Page>) -> Option<Arc<Page>> {
        let paddr = expected.phys_address();
        let current = self.phys2page.get(&paddr)?;
        if !Arc::ptr_eq(&current.0, expected) {
            return None;
        }
        self.remove_page(&paddr)
    }

    /// # 创建一个新页面并加入管理器
    ///
    /// ## 参数
    ///
    /// - `shared`: 是否共享
    /// - `page_type`: 页面类型
    /// - `flags`: 页面标志
    /// - `allocator`: 物理页帧分配器
    ///
    /// ## 返回值
    ///
    /// - `Ok(Arc<Page>)`: 新页面
    /// - `Err(SystemError)`: 错误码
    pub fn create_one_page(
        &mut self,
        page_type: PageType,
        flags: PageFlags,
        allocator: &mut dyn FrameAllocator,
    ) -> Result<Arc<Page>, SystemError> {
        self.create_pages(page_type, flags, allocator, PageFrameCount::ONE)?
            .1
            .first()
            .ok_or(SystemError::ENOMEM)
            .cloned()
    }

    /// # 创建新页面并加入管理器
    ///
    /// ## 参数
    ///
    /// - `shared`: 是否共享
    /// - `page_type`: 页面类型
    /// - `flags`: 页面标志
    /// - `allocator`: 物理页帧分配器
    /// - `count`: 页面数量
    ///
    /// PG_LRU pages must use `allocate_registered_data_page`: callers already
    /// hold this manager guard and cannot prepare fallible LRU capacity here.
    /// This API rejects PG_LRU before invoking the frame allocator.
    ///
    /// ## 返回值
    ///
    /// - `Ok((PhysAddr, Vec<Arc<Page>>))`: 页面起始物理地址，新页面集合
    /// - `Err(SystemError)`: 错误码
    pub fn create_pages(
        &mut self,
        page_type: PageType,
        flags: PageFlags,
        allocator: &mut dyn FrameAllocator,
        count: PageFrameCount,
    ) -> Result<(PhysAddr, Vec<Arc<Page>>), SystemError> {
        self.create_pages_inner(page_type, flags, allocator, count, None)
    }

    fn create_pages_inner(
        &mut self,
        page_type: PageType,
        flags: PageFlags,
        allocator: &mut dyn FrameAllocator,
        count: PageFrameCount,
        mut charge: Option<MemoryCharge>,
    ) -> Result<(PhysAddr, Vec<Arc<Page>>), SystemError> {
        let requested = count.data();
        // Eligible pages require the unlocked birth/capacity preparation API.
        // This caller-owned manager guard cannot provide that protocol.
        if flags.contains(PageFlags::PG_LRU) {
            return Err(SystemError::EINVAL);
        }
        if requested == 0 {
            return Err(SystemError::EINVAL);
        }
        compiler_fence(Ordering::SeqCst);
        let (start_paddr, count) = unsafe {
            allocator
                .allocate_request(data_frame_request(count, charge.as_ref()))
                .ok_or(SystemError::ENOMEM)?
        };
        compiler_fence(Ordering::SeqCst);
        let mut frames = PendingPageFrames {
            allocator,
            next: start_paddr,
            remaining: count.data(),
        };
        if count.data() < requested {
            return Err(SystemError::ENOMEM);
        }
        let bytes = MMArch::PAGE_SIZE
            .checked_mul(count.data())
            .ok_or(SystemError::ENOMEM)?;
        if charge
            .as_ref()
            .is_some_and(|charge| charge.pages() < count.data() as u64)
        {
            return Err(SystemError::ENOMEM);
        }

        let mut ret: Vec<Arc<Page>> = Vec::new();
        if ret.try_reserve_exact(count.data()).is_err()
            || self.phys2page.try_reserve(count.data()).is_err()
        {
            return Err(SystemError::ENOMEM);
        }

        unsafe {
            let vaddr = MMArch::phys_2_virt(start_paddr).ok_or(SystemError::EFAULT)?;
            MMArch::write_bytes(vaddr, 0, bytes);
        }

        for _ in 0..count.data() {
            let page_charge = match charge.as_mut() {
                Some(charge) => Some(charge.split_off(1)?),
                None => None,
            };
            let paddr = frames.transfer_one();
            let page = match Page::try_new_with_charge(paddr, page_type.clone(), flags, page_charge)
            {
                Ok(page) => page,
                Err(err) => {
                    self.rollback_created_pages(ret);
                    return Err(err);
                }
            };
            if let Err(e) = self.insert(&page) {
                ret.push(page);
                self.rollback_created_pages(ret);
                return Err(e);
            }
            ret.push(page);
        }
        Ok((start_paddr, ret))
    }

    fn rollback_created_pages(&mut self, pages: Vec<Arc<Page>>) {
        for page in pages {
            drop(self.remove_page_if_same(&page));
            drop(page_reclaimer_lock().remove_page_if_same(&page));
        }
    }

    pub fn copy_page_as_normal(
        &mut self,
        old_phys: &PhysAddr,
        allocator: &mut dyn FrameAllocator,
    ) -> Result<Arc<Page>, SystemError> {
        self.copy_page_with_type(old_phys, allocator, Some(PageType::Normal), None)
    }

    fn copy_page_with_type(
        &mut self,
        old_phys: &PhysAddr,
        allocator: &mut dyn FrameAllocator,
        page_type: Option<PageType>,
        charge: Option<MemoryCharge>,
    ) -> Result<Arc<Page>, SystemError> {
        let old_page = self.get(old_phys).ok_or(SystemError::EINVAL)?;
        self.phys2page
            .try_reserve(1)
            .map_err(|_| SystemError::ENOMEM)?;
        let paddr = unsafe {
            allocator
                .allocate_request(data_frame_request(PageFrameCount::ONE, charge.as_ref()))
                .map(|(paddr, _)| paddr)
                .ok_or(SystemError::ENOMEM)?
        };

        assert!(!self.contains(&paddr), "phys page: {paddr:?} already exist");

        let normal_copy = matches!(page_type, Some(PageType::Normal));
        // copy always takes ownership of paddr, even on validation/Arc errors.
        let page = Page::copy(old_page.read(), paddr, page_type, charge)?;
        if normal_copy {
            let mut guard = page.write();
            guard.clear_mapping_unevictable_source_for_cow();
        }

        self.insert(&page)?;

        Ok(page)
    }
}

pub static mut PAGE_RECLAIMER: Option<ResourceMutex<PageReclaimer>> = None;

pub fn page_reclaimer_init() {
    info!("page_reclaimer_init");
    let page_reclaimer = ResourceMutex::new(PageReclaimer::new());

    compiler_fence(Ordering::SeqCst);
    unsafe { PAGE_RECLAIMER = Some(page_reclaimer) };
    compiler_fence(Ordering::SeqCst);

    info!("page_reclaimer_init done");
}

/// 页面回收线程
static mut PAGE_RECLAIMER_THREAD: Option<Arc<ProcessControlBlock>> = None;

/// 页面回收线程初始化函数
#[unified_init(INITCALL_CORE)]
fn page_reclaimer_thread_init() -> Result<(), SystemError> {
    let closure = crate::process::kthread::KernelThreadClosure::StaticEmptyClosure((
        &(page_reclaim_thread as fn() -> i32),
        (),
    ));
    let pcb = crate::process::kthread::KernelThreadMechanism::create_and_run(
        closure,
        "page_reclaim".to_string(),
    )
    .ok_or("")
    .expect("create tty_refresh thread failed");
    unsafe {
        PAGE_RECLAIMER_THREAD = Some(pcb);
    }
    Ok(())
}

/// 页面回收线程执行的函数
fn page_reclaim_thread() -> i32 {
    let waits = reclaim_wait::ReclaimWait::new();
    loop {
        // Observe pressure before capacity so a concurrent edge prevents sleep.
        let pressure_epoch = reclaim_wait::pressure_epoch();
        let mut pressure = LockedFrameAllocator::pressure_snapshot();
        // Periodic dirty writeback alone should leave reusable mappings intact.
        if crate::net::socket::buffer::cache::drain_under_pressure(pressure) {
            pressure = LockedFrameAllocator::pressure_snapshot();
        }
        if pressure.total_deficit() != 0 && crate::mm::allocator::slab::drain_spares() {
            pressure = LockedFrameAllocator::pressure_snapshot();
        }
        let page_to_free = pressure.total_deficit();
        if page_to_free != 0 {
            let writeback_generation = async_writeback_progress_snapshot();
            // 分离选择和回收阶段，避免长时间持有页面回收器锁导致与
            // page_manager/page_cache 的锁顺序反转。
            let progress = PageReclaimer::try_shrink_global(
                PageFrameCount::new(page_to_free),
                4096,
                Some(pressure),
            )
            .unwrap_or_default();
            if progress.reclaimed == 0 {
                // Any no-progress pass must yield: dirty pages may need an
                // asynchronous writeback completion, while mapped,
                // unevictable, or otherwise busy pages cannot be reclaimed by
                // immediately draining the same LRU again.  If there is no
                // writeback to wait for, use a bounded retry backoff.
                if progress.dirty_seen == 0
                    || !waits.wait_for_writeback_progress(writeback_generation)
                {
                    waits.pause_us(1_000, pressure_epoch);
                }
            }
        } else {
            // The VFS flusher owns periodic writeback. Retain the pressure
            // watchdog without scanning the file LRU on an idle guest.
            waits.pause_us(5_000_000, pressure_epoch);
        }
    }
}

/// 获取页面回收器
pub fn page_reclaimer_lock() -> ResourceMutexGuard<'static, PageReclaimer> {
    unsafe { ResourceMutexGuard::lock(PAGE_RECLAIMER.as_ref().unwrap()) }
}

pub(crate) fn try_page_reclaimer_lock() -> Option<ResourceMutexGuard<'static, PageReclaimer>> {
    unsafe { ResourceMutexGuard::try_lock(PAGE_RECLAIMER.as_ref()?) }
}

/// Physical eligibility for one reclaim operation. Ordinary reclaim accepts
/// all RAM; constrained allocations count only whole pages they can reach.
/// This is separate from protection quotas and the visited-candidate budget.
#[derive(Clone, Copy)]
struct ReclaimFilter {
    zones: Option<crate::mm::allocator::watermark::ZonePressureSnapshot>,
    max: PhysAddr,
}

impl ReclaimFilter {
    const fn all() -> Self {
        Self {
            zones: None,
            max: PhysAddr::MAX,
        }
    }

    fn allows(self, physical: PhysAddr) -> bool {
        physical
            .data()
            .checked_add(MMArch::PAGE_SIZE - 1)
            .is_some_and(|last| last <= self.max.data())
            && self.zones.is_none_or(|zones| zones.needs_reclaim(physical))
    }
}

/// 页面回收器
pub struct PageReclaimer {
    lru: PageLru,
    writeback_cursor: usize,
}

#[derive(Clone, Copy, Debug, Default)]
pub struct ReclaimProgress {
    pub reclaimed: usize,
    pub detached: usize,
    pub scanned: usize,
    pub dirty_seen: usize,
    pub writeback_scheduled: usize,
    /// Candidate slots examined, including busy and ineligible pages.
    pub visited: usize,
    /// LRU size at this scan's start; never summed across passes/batches.
    pub inventory: usize,
}

/// One pass owns both its remaining visits and whether per-priority quotas
/// apply. An unlimited pass stays unlimited after consuming candidate slots.
struct ReclaimVisitBudget {
    remaining: usize,
    finite: bool,
}

fn priority_visit_budget(remaining: usize, inventory: usize, priority: u32, finite: bool) -> usize {
    if finite {
        remaining.min((inventory >> priority).max(1))
    } else {
        remaining
    }
}

#[cfg(feature = "mm_selftest")]
fn scan_visit_budget_selftest() -> bool {
    // Use the production quota calculation on the formerly starving 49K LRU.
    let mut remaining = 2048usize;
    let mut deepest = 12;
    for priority in (0..=12).rev() {
        let quota = priority_visit_budget(remaining, 49_152, priority, true);
        if quota != 0 {
            deepest = priority;
        }
        remaining = remaining.saturating_sub(quota);
    }
    let mut progress = ReclaimProgress {
        visited: 2,
        inventory: 49_152,
        ..Default::default()
    };
    progress.accumulate(ReclaimProgress {
        visited: 3,
        inventory: usize::MAX,
        ..Default::default()
    });
    deepest < 12
        && remaining == 0
        && progress.visited == 5
        && progress.inventory == 49_152
        && priority_visit_budget(usize::MAX, 49_152, 12, false) == usize::MAX
        && priority_visit_budget(1, 0, 12, true) == 1
        && priority_visit_budget(0, usize::MAX, 0, true) == 0
}

impl ReclaimProgress {
    fn accumulate(&mut self, other: Self) {
        self.reclaimed = self.reclaimed.saturating_add(other.reclaimed);
        self.detached = self.detached.saturating_add(other.detached);
        self.scanned = self.scanned.saturating_add(other.scanned);
        self.visited = self.visited.saturating_add(other.visited);
        self.dirty_seen = self.dirty_seen.saturating_add(other.dirty_seen);
        self.writeback_scheduled = self
            .writeback_scheduled
            .saturating_add(other.writeback_scheduled);
    }
}

impl PageReclaimer {
    pub fn new() -> Self {
        Self {
            lru: PageLru::new(),
            writeback_cursor: 0,
        }
    }

    pub fn get(&mut self, paddr: &PhysAddr) -> Option<Arc<Page>> {
        self.lru.get(paddr).cloned()
    }

    pub(crate) fn contains_page(&self, page: &Arc<Page>) -> bool {
        self.lru
            .peek(&page.phys_address())
            .is_some_and(|current| Arc::ptr_eq(current, page))
    }

    /// A real access hint, separate from registry identity lookups.
    pub(crate) fn mark_accessed(&mut self, paddr: &PhysAddr) {
        self.lru.promote(paddr);
    }

    pub fn remove_page(&mut self, paddr: &PhysAddr) -> Option<Arc<Page>> {
        self.lru.pop(paddr)
    }

    pub(crate) fn remove_page_if_same(&mut self, expected: &Arc<Page>) -> Option<Arc<Page>> {
        let paddr = expected.phys_address();
        let current = self.lru.peek(&paddr)?;
        if !Arc::ptr_eq(current, expected) {
            return None;
        }
        self.lru.pop(&paddr)
    }

    /// lru链表缩减（对外接口，内部自行获取/释放回收器锁）
    /// 分两阶段：
    /// 1) 持有回收器锁，保留原节点并取得固定容量候选快照；
    /// 2) 释放回收器锁后，逐个执行写回与回收，避免锁顺序反转。
    pub fn shrink_list(count: PageFrameCount) -> ReclaimProgress {
        // Both production callers run after task/cgroup initialization and
        // outside MM/resource locks. Registration preallocates this snapshot,
        // so exhausted heap capacity cannot silently disable global reclaim.
        let root = crate::cgroup::cgroup_root_node().memory_account();
        let mut lease = crate::cgroup::memory::protection::global_snapshot(&root);
        crate::mm::allocator::reserve::with_reclaim_reserve(|| {
            Self::shrink_with_protection(
                lease.get_mut(),
                count,
                true,
                false,
                usize::MAX,
                ReclaimFilter::all(),
            )
        })
    }

    /// Reclaim a single batch of clean, unmapped pages without waiting for
    /// writeback or acquiring other address spaces. Use the existing scan
    /// workspace and respect memory protection even under physical pressure.
    pub(crate) fn try_shrink_global_noio() -> Option<ReclaimProgress> {
        let root = crate::cgroup::cgroup_root_node().memory_account();
        let mut lease = crate::cgroup::memory::protection::try_global_snapshot(&root)?;
        Some(Self::shrink_with_protection(
            lease.get_mut(),
            PageFrameCount::new(64),
            true,
            true,
            4096,
            ReclaimFilter::all(),
        ))
    }

    /// Global physical pressure uses a shared visited-candidate budget across
    /// all priorities and the memory.low retry, independently of pages freed.
    /// None means another scan owns the preallocated workspace.
    pub(crate) fn try_shrink_global(
        count: PageFrameCount,
        visits: usize,
        zones: Option<crate::mm::allocator::watermark::ZonePressureSnapshot>,
    ) -> Option<ReclaimProgress> {
        Self::scan_global(count, visits, zones, PhysAddr::MAX)
    }

    /// As above, but only reclaim complete pages below an inclusive physical
    /// limit. Unreachable candidates still consume the shared visit budget;
    /// they cannot satisfy the goal or trigger unrelated writeback.
    pub(crate) fn try_shrink_global_below(
        count: PageFrameCount,
        visits: usize,
        zones: Option<crate::mm::allocator::watermark::ZonePressureSnapshot>,
        max: PhysAddr,
    ) -> Option<ReclaimProgress> {
        // Cached mappings may span zones. Do not credit them to a restricted scan.
        crate::net::socket::buffer::cache::drain();
        Self::scan_global(count, visits, zones, max)
    }

    fn scan_global(
        count: PageFrameCount,
        visits: usize,
        zones: Option<crate::mm::allocator::watermark::ZonePressureSnapshot>,
        max: PhysAddr,
    ) -> Option<ReclaimProgress> {
        let root = crate::cgroup::cgroup_root_node().memory_account();
        let mut lease = crate::cgroup::memory::protection::try_global_snapshot(&root)?;
        let filter = ReclaimFilter { zones, max };
        Some(crate::mm::allocator::reserve::with_reclaim_reserve(|| {
            Self::shrink_with_protection(lease.get_mut(), count, true, false, visits, filter)
        }))
    }

    /// Protection/topology preparation happens before taking any resource
    /// lock. A second pass may consume low reserves, but never min reserves.
    pub(crate) fn shrink_account(
        account: &Arc<MemoryAccount>,
        count: PageFrameCount,
    ) -> Result<ReclaimProgress, SystemError> {
        let mut protection = ProtectionSnapshot::new(account)?;
        Ok(crate::mm::allocator::reserve::with_reclaim_reserve(|| {
            Self::shrink_with_protection(
                &mut protection,
                count,
                false,
                false,
                usize::MAX,
                ReclaimFilter::all(),
            )
        }))
    }

    /// A stacked I/O caller may retain filesystem/cache/MM locks. Only try
    /// retirement of already clean, unmapped pages; never unmap or write back.
    pub(crate) fn shrink_account_noio(
        account: &Arc<MemoryAccount>,
        count: PageFrameCount,
    ) -> Result<ReclaimProgress, SystemError> {
        let mut protection = ProtectionSnapshot::new(account)?;
        Ok(Self::shrink_noio(&mut protection, count))
    }

    /// NOIO does not authorize spending reserves. Keep the snapshot available
    /// to distinguish lock contention from an ineligible scan.
    pub(crate) fn shrink_noio(
        protection: &mut ProtectionSnapshot,
        count: PageFrameCount,
    ) -> ReclaimProgress {
        Self::shrink_with_protection(
            protection,
            count,
            false,
            true,
            usize::MAX,
            ReclaimFilter::all(),
        )
    }

    pub(crate) fn noio_contention_selftest(
        page: &Arc<Page>,
        protection: &mut ProtectionSnapshot,
        hold_reader: bool,
    ) -> ReclaimProgress {
        protection.prepare_scan(0, true, 0);
        if hold_reader {
            let _reader = page.read();
            return Self::evict_page_noio(page.clone(), protection, true);
        }
        let _held = page_manager_lock();
        Self::evict_page_noio(page.clone(), protection, true)
    }

    fn shrink_with_protection(
        protection: &mut ProtectionSnapshot,
        count: PageFrameCount,
        allow_unowned: bool,
        noio: bool,
        visits: usize,
        filter: ReclaimFilter,
    ) -> ReclaimProgress {
        let inventory = if noio {
            let Some(reclaimer) = try_page_reclaimer_lock() else {
                return ReclaimProgress::default();
            };
            reclaimer.lru.len()
        } else {
            page_reclaimer_lock().lru.len()
        };
        // A bounded scan must leave the low-protection fallback reachable.
        // Otherwise protected inventories larger than the entire visit budget
        // exhaust every retry in the first pass and falsely trigger OOM.
        let first_budget = if visits == usize::MAX {
            visits
        } else {
            visits.div_ceil(2)
        };
        let mut budget = ReclaimVisitBudget {
            remaining: first_budget,
            finite: visits != usize::MAX,
        };
        let mut progress = Self::shrink_pass(
            count.data(),
            protection,
            false,
            allow_unowned,
            noio,
            &mut budget,
            filter,
        );
        if progress.reclaimed < count.data() && protection.low_skipped() {
            budget.remaining = visits.saturating_sub(first_budget.saturating_sub(budget.remaining));
            progress.accumulate(Self::shrink_pass(
                count.data() - progress.reclaimed,
                protection,
                true,
                allow_unowned,
                noio,
                &mut budget,
                filter,
            ));
        }
        progress.inventory = inventory;
        progress
    }

    /// Keep the original LRU node until clean retirement commits. pop_lru +
    /// putback would destroy/reallocate a Box (and possibly hash capacity) in
    /// the very path that must operate under allocation pressure.
    fn reclaim_snapshot(&mut self, count: usize) -> [Option<Arc<Page>>; 64] {
        let mut slots = core::array::from_fn(|_| None);
        let count = count.min(slots.len()).min(self.lru.len());
        for slot in slots.iter_mut().take(count) {
            let Some((address, page)) = self.lru.peek_lru() else {
                break;
            };
            let address = *address;
            *slot = Some(page.clone());
            self.lru.promote(&address);
        }
        slots
    }

    fn shrink_pass(
        goal: usize,
        protection: &mut ProtectionSnapshot,
        low_reclaim: bool,
        allow_unowned: bool,
        noio: bool,
        budget: &mut ReclaimVisitBudget,
        filter: ReclaimFilter,
    ) -> ReclaimProgress {
        let mut progress = ReclaimProgress::default();
        for priority in (0..=12).rev() {
            if progress.reclaimed >= goal || budget.remaining == 0 {
                break;
            }
            let lru_len = if noio {
                let Some(reclaimer) = try_page_reclaimer_lock() else {
                    break;
                };
                reclaimer.lru.len()
            } else {
                page_reclaimer_lock().lru.len()
            };
            protection.prepare_scan(
                priority,
                low_reclaim,
                if allow_unowned { lru_len } else { 0 },
            );
            // Small/highly protected inventories commonly have zero raw
            // targets at high priorities. Do not walk resource locks then.
            if !protection.has_scan_budget() {
                continue;
            }
            // A non-consumable unowned protection stock must not trap a
            // finite scan at priority 12. Each priority gets only its share
            // of visited candidates, not the entire outer scan's allowance.
            let priority_limit =
                priority_visit_budget(budget.remaining, lru_len, priority, budget.finite);
            let mut priority_remaining = priority_limit;
            progress.accumulate(Self::shrink_priority(
                goal - progress.reclaimed,
                protection,
                low_reclaim,
                noio,
                &mut priority_remaining,
                filter,
            ));
            budget.remaining = budget
                .remaining
                .saturating_sub(priority_limit.saturating_sub(priority_remaining));
            crate::sched::cond_resched();
        }
        progress
    }

    fn shrink_priority(
        goal: usize,
        protection: &mut ProtectionSnapshot,
        low_reclaim: bool,
        noio: bool,
        remaining_visits: &mut usize,
        filter: ReclaimFilter,
    ) -> ReclaimProgress {
        let mut progress = ReclaimProgress::default();
        let mut remaining = if noio {
            let Some(reclaimer) = try_page_reclaimer_lock() else {
                return progress;
            };
            // Bound this pass by its initial inventory. A fixed prefix of
            // the global LRU can contain only unrelated accounts and would
            // falsely exhaust a memcg with reclaimable pages near the MRU.
            reclaimer.lru.len()
        } else {
            page_reclaimer_lock().lru.len()
        };
        while remaining != 0 && progress.reclaimed < goal && *remaining_visits != 0 {
            let snapshot_count = remaining.min(*remaining_visits);
            let slots = if noio {
                let Some(mut reclaimer) = try_page_reclaimer_lock() else {
                    break;
                };
                reclaimer.reclaim_snapshot(snapshot_count)
            } else {
                page_reclaimer_lock().reclaim_snapshot(snapshot_count)
            };
            let mut visited = 0;
            for page in slots.into_iter().flatten() {
                visited += 1;
                *remaining_visits -= 1;
                // Unprocessed slots only release their snapshot Arc; the
                // original LRU nodes never left the list.
                if progress.reclaimed < goal && filter.allows(page.phys_address()) {
                    progress.accumulate(if noio {
                        Self::evict_page_noio(page, protection, low_reclaim)
                    } else {
                        Self::evict_page(page, protection, low_reclaim)
                    });
                }
            }
            if visited == 0 {
                break;
            }
            progress.visited = progress.visited.saturating_add(visited);
            remaining = remaining.saturating_sub(visited);
            // All candidate and backend pins have left their guard scopes.
            crate::sched::cond_resched();
            if !protection.has_scan_budget() {
                break;
            }
        }
        progress
    }

    fn evict_page_noio(
        page: Arc<Page>,
        protection: &mut ProtectionSnapshot,
        low_reclaim: bool,
    ) -> ReclaimProgress {
        let mut progress = ReclaimProgress::default();
        // Declare pins before the page guard so every rejection unlocks the
        // page before possibly destroying its cache/filesystem owner.
        let cache;
        let mut guard = match page.try_write() {
            Some(guard) => guard,
            None => return progress,
        };
        let PageType::File(info) = guard.page_type() else {
            return progress;
        };
        if !guard.individually_owns_frame()
            || guard.map_count() != 0
            || guard.flags().intersects(
                PageFlags::PG_DIRTY | PageFlags::PG_WRITEBACK | PageFlags::PG_UNEVICTABLE,
            )
        {
            return progress;
        }
        let index = info.index;
        let account = guard.memory_account().cloned();
        cache = info.page_cache.upgrade();
        if cache.as_ref().is_some_and(|cache| {
            cache.mapping_unevictable() || !cache.manager().supports_clean_reclaim()
        }) || !protection.take_scan(account.as_ref(), low_reclaim)
        {
            return progress;
        }
        progress.scanned = 1;
        if let Some(account) = &account {
            account.adjust_stat(MemoryStat::PgScan, 1, true);
            if !protection.permits(account, low_reclaim) {
                return progress;
            }
        }
        // Obtain all registry guards before changing membership. Failure must
        // leave the page on its original cache/LRU/manager, not half-retired.
        let Some(mut reclaimer) = try_page_reclaimer_lock() else {
            protection.noio_contention = Some(NoioContention::Lru);
            return progress;
        };
        let Some(mut manager) = try_page_manager_lock() else {
            protection.noio_contention = Some(NoioContention::Manager);
            return progress;
        };
        let retired_entry = if let Some(cache) = &cache {
            let Some(entry) = cache
                .manager()
                .try_remove_clean_page_for_reclaim(index, &page, &guard)
            else {
                return progress;
            };
            Some(entry)
        } else {
            None
        };
        let lru_owner = reclaimer.remove_page_if_same(&page);
        let manager_owner = manager.remove_page_if_same(&page);
        // Unlike finish_lru_retirement, this cannot reacquire a blocking page
        // write lock: the exclusive guard has covered the entire commit.
        guard.remove_flags(PageFlags::PG_LRU);
        drop(manager);
        drop(reclaimer);
        drop(guard);
        drop(retired_entry);
        drop(lru_owner);
        drop(manager_owner);
        drop(cache);
        progress.detached = 1;
        if let Ok(owned) = Arc::try_unwrap(page) {
            // Report only actual frame return, not merely detached ownership.
            drop(owned);
            progress.reclaimed = 1;
            if let Some(account) = account {
                account.adjust_stat(MemoryStat::PgSteal, 1, true);
            }
        }
        progress
    }

    fn evict_page(
        page: Arc<Page>,
        protection: &mut ProtectionSnapshot,
        low_reclaim: bool,
    ) -> ReclaimProgress {
        let mut progress = ReclaimProgress::default();
        // Every rejected branch retains its original LRU node. Contiguous
        // runs currently belong to intrinsic unevictable ring backing; a
        // member's disappearance cannot prove that the shared run was freed.
        // Do not wait on backend/fault page owners: that would defeat the
        // bounded try-lock protocol and can form an MM -> Page -> MM cycle.
        // Busy candidates keep their original node and report no scan/free.
        // Declare the cache pin before the Page guard: on every early return
        // the read lock must leave before a possible final PageCache Drop.
        let cache;
        let Some(guard) = page.try_read() else {
            return progress;
        };
        let PageType::File(info) = guard.page_type() else {
            return progress;
        };
        if !guard.individually_owns_frame()
            || guard
                .flags()
                .intersects(PageFlags::PG_UNEVICTABLE | PageFlags::PG_WRITEBACK)
        {
            return progress;
        }
        let index = info.index;
        let account = guard.memory_account().cloned();
        cache = info.page_cache.upgrade();
        if cache.as_ref().is_some_and(|cache| {
            cache.mapping_unevictable() || !cache.manager().supports_clean_reclaim()
        }) {
            return progress;
        }
        // Backend-ineligible pages neither consume the raw scan stock nor
        // record a low breach. The pin's declaration still orders retirement.
        if !protection.take_scan(account.as_ref(), low_reclaim) {
            return progress;
        }
        progress.scanned = 1;
        if let Some(account) = &account {
            account.adjust_stat(MemoryStat::PgScan, 1, true);
        }
        let dirty = guard.flags().contains(PageFlags::PG_DIRTY);
        let mapped = guard.map_count() != 0;
        drop(guard);
        let mapping_outcome = if let Some(cache) = &cache {
            cache.unmap_clean_page_for_reclaim(index, &page)
        } else if dirty || mapped {
            // An orphan dirty page is not made clean merely to report progress.
            return progress;
        } else {
            Ok(PageCacheReclaimMapOutcome::Unmapped)
        };
        match mapping_outcome {
            Ok(PageCacheReclaimMapOutcome::Dirty) => {
                progress.dirty_seen = 1;
                if let Some(cache) = &cache {
                    if cache
                        .manager()
                        .try_start_reclaimer_writeback_range(index, index.saturating_add(63))
                        .unwrap_or(false)
                    {
                        progress.writeback_scheduled = 1;
                    }
                }
                return progress;
            }
            Ok(PageCacheReclaimMapOutcome::Unmapped) => {}
            Ok(PageCacheReclaimMapOutcome::Busy) | Err(_) => return progress,
        }
        // Re-read current usage for each single-page commit, not once per
        // batch. Other pages retained by min/low never leave the LRU.
        if let Some(account) = &account {
            if !protection.permits(account, low_reclaim) {
                return progress;
            }
        }
        if let Some(cache) = &cache {
            let Ok(Some(removed)) = cache.manager().remove_clean_page_for_reclaim(index, &page)
            else {
                return progress;
            };
            drop(removed);
        } else {
            let Some(guard) = page.try_read() else {
                return progress;
            };
            if guard.map_count() != 0
                || guard.flags().intersects(
                    PageFlags::PG_DIRTY | PageFlags::PG_WRITEBACK | PageFlags::PG_UNEVICTABLE,
                )
            {
                return progress;
            }
        }
        let lru_owner = page_reclaimer_lock().remove_page_if_same(&page);
        finish_lru_retirement(lru_owner.unwrap_or_else(|| page.clone()));
        let manager_owner = page_manager_lock().remove_page_if_same(&page);
        drop(manager_owner);
        progress.detached = 1;
        match Arc::try_unwrap(page) {
            Ok(owned) => {
                // Synchronous destructor returns the independent physical
                // frame before its charge. No Weak/count observation substitutes
                // for the completed allocator operation.
                drop(owned);
                progress.reclaimed = 1;
                if let Some(account) = account {
                    account.adjust_stat(MemoryStat::PgSteal, 1, true);
                }
            }
            Err(retained) => drop(retained),
        }
        progress
    }

    /// Drop clean pagecache pages only, matching Linux drop_caches semantics.
    pub fn drop_pagecache(clean_only: bool) -> usize {
        if !clean_only {
            return 0;
        }

        let mut dropped = 0;
        for cache in list_page_caches() {
            dropped += cache.drop_clean_pages();
        }

        dropped
    }

    /// 唤醒页面回收线程
    pub fn wakeup_claim_thread() {
        // log::info!("wakeup_claim_thread");
        let _ = ProcessManager::wakeup(unsafe { PAGE_RECLAIMER_THREAD.as_ref().unwrap() });
    }

    /// 脏页回写函数
    /// ## 参数
    ///
    /// - `guard`: 需要回写的脏页
    /// - `unmap`: 是否取消映射
    ///
    /// ## 返回值
    /// - VmFaultReason: 页面错误处理信息标志
    pub fn page_writeback(guard: &mut ResourceWriteGuard<'_, InnerPage>, unmap: bool) {
        // log::debug!("page writeback: {:?}", guard.phys_addr);

        let (page_cache, page_index) = match guard.page_type() {
            PageType::File(info) => match info.page_cache.upgrade() {
                Some(page_cache) => (page_cache, info.index),
                None => {
                    log::warn!("try to writeback a file page but page_cache already dropped");
                    return;
                }
            },
            _ => {
                log::warn!("try to writeback a non-file page");
                return;
            }
        };
        if !page_cache.supports_writeback() {
            return;
        }
        let paddr = guard.phys_address();
        let inode = page_cache.inode().clone().unwrap().upgrade().unwrap();
        let backend = page_cache.backend();

        if let Ok(unmapped_vmas) = page_cache.mkclean_page(page_index, unmap) {
            for vma in unmapped_vmas {
                guard.remove_vma(vma.as_ref());
            }
            if guard.flags().contains(PageFlags::PG_UNEVICTABLE) && !guard.has_unevictable_source()
            {
                guard.remove_flags(PageFlags::PG_UNEVICTABLE);
            }
        }

        let page_start = page_index * MMArch::PAGE_SIZE;
        let len = if let Ok(metadata) = inode.metadata() {
            let file_size = metadata.size.max(0) as usize;
            if file_size <= page_start {
                0
            } else {
                core::cmp::min(MMArch::PAGE_SIZE, file_size - page_start)
            }
        } else {
            MMArch::PAGE_SIZE
        };

        if len > 0 {
            if !page_cache.try_mark_page_writeback(page_index, paddr) {
                return;
            }
            guard.remove_flags(PageFlags::PG_DIRTY);
            let data = unsafe {
                core::slice::from_raw_parts(
                    MMArch::phys_2_virt(paddr).unwrap().data() as *const u8,
                    len,
                )
            };
            let r = if let Some(backend) = backend {
                backend.write_page(page_index, data)
            } else {
                inode.write_direct(
                    page_start,
                    len,
                    data,
                    Mutex::new(FilePrivateData::Unused).lock(),
                )
            };
            if let Err(e) = r {
                log::error!(
                    "page writeback failed: offset={}, len={}, err={:?}",
                    page_start,
                    len,
                    e
                );
                guard.add_flags(PageFlags::PG_ERROR | PageFlags::PG_DIRTY);
                page_cache.mark_page_error(page_index, e);
                return;
            }
        }

        guard.remove_flags(PageFlags::PG_ERROR);
        if guard.flags().contains(PageFlags::PG_DIRTY) {
            let _ = page_cache.mark_page_dirty_page_locked(page_index, guard);
        } else {
            page_cache.mark_page_uptodate(page_index);
        }
    }

    /// Take a bounded, rotating LRU snapshot without acquiring any page lock
    /// while the global reclaimer lock is held.
    fn writeback_scan_snapshot(&mut self, pages: &mut Vec<Arc<Page>>) {
        const MAX_RECLAIMER_SCAN_PAGES: usize = 512;
        const RECLAIMER_SCAN_STRIDE: usize = 8;
        let total = self.lru.len();
        if total == 0 {
            self.writeback_cursor = 0;
            return;
        }

        let start = self.writeback_cursor % total;
        assert!(pages.is_empty());
        let count = total.min(MAX_RECLAIMER_SCAN_PAGES).min(pages.capacity());
        pages.extend(
            self.lru
                .iter()
                .skip(start)
                .chain(self.lru.iter().take(start))
                .take(count)
                .map(|(_paddr, page)| page.clone()),
        );
        // Large LRUs advance by the whole sampled window so every region is
        // visited before windows overlap. When the entire LRU fits, retain a
        // small stride to rotate which hot cache gets the first scheduling
        // slots without skipping any page from the snapshot.
        let advance = if total > count {
            count
        } else {
            RECLAIMER_SCAN_STRIDE.min(total)
        };
        self.writeback_cursor = if advance >= total - start {
            advance - (total - start)
        } else {
            start + advance
        };
    }

    pub fn flush_dirty_pages() {
        let mut pages = Vec::new();
        if pages.try_reserve_exact(512).is_err() {
            return;
        }
        {
            let mut reclaimer = page_reclaimer_lock();
            reclaimer.writeback_scan_snapshot(&mut pages);
        }
        Self::flush_dirty_pages_snapshot(pages);
    }

    fn flush_dirty_pages_snapshot(pages: Vec<Arc<Page>>) {
        const MAX_RECLAIMER_RUNNERS: usize = 8;
        const MAX_RECLAIMER_PAGES_PER_RUN: usize = 512;
        let mut scheduled_runners = 0;
        for page in pages {
            let Some(guard) = page.try_read() else {
                continue;
            };
            if guard.flags().contains(PageFlags::PG_DIRTY) {
                let writeback_target = match guard.page_type() {
                    PageType::File(info) => info
                        .page_cache
                        .upgrade()
                        .map(|page_cache| (page_cache, info.index)),
                    _ => None,
                };
                if let Some((page_cache, page_index)) = writeback_target {
                    drop(guard);
                    if scheduled_runners < MAX_RECLAIMER_RUNNERS {
                        // Anchor every attempt at a page from the LRU snapshot,
                        // then let one cache runner drain the same bounded
                        // 512-page window as multiple backend-sized batches.
                        // A contended cache is skipped immediately and later
                        // snapshot candidates are still considered.
                        let end = page_index.saturating_add(MAX_RECLAIMER_PAGES_PER_RUN - 1);
                        if page_cache
                            .manager()
                            .try_start_reclaimer_writeback_range(page_index, end)
                            .unwrap_or(false)
                        {
                            scheduled_runners += 1;
                        }
                    }
                } else {
                    drop(guard);
                    if let Some(mut guard) = page.try_write() {
                        if guard.flags().contains(PageFlags::PG_DIRTY) {
                            Self::page_writeback(&mut guard, false);
                        }
                    }
                }
            }
        }
    }
}

bitflags! {
    pub struct PageFlags: u32 {
        const PG_LOCKED = 1 << 0;
        const PG_WRITEBACK = 1 << 1;
        const PG_REFERENCED = 1 << 2;
        const PG_UPTODATE = 1 << 3;
        const PG_DIRTY = 1 << 4;
        const PG_LRU = 1 << 5;
        const PG_HEAD = 1 << 6;
        const PG_WAITERS = 1 << 7;
        const PG_ACTIVE = 1 << 8;
        const PG_WORKINGSET = 1 << 9;
        const PG_ERROR = 1 << 10;
        const PG_SLAB = 1 << 11;
        const PG_RESERVED = 1 << 14;
        const PG_PRIVATE = 1 << 15;
        const PG_RECLAIM = 1 << 18;
        const PG_SWAPBACKED = 1 << 19;
        const PG_UNEVICTABLE = 1 << 20;
        const PG_READAHEAD = 1 << 21;
        /// Private anonymous copy created by the write-fault path.
        const PG_COW_COPY = 1 << 22;
    }
}

#[derive(Debug)]
pub struct Page {
    inner: ResourceRwSem<InnerPage>,
    /// Physical-access pins and migration admission share one atomic word.
    /// Arc ownership alone only keeps this fixed PFN alive.
    access_state: AtomicUsize,
    /// 页面所在物理地址
    phys_addr: PhysAddr,
}

#[derive(Debug)]
enum FrameOwner {
    Individual(Option<MemoryCharge>),
    Contiguous(Arc<ContiguousFrameOwner>),
}

impl FrameOwner {
    fn charge(&self) -> Option<&MemoryCharge> {
        match self {
            Self::Individual(charge) => charge.as_ref(),
            Self::Contiguous(owner) => owner.memory_charge.as_ref(),
        }
    }
}

impl Page {
    /// # 创建新页面
    ///
    /// ## 参数
    ///
    /// - `shared`: 是否共享
    /// - `phys_addr`: 物理地址
    /// - `page_type`: 页面类型
    /// - `flags`: 页面标志
    ///
    /// ## 返回值
    ///
    /// - `Arc<Page>`: 新页面
    fn try_new(
        phys_addr: PhysAddr,
        page_type: PageType,
        flags: PageFlags,
    ) -> Result<Arc<Page>, SystemError> {
        Self::try_new_with_charge(phys_addr, page_type, flags, None)
    }

    fn try_new_with_charge(
        phys_addr: PhysAddr,
        page_type: PageType,
        flags: PageFlags,
        memory_charge: Option<MemoryCharge>,
    ) -> Result<Arc<Page>, SystemError> {
        Self::try_new_with_charge_typed(phys_addr, page_type, flags, memory_charge)
            .map_err(MemoryAllocationError::into_errno)
    }

    fn try_new_with_charge_typed(
        phys_addr: PhysAddr,
        page_type: PageType,
        flags: PageFlags,
        memory_charge: Option<MemoryCharge>,
    ) -> Result<Arc<Page>, MemoryAllocationError> {
        let inner = InnerPage::new(
            phys_addr,
            page_type,
            flags,
            FrameOwner::Individual(memory_charge),
        );
        let page = Arc::try_new(Self {
            inner: RwSem::new_resource(inner),
            access_state: AtomicUsize::new(0),
            phys_addr,
        })
        .map_err(|_| MemoryAllocationError::Physical)?;
        // The unlocked birth API publishes manager/LRU together. Construction
        // alone must not expose a page through either registry.
        Ok(page)
    }

    fn try_new_with_contiguous_owner(
        phys_addr: PhysAddr,
        page_type: PageType,
        flags: PageFlags,
        owner: Arc<ContiguousFrameOwner>,
    ) -> Result<Arc<Page>, SystemError> {
        let inner = InnerPage::new(phys_addr, page_type, flags, FrameOwner::Contiguous(owner));
        Arc::try_new(Self {
            inner: RwSem::new_resource(inner),
            access_state: AtomicUsize::new(0),
            phys_addr,
        })
        .map_err(|_| SystemError::ENOMEM)
    }

    /// # 拷贝页面及内容
    ///
    /// ## 参数
    ///
    /// - `old_guard`: 源页面的读守卫
    /// - `new_phys`: 新页面的物理地址
    ///
    /// ## 返回值
    ///
    /// - `Ok(Arc<Page>)`: 新页面
    /// - `Err(SystemError)`: 错误码
    fn copy(
        old_guard: ResourceReadGuard<InnerPage>,
        new_phys: PhysAddr,
        new_type: Option<PageType>,
        memory_charge: Option<MemoryCharge>,
    ) -> Result<Arc<Page>, SystemError> {
        // One physical owner on every error path, including address conversion
        // failures before InnerPage exists and Arc construction failures after.
        let mut raw = RawFrameExtent {
            next: new_phys,
            remaining: 1,
        };
        let normal_copy = matches!(new_type, Some(PageType::Normal));
        let page_type = new_type.unwrap_or_else(|| old_guard.page_type().clone());
        let mut flags = *old_guard.flags();
        if normal_copy {
            // The new private frame has no source file-cache/LRU or dirty
            // ownership. Its destination VMA establishes any real mlock.
            flags.remove(
                PageFlags::PG_LRU
                    | PageFlags::PG_DIRTY
                    | PageFlags::PG_WRITEBACK
                    | PageFlags::PG_UNEVICTABLE,
            );
        }
        unsafe {
            let old_vaddr =
                MMArch::phys_2_virt(old_guard.phys_address()).ok_or(SystemError::EFAULT)?;
            let new_vaddr = MMArch::phys_2_virt(new_phys).ok_or(SystemError::EFAULT)?;
            (new_vaddr.data() as *mut u8)
                .copy_from_nonoverlapping(old_vaddr.data() as *mut u8, MMArch::PAGE_SIZE);
        }
        let inner = InnerPage::new(
            new_phys,
            page_type,
            flags,
            FrameOwner::Individual(memory_charge),
        );
        raw.remaining = 0;
        Arc::try_new(Self {
            inner: RwSem::new_resource(inner),
            access_state: AtomicUsize::new(0),
            phys_addr: new_phys,
        })
        .map_err(|_| SystemError::ENOMEM)
    }

    #[inline(always)]
    pub fn phys_address(&self) -> PhysAddr {
        self.phys_addr
    }

    pub fn read(&self) -> ResourceReadGuard<'_, InnerPage> {
        self.inner.read()
    }

    pub fn try_read(&self) -> Option<ResourceReadGuard<'_, InnerPage>> {
        self.inner.try_read()
    }

    pub fn upread(&self) -> ResourceUpgradeableGuard<'_, InnerPage> {
        self.inner.upread()
    }

    pub fn write(&self) -> ResourceWriteGuard<'_, InnerPage> {
        self.inner.write()
    }

    pub fn try_write(&self) -> Option<ResourceWriteGuard<'_, InnerPage>> {
        self.inner.try_write()
    }

    pub(crate) fn shares_contiguous_frame_owner(&self, other: &Self) -> bool {
        let owner = match &self.read().owner {
            FrameOwner::Contiguous(owner) => owner.clone(),
            FrameOwner::Individual(_) => return false,
        };
        matches!(&other.read().owner, FrameOwner::Contiguous(right) if Arc::ptr_eq(&owner, right))
    }
}

#[derive(Debug)]
/// 物理页面信息
pub struct InnerPage {
    /// 映射到当前page的VMA
    vma_set: PageVmaSet,
    /// 内核子系统显式创建的 non-page-cache unevictable 页。
    intrinsic_unevictable: bool,
    /// Backing object lifetime pins.
    ///
    /// 这只表达“页面仍被 backing 对象拥有，不能从 page_manager 释放”，不表达
    /// reclaim policy，也不应设置 `PG_UNEVICTABLE`。shared-anon backing 使用它
    /// 替代旧的 `PG_UNEVICTABLE` lifetime workaround。
    backing_lifetime_pins: usize,
    /// 标志
    flags: PageFlags,
    /// 页面所在物理地址
    phys_addr: PhysAddr,
    /// 页面类型
    page_type: PageType,
    /// Statistics borrow the original charge. Drop the owner only after
    /// frame retirement and the final state updates in InnerPage::drop.
    owner: FrameOwner,
}

impl InnerPage {
    fn new(phys_addr: PhysAddr, page_type: PageType, flags: PageFlags, owner: FrameOwner) -> Self {
        let intrinsic_unevictable =
            flags.contains(PageFlags::PG_UNEVICTABLE) && !matches!(page_type, PageType::File(_));
        let mut page = Self {
            vma_set: PageVmaSet::new(),
            intrinsic_unevictable,
            backing_lifetime_pins: 0,
            flags: PageFlags::empty(),
            phys_addr,
            page_type,
            owner,
        };
        page.set_flags(flags);
        page
    }

    /// 将vma加入anon_vma
    pub fn insert_vma(&mut self, vma: Arc<LockedVMA>, address: VirtAddr, vma_mlocked: bool) {
        let was_mapped = self.map_count() > 0;
        let inserted = self.vma_set.insert(vma, address, vma_mlocked);
        if inserted && vma_mlocked {
            self.add_flags(PageFlags::PG_UNEVICTABLE);
        }
        if !was_mapped && matches!(self.page_type, PageType::File(_)) {
            pc_stats::inc_file_mapped();
        }
        if !was_mapped && inserted {
            self.account_memory_stat(MemoryStat::FileMapped, true);
        }
    }

    /// 将vma从anon_vma中删去
    ///
    /// This only removes the VMA from the page-level source sets.  Callers that
    /// may have removed the last unevictable source must subsequently run
    /// `InnerAddressSpace::remove_page_unevictable_if_unneeded`.
    pub fn remove_vma(&mut self, vma: &LockedVMA) {
        drop(self.remove_vma_for_oom(vma));
    }

    pub(crate) fn has_vma(&self, vma: &LockedVMA) -> bool {
        self.vma_set.contains(vma)
    }

    /// Consume existing source metadata only; the returned empty backing
    /// must be dropped after all resource locks and the TLB barrier.
    pub(crate) fn remove_vma_for_oom(
        &mut self,
        vma: &LockedVMA,
    ) -> Option<HashMap<u64, PageMapping>> {
        let was_mapped = self.map_count() > 0;
        let (removed, retired) = self.vma_set.remove_deferred(vma);
        if removed
            && was_mapped
            && self.map_count() == 0
            && matches!(self.page_type, PageType::File(_))
        {
            pc_stats::dec_file_mapped();
        }
        if removed && was_mapped && self.map_count() == 0 {
            self.account_memory_stat(MemoryStat::FileMapped, false);
        }
        retired
    }

    pub(crate) fn individually_owns_frame(&self) -> bool {
        matches!(self.owner, FrameOwner::Individual(_))
    }

    pub(crate) fn memory_account(&self) -> Option<&Arc<MemoryAccount>> {
        self.owner.charge().map(MemoryCharge::account)
    }

    /// 判断当前物理页是否能被回
    pub fn can_deallocate(&self) -> bool {
        self.map_count() == 0
            && !self.flags.contains(PageFlags::PG_UNEVICTABLE)
            && self.backing_lifetime_pins == 0
    }

    /// Whether a VMA unmap may release this page from the global page manager.
    ///
    /// Page-cache backed pages are owned by their address_space/PageCache.  VMA
    /// teardown only removes PTE/rmap state; the page cache eviction path is the
    /// authority that unlinks and drops those pages from page_manager.
    pub fn can_deallocate_after_vma_unmap(&self) -> bool {
        self.can_deallocate() && !matches!(self.page_type, PageType::File(_))
    }

    pub fn shared(&self) -> bool {
        self.map_count() > 1
    }

    pub fn add_mlocked_vma_ref(&mut self, vma: &Arc<LockedVMA>) {
        if self.vma_set.set_mlocked(vma, true) {
            self.add_flags(PageFlags::PG_UNEVICTABLE);
        }
    }

    pub fn remove_mlocked_vma_ref(&mut self, vma: &Arc<LockedVMA>) {
        self.vma_set.set_mlocked(vma, false);
    }

    pub fn clear_unlinked_file_mapping_unevictable(&mut self) {
        if matches!(self.page_type, PageType::File(_))
            && self.map_count() == 0
            && !self.has_mlocked_vma_refs()
        {
            self.remove_flags(PageFlags::PG_UNEVICTABLE);
        }
    }

    #[inline(always)]
    pub fn has_mlocked_vma_refs(&self) -> bool {
        self.vma_set.has_mlocked()
    }

    pub(crate) fn replace_vma_for_split(&mut self, old: &LockedVMA, new: Arc<LockedVMA>) {
        assert!(self.vma_set.replace_for_split(old, new));
    }

    pub fn has_unevictable_source(&self) -> bool {
        self.intrinsic_unevictable
            || self.has_mlocked_vma_refs()
            || self
                .page_cache()
                .map(|page_cache| page_cache.mapping_unevictable())
                .unwrap_or(false)
    }

    pub(crate) fn intrinsic_unevictable(&self) -> bool {
        self.intrinsic_unevictable
    }

    pub fn clear_mapping_unevictable_source_for_cow(&mut self) {
        // A private copy has no ownership in the source file's LRU/writeback
        // machinery. Its target VMA will establish any new mlock source.
        self.remove_flags(PageFlags::PG_LRU | PageFlags::PG_WRITEBACK | PageFlags::PG_DIRTY);
        self.intrinsic_unevictable = false;
        if !self.has_unevictable_source() {
            self.remove_flags(PageFlags::PG_UNEVICTABLE);
        }
    }

    pub fn add_backing_lifetime_pin(&mut self) {
        self.backing_lifetime_pins = self
            .backing_lifetime_pins
            .checked_add(1)
            .expect("backing lifetime pin count overflow");
    }

    pub fn remove_backing_lifetime_pin(&mut self) {
        self.backing_lifetime_pins = self
            .backing_lifetime_pins
            .checked_sub(1)
            .expect("backing lifetime pin count underflow");
    }

    pub fn page_cache(&self) -> Option<Arc<PageCache>> {
        match &self.page_type {
            PageType::File(info) => info.page_cache.upgrade(),
            _ => None,
        }
    }

    pub fn page_type(&self) -> &PageType {
        &self.page_type
    }

    pub fn set_page_type(&mut self, page_type: PageType) {
        self.page_type = page_type;
    }

    /// Caller can reserve snapshot storage before locking this Page, then clone
    /// these exact MM/VMA/VA identities without allocating in this iterator.
    pub(crate) fn mappings(&self) -> impl Iterator<Item = &PageMapping> {
        self.vma_set.iter()
    }

    #[inline(always)]
    pub fn map_count(&self) -> usize {
        self.vma_set.len()
    }

    #[inline(always)]
    pub fn flags(&self) -> &PageFlags {
        &self.flags
    }

    #[inline(always)]
    pub fn set_flags(&mut self, flags: PageFlags) {
        let old_lru = self.memory_lru_stat(self.flags);
        let new_lru = self.memory_lru_stat(flags);
        if old_lru != new_lru {
            if let Some(stat) = old_lru {
                self.account_memory_stat(stat, false);
            }
            if let Some(stat) = new_lru {
                self.account_memory_stat(stat, true);
            }
            // Allocation, removal and unevictable transitions are not LRU
            // activation events. Only an already evictable page changes age.
            if old_lru.is_some() && new_lru.is_some() {
                self.account_memory_stat(
                    if flags.contains(PageFlags::PG_ACTIVE) {
                        MemoryStat::PgActivate
                    } else {
                        MemoryStat::PgDeactivate
                    },
                    true,
                );
            }
        }
        for (flag, stat) in [
            (PageFlags::PG_DIRTY, MemoryStat::FileDirty),
            (PageFlags::PG_WRITEBACK, MemoryStat::FileWriteback),
            (PageFlags::PG_UNEVICTABLE, MemoryStat::Unevictable),
        ] {
            if self.flags.contains(flag) != flags.contains(flag) {
                self.account_memory_stat(stat, flags.contains(flag));
            }
        }
        self.flags = flags;
    }

    #[inline(always)]
    pub fn add_flags(&mut self, flags: PageFlags) {
        self.set_flags(self.flags.union(flags));
    }

    #[inline(always)]
    pub fn remove_flags(&mut self, flags: PageFlags) {
        self.set_flags(self.flags.difference(flags));
    }

    fn account_memory_stat(&self, stat: MemoryStat, add: bool) {
        if let Some(charge) = self.owner.charge() {
            let kind = charge.kind();
            // Shmem contributes to file_mapped, but without a backing-store
            // writeback mapping its dirty bit is not Linux NR_FILE_DIRTY.
            let accounted = match stat {
                MemoryStat::Unevictable
                | MemoryStat::InactiveAnon
                | MemoryStat::ActiveAnon
                | MemoryStat::InactiveFile
                | MemoryStat::ActiveFile
                | MemoryStat::PgActivate
                | MemoryStat::PgDeactivate => true,
                MemoryStat::FileMapped => matches!(kind, MemoryKind::File | MemoryKind::Shmem),
                MemoryStat::FileDirty | MemoryStat::FileWriteback => kind == MemoryKind::File,
                _ => false,
            };
            if accounted {
                charge.account().adjust_stat(stat, 1, add);
            }
        }
    }

    fn memory_lru_stat(&self, flags: PageFlags) -> Option<MemoryStat> {
        if !flags.contains(PageFlags::PG_LRU) || flags.contains(PageFlags::PG_UNEVICTABLE) {
            return None;
        }
        let kind = self.owner.charge()?.kind();
        let active = flags.contains(PageFlags::PG_ACTIVE);
        match (kind, active) {
            (MemoryKind::File, false) => Some(MemoryStat::InactiveFile),
            (MemoryKind::File, true) => Some(MemoryStat::ActiveFile),
            (MemoryKind::Anon | MemoryKind::Shmem, false) => Some(MemoryStat::InactiveAnon),
            (MemoryKind::Anon | MemoryKind::Shmem, true) => Some(MemoryStat::ActiveAnon),
            _ => None,
        }
    }

    #[inline(always)]
    pub(crate) fn phys_address(&self) -> PhysAddr {
        self.phys_addr
    }

    /// Only the address escapes. The page guard must remain live while
    /// accessing the bytes, which may also be mapped by userspace.
    pub(crate) fn shared_range(&self, offset: usize, len: usize) -> *mut u8 {
        assert!(offset <= MMArch::PAGE_SIZE && len <= MMArch::PAGE_SIZE - offset);
        let base = unsafe { MMArch::phys_2_virt(self.phys_addr) }.unwrap();
        (base.data() + offset) as *mut u8
    }

    pub(crate) fn read_shared(&self, offset: usize, dst: &mut [u8]) {
        let src = self.shared_range(offset, dst.len());
        // SAFETY: the locked page owns this direct mapping for the transfer.
        unsafe { super::shared_bytes::read(src, dst) };
    }

    pub(crate) fn write_shared(&mut self, offset: usize, src: &[u8]) {
        let dst = self.shared_range(offset, src.len());
        // SAFETY: the locked page owns this direct mapping for the transfer.
        unsafe { super::shared_bytes::write(dst, src) };
    }

    pub unsafe fn as_slice(&self) -> &[u8] {
        core::slice::from_raw_parts(
            MMArch::phys_2_virt(self.phys_addr).unwrap().data() as *const u8,
            MMArch::PAGE_SIZE,
        )
    }

    pub unsafe fn as_slice_mut(&mut self) -> &mut [u8] {
        core::slice::from_raw_parts_mut(
            MMArch::phys_2_virt(self.phys_addr).unwrap().data() as *mut u8,
            MMArch::PAGE_SIZE,
        )
    }

    pub unsafe fn copy_from_slice(&mut self, slice: &[u8]) {
        assert_eq!(
            slice.len(),
            MMArch::PAGE_SIZE,
            "length of slice not match PAGE_SIZE"
        );
        core::slice::from_raw_parts_mut(
            MMArch::phys_2_virt(self.phys_addr).unwrap().data() as *mut u8,
            MMArch::PAGE_SIZE,
        )
        .copy_from_slice(slice);
    }

    pub unsafe fn truncate(&mut self, len: usize) {
        if len > MMArch::PAGE_SIZE {
            return;
        }

        let vaddr = unsafe { MMArch::phys_2_virt(self.phys_addr).unwrap() };

        unsafe {
            core::slice::from_raw_parts_mut(
                (vaddr.data() + len) as *mut u8,
                MMArch::PAGE_SIZE - len,
            )
            .fill(0)
        };
    }
}

impl Drop for InnerPage {
    fn drop(&mut self) {
        assert!(
            self.map_count() == 0,
            "page drop when map count is non-zero"
        );

        if self.individually_owns_frame() {
            unsafe {
                deallocate_page_frames(PhysPageFrame::new(self.phys_addr), PageFrameCount::new(1))
            };
        }
        self.set_flags(PageFlags::empty());
    }
}

/// 页面类型，包含额外的页面信息
#[derive(Debug, Clone)]
pub enum PageType {
    /// 普通页面，不含额外信息
    Normal,
    /// 文件映射页，含文件映射相关信息
    File(FileMapInfo),
    /// 共享内存页，记录ShmId
    Shm,
}

impl PageType {
    /// Data-page accounting is distinct from kernel object/page-table budgets.
    /// Normal includes both private anonymous and shared anonymous backing;
    /// its allocation caller, not this representation, selects that identity.
    fn accepts_memory_kind(&self, kind: MemoryKind) -> bool {
        match self {
            Self::Normal => matches!(kind, MemoryKind::Anon | MemoryKind::Shmem),
            Self::Shm => kind == MemoryKind::Shmem,
            Self::File(info) => info.page_cache.upgrade().is_some_and(|cache| {
                kind == if cache.is_shmem() {
                    MemoryKind::Shmem
                } else {
                    MemoryKind::File
                }
            }),
        }
    }
}

#[derive(Debug, Clone)]
pub struct FileMapInfo {
    /// 指向页缓存的弱引用，避免 PageCache -> Page -> PageCache 的强引用环导致页面无法释放。
    pub page_cache: Weak<PageCache>,
    /// 在pagecache中的偏移
    pub index: usize,
}

#[derive(Debug)]
pub struct PageTable<Arch> {
    /// 当前页表表示的虚拟地址空间的起始地址
    base: VirtAddr,
    /// 当前页表所在的物理地址
    phys: PhysAddr,
    /// 当前页表的层级（请注意，最顶级页表的level为[Arch::PAGE_LEVELS - 1]）
    level: usize,
    phantom: PhantomData<Arch>,
}

#[allow(dead_code)]
impl<Arch: MemoryManagementArch> PageTable<Arch> {
    pub unsafe fn new(base: VirtAddr, phys: PhysAddr, level: usize) -> Self {
        Self {
            base,
            phys,
            level,
            phantom: PhantomData,
        }
    }

    /// 获取顶级页表
    ///
    /// ## 参数
    ///
    /// - table_kind 页表类型
    ///
    /// ## 返回值
    ///
    /// 返回顶级页表
    pub unsafe fn top_level_table(table_kind: PageTableKind) -> Self {
        return Self::new(
            VirtAddr::new(0),
            Arch::table(table_kind),
            Arch::PAGE_LEVELS - 1,
        );
    }

    /// 获取当前页表的物理地址
    #[inline(always)]
    pub fn phys(&self) -> PhysAddr {
        self.phys
    }

    /// 当前页表表示的虚拟地址空间的起始地址
    #[inline(always)]
    pub fn base(&self) -> VirtAddr {
        self.base
    }

    /// 获取当前页表的层级
    #[inline(always)]
    pub fn level(&self) -> usize {
        self.level
    }

    /// 获取当前页表自身所在的虚拟地址
    #[inline(always)]
    pub unsafe fn virt(&self) -> VirtAddr {
        return Arch::phys_2_virt(self.phys).unwrap();
    }

    /// 获取第i个页表项所表示的虚拟内存空间的起始地址
    pub fn entry_base(&self, i: usize) -> Option<VirtAddr> {
        if i < Arch::PAGE_ENTRY_NUM {
            let shift = self.level * Arch::PAGE_ENTRY_SHIFT + Arch::PAGE_SHIFT;
            return Some(self.base.add(i << shift));
        } else {
            return None;
        }
    }

    /// 获取当前页表的第i个页表项所在的虚拟地址（注意与entry_base进行区分）
    pub unsafe fn entry_virt(&self, i: usize) -> Option<VirtAddr> {
        if i < Arch::PAGE_ENTRY_NUM {
            return Some(self.virt().add(i * Arch::PAGE_ENTRY_SIZE));
        } else {
            return None;
        }
    }

    /// 获取当前页表的第i个页表项
    pub unsafe fn entry(&self, i: usize) -> Option<PageEntry<Arch>> {
        let entry_virt = self.entry_virt(i)?;
        return Some(PageEntry::from_usize(Arch::read::<usize>(entry_virt)));
    }

    unsafe fn has_present_entries(&self, cleared: usize) -> bool {
        // Unmaps usually walk a contiguous range. An adjacent mapping proves
        // the table is still live without scanning its entire empty prefix.
        if self.entry(cleared + 1).is_some_and(|entry| entry.present())
            || (cleared != 0 && self.entry(cleared - 1).is_some_and(|entry| entry.present()))
        {
            return true;
        }

        let address = self.virt();
        let present = |index: usize| {
            let entry = Arch::read::<usize>(address.add(index * Arch::PAGE_ENTRY_SIZE));
            PageEntry::<Arch>::from_usize(entry).present()
        };
        // Empty tables need a full scan. Test several independent entries per
        // branch without combining architecture-specific flag encodings.
        let mut i = 0;
        while i + 4 <= Arch::PAGE_ENTRY_NUM {
            if present(i) | present(i + 1) | present(i + 2) | present(i + 3) {
                return true;
            }
            i += 4;
        }
        (i..Arch::PAGE_ENTRY_NUM).any(present)
    }

    /// # Safety
    /// The caller owns the leaf slot, validates alignment and handles any
    /// necessary TLB invalidation before releasing the table.
    #[inline]
    pub(crate) unsafe fn install_leaf(
        &self,
        index: usize,
        phys: PhysAddr,
        flags: EntryFlags<Arch>,
    ) {
        debug_assert_eq!(self.level(), 0);
        compiler_fence(Ordering::SeqCst);
        self.set_entry(index, PageEntry::new(phys, flags))
            .expect("validated leaf slot");
        compiler_fence(Ordering::SeqCst);
    }

    /// Clear one base-page mapping without unlinking the table.
    ///
    /// # Safety
    /// The caller pins this leaf table, owns the slot and must invalidate
    /// the removed translation before releasing its page.
    #[inline]
    pub(crate) unsafe fn clear_leaf(&self, index: usize) -> Option<(PhysAddr, EntryFlags<Arch>)> {
        debug_assert_eq!(self.level(), 0);
        let entry = self.entry(index)?;
        self.set_entry(index, PageEntry::from_usize(0))?;
        Some((entry.address().ok()?, entry.flags()))
    }

    /// Clear only the write bit, preserving concurrent hardware A/D updates.
    ///
    /// # Safety
    /// The caller must pin a writable base-page leaf, exclude other software
    /// edits, and flush the mapping before releasing the mm write lock.
    #[inline]
    pub(crate) unsafe fn write_protect_leaf(&self, index: usize) -> Option<()> {
        let slot = self.entry_virt(index)?.as_ptr::<AtomicUsize>();
        unsafe { &*slot }.fetch_and(!Arch::ENTRY_FLAG_WRITEABLE, Ordering::Relaxed);
        Some(())
    }

    /// 设置当前页表的第i个页表项
    pub unsafe fn set_entry(&self, i: usize, entry: PageEntry<Arch>) -> Option<()> {
        let entry_virt = self.entry_virt(i)?;
        Arch::write::<usize>(entry_virt, entry.data());
        return Some(());
    }

    /// 判断当前页表的第i个页表项是否已经填写了值
    ///
    /// ## 参数
    /// - Some(true) 如果已经填写了值
    /// - Some(false) 如果未填写值
    /// - None 如果i超出了页表项的范围
    pub fn entry_mapped(&self, i: usize) -> Option<bool> {
        let etv = unsafe { self.entry_virt(i) }?;
        if unsafe { Arch::read::<usize>(etv) } != 0 {
            return Some(true);
        } else {
            return Some(false);
        }
    }

    /// 根据虚拟地址，获取对应的页表项在页表中的下标
    ///
    /// ## 参数
    ///
    /// - addr: 虚拟地址
    ///
    /// ## 返回值
    ///
    /// 页表项在页表中的下标。如果addr不在当前页表所表示的虚拟地址空间中，则返回None
    pub fn index_of(&self, addr: VirtAddr) -> Option<usize> {
        let addr = VirtAddr::new(addr.data() & Arch::PAGE_ADDRESS_MASK);
        let shift = self.level * Arch::PAGE_ENTRY_SHIFT + Arch::PAGE_SHIFT;

        let mask = (MMArch::PAGE_ENTRY_NUM << shift) - 1;
        if addr < self.base || addr >= self.base.add(mask) {
            return None;
        } else {
            return Some((addr.data() >> shift) & MMArch::PAGE_ENTRY_MASK);
        }
    }

    /// 获取第i个页表项指向的下一级页表
    pub unsafe fn next_level_table(&self, index: usize) -> Option<Self> {
        if self.level == 0 {
            return None;
        }

        // 返回下一级页表
        return Some(PageTable::new(
            self.entry_base(index)?,
            self.entry(index)?.address().ok()?,
            self.level - 1,
        ));
    }

    unsafe fn visit_base_page_mappings(
        &self,
        mut start: VirtAddr,
        end: VirtAddr,
        visit: &mut impl FnMut(VirtAddr, PhysAddr) -> ControlFlow<()>,
    ) -> ControlFlow<()> {
        let entry_span = 1usize << (self.level * Arch::PAGE_ENTRY_SHIFT + Arch::PAGE_SHIFT);
        while start < end {
            let index = self
                .index_of(start)
                .expect("range must lie within the table");
            let base = self.entry_base(index).expect("invalid page table index");
            let next = (base + entry_span).min(end);
            let entry = self.entry(index).expect("invalid page table index");
            if let Ok(paddr) = entry.address() {
                if self.level == 0 {
                    visit(start, paddr)?;
                } else if !Arch::entry_is_leaf(self.level, entry.flags().data()) {
                    let child = Self::new(base, paddr, self.level - 1);
                    child.visit_base_page_mappings(start, next, visit)?;
                }
            }
            start = next;
        }
        ControlFlow::Continue(())
    }
}

/// 页表项
#[repr(C, align(8))]
#[derive(Copy, Clone)]
pub struct PageEntry<Arch> {
    data: usize,
    phantom: PhantomData<Arch>,
}

impl<Arch> Debug for PageEntry<Arch> {
    fn fmt(&self, f: &mut Formatter<'_>) -> Result<(), Error> {
        f.write_fmt(format_args!("PageEntry({:#x})", self.data))
    }
}

impl<Arch: MemoryManagementArch> PageEntry<Arch> {
    #[inline(always)]
    pub fn new(paddr: PhysAddr, flags: EntryFlags<Arch>) -> Self {
        Self {
            data: MMArch::make_entry(paddr, flags.data()),
            phantom: PhantomData,
        }
    }
    #[inline(always)]
    pub const fn from_usize(data: usize) -> Self {
        Self {
            data,
            phantom: PhantomData,
        }
    }

    #[inline(always)]
    pub fn data(&self) -> usize {
        self.data
    }

    /// 获取当前页表项指向的物理地址
    ///
    /// ## 返回值
    ///
    /// - Ok(PhysAddr) 如果当前页面存在于物理内存中, 返回物理地址
    /// - Err(PhysAddr) 如果当前页表项不存在, 返回物理地址
    #[inline(always)]
    pub fn address(&self) -> Result<PhysAddr, PhysAddr> {
        let paddr: PhysAddr = {
            #[cfg(target_arch = "x86_64")]
            {
                PhysAddr::new(self.data & Arch::PAGE_ADDRESS_MASK)
            }

            #[cfg(target_arch = "riscv64")]
            {
                let ppn = ((self.data & (!((1 << 10) - 1))) >> 10) & ((1 << 54) - 1);
                super::allocator::page_frame::PhysPageFrame::from_ppn(ppn).phys_address()
            }

            #[cfg(target_arch = "loongarch64")]
            {
                todo!("la64: PageEntry::address")
            }
        };

        if self.present() {
            Ok(paddr)
        } else {
            Err(paddr)
        }
    }

    #[inline(always)]
    pub const fn flags(&self) -> EntryFlags<Arch> {
        unsafe { EntryFlags::from_data(self.data & Arch::ENTRY_FLAGS_MASK) }
    }

    #[inline(always)]
    pub fn set_flags(&mut self, flags: EntryFlags<Arch>) {
        self.data = (self.data & !Arch::ENTRY_FLAGS_MASK) | flags.data();
    }

    /// Whether this entry retains a resident mapping, including PROT_NONE.
    /// Like Linux pte_present(), this is a software lifetime predicate. Use
    /// flags().present() when testing the hardware PRESENT bit instead.
    #[inline(always)]
    pub const fn present(&self) -> bool {
        self.flags().present() || self.protnone()
    }

    #[inline(always)]
    pub fn empty(&self) -> bool {
        self.data & !(Arch::ENTRY_FLAG_DIRTY & Arch::ENTRY_FLAG_ACCESSED) == 0
    }

    #[inline(always)]
    pub const fn protnone(&self) -> bool {
        // A zero placeholder mask must never turn an empty entry into PROT_NONE.
        Arch::ENTRY_FLAG_GLOBAL != 0
            && self.data & (Arch::ENTRY_FLAG_PRESENT | Arch::ENTRY_FLAG_GLOBAL)
                == Arch::ENTRY_FLAG_GLOBAL
    }

    #[inline(always)]
    pub fn write(&self) -> bool {
        // `ENTRY_FLAG_READWRITE` is not a single "writable" bit on every
        // architecture (riscv64 encodes R and W as separate bits), so defer to
        // `has_write`, which knows the per-arch encoding.
        return self.flags().has_write();
    }
}

// Check the production predicates for the native architecture at compile time.
// In particular, zero placeholder masks must keep an empty PTE nonresident.
const _: () = {
    let empty = PageEntry::<MMArch>::from_usize(0);
    assert!(!empty.present());
    assert!(!empty.protnone());
    assert!(!empty.flags().present());

    if MMArch::ENTRY_FLAG_PRESENT != 0 {
        let present = PageEntry::<MMArch>::from_usize(MMArch::ENTRY_FLAG_PRESENT);
        assert!(present.present());
        assert!(present.flags().present());
        assert!(!present.protnone());
    }
    if MMArch::ENTRY_FLAG_GLOBAL != 0 {
        let protnone = PageEntry::<MMArch>::from_usize(MMArch::ENTRY_FLAG_GLOBAL);
        assert!(protnone.present());
        assert!(protnone.protnone());
        assert!(!protnone.flags().present());
    }
};

/// 页表项的标志位
#[derive(Copy, Clone, Hash)]
pub struct EntryFlags<Arch> {
    data: usize,
    phantom: PhantomData<Arch>,
}

impl<Arch: MemoryManagementArch> Default for EntryFlags<Arch> {
    fn default() -> Self {
        Self::new()
    }
}

#[allow(dead_code)]
impl<Arch: MemoryManagementArch> EntryFlags<Arch> {
    #[inline(always)]
    pub fn new() -> Self {
        let mut r = unsafe {
            Self::from_data(
                Arch::ENTRY_FLAG_DEFAULT_PAGE
                    | Arch::ENTRY_FLAG_READONLY
                    | Arch::ENTRY_FLAG_NO_EXEC,
            )
        };

        #[cfg(target_arch = "x86_64")]
        {
            if crate::arch::mm::X86_64MMArch::is_xd_reserved() {
                r = r.set_execute(true);
            }
        }

        return r;
    }

    /// 根据ProtFlags生成EntryFlags
    ///
    /// ## 参数
    ///
    /// - prot_flags: 页的保护标志
    /// - user: 用户空间是否可访问
    pub fn from_prot_flags(prot_flags: ProtFlags, user: bool) -> Self {
        if Arch::PAGE_FAULT_ENABLED || cfg!(target_arch = "riscv64") {
            // RISC-V eager mappings still need the architecture's protection
            // encoding: PROT_NONE must clear V while retaining G/R as a
            // resident leaf. Its protection map already keeps private writable
            // pages writable when demand paging is disabled.
            let vm_flags = super::VmFlags::from(prot_flags);
            Arch::vm_get_page_prot(vm_flags).set_user(user)
        } else {
            EntryFlags::new()
                .set_user(user)
                .set_execute(prot_flags.contains(ProtFlags::PROT_EXEC))
                .set_write(prot_flags.contains(ProtFlags::PROT_WRITE))
        }
    }

    #[inline(always)]
    pub fn data(&self) -> usize {
        self.data
    }

    #[inline(always)]
    pub const unsafe fn from_data(data: usize) -> Self {
        return Self {
            data,
            phantom: PhantomData,
        };
    }

    /// 为新页表的页表项设置默认值
    ///
    /// 默认值为：
    /// - present
    /// - read only
    /// - kernel space
    /// - no exec
    #[inline(always)]
    pub fn new_page_table(user: bool) -> Self {
        return unsafe {
            let r = {
                #[cfg(target_arch = "x86_64")]
                {
                    Self::from_data(Arch::ENTRY_FLAG_DEFAULT_TABLE | Arch::ENTRY_FLAG_READWRITE)
                }

                #[cfg(target_arch = "riscv64")]
                {
                    // riscv64指向下一级页表的页表项，不应设置R/W/X权限位
                    Self::from_data(Arch::ENTRY_FLAG_DEFAULT_TABLE)
                }

                #[cfg(target_arch = "loongarch64")]
                {
                    Self::from_data(Arch::ENTRY_FLAG_DEFAULT_TABLE)
                }
            };

            #[cfg(target_arch = "x86_64")]
            {
                if user {
                    r.set_user(true)
                } else {
                    r
                }
            }

            #[cfg(target_arch = "riscv64")]
            {
                r
            }

            #[cfg(target_arch = "loongarch64")]
            {
                todo!("loongarch64: new_page_table")
            }
        };
    }

    /// 取得当前页表项的所有权，更新当前页表项的标志位，并返回更新后的页表项。
    ///
    /// ## 参数
    /// - flag 要更新的标志位的值
    /// - value 如果为true，那么将flag对应的位设置为1，否则设置为0
    ///
    /// ## 返回值
    ///
    /// 更新后的页表项
    #[inline(always)]
    #[must_use]
    pub fn update_flags(mut self, flag: usize, value: bool) -> Self {
        if value {
            self.data |= flag;
        } else {
            self.data &= !flag;
        }
        return self;
    }

    /// 判断当前页表项是否存在指定的flag（只有全部flag都存在才返回true）
    #[inline(always)]
    pub fn has_flag(&self, flag: usize) -> bool {
        return self.data & flag == flag;
    }

    #[inline(always)]
    pub const fn present(&self) -> bool {
        // Hardware presence requires a nonzero bit, including on architectures
        // whose page-table encoding is not implemented yet.
        self.data & Arch::ENTRY_FLAG_PRESENT != 0
    }

    /// 设置当前页表项的权限
    ///
    /// @param value 如果为true，那么将当前页表项的权限设置为用户态可访问
    #[must_use]
    #[inline(always)]
    pub fn set_user(self, value: bool) -> Self {
        return self.update_flags(Arch::ENTRY_FLAG_USER, value);
    }

    /// 用户态是否可以访问当前页表项
    #[inline(always)]
    pub fn has_user(&self) -> bool {
        return self.has_flag(Arch::ENTRY_FLAG_USER);
    }

    /// 设置当前页表项的可写性, 如果为true，那么将当前页表项的权限设置为可写, 否则设置为只读
    ///
    /// ## 返回值
    ///
    /// 更新后的页表项.
    ///
    /// **请注意，**本函数会取得当前页表项的所有权，因此返回的页表项不是原来的页表项
    #[must_use]
    #[inline(always)]
    pub fn set_write(self, value: bool) -> Self {
        #[cfg(target_arch = "x86_64")]
        {
            // 有的架构同时具有可写和不可写的标志位，因此需要同时更新
            return self
                .update_flags(Arch::ENTRY_FLAG_READONLY, !value)
                .update_flags(Arch::ENTRY_FLAG_READWRITE, value);
        }

        #[cfg(target_arch = "riscv64")]
        {
            if value {
                return self.update_flags(Arch::ENTRY_FLAG_READWRITE, true);
            } else {
                return self
                    .update_flags(Arch::ENTRY_FLAG_READONLY, true)
                    .update_flags(Arch::ENTRY_FLAG_WRITEABLE, false);
            }
        }

        #[cfg(target_arch = "loongarch64")]
        {
            todo!("la64: set_write")
        }
    }

    /// 当前页表项是否可写
    #[inline(always)]
    pub fn has_write(&self) -> bool {
        // 有的架构同时具有可写和不可写的标志位，因此需要同时判断
        return self.data & (Arch::ENTRY_FLAG_READWRITE | Arch::ENTRY_FLAG_READONLY)
            == Arch::ENTRY_FLAG_READWRITE;
    }

    /// 设置当前页表项的可执行性, 如果为true，那么将当前页表项的权限设置为可执行, 否则设置为不可执行
    #[must_use]
    #[inline(always)]
    pub fn set_execute(self, mut value: bool) -> Self {
        #[cfg(target_arch = "x86_64")]
        {
            // 如果xd位被保留，那么将可执行性设置为true
            if crate::arch::mm::X86_64MMArch::is_xd_reserved() {
                value = true;
            }
        }

        // 有的架构同时具有可执行和不可执行的标志位，因此需要同时更新
        return self
            .update_flags(Arch::ENTRY_FLAG_NO_EXEC, !value)
            .update_flags(Arch::ENTRY_FLAG_EXEC, value);
    }

    /// 当前页表项是否可执行
    #[inline(always)]
    pub fn has_execute(&self) -> bool {
        // 有的架构同时具有可执行和不可执行的标志位，因此需要同时判断
        return self.data & (Arch::ENTRY_FLAG_EXEC | Arch::ENTRY_FLAG_NO_EXEC)
            == Arch::ENTRY_FLAG_EXEC;
    }

    /// 设置当前页表项的缓存策略
    ///
    /// ## 参数
    ///
    /// - value: 如果为true，那么将当前页表项的缓存策略设置为不缓存。
    #[inline(always)]
    pub fn set_page_cache_disable(self, value: bool) -> Self {
        return self.update_flags(Arch::ENTRY_FLAG_CACHE_DISABLE, value);
    }

    /// 获取当前页表项的缓存策略
    ///
    /// ## 返回值
    ///
    /// 如果当前页表项的缓存策略为不缓存，那么返回true，否则返回false。
    #[inline(always)]
    pub fn has_page_cache_disable(&self) -> bool {
        return self.has_flag(Arch::ENTRY_FLAG_CACHE_DISABLE);
    }

    /// 设置当前页表项的写穿策略
    ///
    /// ## 参数
    ///
    /// - value: 如果为true，那么将当前页表项的写穿策略设置为写穿。
    #[inline(always)]
    pub fn set_page_write_through(self, value: bool) -> Self {
        return self.update_flags(Arch::ENTRY_FLAG_WRITE_THROUGH, value);
    }

    #[inline(always)]
    pub fn set_page_global(self, value: bool) -> Self {
        return self.update_flags(MMArch::ENTRY_FLAG_GLOBAL, value);
    }

    /// 获取当前页表项的写穿策略
    ///
    /// ## 返回值
    ///
    /// 如果当前页表项的写穿策略为写穿，那么返回true，否则返回false。
    #[inline(always)]
    pub fn has_page_write_through(&self) -> bool {
        return self.has_flag(Arch::ENTRY_FLAG_WRITE_THROUGH);
    }

    /// 设置当前页表是否为脏页
    ///
    /// ## 参数
    ///
    /// - value: 如果为true，那么将当前页表项的写穿策略设置为写穿。
    #[inline(always)]
    pub fn set_dirty(self, value: bool) -> Self {
        return self.update_flags(Arch::ENTRY_FLAG_DIRTY, value);
    }

    /// 设置当前页表被访问
    ///
    /// ## 参数
    ///
    /// - value: 如果为true，那么将当前页表项的访问标志设置为已访问。
    #[inline(always)]
    pub fn set_access(self, value: bool) -> Self {
        return self.update_flags(Arch::ENTRY_FLAG_ACCESSED, value);
    }

    /// 设置指向的页是否为大页
    ///
    /// ## 参数
    ///
    /// - value: 如果为true，那么将当前页表项的访问标志设置为已访问。
    #[inline(always)]
    pub fn set_huge_page(self, value: bool) -> Self {
        return self.update_flags(Arch::ENTRY_FLAG_HUGE_PAGE, value);
    }

    /// MMIO内存的页表项标志
    #[inline(always)]
    pub fn mmio_flags() -> Self {
        #[cfg(target_arch = "x86_64")]
        {
            Self::new()
                .set_user(false)
                .set_write(true)
                .set_execute(true)
                .set_page_cache_disable(true)
                .set_page_write_through(true)
                .set_page_global(true)
        }

        #[cfg(target_arch = "riscv64")]
        {
            Self::new()
                .set_user(false)
                .set_write(true)
                .set_execute(true)
                .set_page_global(true)
        }

        #[cfg(target_arch = "loongarch64")]
        {
            todo!("la64: mmio_flags()")
        }
    }
}

impl<Arch: MemoryManagementArch> fmt::Debug for EntryFlags<Arch> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("EntryFlags")
            .field("bits", &format_args!("{:#0x}", self.data))
            .field("present", &self.present())
            .field("has_write", &self.has_write())
            .field("has_execute", &self.has_execute())
            .field("has_user", &self.has_user())
            .finish()
    }
}

/// 页表映射器
pub struct PageMapper<Arch, F> {
    /// 页表类型
    table_kind: PageTableKind,
    /// 根页表物理地址
    table_paddr: PhysAddr,
    /// 页分配器
    frame_allocator: F,
    /// Only owned user mappers have receipts. Borrowed diagnostic views and
    /// kernel/EPT mappers must never acquire ownership of shared table frames.
    user_tables: Option<HashMap<PhysAddr, Box<UserTableFrame>>>,
    #[cfg(all(target_arch = "x86_64", feature = "pvm"))]
    supervisor_root: Option<PhysAddr>,
    phantom: PhantomData<fn() -> Arch>,
}

/// Unique receipt for a user page-table frame. `next` is preallocated teardown
/// metadata: unlinking page tables never allocates or waits for a remote CPU.
pub(crate) struct UserTableFrame {
    frame: Option<PhysAddr>,
    charge: Option<ObjectCharge>,
    next: Option<Box<Self>>,
}

impl Drop for UserTableFrame {
    fn drop(&mut self) {
        debug_assert!(
            self.next.is_none(),
            "page-table chain must be drained iteratively"
        );
        if let Some(frame) = self.frame.take() {
            unsafe { LockedFrameAllocator.free_one(frame) };
        }
        drop(self.charge.take());
    }
}

/// Detached frames must remain alive until the caller's synchronous shootdown.
#[must_use = "stow detached tables in MmuGather before freeing them"]
pub(crate) struct DetachedUserTables {
    head: Option<Box<UserTableFrame>>,
}

impl DetachedUserTables {
    pub(crate) const fn new() -> Self {
        Self { head: None }
    }
    pub(crate) fn is_empty(&self) -> bool {
        self.head.is_none()
    }
    fn push(&mut self, mut frame: Box<UserTableFrame>) {
        frame.next = self.head.take();
        self.head = Some(frame);
    }
    pub(crate) fn append(&mut self, mut other: Self) {
        while let Some(mut frame) = other.head.take() {
            other.head = frame.next.take();
            self.push(frame);
        }
    }
    /// Caller has completed a synchronous shootdown or proved mm unpublished.
    pub(crate) unsafe fn free_after_flush(&mut self) {
        while let Some(mut frame) = self.head.take() {
            self.head = frame.next.take();
            drop(frame);
        }
    }
}

impl<Arch, F: Hash> Hash for PageMapper<Arch, F> {
    fn hash<H: Hasher>(&self, state: &mut H) {
        self.table_kind.hash(state);
        self.table_paddr.hash(state);
        self.frame_allocator.hash(state);
    }
}

impl<Arch: MemoryManagementArch> PageMapper<Arch, LockedFrameAllocator> {
    unsafe fn new_owned_user() -> Self {
        let mut mapper = Self::new(PageTableKind::User, PhysAddr::new(0), LockedFrameAllocator);
        mapper.user_tables = Some(HashMap::new());
        mapper
    }

    /// Fallible construction of a uniquely owned user root. Kernel/EPT roots
    /// keep their existing independent allocation and lifetime contracts.
    pub(crate) unsafe fn create_user(
        account: Option<&Arc<ObjectAccount>>,
    ) -> Result<Option<Self>, ChargeFailure> {
        let mut mapper = Self::new_owned_user();
        let Some(root) = mapper.allocate_owned_table(account)? else {
            return Ok(None);
        };
        mapper.table_paddr = root;
        Ok(Some(mapper))
    }

    #[cfg(all(target_arch = "x86_64", feature = "pvm"))]
    pub(crate) unsafe fn create_pvm_user(
        account: Option<&Arc<ObjectAccount>>,
    ) -> Result<Self, MemoryAllocationError> {
        Self::create_pvm_user_with(account, |allocator| allocator.allocate_table_frame())
    }

    #[cfg(all(target_arch = "x86_64", feature = "pvm"))]
    unsafe fn create_pvm_user_with(
        account: Option<&Arc<ObjectAccount>>,
        mut allocate_frame: impl FnMut(&mut LockedFrameAllocator) -> Option<PhysAddr>,
    ) -> Result<Self, MemoryAllocationError> {
        let mut mapper = Self::new_owned_user();
        mapper.table_paddr = mapper.try_allocate_owned_table(account, &mut allocate_frame)?;
        match mapper.try_allocate_owned_table(account, allocate_frame) {
            Ok(supervisor) => {
                mapper.supervisor_root = Some(supervisor);
                Ok(mapper)
            }
            Err(error) => {
                mapper.release_user_tables();
                Err(error)
            }
        }
    }

    #[cfg(all(target_arch = "x86_64", feature = "pvm", feature = "mm_selftest"))]
    pub(in crate::mm) unsafe fn pvm_second_root_frame_denial(account: &Arc<ObjectAccount>) -> bool {
        use crate::{arch::CurrentIrqArch, exception::InterruptArch};

        let _irq_guard = CurrentIrqArch::save_and_disable_irq();
        let mut attempts = 0;
        let mut first_frame = None;
        let result = Self::create_pvm_user_with(Some(account), |allocator| {
            attempts += 1;
            if attempts == 1 {
                first_frame = allocator.allocate_one();
                first_frame
            } else {
                None
            }
        });
        attempts == 2
            && matches!(result, Err(MemoryAllocationError::Physical))
            && first_frame.is_some_and(|frame| {
                LockedFrameAllocator::with_buddy(|buddy| buddy.owns_returned_frame(frame))
                    == Some(true)
            })
    }
}

#[derive(Clone, Copy, Debug)]
pub struct CreatedPageTable {
    parent_base: VirtAddr,
    parent_phys: PhysAddr,
    parent_level: usize,
    index: usize,
    child_phys: PhysAddr,
}

impl CreatedPageTable {
    pub(crate) fn child_frame(&self) -> PhysAddr {
        self.child_phys
    }
}

impl<Arch: MemoryManagementArch, F: FrameAllocator> PageMapper<Arch, F> {
    /// 创建新的页面映射器
    ///
    /// ## 参数
    /// - table_kind 页表类型
    /// - table_paddr 根页表物理地址
    /// - allocator 页分配器
    ///
    /// ## 返回值
    ///
    /// 页面映射器
    pub unsafe fn new(table_kind: PageTableKind, table_paddr: PhysAddr, allocator: F) -> Self {
        return Self {
            table_kind,
            table_paddr,
            frame_allocator: allocator,
            user_tables: None,
            #[cfg(all(target_arch = "x86_64", feature = "pvm"))]
            supervisor_root: None,
            phantom: PhantomData,
        };
    }

    /// 创建页表，并为这个页表创建页面映射器
    pub unsafe fn create(table_kind: PageTableKind, mut allocator: F) -> Option<Self> {
        let table_paddr = allocator.allocate_table_frame()?;
        // 清空页表
        let Some(table_vaddr) = Arch::phys_2_virt(table_paddr) else {
            allocator.free_one(table_paddr);
            return None;
        };
        Arch::write_bytes(table_vaddr, 0, Arch::PAGE_SIZE);
        return Some(Self::new(table_kind, table_paddr, allocator));
    }

    /// Allocation, admission and publication are deliberately separate. A
    /// failed metadata/frame allocation drops the unpublished receipt/token.
    unsafe fn allocate_owned_table(
        &mut self,
        account: Option<&Arc<ObjectAccount>>,
    ) -> Result<Option<PhysAddr>, ChargeFailure> {
        if self.user_tables.is_none() {
            // Borrowed views do not own frames and cannot satisfy an
            // accounted user allocation request.
            if account.is_some() {
                return Ok(None);
            }
            let Some(frame) = self.frame_allocator.allocate_table_frame() else {
                return Ok(None);
            };
            let Some(address) = Arch::phys_2_virt(frame) else {
                self.frame_allocator.free_one(frame);
                return Ok(None);
            };
            Arch::write_bytes(address, 0, Arch::PAGE_SIZE);
            return Ok(Some(frame));
        }
        match self.try_allocate_owned_table(account, |allocator| allocator.allocate_table_frame()) {
            Ok(frame) => Ok(Some(frame)),
            Err(MemoryAllocationError::Charge(failure)) => Err(failure),
            Err(_) => Ok(None),
        }
    }

    unsafe fn try_allocate_owned_table(
        &mut self,
        account: Option<&Arc<ObjectAccount>>,
        allocate_frame: impl FnOnce(&mut F) -> Option<PhysAddr>,
    ) -> Result<PhysAddr, MemoryAllocationError> {
        let tables = self.user_tables.as_mut().ok_or(SystemError::EINVAL)?;
        tables
            .try_reserve(1)
            .map_err(|_| MemoryAllocationError::Physical)?;
        let mut receipt = Box::try_new(UserTableFrame {
            frame: None,
            charge: None,
            next: None,
        })
        .map_err(|_| MemoryAllocationError::Physical)?;
        receipt.charge = match account {
            Some(account) => {
                Some(account.try_charge(KernelByteKind::PageTables, Arch::PAGE_SIZE as u64)?)
            }
            None => None,
        };
        let frame =
            allocate_frame(&mut self.frame_allocator).ok_or(MemoryAllocationError::Physical)?;
        receipt.frame = Some(frame);
        let address = Arch::phys_2_virt(frame).ok_or(SystemError::EFAULT)?;
        Arch::write_bytes(address, 0, Arch::PAGE_SIZE);
        debug_assert!(!tables.contains_key(&frame));
        tables.insert(frame, receipt);
        Ok(frame)
    }

    /// Only valid after an owned user mm is unpublished / no longer active.
    pub(crate) unsafe fn release_user_tables(&mut self) -> bool {
        let Some(tables) = self.user_tables.take() else {
            return false;
        };
        #[cfg(all(target_arch = "x86_64", feature = "pvm"))]
        {
            self.supervisor_root = None;
        }
        for (_, frame) in tables {
            drop(frame);
        }
        true
    }

    /// Actual uniquely owned frames, including the root and retained empty
    /// tables; shared kernel subtrees and borrowed views are not included.
    pub(crate) fn owned_user_table_pages(&self) -> usize {
        self.user_tables.as_ref().map_or(0, HashMap::len)
    }

    #[cfg(all(target_arch = "x86_64", feature = "pvm"))]
    pub(crate) fn pvm_supervisor_root(&self) -> PhysAddr {
        self.supervisor_root
            .expect("User mapper has no PVM supervisor root")
    }

    #[inline(always)]
    unsafe fn set_mapping_entry(
        &self,
        table: &PageTable<Arch>,
        index: usize,
        entry: PageEntry<Arch>,
    ) -> Option<()> {
        #[cfg(all(target_arch = "x86_64", feature = "pvm"))]
        if let Some(supervisor) = self.supervisor_root {
            if table.level() == Arch::PAGE_LEVELS - 1 {
                set_pvm_supervisor_slot::<Arch>(supervisor, index, entry.data());
            }
        }
        table.set_entry(index, entry)
    }

    /// 获取当前页表的页面映射器
    #[inline(always)]
    pub unsafe fn current(table_kind: PageTableKind, allocator: F) -> Self {
        let table_paddr = Arch::table(table_kind);
        return Self::new(table_kind, table_paddr, allocator);
    }

    /// 判断当前页表分配器所属的页表是否是当前页表
    #[inline(always)]
    pub fn is_current(&self) -> bool {
        return unsafe { self.table().phys() == Arch::table(self.table_kind) };
    }

    /// 将当前页表分配器所属的页表设置为当前页表
    #[inline(always)]
    pub unsafe fn make_current(&self) {
        Arch::set_table(self.table_kind, self.table_paddr);
    }

    /// 获取当前页表分配器所属的根页表的结构体
    #[inline(always)]
    pub fn table(&self) -> PageTable<Arch> {
        // 由于只能通过new方法创建PageMapper，因此这里假定table_paddr是有效的
        return unsafe {
            PageTable::new(VirtAddr::new(0), self.table_paddr, Arch::PAGE_LEVELS - 1)
        };
    }

    /// 获取当前PageMapper所对应的页分配器实例的引用
    #[inline(always)]
    #[allow(dead_code)]
    pub fn allocator_ref(&self) -> &F {
        return &self.frame_allocator;
    }

    /// 获取当前PageMapper所对应的页分配器实例的可变引用
    #[inline(always)]
    pub fn allocator_mut(&mut self) -> &mut F {
        return &mut self.frame_allocator;
    }

    /// Allocate a physical page from this mapper's allocator and map it at the
    /// specified virtual address.
    ///
    /// # Safety
    ///
    /// The caller must hold the mapper's required page-table edit serialization
    /// and ensure that the target leaf entry is empty.
    pub unsafe fn map(
        &mut self,
        virt: VirtAddr,
        flags: EntryFlags<Arch>,
    ) -> Option<PageFlush<Arch>> {
        self.map_new_page(virt, flags).map(|(_, flush)| flush)
    }

    /// Allocate a managed normal page and map it into an empty leaf entry.
    ///
    /// The returned [`Arc<Page>`] is the same object registered in the global
    /// page manager. Callers can use it directly for rmap/LRU accounting
    /// instead of translating the new PTE and looking the page up again.
    ///
    /// # Safety
    ///
    /// The caller must hold the mapper's required page-table edit serialization
    /// and must have established that the target leaf entry is empty. This
    /// method deliberately does not repeat that lookup on the anonymous-fault
    /// hot path.
    pub(crate) unsafe fn map_new_page(
        &mut self,
        virt: VirtAddr,
        flags: EntryFlags<Arch>,
    ) -> Option<(Arc<Page>, PageFlush<Arch>)> {
        self.try_map_new_page(virt, flags, None)
            .expect("unaccounted table allocation cannot fail memcg admission")
    }

    /// Eager mapping counterpart with an explicitly captured table creator.
    /// Data-page admission is independent of this page-table object charge.
    #[expect(
        clippy::type_complexity,
        reason = "A successful mapping owns both the page and its flush obligation"
    )]
    pub(crate) unsafe fn try_map_new_page(
        &mut self,
        virt: VirtAddr,
        flags: EntryFlags<Arch>,
        account: Option<&Arc<ObjectAccount>>,
    ) -> Result<Option<(Arc<Page>, PageFlush<Arch>)>, ChargeFailure> {
        // Legacy kernel/borrowed/custom mappers keep their allocator contract.
        // User fault and eager paths use the explicit charged API below.
        let mut manager = page_manager_lock();
        let page = match manager.create_one_page(
            PageType::Normal,
            PageFlags::empty(),
            &mut self.frame_allocator,
        ) {
            Ok(page) => page,
            Err(_) => return Ok(None),
        };
        drop(manager);
        let phys = page.phys_address();
        match self.try_map_phys(virt, phys, flags, account) {
            Ok(Some(flush)) => Ok(Some((page, flush))),
            result => {
                let retired = { page_manager_lock().remove_page_if_same(&page) };
                drop(retired);
                result.map(|_| None)
            }
        }
    }

    /// Ordinary DragonOS user MM data frames have the global buddy owner.
    /// This is not the allocation API for borrowed/kernel or EPT mappers.
    #[expect(
        clippy::type_complexity,
        reason = "Keep typed admission errors and the paired page/flush ownership"
    )]
    pub(crate) unsafe fn try_map_new_charged_page(
        &mut self,
        virt: VirtAddr,
        flags: EntryFlags<Arch>,
        account: Option<&Arc<ObjectAccount>>,
        charge: Option<MemoryCharge>,
        #[cfg(all(feature = "mm_frame_stats", target_arch = "x86_64"))]
        source: crate::mm::allocator::frame_stats::Source,
    ) -> Result<Option<(Arc<Page>, PageFlush<Arch>)>, crate::mm::allocation::MemoryAllocationError>
    {
        let page = allocate_registered_data_page_initialized_typed(
            PageType::Normal,
            PageFlags::empty(),
            charge,
            #[cfg(all(feature = "mm_frame_stats", target_arch = "x86_64"))]
            source,
            |_| Ok(()),
        )?;
        let phys = page.phys_address();
        match self.try_map_phys(virt, phys, flags, account) {
            Ok(Some(flush)) => Ok(Some((page, flush))),
            result => {
                let retired = { page_manager_lock().remove_page_if_same(&page) };
                drop(retired);
                result.map(|_| None).map_err(Into::into)
            }
        }
    }

    /// 映射一个物理页到指定的虚拟地址
    pub unsafe fn map_phys(
        &mut self,
        virt: VirtAddr,
        phys: PhysAddr,
        flags: EntryFlags<Arch>,
    ) -> Option<PageFlush<Arch>> {
        self.try_map_phys(virt, phys, flags, None)
            .expect("unaccounted table allocation cannot fail memcg admission")
    }

    pub(crate) unsafe fn try_map_phys(
        &mut self,
        virt: VirtAddr,
        phys: PhysAddr,
        flags: EntryFlags<Arch>,
        account: Option<&Arc<ObjectAccount>>,
    ) -> Result<Option<PageFlush<Arch>>, ChargeFailure> {
        // 验证虚拟地址和物理地址是否对齐
        if !(virt.check_aligned(Arch::PAGE_SIZE) && phys.check_aligned(Arch::PAGE_SIZE)) {
            error!(
                "Try to map unaligned page: virt={:?}, phys={:?}",
                virt, phys
            );
            return Ok(None);
        }

        #[cfg(all(target_arch = "x86_64", feature = "pvm"))]
        if self.supervisor_root.is_some() && !virt.check_user() {
            return Ok(None);
        }
        let virt = VirtAddr::new(virt.data() & (!Arch::PAGE_NEGATIVE_MASK));

        // TODO： 验证flags是否合法

        // 创建页表项
        let entry = PageEntry::new(phys, flags);
        let mut table = self.table();
        loop {
            let Some(i) = table.index_of(virt) else {
                return Ok(None);
            };

            assert!(i < Arch::PAGE_ENTRY_NUM);
            if table.level() == 0 {
                compiler_fence(Ordering::SeqCst);

                table.set_entry(i, entry);
                compiler_fence(Ordering::SeqCst);
                return Ok(Some(PageFlush::new(virt)));
            } else {
                let next_table = table.next_level_table(i);
                if let Some(next_table) = next_table {
                    table = next_table;
                    // debug!("Mapping {:?} to next level table...", virt);
                } else {
                    // 分配下一级页表
                    let Some(frame) = self.allocate_owned_table(account)? else {
                        return Ok(None);
                    };
                    // 设置页表项的flags
                    let flags: EntryFlags<Arch> =
                        EntryFlags::new_page_table(virt.kind() == PageTableKind::User);

                    // 把新分配的页表映射到当前页表
                    self.set_mapping_entry(&table, i, PageEntry::new(frame, flags));

                    // 获取新分配的页表
                    let Some(child) = table.next_level_table(i) else {
                        return Ok(None);
                    };
                    table = child;
                }
            }
        }
    }

    /// Prepare a permanent shared kernel subtree before any user roots are copied.
    /// The caller serializes edits and pins the resulting upper tables for boot lifetime.
    pub(crate) unsafe fn prepare_kernel_subtree(
        &mut self,
        virt: VirtAddr,
        level: usize,
    ) -> Option<()> {
        let mut table = self.table();
        while table.level() > level {
            let index = table.index_of(virt)?;
            let entry = table.entry(index)?;
            if entry.empty() {
                let frame = self.allocate_owned_table(None).ok()??;
                table.set_entry(
                    index,
                    PageEntry::new(frame, EntryFlags::new_page_table(false)),
                )?;
            } else if Arch::entry_is_leaf(table.level(), entry.flags().data()) {
                return None;
            }
            table = table.next_level_table(index)?;
        }
        Some(())
    }

    /// Install a caller-owned, zeroed level-0 kernel table below a pinned level-1 table.
    /// No allocation occurs while editing the shared page tables.
    pub(crate) unsafe fn install_kernel_leaf_table(
        &mut self,
        virt: VirtAddr,
        frame: PhysAddr,
    ) -> Option<CreatedPageTable> {
        let mut table = self.table();
        while table.level() > 1 {
            table = table.next_level_table(table.index_of(virt)?)?;
        }
        let index = table.index_of(virt)?;
        if !table.entry(index)?.empty() {
            return None;
        }
        table.set_entry(
            index,
            PageEntry::new(frame, EntryFlags::new_page_table(false)),
        )?;
        Some(CreatedPageTable {
            parent_base: table.base(),
            parent_phys: table.phys(),
            parent_level: 1,
            index,
            child_phys: frame,
        })
    }

    /// Detach an empty transaction table. Its frame remains owned by the caller
    /// until a subsequent synchronous kernel shootdown has completed.
    pub(crate) unsafe fn detach_empty_kernel_table(&mut self, owned: &CreatedPageTable) -> bool {
        self.try_detach_owned_kernel_table(owned) == Some(true)
    }

    /// Return `None` for a stale ownership record, or whether a live table was detached.
    unsafe fn try_detach_owned_kernel_table(&mut self, owned: &CreatedPageTable) -> Option<bool> {
        let parent =
            PageTable::<Arch>::new(owned.parent_base, owned.parent_phys, owned.parent_level);
        let entry = parent.entry(owned.index)?;
        if !entry.present()
            || entry.address().ok() != Some(owned.child_phys)
            || Arch::entry_is_leaf(owned.parent_level, entry.flags().data())
        {
            return None;
        }
        let child = parent.next_level_table(owned.index)?;
        if !(0..Arch::PAGE_ENTRY_NUM)
            .all(|index| child.entry(index).is_some_and(|entry| entry.empty()))
        {
            return Some(false);
        }
        Some(
            parent
                .set_entry(owned.index, PageEntry::from_usize(0))
                .is_some(),
        )
    }

    /// Map an existing physical range at a specific page-table leaf level.
    ///
    /// The target entry must be empty. Any intermediate tables allocated by this call are appended
    /// to `created_tables`, allowing a higher-level transaction to reclaim only tables it owns.
    pub unsafe fn map_phys_at_level(
        &mut self,
        virt: VirtAddr,
        phys: PhysAddr,
        level: usize,
        flags: EntryFlags<Arch>,
        created_tables: &mut Vec<CreatedPageTable>,
    ) -> Option<PageFlush<Arch>> {
        #[cfg(all(target_arch = "x86_64", feature = "pvm"))]
        if self.supervisor_root.is_some() {
            return None;
        }
        if level >= Arch::PAGE_LEVELS {
            return None;
        }
        let shift = level
            .checked_mul(Arch::PAGE_ENTRY_SHIFT)?
            .checked_add(Arch::PAGE_SHIFT)?;
        let size = 1usize.checked_shl(shift as u32)?;
        if !virt.check_aligned(size) || !phys.check_aligned(size) {
            return None;
        }

        let virt = VirtAddr::new(virt.data() & !Arch::PAGE_NEGATIVE_MASK);
        let mut table = self.table();
        while table.level() > level {
            let index = table.index_of(virt)?;
            let entry = table.entry(index)?;
            if entry.present() {
                if Arch::entry_is_leaf(table.level(), entry.flags().data()) {
                    return None;
                }
                table = table.next_level_table(index)?;
                continue;
            }

            let child_phys = self
                .allocate_owned_table(None)
                .expect("unaccounted allocation cannot fail admission")?;
            let child = PageTable::new(table.entry_base(index)?, child_phys, table.level() - 1);
            table.set_entry(
                index,
                PageEntry::new(
                    child_phys,
                    EntryFlags::new_page_table(virt.kind() == PageTableKind::User),
                ),
            )?;
            created_tables.push(CreatedPageTable {
                parent_base: table.base(),
                parent_phys: table.phys(),
                parent_level: table.level(),
                index,
                child_phys,
            });
            table = child;
        }

        let index = table.index_of(virt)?;
        if !table.entry(index)?.empty() {
            return None;
        }
        let flags = if level == 0 {
            flags
        } else {
            flags.set_huge_page(true)
        };
        table.set_entry(index, PageEntry::new(phys, flags))?;
        Some(PageFlush::new(virt))
    }

    /// Return whether every top-level slot covering `[start, end)` already points at a shared
    /// kernel page-table subtree. Device-linear mappings may add lower-level entries to an existing
    /// shared subtree, but must not create a new top-level entry visible only in the current CR3.
    pub unsafe fn has_existing_top_level_subtrees(&self, start: VirtAddr, end: VirtAddr) -> bool {
        if start >= end {
            return false;
        }
        let table = self.table();
        let top_level_size_shift = (Arch::PAGE_LEVELS - 1)
            .checked_mul(Arch::PAGE_ENTRY_SHIFT)
            .and_then(|shift| shift.checked_add(Arch::PAGE_SHIFT));
        let Some(top_level_size) =
            top_level_size_shift.and_then(|shift| 1usize.checked_shl(shift as u32))
        else {
            return false;
        };
        let mut address = start.data();
        while address < end.data() {
            let vaddr = VirtAddr::new(address);
            let Some(index) = table.index_of(vaddr) else {
                return false;
            };
            let Some(entry) = table.entry(index) else {
                return false;
            };
            if !entry.present() || Arch::entry_is_leaf(table.level(), entry.flags().data()) {
                return false;
            }
            let next = (address & !(top_level_size - 1)).saturating_add(top_level_size);
            if next <= address {
                return false;
            }
            address = next.min(end.data());
        }
        true
    }

    /// Clear exactly the leaf entry at `level`, without descending through a huge mapping and
    /// without freeing intermediate page tables.
    pub unsafe fn clear_mapping_at_level(
        &mut self,
        virt: VirtAddr,
        level: usize,
    ) -> Option<(PhysAddr, EntryFlags<Arch>)> {
        let mut table = self.table();
        while table.level() > level {
            let index = table.index_of(virt)?;
            let entry = table.entry(index)?;
            if !entry.present() || Arch::entry_is_leaf(table.level(), entry.flags().data()) {
                return None;
            }
            table = table.next_level_table(index)?;
        }
        let index = table.index_of(virt)?;
        let entry = table.entry(index)?;
        if !entry.present() || !Arch::entry_is_leaf(level, entry.flags().data()) {
            return None;
        }
        table.set_entry(index, PageEntry::from_usize(0))?;
        Some((entry.address().ok()?, entry.flags()))
    }

    /// Partition live records and detached tables in place, dropping stale records.
    /// Returns the start of the detached suffix, which can be freed only after shootdown.
    pub(crate) unsafe fn detach_created_kernel_tables(
        &mut self,
        created_tables: &mut Vec<CreatedPageTable>,
    ) -> usize {
        // This transaction API is for shared kernel device-linear mappings.
        // User receipts may only leave the ledger through the gather-aware
        // unmap API; retained empty tables are freed with their owning mm.
        assert!(
            self.user_tables.is_none(),
            "user table retirement requires a gather sink"
        );
        // A lower-level table must be detached before the parent that points to it. Records that
        // are still non-empty remain owned and are retried by a later device-mapping teardown.
        created_tables.sort_unstable_by_key(|owned| owned.parent_level);
        let mut live_end = 0;
        let mut detached_end = 0;
        for index in 0..created_tables.len() {
            let Some(detached) = self.try_detach_owned_kernel_table(&created_tables[index]) else {
                continue;
            };
            created_tables.swap(index, detached_end);
            if !detached {
                created_tables.swap(detached_end, live_end);
                live_end += 1;
            }
            detached_end += 1;
        }
        created_tables.truncate(detached_end);
        live_end
    }

    /// 进行大页映射
    pub unsafe fn map_huge_page(
        &mut self,
        virt: VirtAddr,
        flags: EntryFlags<Arch>,
    ) -> Option<PageFlush<Arch>> {
        #[cfg(all(target_arch = "x86_64", feature = "pvm"))]
        if self.supervisor_root.is_some() {
            return None;
        }
        // 验证虚拟地址是否对齐
        if !(virt.check_aligned(Arch::PAGE_SIZE)) {
            error!("Try to map unaligned page: virt={:?}", virt);
            return None;
        }

        let virt = VirtAddr::new(virt.data() & (!Arch::PAGE_NEGATIVE_MASK));

        let mut table = self.table();
        loop {
            let i = table.index_of(virt)?;
            assert!(i < Arch::PAGE_ENTRY_NUM);
            let next_table = table.next_level_table(i);
            if let Some(next_table) = next_table {
                table = next_table;
            } else {
                break;
            }
        }

        // 支持2M、1G大页，即页表层级为1、2级的页表可以映射大页
        if table.level == 0 || table.level > 2 {
            return None;
        }

        let (phys, count) = self.frame_allocator.allocate(PageFrameCount::new(
            Arch::PAGE_ENTRY_NUM.pow(table.level as u32),
        ))?;

        MMArch::write_bytes(
            MMArch::phys_2_virt(phys).unwrap(),
            0,
            MMArch::PAGE_SIZE * count.data(),
        );

        table.set_entry(
            table.index_of(virt)?,
            PageEntry::new(phys, flags.set_huge_page(true)),
        )?;
        Some(PageFlush::new(virt))
    }

    /// 为虚拟地址分配指定层级的页表
    /// ## 参数
    ///
    /// - `virt`: 虚拟地址
    /// - `level`: 指定页表层级
    ///
    /// ## 返回值
    /// - Some(PageTable<Arch>): 虚拟地址对应层级的页表
    /// - None: 对应页表不存在
    pub unsafe fn allocate_table(
        &mut self,
        virt: VirtAddr,
        level: usize,
    ) -> Option<PageTable<Arch>> {
        self.try_allocate_table(virt, level, None)
            .expect("unaccounted allocation cannot fail admission")
    }

    pub(crate) unsafe fn try_allocate_table(
        &mut self,
        virt: VirtAddr,
        level: usize,
        account: Option<&Arc<ObjectAccount>>,
    ) -> Result<Option<PageTable<Arch>>, ChargeFailure> {
        #[cfg(all(target_arch = "x86_64", feature = "pvm"))]
        if self.supervisor_root.is_some() && !virt.check_user() {
            return Ok(None);
        }
        let Some(parent) = self.get_table(virt, level + 1) else {
            return Ok(None);
        };
        self.try_child_table_with(&parent, virt, |mapper| mapper.allocate_owned_table(account))
    }

    /// Walk once from the owned user root, charging only missing tables.
    /// Preserve physical allocation failures for recovery outside the mm lock.
    ///
    /// # Safety
    /// The caller must exclude table edits until it is done with the leaf table.
    pub(crate) unsafe fn try_user_leaf_table(
        &mut self,
        virt: VirtAddr,
        creator: &Arc<ObjectAccount>,
    ) -> Result<PageTable<Arch>, MemoryAllocationError> {
        #[cfg(all(target_arch = "x86_64", feature = "pvm"))]
        if self.supervisor_root.is_some() && !virt.check_user() {
            return Err(SystemError::EFAULT.into());
        }
        let mut table = self.table();
        while table.level() != 0 {
            table = self
                .try_child_table_with(&table, virt, |mapper| {
                    mapper
                        .try_allocate_owned_table(Some(creator), |a| a.allocate_table_frame())
                        .map(Some)
                })?
                .ok_or(SystemError::EFAULT)?;
        }
        Ok(table)
    }

    unsafe fn try_child_table_with<E>(
        &mut self,
        table: &PageTable<Arch>,
        virt: VirtAddr,
        allocate: impl FnOnce(&mut Self) -> Result<Option<PhysAddr>, E>,
    ) -> Result<Option<PageTable<Arch>>, E> {
        let Some(i) = table.index_of(virt) else {
            return Ok(None);
        };
        let Some(entry) = table.entry(i) else {
            return Ok(None);
        };
        if let Ok(phys) = entry.address() {
            if Arch::entry_is_leaf(table.level(), entry.flags().data()) {
                return Ok(None);
            }
            return Ok(table
                .entry_base(i)
                .map(|base| PageTable::new(base, phys, table.level() - 1)));
        }
        if !entry.empty() {
            return Ok(None);
        }
        let Some(frame) = allocate(self)? else {
            return Ok(None);
        };

        // 设置页表项的flags
        let flags: EntryFlags<Arch> =
            EntryFlags::new_page_table(virt.kind() == PageTableKind::User);

        self.set_mapping_entry(table, i, PageEntry::new(frame, flags));
        Ok(table.next_level_table(i))
    }

    /// 获取虚拟地址的指定层级页表
    /// ## 参数
    ///
    /// - `virt`: 虚拟地址
    /// - `level`: 指定页表层级
    ///
    /// ## 返回值
    /// - Some(PageTable<Arch>): 虚拟地址对应层级的页表
    /// - None: 对应页表不存在
    pub fn get_table(&self, virt: VirtAddr, level: usize) -> Option<PageTable<Arch>> {
        #[cfg(target_arch = "x86_64")]
        {
            let root = self.table();
            let start = root.level();
            return crate::arch::x86_64::paging::walk_to_level(
                root,
                virt.data() as u64,
                start,
                level,
                |table, slot, parent_level| unsafe {
                    use crate::arch::x86_64::paging::table_address;

                    if table.index_of(virt)? != slot {
                        return None;
                    }
                    let address = table_address(parent_level, table.entry(slot)?.data() as u64)?;
                    Some(PageTable::new(
                        table.entry_base(slot)?,
                        PhysAddr::new(address as usize),
                        parent_level - 1,
                    ))
                },
            );
        }
        #[cfg(not(target_arch = "x86_64"))]
        {
            let mut table = self.table();
            if level > Arch::PAGE_LEVELS - 1 {
                return None;
            }

            unsafe {
                loop {
                    if table.level == level {
                        return Some(table);
                    }
                    let i = table.index_of(virt)?;
                    assert!(i < Arch::PAGE_ENTRY_NUM);

                    table = table.next_level_table(i)?;
                }
            }
        }
    }

    /// Walk to the base-page table without treating a large leaf as a table.
    ///
    /// # Safety
    /// The caller keeps the mapper and its table hierarchy stable through
    /// both this walk and use of the returned table.
    pub(crate) unsafe fn base_page_table(
        &self,
        virt: VirtAddr,
    ) -> Result<Option<PageTable<Arch>>, SystemError> {
        let mut table = self.table();
        while table.level() != 0 {
            let index = table.index_of(virt).ok_or(SystemError::EFAULT)?;
            let entry = table.entry(index).ok_or(SystemError::EFAULT)?;
            let Ok(physical) = entry.address() else {
                return Ok(None);
            };
            if Arch::entry_is_leaf(table.level(), entry.flags().data()) {
                return Err(SystemError::EOPNOTSUPP_OR_ENOTSUP);
            }
            let base = table.entry_base(index).ok_or(SystemError::EFAULT)?;
            table = PageTable::new(base, physical, table.level() - 1);
        }
        Ok(Some(table))
    }

    /// Demote a shared PVM direct-map leaf before a base-page permission change.
    /// The caller holds the writable kernel mapper and flushes the changed addresses.
    #[cfg(all(target_arch = "x86_64", feature = "pvm"))]
    pub(crate) unsafe fn prepare_pvm_direct_map_leaf(
        &mut self,
        virt: VirtAddr,
    ) -> Result<(), SystemError> {
        let ram = crate::arch::x86_64::pvm::DIRECT_RAM_FLAGS as usize;
        let mut table = self.table();
        while table.level() != 0 {
            let index = table.index_of(virt).ok_or(SystemError::EFAULT)?;
            let entry = table.entry(index).ok_or(SystemError::EFAULT)?;
            let physical = entry.address().map_err(|_| SystemError::EFAULT)?;
            let base = table.entry_base(index).ok_or(SystemError::EFAULT)?;
            if Arch::entry_is_leaf(table.level(), entry.flags().data()) {
                let size = Arch::PAGE_SIZE * Arch::PAGE_ENTRY_NUM;
                if table.level() != 1
                    || entry.flags().data() != (ram | Arch::ENTRY_FLAG_HUGE_PAGE)
                    || !physical.data().is_multiple_of(size)
                    || Arch::phys_2_virt(physical) != Some(VirtAddr::new(virt.data() & !(size - 1)))
                {
                    return Err(SystemError::EFAULT);
                }
                let child_phys = self
                    .frame_allocator
                    .allocate_table_frame()
                    .ok_or(SystemError::ENOMEM)?;
                let child = PageTable::<Arch>::new(base, child_phys, 0);
                let flags = EntryFlags::from_data(ram);
                for slot in 0..Arch::PAGE_ENTRY_NUM {
                    child
                        .set_entry(
                            slot,
                            PageEntry::new(physical + slot * Arch::PAGE_SIZE, flags),
                        )
                        .expect("valid PVM direct-map child slot");
                }
                compiler_fence(Ordering::Release);
                table
                    .set_entry(
                        index,
                        PageEntry::new(child_phys, EntryFlags::new_page_table(false)),
                    )
                    .expect("valid PVM direct-map parent slot");
                return Ok(());
            }
            table = PageTable::new(base, physical, table.level() - 1);
        }
        Ok(())
    }

    /// 获取虚拟地址在指定层级页表的PageEntry
    /// ## 参数
    ///
    /// - `virt`: 虚拟地址
    /// - `level`: 指定页表层级
    ///
    /// ## 返回值
    /// - Some(PageEntry<Arch>): 虚拟地址在指定层级的页表的有效PageEntry
    /// - None: 无对应的有效PageEntry
    pub fn get_entry(&self, virt: VirtAddr, level: usize) -> Option<PageEntry<Arch>> {
        let table = self.get_table(virt, level)?;
        let i = table.index_of(virt)?;
        let entry = unsafe { table.entry(i) }?;

        if !entry.empty() {
            Some(entry)
        } else {
            None
        }

        // let mut table = self.table();
        // if level > Arch::PAGE_LEVELS - 1 {
        //     return None;
        // }
        // unsafe {
        //     loop {
        //         let i = table.index_of(virt)?;
        //         assert!(i < Arch::PAGE_ENTRY_NUM);

        //         if table.level == level {
        //             let entry = table.entry(i)?;
        //             if !entry.empty() {
        //                 return Some(entry);
        //             } else {
        //                 return None;
        //             }
        //         }

        //         table = table.next_level_table(i)?;
        //     }
        // }
    }

    /// Locate an existing order-0 leaf without descending through a huge page.
    ///
    /// # Safety
    /// The caller holds this user MM's write guard and PT edit serialization.
    /// The returned slot may only outlive PT serialization while that MM write
    /// guard keeps this anonymous mapping's table hierarchy stable. No tables
    /// are allocated or retired. Atomic exchange is required to retain A/D
    /// updates made by hardware independently of software PT locks.
    #[cfg(target_arch = "x86_64")]
    pub(crate) unsafe fn migration_leaf(
        &self,
        virt: VirtAddr,
    ) -> Option<&core::sync::atomic::AtomicUsize> {
        let mut table = self.table();
        loop {
            let index = table.index_of(virt)?;
            if table.level() == 0 {
                return Some(
                    &*table
                        .entry_virt(index)?
                        .as_ptr::<core::sync::atomic::AtomicUsize>(),
                );
            }
            let entry = table.entry(index)?;
            if !entry.flags().present() || entry.flags().has_flag(Arch::ENTRY_FLAG_HUGE_PAGE) {
                return None;
            }
            table = table.next_level_table(index)?;
        }
    }

    /// 将物理地址映射到具有线性偏移量的虚拟地址
    #[allow(dead_code)]
    pub unsafe fn map_linearly(
        &mut self,
        phys: PhysAddr,
        flags: EntryFlags<Arch>,
    ) -> Option<(VirtAddr, PageFlush<Arch>)> {
        let virt: VirtAddr = Arch::phys_2_virt(phys)?;
        return self.map_phys(virt, phys, flags).map(|flush| (virt, flush));
    }

    /// 修改虚拟地址的页表项的flags，并返回页表项刷新器
    ///
    /// 请注意，需要在修改完flags后，调用刷新器的flush方法，才能使修改生效
    ///
    /// ## 参数
    /// - virt 虚拟地址
    /// - flags 新的页表项的flags
    ///
    /// ## 返回值
    ///
    /// 如果修改成功，返回刷新器，否则返回None
    pub unsafe fn remap(
        &mut self,
        virt: VirtAddr,
        flags: EntryFlags<Arch>,
    ) -> Option<PageFlush<Arch>> {
        return self
            .visit(virt, |p1, i| {
                let mut entry = p1.entry(i)?;

                entry.set_flags(flags);
                p1.set_entry(i, entry);
                Some(PageFlush::new(virt))
            })
            .flatten();
    }

    /// Change flags within one leaf table. Reject a crossing before any write.
    ///
    /// # Safety
    /// The caller must own the mappings, serialize edits and flush the range
    /// before publishing it or returning the backing frames.
    pub(crate) unsafe fn remap_leaf_range(
        &mut self,
        start: VirtAddr,
        pages: usize,
        flags: impl Fn(VirtAddr) -> EntryFlags<Arch>,
    ) -> Option<()> {
        self.visit(start, |table, first| {
            if pages > Arch::PAGE_ENTRY_NUM - first {
                return None;
            }
            // Both entry operations fail only for an out-of-bounds index.
            for offset in 0..pages {
                let index = first + offset;
                let mut entry = table.entry(index).unwrap();
                entry.set_flags(flags(start + offset * Arch::PAGE_SIZE));
                table.set_entry(index, entry).unwrap();
            }
            Some(())
        })?
    }

    /// Modify the leaf PTE flags of an existing mapping without allocating or freeing any page-table pages.
    ///
    /// This variant only touches an already present leaf entry and therefore works with `&self`.
    /// It is intended for reverse-mapping walkers such as `mkclean` / file truncate zap, which
    /// run under a separate page-table edit lock and must not require `&mut PageMapper`.
    pub unsafe fn remap_present(
        &self,
        virt: VirtAddr,
        flags: EntryFlags<Arch>,
    ) -> Option<PageFlush<Arch>> {
        self.visit(virt, |p1, i| {
            let mut entry = p1.entry(i)?;
            if entry.empty() {
                return None;
            }

            entry.set_flags(flags);
            p1.set_entry(i, entry);
            Some(PageFlush::new(virt))
        })
        .flatten()
    }

    /// 根据虚拟地址，查找页表，获取对应的物理地址和页表项的flags
    ///
    /// ## 参数
    ///
    /// - virt 虚拟地址
    ///
    /// ## 返回值
    ///
    /// 如果查找成功，返回物理地址和页表项的flags，否则返回None
    pub fn translate(&self, virt: VirtAddr) -> Option<(PhysAddr, EntryFlags<Arch>)> {
        let entry: PageEntry<Arch> = self.visit(virt, |p1, i| unsafe { p1.entry(i) })??;
        let paddr = entry.address().ok()?;
        let flags = entry.flags();
        return Some((paddr, flags));
    }

    /// Visit resident base-page mappings in a user interval, including
    /// software-resident entries such as PROT_NONE. Missing subtrees and
    /// higher-level leaves are skipped.
    ///
    /// # Safety
    /// The endpoints must define a non-wrapping, page-aligned user interval.
    /// The caller must keep the page-table topology and mapped PFNs stable
    /// throughout the walk, including in the callback.
    pub(crate) unsafe fn visit_user_base_page_mappings(
        &self,
        start: VirtAddr,
        end: VirtAddr,
        mut visit: impl FnMut(VirtAddr, PhysAddr) -> ControlFlow<()>,
    ) -> ControlFlow<()> {
        self.table()
            .visit_base_page_mappings(start, end, &mut visit)
    }

    /// 取消虚拟地址的映射，释放页面，并返回页表项刷新器
    ///
    /// 请注意，需要在取消映射后，调用刷新器的flush方法，才能使修改生效
    ///
    /// ## 参数
    ///
    /// - virt 虚拟地址
    /// - unmap_parents 是否在父页表内，取消空闲子页表的映射
    ///
    /// ## 返回值
    /// 如果取消成功，返回刷新器，否则返回None
    #[allow(dead_code)]
    pub unsafe fn unmap(&mut self, virt: VirtAddr, unmap_parents: bool) -> Option<PageFlush<Arch>> {
        let (paddr, _, flusher) = self.unmap_phys(virt, unmap_parents)?;
        self.frame_allocator.free_one(paddr);
        return Some(flusher);
    }

    /// 取消虚拟地址的映射，并返回物理地址和页表项的flags
    ///
    /// ## 参数
    ///
    /// - vaddr 虚拟地址
    /// - unmap_parents 是否在父页表内，取消空闲子页表的映射
    ///
    /// ## 返回值
    ///
    /// 如果取消成功，返回物理地址和页表项的flags，否则返回None
    pub unsafe fn unmap_phys(
        &mut self,
        virt: VirtAddr,
        unmap_parents: bool,
    ) -> Option<(PhysAddr, EntryFlags<Arch>, PageFlush<Arch>)> {
        // Kernel / borrowed consumers retain their independent TLB contract.
        // Owned user consumers must choose gather or explicit preserve_tables.
        self.unmap_phys_with_freed_tables(virt, unmap_parents)
            .map(|(paddr, flags, flush, _freed)| (paddr, flags, flush))
    }

    /// Same as `unmap_phys`, but also returns whether intermediate page-table pages were freed during unmapping.
    ///
    /// Freed intermediate page-table pages (i.e. this unmap caused a page table level to become empty and
    /// be returned to the allocator) means that other CPUs' TLBs may still cache intermediate-level translation
    /// entries pointing to those pages (corresponding to `tlb->freed_tables` in Linux). The caller should
    /// pass this information to [`MmuGather`] so that shootdown triggers a full-mm invalidation instead of
    /// per-page invlpg, preventing Paging-Structure Cache from retaining stale entries.
    ///
    /// [`MmuGather`]: crate::mm::mmu_gather::MmuGather
    pub unsafe fn unmap_phys_with_freed_tables(
        &mut self,
        virt: VirtAddr,
        unmap_parents: bool,
    ) -> Option<(PhysAddr, EntryFlags<Arch>, PageFlush<Arch>, bool)> {
        assert!(
            self.user_tables.is_none(),
            "owned user unmap requires a gather sink or preserve_tables"
        );
        if !virt.check_aligned(Arch::PAGE_SIZE) {
            error!("Try to unmap unaligned page: virt={:?}", virt);
            return None;
        }

        let table = self.table();
        let mut cleanup = UnmapTableCleanup {
            freed_tables: false,
            user_tables: None,
            detached: DetachedUserTables::new(),
        };
        unmap_phys_inner(
            virt,
            &table,
            unmap_parents,
            &mut self.frame_allocator,
            &mut cleanup,
            #[cfg(all(target_arch = "x86_64", feature = "pvm"))]
            None,
        )
        .map(|step| {
            let (paddr, flags) = step.leaf;
            (
                paddr,
                flags,
                PageFlush::<Arch>::new(virt),
                cleanup.freed_tables,
            )
        })
    }

    /// Unlink user tables without physically freeing them. The returned chain
    /// must be consumed by MmuGather while all frames are still alive.
    pub(crate) unsafe fn unmap_phys_gather(
        &mut self,
        virt: VirtAddr,
        unmap_parents: bool,
        gather: &mut crate::mm::mmu_gather::MmuGather<'_>,
    ) -> Option<(PhysAddr, EntryFlags<Arch>, PageFlush<Arch>)> {
        if !virt.check_aligned(Arch::PAGE_SIZE) {
            return None;
        }
        let table = self.table();
        let mut cleanup = UnmapTableCleanup {
            freed_tables: false,
            user_tables: self.user_tables.as_mut(),
            detached: DetachedUserTables::new(),
        };
        let step = unmap_phys_inner(
            virt,
            &table,
            unmap_parents,
            &mut self.frame_allocator,
            &mut cleanup,
            #[cfg(all(target_arch = "x86_64", feature = "pvm"))]
            self.supervisor_root,
        )?;
        let (phys, flags) = step.leaf;
        gather.stash_user_tables(cleanup.detached);
        Some((phys, flags, PageFlush::new(virt)))
    }

    /// Clear an existing leaf PTE without freeing intermediate page-table pages.
    ///
    /// This is the non-allocating / non-freeing counterpart used by cross-mm file-rmap walkers.
    /// Keeping parent page tables intact avoids needing access to the frame allocator and mirrors
    /// Linux's `zap_pte_range()` style leaf-only invalidation.
    pub unsafe fn unmap_phys_preserve_tables(
        &self,
        virt: VirtAddr,
    ) -> Option<(PhysAddr, EntryFlags<Arch>, PageFlush<Arch>)> {
        self.unmap_phys_preserve_tables_if(virt, |_, _| true)
    }

    /// Conditional leaf clear under the caller's page-table edit lock.
    /// The predicate must only inspect the supplied values: no allocation,
    /// blocking or lock acquisition is permitted inside this callback.
    pub(crate) unsafe fn unmap_phys_preserve_tables_if(
        &self,
        virt: VirtAddr,
        predicate: impl FnOnce(PhysAddr, EntryFlags<Arch>) -> bool,
    ) -> Option<(PhysAddr, EntryFlags<Arch>, PageFlush<Arch>)> {
        if !virt.check_aligned(Arch::PAGE_SIZE) {
            error!("Try to unmap unaligned page: virt={:?}", virt);
            return None;
        }

        self.visit(virt, |p1, i| {
            let entry = p1.entry(i)?;
            if entry.empty() {
                return None;
            }
            let address = entry.address().ok()?;
            let flags = entry.flags();
            if !predicate(address, flags) {
                return None;
            }
            p1.set_entry(i, PageEntry::from_usize(0));
            Some((address, flags, PageFlush::<Arch>::new(virt)))
        })
        .flatten()
    }

    /// 在页表中，访问虚拟地址对应的页表项，并调用传入的函数F
    fn visit<T>(
        &self,
        virt: VirtAddr,
        f: impl FnOnce(&mut PageTable<Arch>, usize) -> T,
    ) -> Option<T> {
        let mut table = self.table();
        unsafe {
            loop {
                let i = table.index_of(virt)?;
                if table.level() == 0 {
                    return Some(f(&mut table, i));
                } else {
                    table = table.next_level_table(i)?;
                }
            }
        }
    }
}

#[cfg(all(target_arch = "x86_64", feature = "pvm"))]
unsafe fn set_pvm_supervisor_slot<Arch: MemoryManagementArch>(
    root: PhysAddr,
    index: usize,
    entry: usize,
) {
    assert!(index < Arch::PAGE_KERNEL_INDEX);
    let supervisor = PageTable::<Arch>::new(VirtAddr::new(0), root, Arch::PAGE_LEVELS - 1);
    let mirrored = if entry == 0 {
        0
    } else {
        entry | Arch::ENTRY_FLAG_NO_EXEC
    };
    supervisor
        .set_entry(index, PageEntry::from_usize(mirrored))
        .expect("PVM supervisor root is not mapped");
}

struct UnmapTableCleanup<'a> {
    freed_tables: bool,
    user_tables: Option<&'a mut HashMap<PhysAddr, Box<UserTableFrame>>>,
    detached: DetachedUserTables,
}

struct UnmapStep<Arch: MemoryManagementArch> {
    leaf: (PhysAddr, EntryFlags<Arch>),
    // None means the child table stayed linked and ancestors are still live.
    cleared_slot: Option<usize>,
}

/// Remove a leaf and report whether this level lost an entry.
///
/// # Safety
/// The caller must exclude concurrent page-table edits and invalidate
/// translations before reusing detached user frames.
unsafe fn unmap_phys_inner<Arch: MemoryManagementArch>(
    vaddr: VirtAddr,
    table: &PageTable<Arch>,
    unmap_parents: bool,
    allocator: &mut impl FrameAllocator,
    cleanup: &mut UnmapTableCleanup<'_>,
    #[cfg(all(target_arch = "x86_64", feature = "pvm"))] root_mirror: Option<PhysAddr>,
) -> Option<UnmapStep<Arch>> {
    // 获取页表项的索引
    let i = table.index_of(vaddr)?;

    // 如果当前是最后一级页表，直接取消页面映射
    if table.level() == 0 {
        return Some(UnmapStep {
            leaf: table.clear_leaf(i)?,
            cleared_slot: Some(i),
        });
    }

    let subtable = table.next_level_table(i)?;
    // 递归地取消映射
    let mut step = unmap_phys_inner(
        vaddr,
        &subtable,
        unmap_parents,
        allocator,
        cleanup,
        #[cfg(all(target_arch = "x86_64", feature = "pvm"))]
        None,
    )?;

    // A retained child is itself a live entry in every ancestor.
    let Some(slot) = step.cleared_slot.take() else {
        return Some(step);
    };
    if !unmap_parents || subtable.has_present_entries(slot) {
        return Some(step);
    }
    #[cfg(all(target_arch = "x86_64", feature = "pvm"))]
    if let Some(supervisor) = root_mirror {
        set_pvm_supervisor_slot::<Arch>(supervisor, i, 0);
    }
    // Unlink the empty table before releasing its frame.
    table.set_entry(i, PageEntry::from_usize(0));
    // User table frames stay pinned until the gather completes.
    if let Some(tables) = cleanup.user_tables.as_deref_mut() {
        let receipt = tables
            .remove(&subtable.phys())
            .expect("owned user table missing unique frame receipt");
        cleanup.detached.push(receipt);
    } else {
        allocator.free_one(subtable.phys());
    }
    // Mark: intermediate page-table pages were freed; upper layer needs a heavier shootdown for this mm (`freed_tables`).
    cleanup.freed_tables = true;
    step.cleared_slot = Some(i);
    Some(step)
}

impl<Arch, F: Debug> Debug for PageMapper<Arch, F> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PageMapper")
            .field("table_paddr", &self.table_paddr)
            .field("frame_allocator", &self.frame_allocator)
            .finish()
    }
}

/// 页表刷新器的trait
pub trait Flusher<Arch: MemoryManagementArch> {
    /// 取消对指定的page flusher的刷新
    fn consume(&mut self, flush: PageFlush<Arch>);
}

/// Invalidate one local TLB entry when explicitly flushed or dropped.
/// `ignore()` transfers that responsibility to the caller's later barrier.
#[must_use = "Flush, drop, or consume this token through a matching TLB barrier"]
pub struct PageFlush<Arch: MemoryManagementArch> {
    virt: VirtAddr,
    phantom: PhantomData<Arch>,
}

impl<Arch: MemoryManagementArch> PageFlush<Arch> {
    pub fn new(virt: VirtAddr) -> Self {
        return Self {
            virt,
            phantom: PhantomData,
        };
    }

    pub fn flush(self) {
        drop(self);
    }

    /// 忽略掉这个刷新器
    pub unsafe fn ignore(self) {
        mem::forget(self);
    }
}

impl<Arch: MemoryManagementArch> Drop for PageFlush<Arch> {
    fn drop(&mut self) {
        unsafe {
            Arch::invalidate_page(self.virt);
        }
    }
}

/// Invalidate the entire local TLB when explicitly flushed or dropped.
/// `ignore()` transfers that responsibility to the caller's later barrier.
///
/// # Usage Constraints
///
/// **Only allowed for mappings not attached to any user `AddressSpace`**, for example:
///
/// - Kernel-mode fixed mappings (kernel mapper)
/// - DMA / IO remap regions that are never loaded as a user mm by another CPU
///
/// Any user-mm PTE modification must go through [`MmuGather`] + [`AddressSpace::flush_tlb_range`],
/// which perform synchronous shootdown on all `active_cpus`, preventing stale TLB hits on freed physical pages.
///
/// A flush initiated with `PageFlushAll` only takes effect on the current CPU (`invalidate_all`)
/// and does not perform cross-core shootdown; using it in a user-mm scenario would break TLB
/// consistency (risk 4).
///
/// [`MmuGather`]: crate::mm::mmu_gather::MmuGather
/// [`AddressSpace::flush_tlb_range`]: crate::mm::ucontext::AddressSpace::flush_tlb_range
#[must_use = "Flush, drop, or consume this token through a matching TLB barrier"]
pub struct PageFlushAll<Arch: MemoryManagementArch> {
    phantom: PhantomData<fn() -> Arch>,
}

#[allow(dead_code)]
impl<Arch: MemoryManagementArch> PageFlushAll<Arch> {
    pub fn new() -> Self {
        return Self {
            phantom: PhantomData,
        };
    }

    pub fn flush(self) {
        drop(self);
    }

    /// 忽略掉这个刷新器
    pub unsafe fn ignore(self) {
        mem::forget(self);
    }
}

impl<Arch: MemoryManagementArch> Flusher<Arch> for PageFlushAll<Arch> {
    /// 为page flush all 实现consume，消除对单个页面的刷新。（刷新整个页表了就不需要刷新单个页面了）
    fn consume(&mut self, flush: PageFlush<Arch>) {
        unsafe { flush.ignore() };
    }
}

impl<Arch: MemoryManagementArch, T: Flusher<Arch> + ?Sized> Flusher<Arch> for &mut T {
    /// 允许一个flusher consume掉另一个flusher
    fn consume(&mut self, flush: PageFlush<Arch>) {
        <T as Flusher<Arch>>::consume(self, flush);
    }
}

impl<Arch: MemoryManagementArch> Flusher<Arch> for () {
    fn consume(&mut self, _flush: PageFlush<Arch>) {}
}

/// "Deferred" flusher: silently forgets `PageFlush` on consume;
/// the caller is responsible for performing a unified mm-aware `AddressSpace::flush_tlb_range` flush later.
///
/// This kind of flusher performs no TLB invalidation; suitable for mprotect/mremap/madvise/munmap etc.
/// where the pattern is "modify PTEs + unified shootdown afterwards".
#[derive(Debug, Default)]
pub struct DeferredFlusher;

impl DeferredFlusher {
    #[inline]
    pub const fn new() -> Self {
        Self
    }
}

impl<Arch: MemoryManagementArch> Flusher<Arch> for DeferredFlusher {
    #[inline]
    fn consume(&mut self, flush: PageFlush<Arch>) {
        // SAFETY: caller guarantees that AddressSpace::flush_tlb_range will be called later for unified TLB flush.
        unsafe { flush.ignore() };
    }
}

impl<Arch: MemoryManagementArch> Drop for PageFlushAll<Arch> {
    fn drop(&mut self) {
        unsafe {
            Arch::invalidate_all();
        }
    }
}

/// # 把一个地址向下对齐到页大小
pub fn round_down_to_page_size(addr: usize) -> usize {
    addr & !(MMArch::PAGE_SIZE - 1)
}

/// # 把一个地址向上对齐到页大小
pub fn round_up_to_page_size(addr: usize) -> usize {
    round_down_to_page_size(addr + MMArch::PAGE_SIZE - 1)
}
