use super::*;
use crate::cgroup::memory::{accounting::KernelByteKind, owned::OwnedBox};
use crate::filesystem::vfs::VmaOpenRollback;
use crate::libs::resource_wait::ResourceMutex;

use core::ops::ControlFlow;

// Keep each pass under the page registry lock small, independently of TLB retirement.
const UNMAP_SCAN_BATCH: usize = 32;

/// The caller serializes PTE edits (or exclusively owns the dying mm). Finish
/// the walk before clearing any entry: whole-VMA unmap can unlink leaf tables.
fn collect_unmap_batch<'a>(
    mapper: &PageMapper,
    cursor: &mut VirtAddr,
    end: VirtAddr,
    slots: &'a mut [(VirtAddr, PhysAddr); UNMAP_SCAN_BATCH],
) -> &'a [(VirtAddr, PhysAddr)] {
    let mut count = 0;
    let result = unsafe {
        mapper.visit_user_base_page_mappings(*cursor, end, |virt, phys| {
            slots[count] = (virt, phys);
            count += 1;
            if count == slots.len() {
                ControlFlow::Break(())
            } else {
                ControlFlow::Continue(())
            }
        })
    };
    *cursor = if result.is_break() {
        slots[count - 1].0 + MMArch::PAGE_SIZE
    } else {
        end
    };
    &slots[..count]
}

/// Keep registry owners and this transaction's TLB pin together until all
/// registry/Page guards have gone. No allocation is needed for the batch.
struct UnmappedPage {
    page: Arc<Page>,
    retired: Retirement,
}

enum Retirement {
    StillMapped,
    Detached {
        _owners: crate::mm::page::retirement::RetiredPageOwners,
    },
    Retry,
}

/// Classification of a present user PTE in a VMA.
///
/// VM_PFNMAP is explicitly driver-owned and pinned by its VMA backing; it
/// bypasses ordinary Page bookkeeping even for registered physical pages.
/// Otherwise, a missing Page is accepted only for VM_MIXEDMAP (external PFNs).
/// This classification is shared by split, fork, unmap, mlock and mremap.
#[derive(Debug)]
pub enum PresentPfn {
    Managed(Arc<Page>),
    Zero,
    External,
}

/// A locked VMA (Virtual Memory Area)
///
/// Note: benchmark to determine whether SpinLock or RwLock performs better.
#[derive(Debug)]
pub struct LockedVMA {
    /// Used for hash computation, avoiding the need to acquire the VMA lock for hashing.
    id: usize,
    /// Stable identity of the logical mapping across VMA splits.
    lineage_id: u64,
    state_seq: AtomicU64,
    vma: OwnedBox<ResourceMutex<VMA>>,
}

impl core::hash::Hash for LockedVMA {
    fn hash<H: Hasher>(&self, state: &mut H) {
        self.id.hash(state);
    }
}

impl PartialEq for LockedVMA {
    fn eq(&self, other: &Self) -> bool {
        self.id.eq(&other.id)
    }
}

impl Eq for LockedVMA {}

#[allow(dead_code)]
impl LockedVMA {
    /// Existing page-cache selftest entry uses an unpublished, truly allocated
    /// VMA body. No PTE/rmap state is fabricated by this lifetime assertion.
    pub(crate) fn debug_accounted_body_lifetime() -> Result<bool, MemoryAllocationError> {
        let account = crate::cgroup::memory::MemoryAccount::new(0, None)?;
        let creator = ObjectAccount::new_for_selftest(&account)?;
        let vma = Self::try_new(
            VMA::new(
                VirtRegion::new(VirtAddr::new(MMArch::PAGE_SIZE), MMArch::PAGE_SIZE),
                VmFlags::VM_NONE,
                EntryFlags::new(),
                None,
                None,
                false,
            ),
            &creator,
        )?;
        let weak = Arc::downgrade(&vma);
        let before = account.snapshot();
        let bytes = crate::mm::allocator::kernel_allocator::allocation_footprint(
            core::alloc::Layout::new::<ResourceMutex<VMA>>(),
        );
        let mut ok = before.current == bytes.div_ceil(MMArch::PAGE_SIZE as u64)
            && before.kernel_object == before.current
            && before.kernel_bytes[KernelByteKind::SlabUnreclaimable as usize] == bytes;
        drop(vma);
        let after = account.snapshot();
        ok &= weak.upgrade().is_none()
            && after.current == 0
            && after.kernel_object == 0
            && after.kernel_bytes.iter().all(|bytes| *bytes == 0);
        drop(weak);
        ok &= account.snapshot().current == 0;
        Ok(ok)
    }

    pub(crate) fn classify_present_pfn(
        page_manager: &PageManager,
        paddr: PhysAddr,
        vm_flags: VmFlags,
    ) -> PresentPfn {
        // An explicit driver-owned PFN VMA is pinned by its File backing,
        // even when the physical frame has a PageManager registration. It
        // never participates in ordinary rmap, RSS, mlock or frame retirement.
        if vm_flags.contains(VmFlags::VM_PFNMAP) {
            return PresentPfn::External;
        }
        if crate::mm::page::is_zero_page(paddr) {
            return PresentPfn::Zero;
        }
        // Identity bookkeeping is not a data access. In particular, fork,
        // split and mlock must not rewrite the global LRU for every PTE.
        if let Some(page) = page_manager.get_registered(&paddr) {
            return PresentPfn::Managed(page);
        }
        assert!(
            vm_flags.contains(VmFlags::VM_MIXEDMAP),
            "unmanaged PFN {paddr:?} installed in a non-mixed VMA"
        );
        PresentPfn::External
    }

    pub(crate) fn try_new(
        mut vma: VMA,
        creator: &Arc<ObjectAccount>,
    ) -> Result<Arc<Self>, MemoryAllocationError> {
        // This value is not published yet. Failed admission must not make its
        // destructor mistake inherited source state for a live new mapping.
        let mapped = vma.mapped;
        vma.mapped = false;
        let lineage_id = LOCKEDVMA_LINEAGE_ID_ALLOCATOR
            .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |id| id.checked_add(1))
            .map_err(|_| SystemError::EOVERFLOW)?;
        let result = Self::try_new_with_lineage(vma, lineage_id, creator)?;
        result.lock().mapped = mapped;
        Ok(result)
    }

    fn try_new_with_lineage(
        vma: VMA,
        lineage_id: u64,
        creator: &Arc<ObjectAccount>,
    ) -> Result<Arc<Self>, MemoryAllocationError> {
        let id = LOCKEDVMA_ID_ALLOCATOR
            .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |id| id.checked_add(1))
            .map_err(|_| SystemError::EOVERFLOW)?;
        let vma = OwnedBox::prepare(creator, KernelByteKind::SlabUnreclaimable)
            .map_err(MemoryAllocationError::Charge)?
            .try_init(ResourceMutex::new(vma))
            .map_err(|_| SystemError::ENOMEM)?;
        let r = Arc::try_new(Self {
            id,
            lineage_id,
            state_seq: AtomicU64::new(0),
            vma,
        })
        .map_err(|_| SystemError::ENOMEM)?;
        r.lock().self_ref = Arc::downgrade(&r);
        Ok(r)
    }

    pub fn id(&self) -> usize {
        self.id
    }

    pub(crate) fn lineage_id(&self) -> u64 {
        self.lineage_id
    }

    pub fn state_seq(&self) -> u64 {
        self.state_seq.load(Ordering::Acquire)
    }

    fn bump_state_seq(&self) {
        self.state_seq.fetch_add(1, Ordering::AcqRel);
    }

    pub fn lock(&self) -> crate::libs::resource_wait::ResourceMutexGuard<'_, VMA> {
        return crate::libs::resource_wait::ResourceMutexGuard::lock(&self.vma);
    }

    pub(crate) fn try_lock(
        &self,
    ) -> Option<crate::libs::resource_wait::ResourceMutexGuard<'_, VMA>> {
        crate::libs::resource_wait::ResourceMutexGuard::try_lock(&self.vma)
    }

    #[expect(
        clippy::result_large_err,
        reason = "Failed preparation returns the actual retirement obligations without a new allocation"
    )]
    pub(super) fn prepare_split_lifecycle(
        &self,
        intersection: VirtRegion,
        creator: &Arc<ObjectAccount>,
    ) -> Result<VmaSplitLifecycle, VmaSplitFailure> {
        let (original_region, sysv_shm, file, vm_flags, before_vma, after_vma) = {
            let guard = self.lock();
            if intersection == *guard.region() {
                return Ok(VmaSplitLifecycle::none());
            }
            let before = guard.region.before(&intersection).map(|region| {
                let mut vma = unsafe { guard.clone() };
                vma.region = region;
                vma.mapped = false;
                vma
            });
            let after = guard.region.after(&intersection).map(|region| {
                let mut vma = unsafe { guard.clone() };
                vma.region = region;
                vma.mapped = false;
                if let Some(pgoff) = vma.backing_pgoff {
                    vma.backing_pgoff = Some(
                        pgoff + ((region.start() - guard.region.start()) >> MMArch::PAGE_SHIFT),
                    );
                }
                vma
            });
            (
                *guard.region(),
                guard.sysv_shm(),
                guard.vm_file(),
                *guard.vm_flags(),
                before,
                after,
            )
        };

        let before = original_region.before(&intersection);
        let after = original_region.after(&intersection);
        let new_vma_count = usize::from(before.is_some()) + usize::from(after.is_some());

        let mut lifecycle = VmaSplitLifecycle {
            sysv_shm: sysv_shm.clone(),
            open_count: 0,
            file_opens: Vec::new(),
            committed: false,
            prepared_sides: (None, None),
            split_source: Some((self.id, original_region)),
        };

        lifecycle.prepared_sides.0 = match before_vma
            .map(|vma| Self::try_new_with_lineage(vma, self.lineage_id, creator))
            .transpose()
        {
            Ok(vma) => vma,
            Err(err) => return Err(lifecycle.failure(err)),
        };
        lifecycle.prepared_sides.1 = match after_vma
            .map(|vma| Self::try_new_with_lineage(vma, self.lineage_id, creator))
            .transpose()
        {
            Ok(vma) => vma,
            Err(err) => return Err(lifecycle.failure(err)),
        };

        if file.is_some()
            && lifecycle
                .file_opens
                .try_reserve_exact(new_vma_count)
                .is_err()
        {
            return Err(lifecycle.failure(SystemError::ENOMEM.into()));
        }

        for region in [before, after].into_iter().flatten() {
            if let Some(sysv_shm) = sysv_shm.as_ref() {
                if let Err(err) = sysv_shm.open_vma() {
                    return Err(lifecycle.failure(err.into()));
                }
                lifecycle.open_count += 1;
            }

            if let Some(file) = file.as_ref() {
                let rollback = file.with_io_fs(|fs| fs.vma_open(file, region, vm_flags));
                if rollback == VmaOpenRollback::Close {
                    lifecycle.file_opens.push(VmaCloseNotification {
                        file: file.clone(),
                        region,
                        vm_flags,
                    });
                }
            }
        }
        Ok(lifecycle)
    }

    /// Adjust the flags of the pages in the current VMA
    ///
    /// TODO: add the ability to adjust the physical address mapped by a virtual page
    ///
    /// @param flags the new flags
    /// @param mapper the page table mapper
    /// @param flusher the PTE flusher
    ///
    pub fn remap(
        &self,
        flags: EntryFlags<MMArch>,
        mapper: &mut PageMapper,
        mut flusher: impl Flusher<MMArch>,
    ) -> Result<(), SystemError> {
        let mut guard = self.lock();
        let mut page_manager = page_manager_lock();
        for page in guard.region.pages() {
            if let Some((paddr, _)) = mapper.translate(page.virt_address()) {
                let page_flags = if crate::mm::page::is_zero_page(paddr) {
                    flags.set_write(false).set_dirty(false)
                } else if page_manager.get(&paddr).is_none()
                    && guard.vm_flags().contains(VmFlags::VM_MIXEDMAP)
                {
                    // mprotect must not bypass the filesystem's pfn_mkwrite
                    // transaction. A subsequent write fault performs the
                    // external mapping upgrade and PTE identity revalidation.
                    flags.set_write(false)
                } else {
                    flags
                };
                let r = unsafe {
                    mapper
                        .remap(page.virt_address(), page_flags)
                        .expect("Failed to remap")
                };
                flusher.consume(r);
            }
        }
        guard.flags = flags;
        return Ok(());
    }

    fn has_recency(vma: &VMA) -> bool {
        !vma.vm_flags()
            .intersects(VmFlags::VM_SEQ_READ | VmFlags::VM_RAND_READ)
            && vma
                .vm_file()
                .is_none_or(|file| !file.mode().contains(FileMode::FMODE_NOREUSE))
    }

    /// Preserve the access hint from the PTE being removed, independently of
    /// PFN classification (Linux zap_pte_range()/vma_has_recency()).
    fn unmap_managed_page(
        &self,
        page: Arc<Page>,
        old_flags: EntryFlags<MMArch>,
        allow_recency: bool,
        manager: &mut crate::mm::page::PageManager,
    ) -> UnmappedPage {
        let (accessed_file, retired) = {
            let mut guard = page.write();
            let accessed_file = allow_recency
                && old_flags.has_flag(MMArch::ENTRY_FLAG_ACCESSED)
                && matches!(guard.page_type(), PageType::File(_));
            guard.remove_vma(self);
            // The final rmap remover owns retirement. Keep our own TLB pin
            // even if another CPU removes that mapping immediately.
            let retired = if matches!(guard.page_type(), PageType::Normal)
                && guard.map_count() != 0
                && !guard.flags().contains(PageFlags::PG_UNEVICTABLE)
            {
                Retirement::StillMapped
            } else {
                match crate::mm::page::retirement::try_detach_unmapped_page_with_manager(
                    &page, &mut guard, manager,
                ) {
                    Some(owners) => Retirement::Detached { _owners: owners },
                    None => Retirement::Retry,
                }
            };
            (accessed_file, retired)
        };
        // The caller holds PageManager. Drop the Page guard before acquiring
        // the reclaimer, retaining the existing manager -> reclaimer order.
        if accessed_file {
            crate::mm::page::page_reclaimer_lock().mark_accessed(&page.phys_address());
        }
        UnmappedPage { page, retired }
    }

    /// Unmap the entire VMA, stashing physical pages pending release into `tlb` and accumulating the TLB flush range.
    ///
    /// The caller must complete all PTE clears before calling `tlb.finish()`, which uniformly
    /// performs cross-core TLB shootdown first and then frees physical pages (INV-3).
    pub fn unmap(&self, mapper: &mut PageMapper, tlb: &mut MmuGather<'_>) {
        // todo: if the current VMA is associated with a file, complete the file-related logic
        let (region, should_wakeup_writeback, mm, vm_flags, allow_recency) = {
            let mut self_guard = self.lock();
            let region = *self_guard.region();
            let mm = self_guard.address_space().and_then(|mm| mm.upgrade());
            self_guard.mapped = false;
            let should_wakeup_writeback = self_guard.vm_file().is_some()
                && self_guard
                    .vm_flags()
                    .contains(VmFlags::VM_SHARED | VmFlags::VM_WRITE);
            let allow_recency = Self::has_recency(&self_guard);
            (
                region,
                should_wakeup_writeback,
                mm,
                *self_guard.vm_flags(),
                allow_recency,
            )
        };

        let mut cursor = region.start();
        let mut slots = [(VirtAddr::new(0), PhysAddr::new(0)); UNMAP_SCAN_BATCH];
        while cursor < region.end() {
            let batch = collect_unmap_batch(mapper, &mut cursor, region.end(), &mut slots);
            if batch.is_empty() {
                break;
            }
            let mut pending: [Option<UnmappedPage>; UNMAP_SCAN_BATCH] =
                core::array::from_fn(|_| None);
            let mut used = 0;
            {
                let mut page_manager_guard = page_manager_lock();
                let span = MMArch::PAGE_SIZE * MMArch::PAGE_ENTRY_NUM;
                for group in batch.chunk_by(|a, b| a.0.data() / span == b.0.data() / span) {
                    // The last mapping pins this leaf until we return to the
                    // normal teardown path for that entry.
                    let mut leaf = None;
                    for (pos, &(virt, _)) in group.iter().enumerate() {
                        let (paddr, old_flags) = if pos + 1 == group.len() {
                            let (phys, flags, flush) =
                                unsafe { mapper.unmap_phys_gather(virt, true, tlb) }
                                    .expect("collected mapping");
                            unsafe { flush.ignore() };
                            (phys, flags)
                        } else {
                            let table = leaf.get_or_insert_with(|| unsafe {
                                mapper
                                    .base_page_table(virt)
                                    .expect("base mapping")
                                    .expect("pinned table")
                            });
                            let index = table.index_of(virt).expect("address in leaf");
                            unsafe { table.clear_leaf(index) }.expect("collected mapping")
                        };
                        tlb.accumulate_range(virt);
                        // Remove the current VMA from anon_vma
                        let PresentPfn::Managed(page_arc) =
                            Self::classify_present_pfn(&page_manager_guard, paddr, vm_flags)
                        else {
                            continue;
                        };
                        pending[used] = Some(self.unmap_managed_page(
                            page_arc,
                            old_flags,
                            allow_recency,
                            &mut page_manager_guard,
                        ));
                        used += 1;
                    }
                }
            }
            Self::retire_unmapped_batch(&mut pending[..used], mm.as_ref(), tlb);
        }

        // When the VMA corresponds to a shared file write mapping, wake up the dirty page writeback thread
        if should_wakeup_writeback {
            crate::mm::page::PageReclaimer::wakeup_claim_thread();
        }
    }

    /// Unmap an intersecting sub-range of this VMA while keeping the VMA metadata itself alive.
    ///
    /// This is used by file truncate/invalidate paths: future access should fault back in against
    /// the updated file size/content instead of tearing down the VMA object.
    pub fn unmap_range(
        &self,
        region: VirtRegion,
        mapper: &PageMapper,
        tlb: &mut MmuGather<'_>,
        mode: UnmapMappingMode,
    ) {
        let self_guard = self.lock();
        let Some(intersection) = self_guard.region().intersect(&region) else {
            return;
        };
        let mm = self_guard.address_space().and_then(|mm| mm.upgrade());
        let vma_start = self_guard.region().start();
        let backing_pgoff = self_guard.backing_page_offset();
        let vm_flags = *self_guard.vm_flags();
        let allow_recency = Self::has_recency(&self_guard);
        let file_page_cache = self_guard
            .vm_file()
            .and_then(|file| file.inode().page_cache());
        drop(self_guard);

        let mut cursor = intersection.start();
        let mut slots = [(VirtAddr::new(0), PhysAddr::new(0)); UNMAP_SCAN_BATCH];
        while cursor < intersection.end() {
            let batch = collect_unmap_batch(mapper, &mut cursor, intersection.end(), &mut slots);
            if batch.is_empty() {
                break;
            }
            let mut pending: [Option<UnmappedPage>; UNMAP_SCAN_BATCH] =
                core::array::from_fn(|_| None);
            let mut used = 0;
            {
                let mut page_manager_guard = page_manager_lock();
                for &(virt, paddr) in batch {
                    let PresentPfn::Managed(page_arc) =
                        Self::classify_present_pfn(&page_manager_guard, paddr, vm_flags)
                    else {
                        // A raw mixed PFN belongs to this file VMA. CacheOnly and
                        // EvenCow both zap it; private COW pages are managed and are
                        // filtered below by PageType.
                        let Some((_paddr, _, flush)) =
                            (unsafe { mapper.unmap_phys_preserve_tables(virt) })
                        else {
                            continue;
                        };
                        unsafe { flush.ignore() };
                        tlb.accumulate_range(virt);
                        continue;
                    };
                    if let Some(page_cache) = file_page_cache.as_ref() {
                        let Some(base_pgoff) = backing_pgoff else {
                            continue;
                        };
                        let pgoff =
                            base_pgoff + ((virt.data() - vma_start.data()) >> MMArch::PAGE_SHIFT);
                        let page_guard = page_arc.read();
                        let is_target_page = match page_guard.page_type() {
                            PageType::File(info) if info.index == pgoff => info
                                .page_cache
                                .upgrade()
                                .is_some_and(|mapped_cache| Arc::ptr_eq(&mapped_cache, page_cache)),
                            // Truncate must also zap private COW pages. For file VMAs those pages are
                            // represented as normal pages, while shared file mappings remain page-cache
                            // backed and are covered by the PageType::File branch above.
                            PageType::Normal if mode == UnmapMappingMode::EvenCow => true,
                            _ => false,
                        };
                        drop(page_guard);
                        if !is_target_page {
                            continue;
                        }
                    }

                    let Some((_, old_flags, flush)) =
                        (unsafe { mapper.unmap_phys_preserve_tables(virt) })
                    else {
                        continue;
                    };

                    pending[used] = Some(self.unmap_managed_page(
                        page_arc,
                        old_flags,
                        allow_recency,
                        &mut page_manager_guard,
                    ));
                    used += 1;

                    unsafe { flush.ignore() };
                    tlb.accumulate_range(virt);
                }
            }
            Self::retire_unmapped_batch(&mut pending[..used], mm.as_ref(), tlb);
        }
    }

    /// All registry and Page guards have gone before classification, owner
    /// retirement or a gather batch's synchronous TLB acknowledgement.
    fn retire_unmapped_batch(
        pages: &mut [Option<UnmappedPage>],
        mm: Option<&Arc<AddressSpace>>,
        tlb: &mut MmuGather<'_>,
    ) {
        for entry in pages.iter().flatten() {
            if matches!(entry.retired, Retirement::Retry) {
                InnerAddressSpace::remove_page_unevictable_if_unneeded(&entry.page);
            }
        }
        if let Some(mm) = mm {
            mm.account_present_pages_sub(pages.len());
        }
        for slot in pages {
            let UnmappedPage { page, retired } = slot.take().expect("filled unmap batch slot");
            if matches!(retired, Retirement::Retry) {
                crate::mm::page::retire_unmapped_page(&page);
            }
            // This transaction keeps its own pin even if another MM removes
            // the final rmap. That MM's barrier cannot substitute for ours.
            // The local Page Arc pins the frame while registry owners drop.
            // stash_page may flush a full batch synchronously, so no retired
            // registry owner should outlive that batch's release boundary.
            drop(retired);
            tlb.stash_page(page);
        }
    }

    pub fn mapped(&self) -> bool {
        return self.lock().mapped;
    }

    /// Split the current VMA into at most three segments (before / middle / after).
    ///
    /// ### Parameters
    /// - `region`: the target split region, must be page-aligned and **must fall completely within** the current VMA.
    /// - `utable`: used to look up virtual-to-physical page mappings for updating the page's reverse mapping (anon_vma).
    ///
    /// ### Return Value
    /// - `Some(VMASplitResult)`: split succeeded.
    ///   - `prev`: the VMA before `region` (may be `None`).
    ///   - `middle`: the VMA corresponding to `region` (the original VMA is shrunk to this segment).
    ///   - `after`: the VMA after `region` (may be `None`).
    /// - `None`: `region` is invalid (not fully contained within the current VMA, or no intersection could be formed).
    ///
    /// ### Critical Side Effects
    /// - **`self` is modified in-place to become `middle`**: the current VMA's (`self`) `region` is changed to the given `region` argument,
    ///   and its `backing_pgoff` is adjusted accordingly. **The returned `middle` is the same VMA as `self`** (the same `Arc` instance),
    ///   so after modification `self` *is* `middle`. This is an in-place modification, not a new VMA creation.
    /// - New VMAs (`before`/`after`) may be created, but they start off in an unmapped state.
    /// - The reverse mappings (anon_vma) of the pages covered by `before`/`after` are updated and removed from the original VMA.
    ///
    /// ### Complex / Implicit Logic Notes
    /// - `backing_pgoff` adjustment for `before`/`after`:
    ///   `after` needs to be offset to the corresponding page offset within the original VMA; `before` keeps the original offset.
    /// - Reason for reverse mapping updates:
    ///   After a VMA split, physical pages should belong to the new VMA (`before`/`after`), otherwise page reclamation/sharing decisions will be wrong.
    /// - When `region` exactly matches the VMA, the current VMA is returned directly to avoid an unnecessary split.
    pub(super) fn extract(
        &self,
        region: VirtRegion,
        utable: &PageMapper,
        prepared: &mut VmaSplitLifecycle,
    ) -> Option<VMASplitResult> {
        assert!(region.start().check_aligned(MMArch::PAGE_SIZE));
        assert!(region.end().check_aligned(MMArch::PAGE_SIZE));

        let mut guard = self.lock();

        // ============================================================
        // Early check: handle three boundary cases that do not require a split
        // ============================================================
        // This block handles three special cases where no VMA split is needed:
        // 1. region crosses the VMA's lower or upper boundary → return None
        // 2. region does not intersect the current VMA at all → return None
        // 3. region exactly equals the current VMA → return the current VMA directly, no split needed
        {
            // If the given region crosses the VMA's lower or upper boundary, return None (cannot split).
            // The check `region.start() < vma.start || region.end() > vma.end` is deliberately used as the error condition,
            // not the more common “no-intersection” check (`region.end <= vma.start || region.start >= vma.end`).
            // This ensures that the three segments `before`/`after`/`middle` are always a strict partition of the original VMA.
            if unlikely(region.start() < guard.region.start() || region.end() > guard.region.end())
            {
                return None;
            }
            let intersect: Option<VirtRegion> = guard.region.intersect(&region);

            // If the current VMA.region does not intersect the given region, return None directly
            if unlikely(intersect.is_none()) {
                return None;
            }
            let intersect: VirtRegion = intersect.unwrap();

            // If the current VMA.region exactly equals the given region, no split is needed; return the current VMA directly.
            if unlikely(intersect == guard.region) {
                return Some(VMASplitResult::new(
                    None,
                    guard.self_ref.upgrade().unwrap(),
                    None,
                ));
            }
        }

        assert_eq!(prepared.split_source, Some((self.id, guard.region)));
        let (before, after) = core::mem::take(&mut prepared.prepared_sides);
        assert_eq!(before.is_some(), guard.region.before(&region).is_some());
        assert_eq!(after.is_some(), guard.region.after(&region).is_some());
        // Phase-one allocation predates executable-publication barriers. Keep
        // the old extract-at-commit permission semantics without allocating.
        for fragment in [&before, &after].into_iter().flatten() {
            let mut fragment_guard = fragment.lock();
            fragment_guard.flags = guard.flags;
            fragment_guard.vm_flags = guard.vm_flags;
        }

        // Transfer reverse mappings only for resident pages in the fragments.
        let page_manager_guard = page_manager_lock();
        for fragment in [&before, &after].into_iter().flatten() {
            let region = *fragment.lock().region();
            let mut mapped = false;
            // The user's MM write transaction keeps the page tables and PFNs
            // stable while the old VMA's page references are reassigned.
            unsafe {
                let _ = utable.visit_user_base_page_mappings(
                    region.start(),
                    region.end(),
                    |_, paddr| {
                        if let PresentPfn::Managed(page) = Self::classify_present_pfn(
                            &page_manager_guard,
                            paddr,
                            *guard.vm_flags(),
                        ) {
                            page.write().replace_vma_for_split(self, fragment.clone());
                        }
                        mapped = true;
                        ControlFlow::Continue(())
                    },
                );
            }
            if mapped {
                fragment.lock().mapped = true;
            }
        }

        // Adjust the region and backing_pgoff of the middle VMA
        let original_start = guard.region.start();
        guard.region = region;
        if let Some(original_pgoff) = guard.backing_pgoff {
            let offset_pages = (region.start() - original_start) >> MMArch::PAGE_SHIFT;
            guard.backing_pgoff = Some(original_pgoff + offset_pages);
        }

        return Some(VMASplitResult::new(
            before,
            guard.self_ref.upgrade().unwrap(),
            after,
        ));
    }

    /// Determine whether this VMA is foreign (not belonging to the current process's address space)
    pub fn is_foreign(&self) -> bool {
        let guard = self.lock();
        if let Some(space) = guard.user_address_space.clone() {
            if let Some(space) = space.upgrade() {
                return !AddressSpace::is_current(&space);
            } else {
                return true;
            }
        } else {
            return true;
        }
    }

    /// Determine whether the VMA is accessible
    pub fn is_accessible(&self) -> bool {
        let guard = self.lock();
        let vm_access_flags: VmFlags = VmFlags::VM_READ | VmFlags::VM_WRITE | VmFlags::VM_EXEC;
        guard.vm_flags().intersects(vm_access_flags)
    }

    /// Determine whether the VMA is an anonymous mapping
    pub fn is_anonymous(&self) -> bool {
        let guard = self.lock();
        guard.vm_file.is_none()
    }

    /// Determine whether the VMA is a huge page mapping
    pub fn is_hugepage(&self) -> bool {
        // TODO: implement huge page mapping detection logic; huge page mappings are not currently supported
        false
    }

    pub fn file_pgoff_intersection(
        &self,
        start_page_index: usize,
        end_page_index_exclusive: Option<usize>,
    ) -> Option<VirtRegion> {
        let guard = self.lock();
        let vma_pgoff = guard.backing_page_offset()?;
        let vma_pages = guard.region().size() >> MMArch::PAGE_SHIFT;
        let vma_end = vma_pgoff.saturating_add(vma_pages);
        let intersect_start = core::cmp::max(start_page_index, vma_pgoff);
        let intersect_end = match end_page_index_exclusive {
            Some(end) => core::cmp::min(end, vma_end),
            None => vma_end,
        };
        if intersect_start >= intersect_end {
            return None;
        }

        let offset_pages = intersect_start - vma_pgoff;
        let start = guard.region().start() + (offset_pages << MMArch::PAGE_SHIFT);
        Some(VirtRegion::new(
            start,
            (intersect_end - intersect_start) << MMArch::PAGE_SHIFT,
        ))
    }
}

/// Result of a VMA split
#[allow(dead_code)]
pub struct VMASplitResult {
    pub prev: Option<Arc<LockedVMA>>,
    pub middle: Arc<LockedVMA>,
    pub after: Option<Arc<LockedVMA>>,
}

pub(super) type VmaSplitSides = (Option<Arc<LockedVMA>>, Option<Arc<LockedVMA>>);

impl VMASplitResult {
    pub fn new(
        prev: Option<Arc<LockedVMA>>,
        middle: Arc<LockedVMA>,
        post: Option<Arc<LockedVMA>>,
    ) -> Self {
        Self {
            prev,
            middle,
            after: post,
        }
    }
}

/// Virtual Memory Area
#[derive(Debug)]
pub struct VMA {
    /// Virtual address range of this VMA
    pub(super) region: VirtRegion,
    /// VMA flags
    pub(super) vm_flags: VmFlags,
    /// Flags of the page frames within this VMA
    pub(super) flags: EntryFlags<MMArch>,
    /// Whether the page frames within this VMA have been mapped into the page table
    pub(super) mapped: bool,
    /// The user address space that this VMA belongs to
    pub(super) user_address_space: Option<Weak<AddressSpace>>,
    pub(super) self_ref: Weak<LockedVMA>,

    pub(super) vm_file: Option<Arc<File>>,
    /// The actual file-rmap registration owner. Keep it through PTE/TLB
    /// retirement; terminal detach only borrows this pin and never queries FS.
    pub(super) registered_file_cache: Option<Arc<crate::filesystem::page_cache::PageCache>>,
    /// The offset (in pages) of the VMA's backing object (file) relative to the entire backing object
    pub(super) backing_pgoff: Option<usize>,

    pub(super) provider: Provider,
    /// SysV SHM attach identity, used for Linux-style VMA open/close lifecycle.
    pub(super) sysv_shm: Option<Arc<SysVShmAttach>>,
}

impl core::hash::Hash for VMA {
    fn hash<H: Hasher>(&self, state: &mut H) {
        self.region.hash(state);
        self.flags.hash(state);
        self.mapped.hash(state);
    }
}

/// Describes different types of memory providers or resources
#[derive(Debug)]
pub enum Provider {
    Allocated, // TODO: others
}

#[allow(dead_code)]
impl VMA {
    pub fn new(
        region: VirtRegion,
        vm_flags: VmFlags,
        flags: EntryFlags<MMArch>,
        file: Option<Arc<File>>,
        pgoff: Option<usize>,
        mapped: bool,
    ) -> Self {
        VMA {
            region,
            vm_flags,
            flags,
            mapped,
            user_address_space: None,
            self_ref: Weak::default(),
            provider: Provider::Allocated,
            vm_file: file,
            registered_file_cache: None,
            backing_pgoff: pgoff,
            sysv_shm: None,
        }
    }

    pub fn region(&self) -> &VirtRegion {
        return &self.region;
    }

    pub fn vm_flags(&self) -> &VmFlags {
        return &self.vm_flags;
    }

    pub fn vm_file(&self) -> Option<Arc<File>> {
        return self.vm_file.clone();
    }

    pub fn address_space(&self) -> Option<Weak<AddressSpace>> {
        return self.user_address_space.clone();
    }

    pub fn set_vm_flags(&mut self, vm_flags: VmFlags) {
        let changed = self.vm_flags != vm_flags;
        self.vm_flags = vm_flags;
        if changed {
            if let Some(vma) = self.self_ref.upgrade() {
                vma.bump_state_seq();
            }
        }
    }

    pub fn set_region_size(&mut self, new_region_size: usize) {
        self.region.set_size(new_region_size);
    }

    pub fn set_mapped(&mut self, mapped: bool) {
        self.mapped = mapped;
    }

    pub fn set_flags(&mut self) {
        self.flags = MMArch::vm_get_page_prot(self.vm_flags);
    }

    /// Override only the execute bit used when publishing PTEs for this VMA.
    /// The logical `VM_EXEC` permission is intentionally unchanged.
    pub(super) fn set_entry_execute(&mut self, executable: bool) {
        self.flags = self.flags.set_execute(executable);
    }

    /// Override only the write bit used when publishing PTEs for this VMA.
    /// The logical `VM_WRITE` permission is intentionally unchanged.
    pub(super) fn set_entry_write(&mut self, writable: bool) {
        self.flags = self.flags.set_write(writable);
    }

    #[inline(always)]
    pub fn set_sysv_shm(&mut self, sysv_shm: Option<Arc<SysVShmAttach>>) {
        self.sysv_shm = sysv_shm;
    }

    #[inline(always)]
    pub fn sysv_shm(&self) -> Option<Arc<SysVShmAttach>> {
        self.sysv_shm.clone()
    }

    /// # Copy the contents of the current VMA
    ///
    /// ### Safety
    ///
    /// This operation may cause memory leaks, double-free bugs, and other issues if copied incorrectly, so it must be used with care.
    pub unsafe fn clone(&self) -> Self {
        return Self {
            region: self.region,
            vm_flags: self.vm_flags,
            flags: self.flags,
            mapped: self.mapped,
            user_address_space: self.user_address_space.clone(),
            self_ref: self.self_ref.clone(),
            provider: Provider::Allocated,
            backing_pgoff: self.backing_pgoff,
            vm_file: self.vm_file.clone(),
            // A new VMA identity registers independently when attached.
            registered_file_cache: None,
            sysv_shm: self.sysv_shm.clone(),
        };
    }

    pub fn clone_info_only(&self) -> Self {
        return Self {
            region: self.region,
            vm_flags: self.vm_flags,
            flags: self.flags,
            mapped: self.mapped,
            user_address_space: None,
            self_ref: Weak::default(),
            provider: Provider::Allocated,
            backing_pgoff: self.backing_pgoff,
            vm_file: self.vm_file.clone(),
            // A new VMA identity registers independently when attached.
            registered_file_cache: None,
            sysv_shm: self.sysv_shm.clone(),
        };
    }

    #[inline(always)]
    pub fn flags(&self) -> EntryFlags<MMArch> {
        return self.flags;
    }

    #[inline(always)]
    pub fn backing_page_offset(&self) -> Option<usize> {
        return self.backing_pgoff;
    }

    pub fn pages(&self) -> VirtPageFrameIter {
        return VirtPageFrameIter::new(
            VirtPageFrame::new(self.region.start()),
            VirtPageFrame::new(self.region.end()),
        );
    }

    /// Modify the flags of all existing PTEs covered by this VMA (without changing physical page ownership).
    ///
    /// Does not immediately perform TLB invalidation; the range is accumulated into the passed `MmuGather`,
    /// and the upper layer performs unified shootdown after all modifications are complete
    /// (TLB first, then free/modify, guaranteeing INV-3).
    pub fn remap(
        &mut self,
        flags: EntryFlags<MMArch>,
        mapper: &mut PageMapper,
        tlb: &mut MmuGather<'_>,
    ) {
        let pte_flags = if self.vm_file.is_some()
            && self
                .vm_flags
                .contains(VmFlags::VM_SHARED | VmFlags::VM_WRITE)
        {
            flags.set_write(false)
        } else {
            flags
        };
        // On RV64 eager allocation does not imply exclusive ownership: fork
        // may have shared this private page. Preserve the write-fault boundary
        // when mprotect restores writes, so do_wp_page can establish COW first.
        #[cfg(target_arch = "riscv64")]
        let pte_flags = if self.vm_flags.contains(VmFlags::VM_WRITE)
            && !self.vm_flags.contains(VmFlags::VM_SHARED)
        {
            pte_flags.set_write(false)
        } else {
            pte_flags
        };
        let mut page_manager = page_manager_lock();
        for page in self.region.pages() {
            // debug!("remap page {:?}", page.virt_address());
            if let Some((paddr, _)) = mapper.translate(page.virt_address()) {
                let external = self.vm_flags.contains(VmFlags::VM_MIXEDMAP)
                    && page_manager.get(&paddr).is_none();
                let page_flags = if crate::mm::page::is_zero_page(paddr) {
                    pte_flags.set_write(false).set_dirty(false)
                } else if external {
                    // Adding PROT_WRITE must still fault through DAX
                    // pfn_mkwrite/private COW and revalidate the PFN identity.
                    pte_flags.set_write(false)
                } else {
                    pte_flags
                };
                let r = unsafe {
                    mapper
                        .remap(page.virt_address(), page_flags)
                        .expect("Failed to remap")
                };
                unsafe { r.ignore() };
                tlb.accumulate_range(page.virt_address());
            }
            // debug!("consume page {:?}", page.virt_address());
            // debug!("remap page {:?} done", page.virt_address());
        }
        self.flags = flags;
    }

    /// Check whether the current VMA can hold the specified flags
    ///
    /// ## Parameters
    ///
    /// - `prot_flags` the flags to check
    pub fn can_have_flags(&self, prot_flags: ProtFlags) -> bool {
        if prot_flags.contains(ProtFlags::PROT_READ) && !self.vm_flags.contains(VmFlags::VM_MAYREAD)
        {
            return false;
        }
        if prot_flags.contains(ProtFlags::PROT_WRITE)
            && !self.vm_flags.contains(VmFlags::VM_MAYWRITE)
        {
            return false;
        }
        if prot_flags.contains(ProtFlags::PROT_EXEC) && !self.vm_flags.contains(VmFlags::VM_MAYEXEC)
        {
            return false;
        }

        let is_downgrade = (self.flags.has_write() || !prot_flags.contains(ProtFlags::PROT_WRITE))
            && (self.flags.has_execute() || !prot_flags.contains(ProtFlags::PROT_EXEC));

        #[allow(clippy::unneeded_struct_pattern)]
        match self.provider {
            Provider::Allocated { .. } => true,

            #[allow(unreachable_patterns)]
            _ => is_downgrade,
        }
    }

    /// Eagerly map shared shmem pages on architectures without demand faults.
    /// The caller owns an empty reserved range and the MM/page-table edit locks.
    /// Mutable backings also require invalidation exclusion through VMA commit.
    /// EOF is rejected before publishing any PTE: these architectures cannot
    /// currently deliver the SIGBUS that a demand-fault implementation would.
    #[allow(clippy::too_many_arguments)]
    pub fn map_shmem_eager(
        destination: VirtPageFrame,
        page_count: PageFrameCount,
        vm_flags: VmFlags,
        flags: EntryFlags<MMArch>,
        mapper: &mut PageMapper,
        file: Arc<File>,
        page_cache: &Arc<crate::filesystem::page_cache::PageCache>,
        pgoff: usize,
        mm: &Arc<AddressSpace>,
        creator: Option<&Arc<ObjectAccount>>,
        data_account: &Arc<crate::cgroup::memory::MemoryAccount>,
    ) -> Result<Arc<LockedVMA>, MemoryAllocationError> {
        debug_assert!(page_cache.is_shmem() && vm_flags.contains(VmFlags::VM_MAYSHARE));
        let size = file.inode().metadata()?.size.max(0) as usize;
        let file_pages = size.div_ceil(MMArch::PAGE_SIZE);
        let end = pgoff
            .checked_add(page_count.data())
            .ok_or(SystemError::EOVERFLOW)?;
        if end > file_pages {
            return Err(SystemError::ENXIO.into());
        }

        // Pins keep the exact cache entries alive through mapping or rollback.
        let mut mapped = Vec::new();
        mapped
            .try_reserve_exact(page_count.data())
            .map_err(|_| SystemError::ENOMEM)?;
        let vma = LockedVMA::try_new(
            VMA::new(
                VirtRegion::new(destination.virt_address(), page_count.bytes()),
                vm_flags,
                flags,
                Some(file),
                Some(pgoff),
                false,
            ),
            creator.ok_or(SystemError::EINVAL)?,
        )?;
        let mlocked = vm_flags.contains(VmFlags::VM_LOCKED);
        let result = (|| {
            for index in pgoff..end {
                let pin = page_cache.manager().try_commit_overwrite_pinned(
                    index,
                    data_account,
                    creator.ok_or(SystemError::EINVAL)?,
                )?;
                let page = pin.page();
                if vm_flags.contains(VmFlags::VM_WRITE) {
                    page_cache.manager().prepare_page_mkwrite(index, &page)?;
                }
                let address = destination.next_by(index - pgoff).virt_address();
                let flush =
                    unsafe { mapper.try_map_phys(address, page.phys_address(), flags, creator) }?
                        .ok_or(SystemError::ENOMEM)?;
                flush.flush();
                page.write().insert_vma(vma.clone(), address, mlocked);
                mapped.push((address, pin));
            }
            Ok::<(), MemoryAllocationError>(())
        })();
        if let Err(error) = result {
            let mut tlb = MmuGather::gather(mm);
            for (address, pin) in mapped.iter().rev() {
                let (_, _, flush) = unsafe { mapper.unmap_phys_preserve_tables(*address) }
                    .expect("new shmem PTE disappeared under page-table edit lock");
                unsafe { flush.ignore() };
                tlb.accumulate_range(*address);
                let page = pin.page();
                page.write().remove_vma(&vma);
                InnerAddressSpace::remove_page_unevictable_if_unneeded(&page);
                // Cache membership owns the physical page, including on error.
            }
            tlb.finish();
            drop(mapped);
            return Err(error);
        }
        vma.lock().set_mapped(true);
        Ok(vma)
    }

    /// Allocate some physical pages from the page allocator, map them to the specified virtual address, and then create a VMA.
    /// ## Parameters
    ///
    /// - `destination`: the virtual address to map to
    /// - `page_count`: the number of page frames to map
    /// - `vm_flags`: VMA flags
    /// - `flags`: page flags
    /// - `mapper`: the page table mapper
    /// - `flusher`: the PTE flusher
    /// - `file`: the mapped file
    /// - `pgoff`: the backing page offset
    ///
    /// ## Return Value
    /// - Page fault handling info flags
    #[allow(clippy::too_many_arguments)]
    pub fn zeroed(
        destination: VirtPageFrame,
        page_count: PageFrameCount,
        vm_flags: VmFlags,
        flags: EntryFlags<MMArch>,
        mapper: &mut PageMapper,
        mut flusher: impl Flusher<MMArch>,
        file: Option<Arc<File>>,
        pgoff: Option<usize>,
        mm: &Arc<AddressSpace>,
        creator: Option<&Arc<ObjectAccount>>,
        data_account: &Arc<crate::cgroup::memory::MemoryAccount>,
    ) -> Result<Arc<LockedVMA>, MemoryAllocationError> {
        // The caller retains mm.write() throughout the eager transaction.
        if mm.is_oom_unstable() && super::oom_reap::is_reapable_vma(file.is_none(), vm_flags) {
            return Err(SystemError::EFAULT.into());
        }
        let mut cur_dest: VirtPageFrame = destination;
        let mut mapped_pages: Vec<(VirtAddr, Arc<crate::mm::page::Page>)> = Vec::new();
        mapped_pages
            .try_reserve_exact(page_count.data())
            .map_err(|_| SystemError::ENOMEM)?;
        // Prepare the fallible VMA body before installing the first PTE.
        let r = LockedVMA::try_new(
            VMA::new(
                VirtRegion::new(destination.virt_address(), page_count.bytes()),
                vm_flags,
                flags,
                file,
                pgoff,
                false,
            ),
            creator.ok_or(SystemError::EINVAL)?,
        )?;
        // debug!(
        //     "VMA::zeroed: page_count = {:?}, destination={destination:?}",
        //     page_count
        // );
        for _ in 0..page_count.data() {
            // debug!(
            //     "VMA::zeroed: cur_dest={cur_dest:?}, vaddr = {:?}",
            //     cur_dest.virt_address()
            // );
            let result = data_account
                .try_charge(crate::cgroup::memory::MemoryKind::Anon, 1)
                .map_err(MemoryAllocationError::Charge)
                .and_then(|charge| unsafe {
                    mapper.try_map_new_charged_page(
                        cur_dest.virt_address(),
                        flags,
                        creator,
                        Some(charge),
                        #[cfg(all(feature = "mm_frame_stats", target_arch = "x86_64"))]
                        crate::mm::allocator::frame_stats::Source::Populate,
                    )
                });
            let (page, r) = match result {
                Ok(Some(mapped)) => mapped,
                failure => {
                    let mut tlb = MmuGather::gather(mm);
                    let mut page_manager_guard = page_manager_lock();
                    for (mapped, page) in mapped_pages.iter().rev() {
                        if let Some((paddr, _flags, flush)) =
                            unsafe { mapper.unmap_phys_preserve_tables(*mapped) }
                        {
                            unsafe { flush.ignore() };
                            tlb.accumulate_range(*mapped);
                            debug_assert_eq!(paddr, page.phys_address());
                            let _ = page_manager_guard.remove_page_if_same(page);
                        }
                    }
                    drop(page_manager_guard);
                    tlb.finish();
                    drop(mapped_pages);
                    return Err(match failure {
                        Err(error) => error,
                        _ => SystemError::ENOMEM.into(),
                    });
                }
            };

            // Defer TLB flush; cancel the flush here
            flusher.consume(r);
            mapped_pages.push((cur_dest.virt_address(), page));
            cur_dest = cur_dest.next();
        }
        r.lock().set_mapped(true);
        drop(flusher);
        // debug!("VMA::zeroed: flusher dropped");

        // Zero out this memory and add the VMA to anon_vma
        let mut page_manager_guard = page_manager_lock();
        let virt_iter: VirtPageFrameIter =
            VirtPageFrameIter::new(destination, destination.add(page_count));
        let vma_mlocked = vm_flags.contains(VmFlags::VM_LOCKED);
        for frame in virt_iter {
            let paddr = mapper.translate(frame.virt_address()).unwrap().0;

            // Add the VMA to anon_vma
            let page = page_manager_guard.get_unwrap(&paddr);
            page.write()
                .insert_vma(r.clone(), frame.virt_address(), vma_mlocked);
        }
        // debug!("VMA::zeroed: done");
        return Ok(r);
    }

    pub fn page_address(&self, index: usize) -> Result<VirtAddr, SystemError> {
        if index >= self.backing_pgoff.unwrap() {
            let address =
                self.region.start + ((index - self.backing_pgoff.unwrap()) << MMArch::PAGE_SHIFT);
            if address <= self.region.end() {
                return Ok(address);
            }
        }
        return Err(SystemError::EFAULT);
    }
}

impl Drop for VMA {
    fn drop(&mut self) {
        // When a VMA is dropped, it must have already been unmapped from the page table
        assert!(!self.mapped, "VMA is still mapped");
    }
}

impl PartialEq for VMA {
    fn eq(&self, other: &Self) -> bool {
        return self.region == other.region;
    }
}

impl Eq for VMA {}

impl PartialOrd for VMA {
    fn partial_cmp(&self, other: &Self) -> Option<cmp::Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for VMA {
    fn cmp(&self, other: &Self) -> cmp::Ordering {
        return self.region.cmp(&other.region);
    }
}
