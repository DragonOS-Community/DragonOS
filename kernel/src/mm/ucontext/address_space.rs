use super::*;
use crate::libs::resource_wait::ResourceMutex;
use crate::process::ProcessControlBlock;
use core::sync::atomic::{AtomicBool, AtomicU8};

#[cfg(target_arch = "x86_64")]
struct MremapExecFallbacks {
    regions: [Option<VirtRegion>; 2],
}

#[cfg(target_arch = "x86_64")]
impl MremapExecFallbacks {
    fn finish(self, mm: &Arc<AddressSpace>) {
        for region in self.regions.into_iter().flatten() {
            super::uprobe::uprobe_apply_to_range(mm, region);
        }
    }
}

pub struct FileMappingWithFileArgs {
    pub file: Arc<File>,
    pub start_vaddr: VirtAddr,
    pub len: usize,
    pub prot_flags: ProtFlags,
    pub map_flags: MapFlags,
    pub may_exec: bool,
    pub offset: usize,
    pub round_to_min: bool,
    pub allocate_at_once: bool,
    pub sysv_shm: Option<Arc<SysVShmAttach>>,
    pub fixed_noreplace_conflict_error_before_mmap_min: Option<SystemError>,
}

#[derive(Debug)]
struct MemoryOwnerState {
    task: Weak<ProcessControlBlock>,
    /// Detect shared-task publication between candidate lookup and owner clear.
    publication_sequence: u64,
}

#[derive(Debug)]
pub struct AddressSpace {
    data: crate::cgroup::memory::owned::OwnedBox<AddressSpaceData>,
}

/// Uniquely owned MM storage. Weak MM identities retain only the thin header;
/// the actual allocation is freed before its objcg receipt at last strong drop.
/// Dynamic trees and buffers have their own allocation lifetimes, not this one.
#[derive(Debug)]
pub struct AddressSpaceData {
    /// Globally unique address space ID, used to identify different address spaces
    /// This ID remains unchanged throughout the address space's lifecycle and is never reused
    id: u64,
    oom_reap_slot: crate::mm::oom_reaper::OomReapSlot,
    pub(crate) lazy_drop_link: SpinLock<crate::mm::lazy_mm_drop::LazyMmDropLink>,
    /// Page table physical address (unchanged after creation, lock-free access)
    /// Used for fast page table switching in scheduler context without acquiring the RwSem lock
    table_paddr: PhysAddr,
    #[cfg(all(target_arch = "x86_64", feature = "pvm"))]
    supervisor_paddr: PhysAddr,
    /// The set of CPUs that may currently hold TLB entries for this mm.
    ///
    /// Maintained by context switch / exec / process exit paths; `flush_tlb_mm_range` uses this to determine shootdown targets.
    /// Cf. Linux 6.6 `struct mm_struct::cpu_bitmap` semantics.
    pub active_cpus: SpinLock<CpuMask>,
    /// RISC-V harts which must execute `fence.i` before this mm next runs.
    ///
    /// Active harts are fenced synchronously by a writer; retaining their bits
    /// is intentional, because clearing them after SBI acknowledgement could
    /// erase a concurrent writer's newer stale mark.
    #[cfg(target_arch = "riscv64")]
    icache_stale_cpus: SpinLock<CpuMask>,
    /// Monotonically increasing count of page table modifications for this mm.
    ///
    /// `flush_tlb_*` must increment this after publishing page table writes and before snapshotting `active_cpus`;
    /// remote CPUs receiving IPI write this to per-CPU `TlbState::loaded_tlb_gen` as a "highest observed generation" marker.
    pub tlb_gen: AtomicU64,
    /// Serialize all user page-table edits for this mm.
    ///
    /// This is intentionally separate from `inner: ResourceRwSem<InnerAddressSpace>`:
    /// file-rmap walkers need to edit remote PTEs under `mapping->i_mmap.read()`
    /// without taking `mm.write()`, while fault/munmap/mprotect/mremap paths must
    /// still synchronize with those edits.
    page_table_edit_lock: ResourceMutex<()>,
    /// Per-mm resident user pages, counted by present user PTEs.
    resident_user_pages: AtomicUsize,
    /// Peak resident user pages over this address space's lifetime.
    peak_resident_user_pages: AtomicUsize,
    /// Monotonic OOM reclaim progress generation.
    ///
    /// This is advanced only after unmapped pages have passed the required TLB
    /// shootdown and their deferred `Arc<Page>` references are actually dropped.
    /// OOM waiters must not treat the earlier resident-page accounting decrement
    /// as reclaim progress.
    oom_reclaim_generation: AtomicU64,
    /// Reaped private contents must never be recreated by a later fault.
    pub(super) oom_unstable: AtomicBool,
    /// Explicit tear-down flag
    /// After the last active user exits/execs away, the mappings are already
    /// gone even if external references (e.g. a /proc/[pid]/mem fd) remain.
    /// Later reads/writes through pinned references return EOF.
    torn_down: AtomicBool,
    /// Tasks that still have this address space installed and have not released it.
    user_count: AtomicUsize,
    /// Allocation identity, not a fixed cgroup. Weak ownership avoids pinning
    /// a task through its own mm; resolving it observes later task migration.
    /// A prospective exec/fork mm can have an owner before task->mm installs it.
    memory_owner: SpinLock<MemoryOwnerState>,
    /// Dumpability is an address-space property, matching Linux `mm_struct`.
    /// Threads sharing an mm must never observe different ptrace access state.
    dumpable: AtomicU8,
    /// Completed REGISTER commands, shared by all users of this mm.
    #[cfg(target_arch = "x86_64")]
    membarrier_state: AtomicU8,
    /// User namespace which owns this mm for ptrace capability checks.
    /// Exec may monotonically promote it before publishing the new image.
    /// This is a cold permission-check path, so a narrow lock is simpler and
    /// avoids RCU callback allocation during an exec security transition.
    user_ns: SpinLock<Arc<UserNamespace>>,
    /// Linux BINPRM_FLAGS_ENFORCE_NONDUMP equivalent for the prospective exec mm.
    exec_enforce_nondump: AtomicBool,
    /// Uses RwSem instead of RwLock because address space operations may require I/O (e.g., file reads on page faults)
    inner: ResourceRwSem<InnerAddressSpace>,
    /// Wait for pending mmap reservations to be committed or cancelled.
    reservation_wait: WaitQueue,
    // ── uprobe subsystem fields (planned step 3) ──
    //
    // These fields live **outside** `inner` and are protected by their own irqsave
    // `SpinLock`s (review F8). The hit path (#BP/#DB with interrupts off) only takes
    // `lock_irqsave` + a table lookup, never the `inner` RwSem (which could sleep).
    //
    /// Per-mm uprobe table: the single write-control table + an immutable RCU snapshot for #BP.
    #[cfg(target_arch = "x86_64")]
    pub uprobe_list: UprobeSiteTable,
    /// Per-mm XOL page pool (grown lazily by uprobe registration).
    #[cfg(target_arch = "x86_64")]
    pub xol_pool: XolPool,
    /// Per-mm uretprobe trampoline slot (one XOL slot holding a lone INT3,
    /// allocated lazily on the first uretprobe hit). Shared by every task in
    /// this mm; each task's hijacked stack slots all point here.
    #[cfg(target_arch = "x86_64")]
    pub(crate) uret_trampoline: SpinLock<Option<Arc<XolSlotLease>>>,
    /// Per-page breakpoint state (tracks the COW copy + refcount, used by unregister to restore the original page).
    #[cfg(target_arch = "x86_64")]
    pub(crate) uprobe_page_state: SpinLock<BTreeMap<usize, UprobePageState>>,
}

impl AddressSpace {
    /// Lazily allocate this mm's uretprobe trampoline and return its user
    /// address. Called from process context (entry hit with interrupts
    /// enabled); the trampoline is a lone INT3 in an XOL slot, so any slot in
    /// any pool page works (unlike site slots it never needs a disp32 jump
    /// back). Idempotent; returns `None` when the pool has no free slot.
    #[cfg(target_arch = "x86_64")]
    pub(crate) fn ensure_uret_trampoline(&self) -> Option<usize> {
        if let Some(vaddr) = self.uret_trampoline_vaddr() {
            return Some(vaddr);
        }
        // The pool takes a sleeping mutex: allocate before the IRQ-safe
        // publication lock and discard a racing candidate after unlocking.
        let lease = self.xol_pool.alloc_slot_in(&(0..=usize::MAX))?;
        let phys = lease.page_paddr() + lease.offset();
        let insn_addr = unsafe { crate::arch::MMArch::phys_2_virt(phys) }?;
        unsafe { core::ptr::write_volatile(insn_addr.as_ptr::<u8>(), 0xCC) };
        let vaddr = lease.slot_vaddr().data();
        let mut slot = self.uret_trampoline.lock_irqsave();
        if let Some(existing) = slot.as_ref() {
            let existing_vaddr = existing.slot_vaddr().data();
            drop(slot);
            drop(lease);
            return Some(existing_vaddr);
        }
        *slot = Some(lease);
        Some(vaddr)
    }

    /// Recreate the parent's trampoline at the exact inherited return address.
    /// XOL VMAs are DONTCOPY, so an independent child must own a fresh page.
    /// Register it in the normal pool to retain all XOL mutation protections.
    /// Keep the clone transaction's write guard: file-rmap already exposes
    /// child VMAs to global registrations which could otherwise occupy this VA.
    #[cfg(target_arch = "x86_64")]
    pub(super) fn inherit_uret_trampoline_locked(
        self: &Arc<Self>,
        inner: &mut ResourceWriteGuard<'_, InnerAddressSpace>,
        vaddr: usize,
        creator: &Arc<crate::cgroup::memory::object::ObjectAccount>,
        data_account: &Arc<crate::cgroup::memory::MemoryAccount>,
    ) -> Result<(), MemoryAllocationError> {
        self.xol_pool.reserve_page()?;
        let base = vaddr & !(MMArch::PAGE_SIZE - 1);
        let page = inner.map_anonymous(
            VirtAddr::new(base),
            MMArch::PAGE_SIZE,
            ProtFlags::PROT_READ | ProtFlags::PROT_EXEC,
            MapFlags::MAP_PRIVATE | MapFlags::MAP_ANONYMOUS | MapFlags::MAP_FIXED_NOREPLACE,
            true,
            true,
            Some(creator),
            data_account,
        )?;
        let mapping = inner
            .mappings
            .contains(page.virt_address())
            .expect("fresh inherited trampoline mapping disappeared");
        {
            let mut mapping = mapping.lock();
            let special = VmFlags::VM_DONTCOPY
                | VmFlags::VM_IO
                | VmFlags::VM_DONTEXPAND
                | VmFlags::VM_DONTDUMP;
            let flags = *mapping.vm_flags() | special;
            mapping.set_vm_flags(flags);
        }
        let paddr = inner
            .user_mapper
            .utable
            .translate(page.virt_address())
            .expect("eager trampoline mapping has no PTE")
            .0;
        let owned_page = crate::mm::page::page_manager_lock()
            .get(&paddr)
            .expect("fresh trampoline page absent from page manager");
        let access = owned_page
            .try_pin_access()
            .expect("fresh trampoline page protected by child mm.write");
        let xol_page = super::uprobe::XolPage::new(page.virt_address(), access);
        let lease = xol_page
            .alloc_slot_in(&(vaddr..=vaddr))
            .map(Arc::new)
            .expect("inherited trampoline slot must fit its page");
        let kernel = unsafe { MMArch::phys_2_virt(paddr + lease.offset()) }
            .expect("allocated trampoline page has no direct mapping");
        unsafe { core::ptr::write_volatile(kernel.as_ptr::<u8>(), 0xCC) };
        self.xol_pool.add_page(xol_page);
        *self.uret_trampoline.lock_irqsave() = Some(lease);
        Ok(())
    }

    /// Fast read of the trampoline address for the #BP discriminator, or
    /// `None` when no uretprobe has ever hijacked in this mm.
    #[cfg(target_arch = "x86_64")]
    pub(crate) fn uret_trampoline_vaddr(&self) -> Option<usize> {
        self.uret_trampoline
            .lock_irqsave()
            .as_ref()
            .map(|lease| lease.slot_vaddr().data())
    }
}

impl AddressSpace {
    /// Apply every deferred mremap range and publish execute permission while
    /// the original mm write guard is still held. The fixed fallback slots
    /// preserve Linux's best-effort behavior without allocating after commit.
    #[cfg(target_arch = "x86_64")]
    fn finalize_mremap_exec_publication_locked(
        self: &Arc<Self>,
        guard: &mut ResourceWriteGuard<'_, InnerAddressSpace>,
        publication: super::mremap::MremapExecPublication,
        creator: &Arc<ObjectAccount>,
        data_account: &Arc<crate::cgroup::memory::MemoryAccount>,
    ) -> MremapExecFallbacks {
        let mut fallbacks = MremapExecFallbacks { regions: [None; 2] };
        for (index, (vma, region)) in publication.ranges().enumerate() {
            if super::uprobe::uprobe_apply_vma_range_locked(
                self,
                guard,
                vma,
                region,
                creator,
                data_account,
            ) {
                fallbacks.regions[index] = Some(region);
            }
        }
        publication.publish(guard, self);
        fallbacks
    }

    /// Populate pages after a VMA operation has committed.
    ///
    /// A file fault may return `VM_FAULT_RETRY` with a wait token.  The token
    /// is specifically a request to drop `AddressSpace::write()` before
    /// blocking, so this routine owns the guard and reacquires it after every
    /// retry.  Do not move this loop back into `InnerAddressSpace`: doing so
    /// would turn a normal PageCache invalidation conflict into a false
    /// population failure or recreate the mmap/writeback lock cycle.
    pub(crate) fn populate_range_post_commit(
        self: &Arc<Self>,
        start: VirtAddr,
        len: usize,
        force_fault_in_missing: bool,
        locked_vmas_only: bool,
        expected_vma: Option<Weak<LockedVMA>>,
    ) -> Result<(), SystemError> {
        self.populate_range_post_commit_inner(
            start,
            len,
            force_fault_in_missing,
            locked_vmas_only,
            expected_vma,
            false,
        )
    }

    #[cfg(target_arch = "x86_64")]
    pub(crate) fn populate_uprobe_range_post_commit(
        self: &Arc<Self>,
        start: VirtAddr,
        len: usize,
        expected_vma: Option<Weak<LockedVMA>>,
    ) -> Result<(), SystemError> {
        self.populate_range_post_commit_inner(start, len, true, false, expected_vma, true)
    }

    fn populate_range_post_commit_inner(
        self: &Arc<Self>,
        start: VirtAddr,
        len: usize,
        force_fault_in_missing: bool,
        locked_vmas_only: bool,
        expected_vma: Option<Weak<LockedVMA>>,
        force_remote_access: bool,
    ) -> Result<(), SystemError> {
        if len == 0 {
            return Ok(());
        }
        let end = start
            .data()
            .checked_add(len)
            .filter(|end| *end <= MMArch::USER_END_VADDR.data())
            .ok_or(SystemError::EINVAL)?;
        if !start.check_aligned(MMArch::PAGE_SIZE) || !len.is_multiple_of(MMArch::PAGE_SIZE) {
            return Err(SystemError::EINVAL);
        }

        let mut addr = start;
        let mut retried = false;
        let mut charge_recovery = crate::mm::allocation::AllocationRecoveryState::new();
        let mut retry_context = crate::mm::fault::FaultRetryContext::default();
        while addr.data() < end {
            let creator = crate::cgroup::memory::object_for_task(&ProcessManager::current_pcb());
            let data_account = self.memory_account();
            let (retry_wait, retry_flags, charge_failure) = {
                let mut guard = self.write();
                let Some(vma) = guard.mappings.contains(addr) else {
                    retry_context.clear();
                    addr = VirtAddr::new(addr.data() + MMArch::PAGE_SIZE);
                    retried = false;
                    continue;
                };
                if let Some(expected_vma) = expected_vma.as_ref() {
                    let Some(expected_vma) = expected_vma.upgrade() else {
                        return Ok(());
                    };
                    if !Arc::ptr_eq(&vma, &expected_vma) {
                        return Ok(());
                    }
                }
                let vm_flags = *vma.lock().vm_flags();
                if vm_flags.is_mlock_population_unsupported()
                    || (locked_vmas_only && !vm_flags.contains(VmFlags::VM_LOCKED))
                {
                    retry_context.clear();
                    addr = VirtAddr::new(addr.data() + MMArch::PAGE_SIZE);
                    retried = false;
                    continue;
                }

                // A writable private mapping must break zero-page sharing
                // before the existing mlock population path can pin it.
                if guard
                    .user_mapper
                    .utable
                    .translate(addr)
                    .is_some_and(|(phys, _)| {
                        !(vm_flags.contains(VmFlags::VM_WRITE)
                            && crate::mm::page::is_zero_page(phys))
                    })
                {
                    if vm_flags.contains(VmFlags::VM_LOCKED) {
                        guard.add_present_page_mlock_ref(addr, &vma);
                    }
                    retry_context.clear();
                    addr = VirtAddr::new(addr.data() + MMArch::PAGE_SIZE);
                    retried = false;
                    continue;
                }

                let fault_in_missing = force_fault_in_missing
                    || (vm_flags.contains(VmFlags::VM_LOCKED)
                        && !vm_flags.contains(VmFlags::VM_LOCKONFAULT));
                if !fault_in_missing {
                    retry_context.clear();
                    addr = VirtAddr::new(addr.data() + MMArch::PAGE_SIZE);
                    retried = false;
                    continue;
                }

                let mut fault_flags = InnerAddressSpace::mlock_fault_flags(vm_flags)
                    .or_else(|| force_remote_access.then_some(FaultFlags::FAULT_FLAG_REMOTE))
                    .ok_or(SystemError::ENOMEM)?
                    | FaultFlags::FAULT_FLAG_ALLOW_RETRY
                    | FaultFlags::FAULT_FLAG_KILLABLE;
                if force_remote_access {
                    fault_flags |= FaultFlags::FAULT_FLAG_REMOTE;
                }
                if retried {
                    fault_flags |= FaultFlags::FAULT_FLAG_TRIED;
                }
                let outcome = unsafe {
                    let message = PageFaultMessage::new(
                        vma,
                        addr,
                        fault_flags,
                        &mut guard.user_mapper.utable,
                        self.clone(),
                        creator.clone(),
                        data_account.clone(),
                    )
                    .with_retry_context(&mut retry_context);
                    PageFaultHandler::handle_mm_fault(message)
                };

                if outcome.reason.contains(VmFaultReason::VM_FAULT_COMPLETED) {
                    retry_context.clear();
                    addr = VirtAddr::new(addr.data() + MMArch::PAGE_SIZE);
                    retried = false;
                    continue;
                }
                if outcome.reason.contains(VmFaultReason::VM_FAULT_RETRY) {
                    (outcome.retry_wait, fault_flags, outcome.charge_failure)
                } else if outcome.reason.contains(VmFaultReason::VM_FAULT_OOM) {
                    return Err(SystemError::EAGAIN_OR_EWOULDBLOCK);
                } else {
                    return Err(SystemError::ENOMEM);
                }
            };

            if let Some(failure) = charge_failure {
                crate::mm::fault::recover_fault_charge(
                    failure,
                    &mut charge_recovery,
                    &data_account,
                    retry_flags,
                )?;
                continue;
            }

            // The write guard above is out of scope here.  This is the
            // required fault-retry boundary: a writeback snapshot holding a
            // PageCache invalidation read guard may now acquire the mm read
            // side and complete before this population retry blocks.
            if let Some(wait) = retry_wait {
                let result = match retry_context.wait(addr, wait) {
                    Err(crate::mm::allocation::MemoryAllocationError::Charge(failure)) => {
                        crate::mm::fault::recover_fault_charge(
                            failure,
                            &mut charge_recovery,
                            &data_account,
                            retry_flags,
                        )?;
                        retried = true;
                        continue;
                    }
                    Err(crate::mm::allocation::MemoryAllocationError::System(error)) => Err(error),
                    Err(error @ crate::mm::allocation::MemoryAllocationError::Physical) => {
                        if let Err(error) = error.recover(&mut charge_recovery) {
                            crate::mm::fault::account_fault_recovery_failure(
                                &data_account,
                                retry_flags,
                                error.clone(),
                            );
                            return Err(error);
                        }
                        retried = true;
                        continue;
                    }
                    Ok(()) => Ok(()),
                };
                if let Err(error) = result {
                    if !matches!(error, SystemError::EINTR | SystemError::ERESTARTSYS) {
                        crate::mm::fault::account_fault_result(
                            &data_account,
                            retry_flags,
                            VmFaultReason::VM_FAULT_SIGBUS,
                        );
                    }
                    return Err(error);
                }
            } else {
                // A legacy retry (for example, a changed backing index) has
                // no blocking predicate.  The guard is still released, and
                // yielding prevents this post-commit best-effort path from
                // monopolizing a CPU while it revalidates the VMA.
                crate::sched::sched_yield();
            }
            retried = true;
        }
        Ok(())
    }

    /// Populate a range after mlock flags have been committed and the commit
    /// guard released.  Holes created after the commit are skipped, matching
    /// Linux's post-commit `__mm_populate()` behavior.
    pub fn populate_mlock_range_post_commit(
        self: &Arc<Self>,
        start: VirtAddr,
        len: usize,
    ) -> Result<(), SystemError> {
        self.populate_range_post_commit(start, len, false, true, None)
    }

    /// Execute a population request produced by a low-level anonymous mapping
    /// operation after the caller has dropped `AddressSpace::write()`.
    pub(crate) fn populate_locked_vma_post_commit(
        self: &Arc<Self>,
        request: LockedPopulationRequest,
    ) -> Result<(), SystemError> {
        self.populate_range_post_commit(
            request.region.start(),
            request.region.size(),
            false,
            true,
            Some(request.expected_vma),
        )
    }

    /// Best-effort post-commit population for mlockall(MCL_CURRENT).
    pub fn populate_mlockall_post_commit(self: &Arc<Self>) {
        // Do not wait for reservations created after the mlockall commit.
        // They are not part of MCL_CURRENT's committed VMA set and a blocking
        // file mmap must not indefinitely delay this best-effort phase.
        let ranges = {
            let guard = self.read();
            guard
                .mappings
                .iter_vmas()
                .filter_map(|vma| {
                    let vma_guard = vma.lock();
                    vma_guard
                        .vm_flags()
                        .contains(VmFlags::VM_LOCKED)
                        .then_some(*vma_guard.region())
                })
                .collect::<Vec<_>>()
        };
        for region in ranges {
            let _ =
                self.populate_range_post_commit(region.start(), region.size(), false, true, None);
        }
    }

    pub fn new(
        create_stack: bool,
        user_ns: Arc<UserNamespace>,
        dumpable: u8,
    ) -> Result<Arc<Self>, crate::mm::allocation::MemoryAllocationError> {
        let creator = if ProcessManager::initialized() {
            crate::cgroup::memory::object_for_task(&ProcessManager::current_pcb())
        } else {
            crate::cgroup::cgroup_root_node()
                .effective_memory_generation()
                .object_account
        };
        let prepared = crate::mm::oom_reaper::PreparedOomReapSlot::try_new(&creator)?;
        Self::new_with_memory_owner(
            create_stack,
            user_ns,
            dumpable,
            Weak::new(),
            &creator,
            prepared,
        )
    }

    pub(crate) fn new_for_task(
        owner: &Arc<ProcessControlBlock>,
        create_stack: bool,
        user_ns: Arc<UserNamespace>,
        dumpable: u8,
    ) -> Result<Arc<Self>, SystemError> {
        let mut recovery = crate::mm::allocation::AllocationRecoveryState::new();
        loop {
            let creator = crate::cgroup::memory::object_for_task(&ProcessManager::current_pcb());
            match Self::new_for_task_with_creator(
                owner,
                create_stack,
                user_ns.clone(),
                dumpable,
                &creator,
            ) {
                Ok(mm) => return Ok(mm),
                Err(error) => error.recover(&mut recovery)?,
            }
        }
    }

    pub(crate) fn new_for_task_with_creator(
        owner: &Arc<ProcessControlBlock>,
        create_stack: bool,
        user_ns: Arc<UserNamespace>,
        dumpable: u8,
        creator: &Arc<crate::cgroup::memory::object::ObjectAccount>,
    ) -> Result<Arc<Self>, crate::mm::allocation::MemoryAllocationError> {
        let prepared = crate::mm::oom_reaper::PreparedOomReapSlot::try_new(creator)?;
        Self::new_with_memory_owner(
            create_stack,
            user_ns,
            dumpable,
            Arc::downgrade(owner),
            creator,
            prepared,
        )
    }

    fn new_with_memory_owner(
        create_stack: bool,
        user_ns: Arc<UserNamespace>,
        dumpable: u8,
        memory_owner: Weak<ProcessControlBlock>,
        creator: &Arc<crate::cgroup::memory::object::ObjectAccount>,
        prepared: crate::mm::oom_reaper::PreparedOomReapSlot,
    ) -> Result<Arc<Self>, crate::mm::allocation::MemoryAllocationError> {
        // Prepare actual body storage before PGD/resource creation or taking
        // an MM lock. All rejection paths preserve admission provenance.
        let body = crate::cgroup::memory::owned::OwnedBox::<AddressSpaceData>::prepare(
            creator,
            crate::cgroup::memory::accounting::KernelByteKind::SlabUnreclaimable,
        )?
        .try_allocate()
        .map_err(|_| SystemError::ENOMEM)?;
        #[cfg(target_arch = "x86_64")]
        let uprobe_list = UprobeSiteTable::try_new().map_err(|_| SystemError::ENOMEM)?;
        let inner = InnerAddressSpace::new(false, Some(creator))?;
        let table_paddr = inner.user_mapper.utable.table().phys();
        let id = ADDRESS_SPACE_ID_ALLOCATOR.fetch_add(1, Ordering::Relaxed);
        let data = AddressSpaceData {
            id,
            oom_reap_slot: prepared.bind(id),
            lazy_drop_link: SpinLock::new(Default::default()),
            table_paddr,
            #[cfg(all(target_arch = "x86_64", feature = "pvm"))]
            supervisor_paddr: inner.user_mapper.utable.pvm_supervisor_root(),
            active_cpus: SpinLock::new(CpuMask::new()),
            #[cfg(target_arch = "riscv64")]
            icache_stale_cpus: SpinLock::new(CpuMask::new()),
            tlb_gen: AtomicU64::new(0),
            page_table_edit_lock: ResourceMutex::new(()),
            resident_user_pages: AtomicUsize::new(0),
            peak_resident_user_pages: AtomicUsize::new(0),
            oom_reclaim_generation: AtomicU64::new(0),
            oom_unstable: AtomicBool::new(false),
            torn_down: AtomicBool::new(false),
            // Baseline 1 stands for the first task installing this space (exec'd table or deep-copied child).
            // The IDLE space's baseline 1 has no task; it is a deliberate floor preventing tear-down.
            user_count: AtomicUsize::new(1),
            memory_owner: SpinLock::new(MemoryOwnerState {
                task: memory_owner,
                publication_sequence: 0,
            }),
            dumpable: AtomicU8::new(dumpable),
            #[cfg(target_arch = "x86_64")]
            membarrier_state: AtomicU8::new(0),
            user_ns: SpinLock::new(user_ns),
            exec_enforce_nondump: AtomicBool::new(false),
            inner: RwSem::new_resource(inner),
            reservation_wait: WaitQueue::default(),
            #[cfg(target_arch = "x86_64")]
            uprobe_list,
            #[cfg(target_arch = "x86_64")]
            xol_pool: XolPool::new(),
            #[cfg(target_arch = "x86_64")]
            uret_trampoline: SpinLock::new(None),
            #[cfg(target_arch = "x86_64")]
            uprobe_page_state: SpinLock::new(BTreeMap::new()),
        };
        let result = Arc::try_new(Self {
            data: body.init(data),
        })
        .map_err(|_| SystemError::ENOMEM)?;
        // Back-fill the Weak<AddressSpace> so that InnerAddressSpace methods can obtain
        // the outer Arc to construct MmuGather / initiate TLB shootdown.
        {
            let data_account = result.memory_account();
            let mut g = result.inner.write();
            g.mm_id = id;
            g.outer = Arc::downgrade(&result);
            g.mappings.set_owner(Arc::downgrade(&result));
            if create_stack {
                g.new_user_stack(
                    UserStack::DEFAULT_USER_STACK_SIZE,
                    Some(creator),
                    &data_account,
                )?;
                #[cfg(target_arch = "riscv64")]
                g.map_signal_trampoline(creator, &data_account)?;
            }
        }
        #[cfg(target_arch = "riscv64")]
        if create_stack {
            result.sync_remote_user_icache();
        }
        return Ok(result);
    }

    pub(crate) fn oom_reap_slot(&self) -> &crate::mm::oom_reaper::OomReapSlot {
        &self.oom_reap_slot
    }

    /// Existing accounting debug fixture: allocate a real, never-installed MM
    /// and keep only its Weak identity after last strong storage retirement.
    pub(crate) fn debug_accounted_body_lifetime() -> Result<bool, SystemError> {
        let account = crate::cgroup::memory::MemoryAccount::new(0, None)?;
        let creator = crate::cgroup::memory::object::ObjectAccount::new_for_selftest(&account)?;
        let current = ProcessManager::current_pcb();
        let user_ns = ProcessManager::current_cred().user_ns.clone();
        let mm = match Self::new_for_task_with_creator(
            &current,
            false,
            user_ns,
            crate::process::cred::SUID_DUMP_DISABLE as u8,
            &creator,
        ) {
            Ok(mm) => mm,
            Err(MemoryAllocationError::System(error)) => return Err(error),
            Err(MemoryAllocationError::Physical) => return Err(SystemError::ENOMEM),
            // An unlimited private fixture must not reject admission. This is
            // a failed assertion, not production scope-to-errno conversion.
            Err(MemoryAllocationError::Charge(_)) => return Ok(false),
        };
        let weak = Arc::downgrade(&mm);
        let before = account.snapshot();
        let body_bytes = crate::mm::allocator::kernel_allocator::allocation_footprint(
            core::alloc::Layout::new::<AddressSpaceData>(),
        );
        let table_pages = mm.page_table_pages();
        let mut ok = mm.active_cpus.lock().is_empty()
            && table_pages > 0
            && before.current > 0
            && before.kernel_bytes
                [crate::cgroup::memory::accounting::KernelByteKind::PageTables as usize]
                == (table_pages * MMArch::PAGE_SIZE) as u64
            && before.kernel_bytes
                [crate::cgroup::memory::accounting::KernelByteKind::SlabUnreclaimable as usize]
                >= body_bytes;
        drop(mm);
        let after = account.snapshot();
        ok &= weak.upgrade().is_none()
            && after.current == 0
            && after.pagetables == 0
            && after.kernel_object == 0
            && after.kernel_bytes.iter().all(|bytes| *bytes == 0);
        drop(weak);
        ok &= account.snapshot().current == 0;
        Ok(ok)
    }

    /// Resolve before entering charge admission. In particular do not require
    /// owner.user_vm == self: Linux mm_alloc assigns the prospective exec mm's
    /// owner while the same task still has its old image installed.
    pub(crate) fn memory_account(&self) -> Arc<crate::cgroup::memory::MemoryAccount> {
        let owner = self.memory_owner.lock_irqsave().task.clone();
        match owner.upgrade() {
            Some(owner) => crate::cgroup::memory::account_for_task(&owner),
            None => crate::cgroup::cgroup_root_node().memory_account(),
        }
    }

    /// Called after a task detaches this mm on exit or committed exec, outside
    /// its task/basic/mm/page-table locks. Candidate task locking validates its
    /// installed mm before publishing a new weak owner, like mm_update_next_owner.
    pub(crate) fn replace_departing_memory_owner(
        self: &Arc<Self>,
        departing: &Arc<ProcessControlBlock>,
    ) {
        let departing_owner = Arc::downgrade(departing);
        loop {
            let sequence = {
                let owner = self.memory_owner.lock_irqsave();
                if !owner.task.ptr_eq(&departing_owner) {
                    return;
                }
                owner.publication_sequence
            };

            // Like Linux mm_update_next_owner, avoid a registry walk for the
            // last installed user. Publication racing this check either changes
            // the sequence or adopts the cleared owner below.
            let (candidate, contended) = if self.user_count() <= 1 {
                (None, false)
            } else {
                ProcessManager::find_mm_owner_candidate(self, departing)
            };
            if let Some(candidate) = candidate {
                let done = candidate.with_task_lock_irqsave(|| {
                    if !candidate
                        .basic()
                        .user_vm()
                        .is_some_and(|mm| Arc::ptr_eq(&mm, self))
                    {
                        return false;
                    }
                    let mut owner = self.memory_owner.lock_irqsave();
                    if !owner.task.ptr_eq(&departing_owner) {
                        return true;
                    }
                    if owner.publication_sequence != sequence {
                        return false;
                    }
                    owner.task = Arc::downgrade(&candidate);
                    true
                });
                if done {
                    return;
                }
            } else if !contended {
                let mut owner = self.memory_owner.lock_irqsave();
                if !owner.task.ptr_eq(&departing_owner) {
                    return;
                }
                if owner.publication_sequence == sequence {
                    owner.task = Weak::new();
                    return;
                }
            }
            // A busy basic-info lock is not evidence that no task owns the mm.
            // Retry with all registry, task and owner locks released.
            crate::sched::sched_yield();
        }
    }

    /// Complete CLONE_VM publication after the task is visible in the registry.
    /// Only the owner lock is acquired: do not inspect task->mm here, since an
    /// exec owner may temporarily switch to a prospective mm and roll back.
    pub(crate) fn note_shared_task_published(&self, task: &Arc<ProcessControlBlock>) {
        let mut owner = self.memory_owner.lock_irqsave();
        owner.publication_sequence = owner.publication_sequence.wrapping_add(1);
        if owner.task.strong_count() == 0 {
            owner.task = Arc::downgrade(task);
        }
    }

    #[inline]
    pub fn dumpable(&self) -> u8 {
        self.dumpable.load(Ordering::Acquire)
    }

    #[inline]
    pub fn set_dumpable(&self, value: u8) {
        self.dumpable.store(value, Ordering::Release);
    }

    #[cfg(target_arch = "x86_64")]
    #[inline]
    pub(crate) fn membarrier_state(&self) -> u8 {
        self.membarrier_state.load(Ordering::Acquire)
    }

    #[cfg(target_arch = "x86_64")]
    #[inline]
    pub(crate) fn register_membarrier_state(&self, bits: u8) {
        self.membarrier_state.fetch_or(bits, Ordering::SeqCst);
    }

    #[inline]
    pub fn user_ns(&self) -> Arc<UserNamespace> {
        self.user_ns.lock_irqsave().clone()
    }

    /// Mark an unreadable executable/interpreter and monotonically promote
    /// the prospective exec mm's owning user namespace.
    ///
    /// The caller holds the task's exec-update write lock. Keeping this API on
    /// AddressSpace makes all recursive ELF interpreter ExecParams converge on
    /// the same security state without a second transaction object.
    pub(crate) fn enforce_exec_nondump_in(&self, user_ns: Arc<UserNamespace>) {
        self.exec_enforce_nondump.store(true, Ordering::Release);
        let current = self.user_ns();
        if user_ns.level() < current.level() {
            let old = {
                let mut slot = self.user_ns.lock_irqsave();
                core::mem::replace(&mut *slot, user_ns)
            };
            drop(old);
        }
    }

    #[inline]
    pub(crate) fn exec_enforces_nondump(&self) -> bool {
        self.exec_enforce_nondump.load(Ordering::Acquire)
    }

    /// Get the globally unique ID of this address space
    #[inline(always)]
    pub fn id(&self) -> u64 {
        self.id
    }

    /// Get the page table physical address (lock-free access)
    /// Used for fast page table switching in scheduler context
    #[inline(always)]
    pub fn table_paddr(&self) -> PhysAddr {
        self.table_paddr
    }

    /// Get the current process's address space Arc pointer from the PCB
    pub fn current() -> Result<Arc<AddressSpace>, SystemError> {
        ProcessManager::current_pcb()
            .basic()
            .user_vm()
            .ok_or(SystemError::EFAULT)
    }

    /// Mark this address space as explicitly torn down
    /// Readers either finish before tear-down or observe torn_down
    #[inline]
    pub fn mark_torn_down(&self) {
        self.torn_down.store(true, Ordering::Release);
    }

    /// Whether this address space has been explicitly torn down.
    #[inline]
    pub fn is_torn_down(&self) -> bool {
        self.torn_down.load(Ordering::Acquire)
    }

    /// Number of tasks still holding this space unreleased (see field docs).
    #[inline]
    pub fn user_count(&self) -> usize {
        self.user_count.load(Ordering::Acquire)
    }

    /// Increment the user count when a task installs this address space
    #[inline]
    pub fn user_count_inc(&self) {
        self.user_count.fetch_add(1, Ordering::Release);
    }

    #[inline]
    pub fn try_acquire(self: &Arc<Self>) -> Option<MmUserRef> {
        if self.mmget_not_zero() {
            Some(MmUserRef { vm: self.clone() })
        } else {
            None
        }
    }

    #[inline]
    pub(crate) fn mmget_not_zero(&self) -> bool {
        self.user_count
            .fetch_update(Ordering::AcqRel, Ordering::Acquire, |c| {
                if c == 0 {
                    None
                } else {
                    Some(c + 1)
                }
            })
            .is_ok()
    }

    #[inline]
    pub(crate) fn mmput(&self) {
        if self.user_count_dec_and_test() {
            let exec_write_guard = {
                let mut inner = self.write();
                unsafe { inner.unmap_all() };
                inner.exec_write_guard.take()
            };
            // A /proc/.../mem reference can outlive the last user. It must not
            // keep the executable write-protected after the mappings are gone.
            drop(exec_write_guard);
            self.mark_torn_down();
            crate::mm::oom::note_oom_victim_mm_released(self.id());
        }
    }

    /// Decrement when a task releases it (exit or exec swap);
    /// returns true if the caller is the last user and must tear down the mappings.
    #[inline]
    pub(crate) fn user_count_dec_and_test(&self) -> bool {
        let prev = self.user_count.fetch_sub(1, Ordering::AcqRel);
        debug_assert!(prev > 0, "AddressSpace user_count underflow");
        prev == 1
    }

    /// Check whether this address space belongs to the current process
    pub fn is_current(self: &Arc<Self>) -> bool {
        let current = Self::current();
        if let Ok(current) = current {
            return Arc::ptr_eq(&current, self);
        }
        return false;
    }

    /// Set this address space's page table as the current page table (lock-free)
    ///
    /// This method is used for fast page table switching in scheduler context, without acquiring the RwSem lock.
    /// # Safety
    /// Switch only during an address-space handoff with interrupts disabled.
    /// Keep both roots alive and active on this CPU across the hardware switch.
    #[inline(always)]
    pub unsafe fn make_current(&self) {
        #[cfg(all(target_arch = "x86_64", feature = "pvm"))]
        MMArch::switch_pvm_roots(self.supervisor_paddr, self.table_paddr);
        #[cfg(not(all(target_arch = "x86_64", feature = "pvm")))]
        MMArch::set_table(PageTableKind::User, self.table_paddr);
    }

    /// The caller keeps the current vCPU and its installed root pair stable.
    #[cfg(all(target_arch = "x86_64", feature = "pvm"))]
    pub(crate) unsafe fn has_installed_root_pair(&self) -> bool {
        use crate::mm::PageTableKind;

        MMArch::table(PageTableKind::User) == self.table_paddr
            && MMArch::table(PageTableKind::Kernel) == self.supervisor_paddr
    }

    #[cfg(all(target_arch = "x86_64", feature = "pvm", feature = "mm_selftest"))]
    pub(crate) fn pvm_root_pair_selftest_report() -> Result<alloc::string::String, SystemError> {
        use crate::mm::page::PageTable;

        let mm = Self::current()?;
        let (slots, user_high, supervisor_high, io_pages) = {
            let _mm_guard = mm.read();
            let _edit_guard = mm.page_table_edit();
            let _irq_guard = unsafe { CurrentIrqArch::save_and_disable_irq() };
            if mm.table_paddr == mm.supervisor_paddr || !unsafe { mm.has_installed_root_pair() } {
                return Err(SystemError::EIO);
            }
            let root = |phys| unsafe {
                PageTable::<MMArch>::new(VirtAddr::new(0), phys, MMArch::PAGE_LEVELS - 1)
            };
            let user = root(mm.table_paddr);
            let supervisor = root(mm.supervisor_paddr);
            let mut slots = [0u64; MMArch::PAGE_KERNEL_INDEX / u64::BITS as usize];
            let mut user_high = 0;
            let mut supervisor_high = 0;
            for slot in 0..MMArch::PAGE_ENTRY_NUM {
                let user_entry = unsafe { user.entry(slot) }.ok_or(SystemError::EIO)?;
                let supervisor_entry = unsafe { supervisor.entry(slot) }.ok_or(SystemError::EIO)?;
                if slot >= MMArch::PAGE_KERNEL_INDEX {
                    if !crate::arch::x86_64::pvm::io_permissions::expected_user_high(
                        slot, user_entry,
                    ) {
                        return Err(SystemError::EIO);
                    }
                    user_high += usize::from(user_entry.present());
                    supervisor_high += usize::from(supervisor_entry.present());
                    continue;
                }
                if user_entry.data() == 0 && supervisor_entry.data() == 0 {
                    continue;
                }
                let status_mask = !MMArch::ENTRY_FLAG_ACCESSED;
                let expected = (user_entry.data() | MMArch::ENTRY_FLAG_NO_EXEC) & status_mask;
                if !user_entry.present() || supervisor_entry.data() & status_mask != expected {
                    return Err(SystemError::EIO);
                }
                slots[slot / u64::BITS as usize] |= 1 << (slot % u64::BITS as usize);
            }
            if supervisor_high == 0 {
                return Err(SystemError::EIO);
            }
            let io_pages =
                crate::arch::x86_64::pvm::io_permissions::user_io_page_count(mm.table_paddr)
                    .ok_or(SystemError::EIO)?;
            (slots, user_high, supervisor_high, io_pages)
        };
        let [first, second, third, fourth] = slots;
        Ok(alloc::format!(
            "user_high={user_high} supervisor_high={supervisor_high} io_pages={io_pages}\nuser_low={first:016x} {second:016x} {third:016x} {fourth:016x}\n"
        ))
    }

    #[cfg(all(target_arch = "x86_64", feature = "pvm", feature = "mm_selftest"))]
    pub(crate) fn pvm_root_allocation_selftest_report() -> Result<alloc::string::String, SystemError>
    {
        use crate::cgroup::memory::{
            accounting::KernelByteKind, object::ObjectAccount, ChargeFailureReason, MemoryAccount,
            MemoryPolicy,
        };
        use crate::mm::allocation::MemoryAllocationError;

        let mm = Self::current()?;
        let installed = || {
            let _irq_guard = unsafe { CurrentIrqArch::save_and_disable_irq() };
            unsafe {
                mm.has_installed_root_pair()
                    && crate::arch::x86_64::mm::pvm_user_root_matches(mm.table_paddr)
            }
        };
        if !installed() {
            return Err(SystemError::EIO);
        }
        let parent = MemoryAccount::new(0, None)?;
        let account = MemoryAccount::new(1, Some(parent.clone()))?;
        let owner = ObjectAccount::prepare(&account)?;
        let set_limit = |max| {
            account.set_policy(MemoryPolicy {
                max: Some(max),
                ..MemoryPolicy::default()
            });
        };
        let empty = || {
            [&account, &parent].into_iter().all(|node| {
                let state = node.snapshot();
                state.current == 0 && state.kernel_bytes[KernelByteKind::PageTables as usize] == 0
            })
        };
        set_limit(1);
        match MMArch::setup_new_usermapper(Some(owner.object_account())) {
            Err(MemoryAllocationError::Charge(failure))
                if failure.reason == ChargeFailureReason::Max
                    && failure.requested_pages == 1
                    && Arc::ptr_eq(&failure.account, &account) => {}
            _ => return Err(SystemError::EIO),
        }
        if account.snapshot().peak != 1 || !empty() || !installed() {
            return Err(SystemError::EIO);
        }

        set_limit(2);
        if !unsafe {
            crate::mm::page::PageMapper::<MMArch, _>::pvm_second_root_frame_denial(
                owner.object_account(),
            )
        } || account.snapshot().peak != 2
            || !empty()
            || !installed()
        {
            return Err(SystemError::EIO);
        }
        let mapper = MMArch::setup_new_usermapper(Some(owner.object_account()))
            .map_err(|_| SystemError::EIO)?;
        let retry = account.snapshot();
        if mapper.utable.owned_user_table_pages() != 2
            || mapper.utable.table().phys() == mapper.utable.pvm_supervisor_root()
            || retry.current != 2
            || retry.kernel_bytes[KernelByteKind::PageTables as usize]
                != 2 * MMArch::PAGE_SIZE as u64
            || !installed()
        {
            return Err(SystemError::EIO);
        }
        drop(mapper);
        if !empty() || !installed() {
            return Err(SystemError::EIO);
        }
        Ok(alloc::string::String::from(
            "second_root_denial=ok\nsecond_root_frame_denial=ok\nfirst_frame_returned=ok\ncharge_rollback=ok\nretry_two_roots=ok\nroot_tracking_unchanged=ok\nhost_user_root_unchanged=ok\n",
        ))
    }

    /// Add the specified CPU to this mm's `active_cpus`.
    ///
    /// The caller should invoke this after the hardware has loaded this mm's page table, or immediately before loading,
    /// so that `flush_tlb_mm_range` can see this CPU after inc_tlb_gen.
    #[inline]
    pub fn active_cpus_set(&self, cpu: crate::smp::cpu::ProcessorId) {
        let mut g = self.active_cpus.lock();
        g.set(cpu, true);
    }

    /// Remove the specified CPU from `active_cpus`.
    ///
    /// The caller must invoke this after switching the hardware page table to a different mm,
    /// ensuring that any subsequent shootdown will no longer consider this CPU a target.
    #[inline]
    pub fn active_cpus_clear(&self, cpu: crate::smp::cpu::ProcessorId) {
        let mut g = self.active_cpus.lock();
        g.set(cpu, false);
    }

    /// Synchronize instruction fetch after a remote user-memory write.
    ///
    /// x86 has coherent instruction/data caches. LoongArch's Linux
    /// `flush_icache_user_page` is also a no-op because hardware maintains
    /// I/D coherence; `ibar` is reserved for local kernel instruction-patch
    /// hazards. RISC-V requires the explicit protocol below.
    #[inline]
    pub(crate) fn sync_remote_user_icache(&self) {
        #[cfg(target_arch = "riscv64")]
        self.sync_remote_user_icache_riscv();
    }

    /// Validate architecture support before a remote write changes any byte.
    #[inline]
    pub(crate) fn prepare_remote_user_write(&self) -> Result<(), SystemError> {
        #[cfg(target_arch = "riscv64")]
        {
            use crate::arch::driver::sbi::{SBIExtensions, SbiDriver};

            if !SbiDriver::extensions().contains(SBIExtensions::RFENCE) {
                return Err(SystemError::EIO);
            }
        }
        Ok(())
    }

    #[cfg(target_arch = "riscv64")]
    fn sync_remote_user_icache_riscv(&self) {
        use crate::{
            arch::mm::RiscV64MMArch,
            mm::percpu::PerCpu,
            smp::{core::smp_get_processor_id, cpu::smp_cpu_manager},
        };

        // Prevent migration between clearing the local stale bit, local
        // fence.i and the active-cpu snapshot.
        let irq_guard = unsafe { CurrentIrqArch::save_and_disable_irq() };
        let current = smp_get_processor_id();
        {
            let mut stale = self.icache_stale_cpus.lock();
            for id in 0..PerCpu::MAX_CPU_NUM {
                stale.set(crate::smp::cpu::ProcessorId::new(id), true);
            }
            stale.set(current, false);
        }

        // Publish copied instructions before either local or SBI fence.i.
        core::sync::atomic::fence(Ordering::SeqCst);
        RiscV64MMArch::local_flush_icache_all();

        // Writer order is stale -> active. Switch order is active -> stale:
        // whichever publication happens first is therefore observed by the
        // other side, closing the switch-in race without a generation token.
        let remote = {
            let active = self.active_cpus.lock();
            let mut remote = active.clone();
            remote.set(current, false);
            remote
        };
        core::sync::atomic::fence(Ordering::SeqCst);
        for cpu in remote.iter_cpu() {
            if smp_cpu_manager().is_online_cpu(cpu) {
                RiscV64MMArch::remote_flush_icache(cpu)
                    // RFENCE was checked before any byte was copied. Failure
                    // after firmware advertised the extension violates the
                    // SBI platform contract; returning would let an active
                    // hart execute stale instructions.
                    .expect("SBI remote_fence_i failed for an active user mm");
            }
        }
        core::sync::atomic::fence(Ordering::SeqCst);
        drop(irq_guard);
    }

    /// Complete a deferred RISC-V instruction-cache synchronization after
    /// publishing this CPU in `active_cpus`, but before it can return to user.
    #[cfg(target_arch = "riscv64")]
    pub(crate) fn flush_stale_user_icache_on_switch(&self, cpu: crate::smp::cpu::ProcessorId) {
        let stale = {
            let mut mask = self.icache_stale_cpus.lock();
            let stale = mask.get(cpu).unwrap_or(false);
            if stale {
                mask.set(cpu, false);
            }
            stale
        };
        if stale {
            // Pairs with the writer's stale publication barrier and makes its
            // instruction bytes visible before the local fence.i.
            core::sync::atomic::fence(Ordering::SeqCst);
            crate::arch::mm::RiscV64MMArch::local_flush_icache_all();
        }
    }

    /// Issue a range-based TLB flush for this mm (including remote shootdown + local).
    ///
    /// See `crate::mm::tlb::flush_tlb_mm_range` for constraints.
    #[inline]
    pub fn flush_tlb_range(
        self: &Arc<Self>,
        start: VirtAddr,
        end: VirtAddr,
        stride_shift: u8,
        freed_tables: bool,
    ) {
        crate::mm::tlb::flush_tlb_mm_range(self, start, end, stride_shift, freed_tables);
    }

    /// Issue a full-mm TLB flush.
    #[inline]
    pub fn flush_tlb_all(self: &Arc<Self>) {
        crate::mm::tlb::flush_tlb_mm(self);
    }

    #[cfg(feature = "mm_selftest")]
    pub(crate) fn inner_resource_key_for_test(&self) -> usize {
        self.inner.resource_key_for_test()
    }

    #[inline]
    pub fn page_table_edit(&self) -> crate::libs::resource_wait::ResourceMutexGuard<'_, ()> {
        debug_assert!(
            CurrentIrqArch::is_irq_enabled(),
            "page_table_edit_lock must not be taken with interrupts disabled"
        );
        crate::libs::resource_wait::ResourceMutexGuard::lock(&self.page_table_edit_lock)
    }

    pub(crate) fn try_page_table_edit(
        &self,
    ) -> Option<crate::libs::resource_wait::ResourceMutexGuard<'_, ()>> {
        crate::libs::resource_wait::ResourceMutexGuard::try_lock(&self.page_table_edit_lock)
    }

    pub(crate) fn is_oom_unstable(&self) -> bool {
        self.oom_unstable.load(Ordering::Acquire)
    }

    #[inline(always)]
    pub fn resident_pages(&self) -> usize {
        self.resident_user_pages.load(Ordering::Relaxed)
    }

    /// Actual owned user page-table frames, including retained empty tables.
    pub(crate) fn page_table_pages(&self) -> usize {
        self.read().user_mapper.utable.owned_user_table_pages()
    }

    /// Like Linux get_mm_hiwater_rss(), include the current count while an
    /// accounting update may still be publishing its high-water mark.
    #[inline]
    pub fn peak_resident_pages(&self) -> usize {
        self.peak_resident_user_pages
            .load(Ordering::Relaxed)
            .max(self.resident_pages())
    }

    #[inline(always)]
    pub fn oom_reclaim_generation(&self) -> u64 {
        self.oom_reclaim_generation.load(Ordering::Acquire)
    }

    #[inline(always)]
    pub fn advance_oom_reclaim_generation(&self) {
        self.oom_reclaim_generation.fetch_add(1, Ordering::AcqRel);
    }

    #[inline(always)]
    pub fn account_present_page_add(&self) {
        self.account_present_pages_add(1);
    }

    #[inline(always)]
    pub fn account_present_pages_add(&self, count: usize) {
        if count != 0 {
            let resident = self.resident_user_pages.fetch_add(count, Ordering::Relaxed) + count;
            // Use this increment's result: a concurrent unmap must not hide
            // the peak before we record it.
            self.peak_resident_user_pages
                .fetch_max(resident, Ordering::Relaxed);
        }
    }

    #[inline(always)]
    pub fn account_present_page_sub(&self) {
        self.account_present_pages_sub(1);
    }

    #[inline(always)]
    pub fn account_present_pages_sub(&self, count: usize) {
        if count == 0 {
            return;
        }

        let prev = self
            .resident_user_pages
            .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |pages| {
                Some(pages.saturating_sub(count))
            })
            .unwrap_or(0);
        if prev < count {
            error!(
                "resident_user_pages underflow on mm id={}, prev={}, sub={}",
                self.id(),
                prev,
                count
            );
        }
        debug_assert!(
            prev >= count,
            "resident_user_pages underflow on mm id={}, prev={}, sub={}",
            self.id(),
            prev,
            count
        );
    }

    pub fn wait_for_no_reservation_conflict(self: &Arc<Self>, region: VirtRegion) {
        self.reservation_wait.wait_until(|| {
            let guard = self.write();
            if guard.mappings.first_reservation_conflict(region).is_none() {
                Some(())
            } else {
                None
            }
        });
    }

    pub fn wait_for_no_reservation_conflict_interruptible(
        self: &Arc<Self>,
        region: VirtRegion,
    ) -> Result<(), SystemError> {
        self.reservation_wait.wait_until_interruptible(|| {
            let guard = self.write();
            if guard.mappings.first_reservation_conflict(region).is_none() {
                Some(())
            } else {
                None
            }
        })
    }

    pub fn wait_for_no_reservations(self: &Arc<Self>) {
        self.reservation_wait.wait_until(|| {
            let guard = self.write();
            if guard.mappings.first_reservation_region().is_none() {
                Some(())
            } else {
                None
            }
        });
    }

    pub fn wait_for_no_reservations_interruptible(self: &Arc<Self>) -> Result<(), SystemError> {
        self.reservation_wait.wait_until_interruptible(|| {
            let guard = self.write();
            if guard.mappings.first_reservation_region().is_none() {
                Some(())
            } else {
                None
            }
        })
    }

    pub fn read_guard_no_reservation_conflict(
        self: &Arc<Self>,
        region: VirtRegion,
    ) -> ResourceReadGuard<'_, InnerAddressSpace> {
        self.reservation_wait.wait_until(|| {
            let guard = self.read();
            if guard.mappings.first_reservation_conflict(region).is_none() {
                Some(guard)
            } else {
                None
            }
        })
    }

    pub fn write_guard_no_reservation_conflict(
        self: &Arc<Self>,
        region: VirtRegion,
    ) -> ResourceWriteGuard<'_, InnerAddressSpace> {
        self.reservation_wait.wait_until(|| {
            let guard = self.write();
            if guard.mappings.first_reservation_conflict(region).is_none() {
                Some(guard)
            } else {
                None
            }
        })
    }

    pub fn read_guard_no_reservations(
        self: &Arc<Self>,
    ) -> ResourceReadGuard<'_, InnerAddressSpace> {
        self.reservation_wait.wait_until(|| {
            let guard = self.read();
            if guard.mappings.first_reservation_region().is_none() {
                Some(guard)
            } else {
                None
            }
        })
    }

    pub fn write_guard_no_reservations(
        self: &Arc<Self>,
    ) -> ResourceWriteGuard<'_, InnerAddressSpace> {
        self.reservation_wait.wait_until(|| {
            let guard = self.write();
            if guard.mappings.first_reservation_region().is_none() {
                Some(guard)
            } else {
                None
            }
        })
    }

    fn wake_reservation_waiters(&self) {
        self.reservation_wait.wake_all();
    }

    pub(super) fn round_mmap_hint(
        start_vaddr: VirtAddr,
        round_to_min: bool,
        fixed_hint: bool,
    ) -> Option<VirtAddr> {
        let addr = start_vaddr.data() & (!MMArch::PAGE_OFFSET_MASK);
        if !fixed_hint && (addr != 0) && round_to_min && (addr < DEFAULT_MMAP_MIN_ADDR) {
            Some(VirtAddr::new(page_align_up(DEFAULT_MMAP_MIN_ADDR)))
        } else if addr == 0 && fixed_hint {
            Some(VirtAddr::new(0))
        } else if addr == 0 {
            None
        } else {
            Some(VirtAddr::new(addr))
        }
    }

    fn reservation_region_for_hint(
        start_vaddr: VirtAddr,
        len: usize,
        round_to_min: bool,
        fixed_hint: bool,
    ) -> Option<VirtRegion> {
        Self::round_mmap_hint(start_vaddr, round_to_min, fixed_hint)
            .map(|start| VirtRegion::new(start, len))
    }

    #[allow(clippy::too_many_arguments)]
    pub fn map_anonymous_wait(
        self: &Arc<Self>,
        start_vaddr: VirtAddr,
        len: usize,
        prot_flags: ProtFlags,
        map_flags: MapFlags,
        round_to_min: bool,
        allocate_at_once: bool,
    ) -> Result<VirtPageFrame, SystemError> {
        let mut charge_recovery = crate::mm::allocation::AllocationRecoveryState::new();
        let len = page_align_up(len);
        if map_flags.contains(MapFlags::MAP_SHARED) {
            if len == 0 {
                return Err(SystemError::EINVAL);
            }
            let file = loop {
                match crate::filesystem::tmpfs::create_unlinked_shmem_file("dev/zero", len) {
                    Ok(backing) => break backing.file(),
                    Err(error) => error.recover(&mut charge_recovery)?,
                }
            };
            return self.file_mapping_with_file(
                file,
                start_vaddr,
                len,
                prot_flags,
                map_flags,
                0,
                round_to_min,
                allocate_at_once,
            );
        }
        loop {
            let creator = crate::cgroup::memory::object_for_task(&ProcessManager::current_pcb());
            let data_account = self.memory_account();
            let mut guard = self.write();
            let fixed_hint =
                map_flags.intersects(MapFlags::MAP_FIXED | MapFlags::MAP_FIXED_NOREPLACE);
            if let Some(region) =
                Self::reservation_region_for_hint(start_vaddr, len, round_to_min, fixed_hint)
            {
                if guard.mappings.first_reservation_conflict(region).is_some() {
                    drop(guard);
                    self.wait_for_no_reservation_conflict(region);
                    continue;
                }
            }

            #[cfg(target_arch = "x86_64")]
            let mut uprobe_changes = Vec::new();

            let (page, notifications) = match guard.map_anonymous_collect(
                start_vaddr,
                len,
                prot_flags,
                map_flags,
                round_to_min,
                allocate_at_once,
                Some(&creator),
                &data_account,
                |inner, ranges| {
                    #[cfg(target_arch = "x86_64")]
                    uprobe_changes.push(super::uprobe::PreparedUprobeChange::prepare(
                        self, inner, ranges,
                    )?);
                    #[cfg(not(target_arch = "x86_64"))]
                    let _ = (inner, ranges);
                    Ok(())
                },
            ) {
                Ok(outcome) => outcome,
                Err(failure) => {
                    drop(guard);
                    #[cfg(target_arch = "x86_64")]
                    for change in uprobe_changes {
                        change.finish(self);
                    }
                    InnerAddressSpace::notify_close_notifications(failure.notifications);
                    failure.err.recover(&mut charge_recovery)?;
                    continue;
                }
            };
            // A normal lazy anonymous mmap has no post-commit work. Do not
            // feed it into the per-page population engine: doing so turns a
            // large mapping into one AddressSpace::write() acquisition per
            // page. Capture identity only for MAP_POPULATE or an inherited /
            // explicit locked mapping, both of which genuinely need the
            // post-commit pass.
            let population_vma = guard
                .mappings
                .contains(page.virt_address())
                .and_then(|vma| {
                    let needs_population = map_flags.contains(MapFlags::MAP_POPULATE)
                        || vma.lock().vm_flags().contains(VmFlags::VM_LOCKED);
                    needs_population.then(|| Arc::downgrade(&vma))
                });
            drop(guard);
            #[cfg(target_arch = "x86_64")]
            {
                for change in uprobe_changes {
                    change.finish(self);
                }
                super::uprobe::uprobe_apply_to_range(
                    self,
                    VirtRegion::new(page.virt_address(), len),
                );
            }
            InnerAddressSpace::notify_close_notifications(notifications);
            // Page faults may need to drop and reacquire the address-space
            // write guard.  Keep post-map population at this outer boundary;
            // `InnerAddressSpace` cannot honor VM_FAULT_RETRY safely.
            if let Some(expected_vma) = population_vma {
                let _ = self.populate_range_post_commit(
                    page.virt_address(),
                    len,
                    map_flags.contains(MapFlags::MAP_POPULATE),
                    false,
                    Some(expected_vma),
                );
            }
            return Ok(page);
        }
    }

    pub fn has_vma_intersection(
        self: &Arc<Self>,
        start_vaddr: VirtAddr,
        len: usize,
    ) -> Result<bool, SystemError> {
        let end = start_vaddr
            .data()
            .checked_add(len)
            .ok_or(SystemError::EINVAL)?;
        if len == 0 || end > MMArch::USER_END_VADDR.data() {
            return Err(SystemError::EINVAL);
        }

        let requested = VirtRegion::new(start_vaddr, len);
        let guard = self.read();
        Ok(guard.mappings.has_conflict(requested))
    }

    #[allow(clippy::too_many_arguments)]
    pub fn file_mapping(
        self: &Arc<Self>,
        start_vaddr: VirtAddr,
        len: usize,
        prot_flags: ProtFlags,
        map_flags: MapFlags,
        fd: i32,
        offset: usize,
        round_to_min: bool,
        allocate_at_once: bool,
    ) -> Result<VirtPageFrame, SystemError> {
        let binding = ProcessManager::current_pcb().fd_table();
        let fd_table_guard = binding.read();
        let file = fd_table_guard
            .get_file_by_fd(fd)
            .ok_or(SystemError::EBADF)?;
        drop(fd_table_guard);

        self.file_mapping_with_file(
            file,
            start_vaddr,
            len,
            prot_flags,
            map_flags,
            offset,
            round_to_min,
            allocate_at_once,
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub fn file_mapping_with_file(
        self: &Arc<Self>,
        file: Arc<File>,
        start_vaddr: VirtAddr,
        len: usize,
        prot_flags: ProtFlags,
        map_flags: MapFlags,
        offset: usize,
        round_to_min: bool,
        allocate_at_once: bool,
    ) -> Result<VirtPageFrame, SystemError> {
        self.file_mapping_with_file_ext(FileMappingWithFileArgs {
            file,
            start_vaddr,
            len,
            prot_flags,
            map_flags,
            may_exec: true,
            offset,
            round_to_min,
            allocate_at_once,
            sysv_shm: None,
            fixed_noreplace_conflict_error_before_mmap_min: None,
        })
    }

    pub fn file_mapping_with_file_ext(
        self: &Arc<Self>,
        args: FileMappingWithFileArgs,
    ) -> Result<VirtPageFrame, SystemError> {
        let mut charge_recovery = crate::mm::allocation::AllocationRecoveryState::new();
        let FileMappingWithFileArgs {
            file,
            start_vaddr,
            len,
            prot_flags,
            map_flags,
            mut may_exec,
            offset,
            round_to_min,
            allocate_at_once,
            sysv_shm,
            fixed_noreplace_conflict_error_before_mmap_min,
        } = args;
        let len = page_align_up(len);
        if len == 0 {
            return Err(SystemError::EINVAL);
        }
        let noexec = file
            .inode()
            .mount_flags()
            .contains(crate::filesystem::vfs::mount::MountFlags::NOEXEC);
        if noexec && prot_flags.contains(ProtFlags::PROT_EXEC) {
            return Err(SystemError::EPERM);
        }
        may_exec &= !noexec;

        let _force_lazy_on_page_fault_arch = allocate_at_once && MMArch::PAGE_FAULT_ENABLED;

        let file_mode = file.mode();
        if file_mode.contains(FileMode::FMODE_PATH) {
            return Err(SystemError::EBADF);
        }

        // Linux requires a readable mapping fd even for PROT_NONE.
        if !file_mode.contains(FileMode::FMODE_READ) {
            return Err(SystemError::EACCES);
        }
        if prot_flags.contains(ProtFlags::PROT_WRITE)
            && map_flags.contains(MapFlags::MAP_SHARED)
            && !file_mode.contains(FileMode::FMODE_WRITE)
        {
            return Err(SystemError::EACCES);
        }

        if matches!(file.file_type(), FileType::Pipe | FileType::Dir) {
            return Err(SystemError::ENODEV);
        }
        if (offset & (MMArch::PAGE_SIZE - 1)) != 0 {
            return Err(SystemError::EINVAL);
        }

        let pgoff = offset >> MMArch::PAGE_SHIFT;
        let page_count = PageFrameCount::from_bytes(len).unwrap();
        let may_write =
            !map_flags.contains(MapFlags::MAP_SHARED) || file_mode.contains(FileMode::FMODE_WRITE);
        let vma_file = loop {
            match file.inode().mmap_effective_file(&file) {
                Ok(file) => break file,
                Err(error) => error.recover(&mut charge_recovery)?,
            }
        };

        loop {
            let creator = crate::cgroup::memory::object_for_task(&ProcessManager::current_pcb());
            let mut guard = self.write();
            let fixed_hint =
                map_flags.intersects(MapFlags::MAP_FIXED | MapFlags::MAP_FIXED_NOREPLACE);
            let mut close_notifications = VmaCloseNotifications::default();
            #[cfg(target_arch = "x86_64")]
            let mut uprobe_change: Option<super::uprobe::PreparedUprobeChange> = None;
            macro_rules! map_fail {
                ($err:expr) => {{
                    drop(guard);
                    #[cfg(target_arch = "x86_64")]
                    if let Some(uprobe_change) = uprobe_change.take() {
                        uprobe_change.finish(self);
                    }
                    InnerAddressSpace::notify_close_notifications(close_notifications);
                    let error: MemoryAllocationError = ($err).into();
                    error.recover(&mut charge_recovery)?;
                    continue;
                }};
            }
            if let Some(conflict_error) = fixed_noreplace_conflict_error_before_mmap_min.as_ref() {
                if map_flags.contains(MapFlags::MAP_FIXED_NOREPLACE) {
                    let end = start_vaddr
                        .data()
                        .checked_add(len)
                        .ok_or(SystemError::EINVAL)?;
                    if end > MMArch::USER_END_VADDR.data()
                        || !start_vaddr.check_aligned(MMArch::PAGE_SIZE)
                    {
                        map_fail!(SystemError::EINVAL);
                    }
                    let requested = VirtRegion::new(start_vaddr, len);
                    if guard
                        .mappings
                        .first_reservation_conflict(requested)
                        .is_some()
                    {
                        drop(guard);
                        self.wait_for_no_reservation_conflict(requested);
                        continue;
                    }
                    if guard.mappings.has_conflict(requested) {
                        map_fail!(conflict_error.clone());
                    }
                }
            }
            let page = match Self::round_mmap_hint(start_vaddr, round_to_min, fixed_hint) {
                Some(vaddr) => {
                    let mmap_min = guard.mmap_min;
                    match guard.find_free_at_prepare(mmap_min, vaddr, len, map_flags, &creator) {
                        Ok(region) => VirtPageFrame::new(region.start()),
                        Err(MemoryAllocationError::System(SystemError::EAGAIN_OR_EWOULDBLOCK)) => {
                            let region = VirtRegion::new(vaddr, len);
                            drop(guard);
                            self.wait_for_no_reservation_conflict(region);
                            continue;
                        }
                        Err(err) => {
                            drop(guard);
                            err.recover(&mut charge_recovery)?;
                            continue;
                        }
                    }
                }
                None => {
                    let region = guard
                        .mappings
                        .find_free(guard.mmap_min, len)
                        .ok_or(SystemError::ENOMEM)?;
                    VirtPageFrame::new(region.start())
                }
            };
            let region = VirtRegion::new(page.virt_address(), len);

            let mut vm_flags = VmFlags::from(prot_flags)
                | VmFlags::from(map_flags)
                | guard.mlock_future
                | VmFlags::VM_MAYREAD
                | VmFlags::VM_NONE;
            if may_exec {
                vm_flags |= VmFlags::VM_MAYEXEC;
            }
            if may_write {
                vm_flags |= VmFlags::VM_MAYWRITE;
            } else {
                // A read-only shared fd retains MAYSHARE, but cannot create
                // a writable shared backing (notably mmap_zero in Linux).
                vm_flags.remove(VmFlags::VM_SHARED);
            }

            vm_flags = match vma_file.inode().mmap_vm_flags(&vma_file, vm_flags) {
                Ok(flags) => flags,
                Err(err) => map_fail!(err),
            };

            // The reservation serializes seal addition with mapping creation.
            // It must precede MAP_FIXED's irreversible removal of old VMAs.
            let (mut vm_flags, _mmap_admission) =
                match crate::filesystem::vfs::MmapAdmission::prepare(&vma_file, vm_flags) {
                    Ok(prepared) => prepared,
                    Err(err) => map_fail!(err),
                };

            if vm_flags.contains(VmFlags::VM_LOCKED) {
                let error = if map_flags.contains(MapFlags::MAP_LOCKED)
                    && !InnerAddressSpace::has_mlock_quota()
                {
                    SystemError::EPERM
                } else {
                    SystemError::EAGAIN_OR_EWOULDBLOCK
                };
                if let Err(err) = guard.check_mlock_rlimit_for_pages(page_count.data(), error) {
                    map_fail!(err);
                }
            }
            if vm_flags.is_mlock_flag_unsupported() {
                vm_flags &= VmFlags::VM_LOCKED_CLEAR_MASK;
            }
            if let Err(err) = guard.check_mmap_limits(region, vm_flags) {
                map_fail!(err);
            }

            if let Err(err) = vma_file
                .inode()
                .check_mmap_file(&vma_file, len, offset, vm_flags)
            {
                map_fail!(err);
            }

            let mut locked_vm_after_commit = None;

            if map_flags.contains(MapFlags::MAP_FIXED) && guard.mappings.has_conflict(region) {
                let prepared = match guard.prepare_munmap(
                    VirtPageFrame::new(region.start()),
                    PageFrameCount::from_bytes(region.size()).unwrap(),
                    &creator,
                ) {
                    Ok(prepared) => prepared,
                    Err(failure) => {
                        close_notifications.extend(failure.notifications);
                        map_fail!(failure.err);
                    }
                };
                if vm_flags.contains(VmFlags::VM_LOCKED) {
                    locked_vm_after_commit = match prepared
                        .locked_vm_after_commit()
                        .checked_add(page_count.data())
                    {
                        Some(value) => Some(value),
                        None => {
                            close_notifications.extend(prepared.rollback());
                            map_fail!(SystemError::ENOMEM)
                        }
                    };
                }
                #[cfg(target_arch = "x86_64")]
                {
                    uprobe_change = Some(
                        match super::uprobe::PreparedUprobeChange::prepare(
                            self,
                            &mut guard,
                            &prepared.affected_ranges(),
                        ) {
                            Ok(change) => change,
                            Err(err) => {
                                close_notifications.extend(prepared.rollback());
                                map_fail!(err)
                            }
                        },
                    );
                }
                close_notifications.extend(guard.commit_munmap(prepared));
            }
            if vm_flags.contains(VmFlags::VM_LOCKED) && locked_vm_after_commit.is_none() {
                locked_vm_after_commit = match guard.locked_vm.checked_add(page_count.data()) {
                    Some(value) => Some(value),
                    None => map_fail!(SystemError::ENOMEM),
                };
            }

            let reservation_id = match guard.mappings.reserve_region(region, vm_flags) {
                Ok(reservation_id) => reservation_id,
                Err(err) => map_fail!(err),
            };
            let entry_flags = EntryFlags::from_prot_flags(prot_flags, true);
            let locked_pages_reserved = if let Some(locked_vm_after_commit) = locked_vm_after_commit
            {
                guard.locked_vm = locked_vm_after_commit;
                true
            } else {
                false
            };
            drop(guard);
            #[cfg(target_arch = "x86_64")]
            if let Some(uprobe_change) = uprobe_change.take() {
                uprobe_change.finish(self);
            }
            InnerAddressSpace::notify_close_notifications(close_notifications);

            let mut reservation = MmapReservationGuard::new(self.clone(), reservation_id);
            let hook_result =
                vma_file
                    .inode()
                    .mmap_file(&vma_file, region.start().data(), len, offset, vm_flags);
            let file_mmap_opened = hook_result.is_ok();
            let (vma_file, hook_error) = match hook_result {
                Ok(backing) => (backing, None),
                Err(MemoryAllocationError::System(SystemError::ENOSYS)) => (vma_file.clone(), None),
                Err(err) => (vma_file.clone(), Some(err)),
            };
            let data_account = self.memory_account();
            let mut guard = self.write();
            macro_rules! close_file_mmap_if_opened {
                () => {
                    if file_mmap_opened {
                        InnerAddressSpace::notify_vma_close(VmaCloseNotification {
                            file: vma_file.clone(),
                            region,
                            vm_flags,
                        });
                    }
                };
            }
            macro_rules! release_locked_pages_if_reserved {
                () => {
                    if locked_pages_reserved {
                        guard.locked_vm =
                            guard.locked_vm.checked_sub(page_count.data()).unwrap_or_else(|| {
                                error!(
                                    "file mmap locked_vm accounting underflow: locked_vm={}, pages={}",
                                    guard.locked_vm,
                                    page_count.data()
                                );
                                0
                            });
                    }
                };
            }
            macro_rules! cancel_reservation_and_unlock_pages {
                () => {{
                    release_locked_pages_if_reserved!();
                    if guard.mappings.cancel_reservation(reservation_id).is_some() {
                        drop(guard);
                        reservation.disarm();
                        self.wake_reservation_waiters();
                    } else {
                        drop(guard);
                        reservation.disarm();
                    }
                }};
            }

            if let Some(err) = hook_error {
                cancel_reservation_and_unlock_pages!();
                err.recover(&mut charge_recovery)?;
                continue;
            }

            let eager_cache =
                if !MMArch::PAGE_FAULT_ENABLED && vm_flags.contains(VmFlags::VM_MAYSHARE) {
                    vma_file
                        .inode()
                        .page_cache()
                        .filter(|cache| cache.is_shmem())
                } else {
                    None
                };
            // Do not wait on invalidation while holding MM write: truncate
            // may already be waiting to unmap this address space. Keep the
            // successful admission through publication in the VMA index.
            let eager_invalidate = match eager_cache.as_ref() {
                Some(cache) => match cache.try_invalidate_read() {
                    Some(invalidate) => Some(invalidate),
                    None => {
                        cancel_reservation_and_unlock_pages!();
                        close_file_mmap_if_opened!();
                        return Err(SystemError::EAGAIN_OR_EWOULDBLOCK);
                    }
                },
                None => None,
            };

            let new_vma = if MMArch::PAGE_FAULT_ENABLED {
                let vma = match LockedVMA::try_new(
                    VMA::new(
                        region,
                        vm_flags,
                        entry_flags,
                        Some(vma_file.clone()),
                        Some(pgoff),
                        false,
                    ),
                    &creator,
                ) {
                    Ok(vma) => vma,
                    Err(error) => {
                        drop(eager_invalidate);
                        cancel_reservation_and_unlock_pages!();
                        close_file_mmap_if_opened!();
                        error.recover(&mut charge_recovery)?;
                        continue;
                    }
                };
                if let Some(sysv_shm) = sysv_shm.clone() {
                    vma.lock().set_sysv_shm(Some(sysv_shm));
                }
                vma
            } else {
                let result = {
                    let mut flusher = crate::mm::page::DeferredFlusher::new();
                    compiler_fence(Ordering::SeqCst);
                    let _pt_edit = self.page_table_edit();
                    if let Some(cache) = eager_cache.as_ref() {
                        VMA::map_shmem_eager(
                            page,
                            page_count,
                            vm_flags,
                            entry_flags,
                            &mut guard.user_mapper.utable,
                            vma_file.clone(),
                            cache,
                            pgoff,
                            self,
                            Some(&creator),
                            &data_account,
                        )
                    } else {
                        VMA::zeroed(
                            page,
                            page_count,
                            vm_flags,
                            entry_flags,
                            &mut guard.user_mapper.utable,
                            &mut flusher,
                            Some(vma_file.clone()),
                            Some(pgoff),
                            self,
                            Some(&creator),
                            &data_account,
                        )
                    }
                };
                match result {
                    Ok(vma) => {
                        if let Some(sysv_shm) = sysv_shm.clone() {
                            vma.lock().set_sysv_shm(Some(sysv_shm));
                        }
                        vma
                    }
                    Err(err) => {
                        self.flush_tlb_range(
                            region.start(),
                            region.end(),
                            MMArch::PAGE_SHIFT as u8,
                            true,
                        );
                        drop(eager_invalidate);
                        cancel_reservation_and_unlock_pages!();
                        close_file_mmap_if_opened!();
                        err.recover(&mut charge_recovery)?;
                        continue;
                    }
                }
            };

            macro_rules! rollback_unpublished_vma {
                () => {
                    if new_vma.mapped() {
                        let _pt_edit = self.page_table_edit();
                        let mut tlb = MmuGather::gather(self);
                        new_vma.unmap(&mut guard.user_mapper.utable, &mut tlb);
                        tlb.finish();
                    }
                };
            }

            let sysv_opened = if let Some(sysv_shm) = sysv_shm.as_ref() {
                if let Err(err) = sysv_shm.open_vma() {
                    rollback_unpublished_vma!();
                    drop(eager_invalidate);
                    cancel_reservation_and_unlock_pages!();
                    close_file_mmap_if_opened!();
                    return Err(err);
                }
                true
            } else {
                false
            };

            let new_present_pages = if new_vma.mapped() {
                page_count.data()
            } else {
                0
            };
            // Preserve the identity of the VMA just committed.  MAP_POPULATE
            // must not fault a later MAP_FIXED replacement after a retry
            // releases the address-space write guard.
            let post_commit_population = (map_flags.contains(MapFlags::MAP_POPULATE)
                || vm_flags.contains(VmFlags::VM_LOCKED))
            .then(|| Arc::downgrade(&new_vma));

            if let Err(err) = guard
                .mappings
                .commit_reserved_vma(reservation_id, new_vma.clone())
            {
                let sysv_to_close = if sysv_opened { sysv_shm.clone() } else { None };
                rollback_unpublished_vma!();
                drop(eager_invalidate);
                cancel_reservation_and_unlock_pages!();
                close_file_mmap_if_opened!();
                if let Some(sysv_shm) = sysv_to_close {
                    sysv_shm.close_vma();
                }
                return Err(err);
            }
            drop(eager_invalidate);

            // Match Linux's uprobe_mmap ordering: publish probes for the new
            // executable file VMA while the address-space write lock still
            // excludes competing VMA mutations, and before MAP_POPULATE can
            // expose the mapping to userspace execution. Installation remains
            // best-effort and must not change a successful mmap result.
            #[cfg(target_arch = "x86_64")]
            let uprobe_needs_fallback = super::uprobe::uprobe_apply_new_vma_locked(
                self,
                &mut guard,
                &new_vma,
                &creator,
                &data_account,
            );

            self.account_present_pages_add(new_present_pages);
            reservation.disarm();
            drop(guard);
            self.wake_reservation_waiters();
            #[cfg(target_arch = "x86_64")]
            if uprobe_needs_fallback {
                super::uprobe::uprobe_apply_to_range(self, region);
            }
            if let Some(expected_vma) = post_commit_population {
                let _ = self.populate_range_post_commit(
                    region.start(),
                    region.size(),
                    map_flags.contains(MapFlags::MAP_POPULATE),
                    false,
                    Some(expected_vma),
                );
            }
            return Ok(page);
        }
    }

    pub fn munmap_wait(
        self: &Arc<Self>,
        start_page: VirtPageFrame,
        page_count: PageFrameCount,
    ) -> Result<(), SystemError> {
        let region = VirtRegion::new(start_page.virt_address(), page_count.bytes());
        let mut charge_recovery = crate::mm::allocation::AllocationRecoveryState::new();
        loop {
            let creator = crate::cgroup::memory::object_for_task(&ProcessManager::current_pcb());
            let mut guard = self.write();
            if guard.mappings.first_reservation_conflict(region).is_some() {
                drop(guard);
                self.wait_for_no_reservation_conflict(region);
                continue;
            }
            let prepared = match guard.prepare_munmap(start_page, page_count, &creator) {
                Ok(prepared) => prepared,
                Err(failure) => {
                    drop(guard);
                    InnerAddressSpace::notify_close_notifications(failure.notifications);
                    failure.err.recover(&mut charge_recovery)?;
                    continue;
                }
            };
            #[cfg(target_arch = "x86_64")]
            let uprobe_change = match super::uprobe::PreparedUprobeChange::prepare(
                self,
                &mut guard,
                &prepared.affected_ranges(),
            ) {
                Ok(change) => change,
                Err(err) => {
                    let notifications = prepared.rollback();
                    drop(guard);
                    InnerAddressSpace::notify_close_notifications(notifications);
                    return Err(err);
                }
            };
            let notifications = guard.commit_munmap(prepared);
            drop(guard);
            #[cfg(target_arch = "x86_64")]
            uprobe_change.finish(self);
            InnerAddressSpace::notify_close_notifications(notifications);
            return Ok(());
        }
    }

    pub fn detach_sysv_shm_wait(self: &Arc<Self>, addr: VirtAddr) -> Result<(), SystemError> {
        let notifications = {
            let mut guard = self.write_guard_no_reservations();
            guard.detach_sysv_shm(addr)?
        };
        InnerAddressSpace::notify_close_notifications(notifications);
        Ok(())
    }

    pub fn mprotect_wait(
        self: &Arc<Self>,
        start_page: VirtPageFrame,
        page_count: PageFrameCount,
        prot_flags: ProtFlags,
    ) -> Result<(), SystemError> {
        let region = VirtRegion::new(start_page.virt_address(), page_count.bytes());
        let mut charge_recovery = crate::mm::allocation::AllocationRecoveryState::new();
        loop {
            let creator = crate::cgroup::memory::object_for_task(&ProcessManager::current_pcb());
            let data_account = self.memory_account();
            let mut guard = self.write();
            if guard.mappings.first_reservation_conflict(region).is_some() {
                drop(guard);
                self.wait_for_no_reservation_conflict(region);
                continue;
            }
            let prepared =
                match guard.prepare_mprotect(start_page, page_count, prot_flags, &creator) {
                    Ok(prepared) => prepared,
                    Err(failure) => {
                        drop(guard);
                        InnerAddressSpace::notify_close_notifications(failure.notifications);
                        failure.err.recover(&mut charge_recovery)?;
                        continue;
                    }
                };
            #[cfg(target_arch = "x86_64")]
            let validation_ranges = prepared.validation_ranges();
            #[cfg(target_arch = "x86_64")]
            let uprobe_ranges = prepared.uprobe_affected_ranges();
            #[cfg(target_arch = "x86_64")]
            if let Err(err) =
                super::uprobe::PreparedUprobeChange::validate(self, &validation_ranges)
            {
                let notifications = prepared.rollback();
                drop(guard);
                InnerAddressSpace::notify_close_notifications(notifications);
                return Err(err);
            }
            let (deferred_execute, notifications, terminal_error) = guard.commit_mprotect(prepared);
            #[cfg(not(target_arch = "x86_64"))]
            let _ = deferred_execute;
            #[cfg(target_arch = "x86_64")]
            let uprobe_change = super::uprobe::PreparedUprobeChange::prepare_after_pte_commit(
                self,
                &mut guard,
                &uprobe_ranges,
            );
            #[cfg(target_arch = "x86_64")]
            let uprobe_change =
                uprobe_change.finish_locked(self, &mut guard, &creator, &data_account);
            #[cfg(target_arch = "x86_64")]
            guard.publish_mprotect_permissions(self, deferred_execute);
            drop(guard);
            #[cfg(target_arch = "x86_64")]
            if let Some(uprobe_change) = uprobe_change {
                uprobe_change.finish(self);
            }
            InnerAddressSpace::notify_close_notifications(notifications);
            return terminal_error.map_or(Ok(()), Err);
        }
    }

    pub fn madvise_wait(
        self: &Arc<Self>,
        start_page: VirtPageFrame,
        page_count: PageFrameCount,
        behavior: MadvFlags,
    ) -> Result<(), SystemError> {
        let region = VirtRegion::new(start_page.virt_address(), page_count.bytes());
        if behavior == MadvFlags::MADV_WILLNEED {
            return self.madvise_willneed(region);
        }
        let mut charge_recovery = crate::mm::allocation::AllocationRecoveryState::new();
        loop {
            let creator = crate::cgroup::memory::object_for_task(&ProcessManager::current_pcb());
            let data_account = self.memory_account();
            let mut guard = self.write();
            if guard.mappings.first_reservation_conflict(region).is_some() {
                drop(guard);
                self.wait_for_no_reservation_conflict(region);
                continue;
            }
            if behavior == MadvFlags::MADV_DONTNEED || behavior == MadvFlags::MADV_DONTNEED_LOCKED {
                let prepared = guard.prepare_madvise_dontneed(start_page, page_count, behavior);
                #[cfg(target_arch = "x86_64")]
                let uprobe_ranges = prepared.affected_ranges();
                #[cfg(target_arch = "x86_64")]
                super::uprobe::PreparedUprobeChange::validate(self, &uprobe_ranges)?;
                #[cfg(target_arch = "x86_64")]
                let uprobe_publication = prepared.defer_uprobe_execute(self);
                let result = guard.commit_madvise_dontneed(prepared);
                #[cfg(target_arch = "x86_64")]
                let uprobe_change = super::uprobe::PreparedUprobeChange::prepare_after_pte_commit(
                    self,
                    &mut guard,
                    &uprobe_ranges,
                );
                #[cfg(target_arch = "x86_64")]
                let uprobe_change =
                    uprobe_change.finish_locked(self, &mut guard, &creator, &data_account);
                #[cfg(target_arch = "x86_64")]
                uprobe_publication.publish(&mut guard, self);
                drop(guard);
                #[cfg(target_arch = "x86_64")]
                if let Some(uprobe_change) = uprobe_change {
                    uprobe_change.finish(self);
                }
                match result {
                    Ok(()) => return Ok(()),
                    Err(failure) => {
                        failure.err.recover(&mut charge_recovery)?;
                        continue;
                    }
                }
            }
            match guard.madvise_collect(start_page, page_count, behavior, &creator) {
                Ok(()) => {
                    drop(guard);
                    return Ok(());
                }
                Err(err) => {
                    drop(guard);
                    InnerAddressSpace::notify_close_notifications(err.notifications);
                    err.err.recover(&mut charge_recovery)?;
                    continue;
                }
            }
        }
    }

    fn madvise_willneed(self: &Arc<Self>, region: VirtRegion) -> Result<(), SystemError> {
        let mut cursor = region.start();
        let mut has_unmapped = false;
        while cursor < region.end() {
            let (end, advice) = {
                let mm = self.read();
                let remaining = VirtRegion::new(cursor, region.end().data() - cursor.data());
                if mm.mappings.first_reservation_conflict(remaining).is_some() {
                    drop(mm);
                    self.wait_for_no_reservation_conflict(remaining);
                    continue;
                }
                let vma = mm
                    .mappings
                    .find_nearest(cursor)
                    .ok_or(SystemError::ENOMEM)?;
                let vma = vma.lock();
                let Some(intersection) = vma.region().intersect(&remaining) else {
                    return Err(SystemError::ENOMEM);
                };
                has_unmapped |= intersection.start() > cursor;
                let advice =
                    vma.vm_file()
                        .zip(vma.backing_page_offset())
                        .and_then(|(file, pgoff)| {
                            let delta = intersection.start().data() - vma.region().start().data();
                            let offset =
                                pgoff.checked_mul(MMArch::PAGE_SIZE)?.checked_add(delta)?;
                            Some((
                                file,
                                i64::try_from(offset).ok()?,
                                i64::try_from(intersection.size()).ok()?,
                            ))
                        });
                (intersection.end(), advice)
            };
            // The file stays alive even if the advised VMA is removed while
            // the filesystem takes locks or waits for the backend.
            if let Some((file, offset, len)) = advice {
                let _ = crate::mm::syscall::fadvise_file(
                    &file,
                    offset,
                    len,
                    crate::mm::syscall::PosixFadviseFlag::WillNeed as i32,
                );
            }
            cursor = end;
        }
        if has_unmapped {
            Err(SystemError::ENOMEM)
        } else {
            Ok(())
        }
    }

    /// Collect the contiguous mapped prefix without allocating a VMA list.
    /// Publish any progress before reporting a gap on the next lookup.
    pub fn mincore_wait(
        self: &Arc<Self>,
        start_page: VirtPageFrame,
        result: &mut [u8],
        single_vma: bool,
    ) -> Result<usize, SystemError> {
        let start = start_page.virt_address();
        let region = VirtRegion::new(start, result.len() << MMArch::PAGE_SHIFT);
        loop {
            let guard = self.read();
            if guard.mappings.first_reservation_conflict(region).is_some() {
                drop(guard);
                self.wait_for_no_reservation_conflict(region);
                continue;
            }
            let index = &guard.mappings.vmas_by_start;
            let (&first, _) = index
                .range(..=start)
                .next_back()
                .ok_or(SystemError::ENOMEM)?;
            let mut cursor = start;
            let mut count = 0;
            for (_, vma) in index.range(first..region.end()) {
                let mapping = *vma.lock().region();
                if !mapping.contains(cursor) {
                    break;
                }
                let end = mapping.end().min(region.end());
                let limit = (end - start) >> MMArch::PAGE_SHIFT;
                vma.do_mincore(
                    self,
                    &guard.user_mapper.utable,
                    cursor,
                    &mut result[count..limit],
                );
                count = limit;
                if single_vma || end == region.end() {
                    break;
                }
                cursor = end;
            }
            if count == 0 {
                return Err(SystemError::ENOMEM);
            }
            return Ok(count);
        }
    }

    pub fn mremap_wait(
        self: &Arc<Self>,
        old_vaddr: VirtAddr,
        old_len: usize,
        new_len: usize,
        mremap_flags: MremapFlags,
        new_vaddr: VirtAddr,
    ) -> Result<VirtAddr, SystemError> {
        let mut charge_recovery = crate::mm::allocation::AllocationRecoveryState::new();
        loop {
            let creator = crate::cgroup::memory::object_for_task(&ProcessManager::current_pcb());
            let data_account = self.memory_account();
            let mut guard = self.write();
            let mut wait_region = None;
            // A reservation cannot overlap a published source VMA. If the
            // source is still being installed, wait only on its first page;
            // the locked mremap transaction will validate the eventual span.
            if guard.mappings.contains(old_vaddr).is_none() {
                let source_probe = VirtRegion::new(old_vaddr, MMArch::PAGE_SIZE);
                if guard
                    .mappings
                    .first_reservation_conflict(source_probe)
                    .is_some()
                {
                    wait_region = Some(source_probe);
                }
            }
            // Plain shrink mutates only the discarded tail. Equal-size no-op
            // has no reservation dependency at all.
            if wait_region.is_none() && old_len > new_len {
                let tail_region = VirtRegion::new(old_vaddr + new_len, old_len - new_len);
                if guard
                    .mappings
                    .first_reservation_conflict(tail_region)
                    .is_some()
                {
                    wait_region = Some(tail_region);
                }
            } else if wait_region.is_none()
                && new_len > old_len
                && !mremap_flags.contains(MremapFlags::MREMAP_FIXED)
            {
                if let Some(grow_start) = old_vaddr.data().checked_add(old_len) {
                    let grow_region = VirtRegion::new(VirtAddr::new(grow_start), new_len - old_len);
                    if guard
                        .mappings
                        .first_reservation_conflict(grow_region)
                        .is_some()
                    {
                        wait_region = Some(grow_region);
                    }
                }
            }
            if wait_region.is_none() && mremap_flags.contains(MremapFlags::MREMAP_FIXED) {
                let new_region = VirtRegion::new(new_vaddr, new_len);
                if guard
                    .mappings
                    .first_reservation_conflict(new_region)
                    .is_some()
                {
                    wait_region = Some(new_region);
                }
            }
            if wait_region.is_none()
                && mremap_flags.contains(MremapFlags::MREMAP_DONTUNMAP)
                && !mremap_flags.contains(MremapFlags::MREMAP_FIXED)
                && new_vaddr != VirtAddr::new(0)
                && new_vaddr
                    .data()
                    .checked_add(new_len)
                    .is_some_and(|end| end <= MMArch::USER_END_VADDR.data())
            {
                let new_region = VirtRegion::new(new_vaddr, new_len);
                if guard
                    .mappings
                    .first_reservation_conflict(new_region)
                    .is_some()
                {
                    wait_region = Some(new_region);
                }
            }

            if let Some(region) = wait_region {
                drop(guard);
                self.wait_for_no_reservation_conflict(region);
                continue;
            }

            #[cfg(target_arch = "x86_64")]
            let mut uprobe_changes = Vec::new();

            match guard.mremap(
                super::mremap::MremapRequest {
                    old_vaddr,
                    old_len,
                    new_len,
                    flags: mremap_flags,
                    new_vaddr,
                },
                &creator,
                |inner, ranges| {
                    #[cfg(target_arch = "x86_64")]
                    uprobe_changes.push(super::uprobe::PreparedUprobeChange::prepare(
                        self, inner, ranges,
                    )?);
                    #[cfg(not(target_arch = "x86_64"))]
                    let _ = (inner, ranges);
                    Ok(())
                },
            ) {
                Ok(outcome) => {
                    let post_commit_population = outcome.post_commit_population;
                    #[cfg(target_arch = "x86_64")]
                    let exec_fallbacks = self.finalize_mremap_exec_publication_locked(
                        &mut guard,
                        outcome.exec_publication,
                        &creator,
                        &data_account,
                    );
                    drop(guard);
                    #[cfg(target_arch = "x86_64")]
                    {
                        for change in uprobe_changes {
                            change.finish(self);
                        }
                        exec_fallbacks.finish(self);
                    }
                    InnerAddressSpace::notify_close_notifications(outcome.notifications);
                    if let Some((region, expected_vma)) = post_commit_population {
                        let _ = self.populate_range_post_commit(
                            region.start(),
                            region.size(),
                            false,
                            true,
                            Some(expected_vma),
                        );
                    }
                    return Ok(outcome.addr);
                }
                Err(failure)
                    if matches!(
                        &failure.err,
                        MemoryAllocationError::System(SystemError::EAGAIN_OR_EWOULDBLOCK)
                    ) =>
                {
                    #[cfg(target_arch = "x86_64")]
                    let exec_fallbacks = self.finalize_mremap_exec_publication_locked(
                        &mut guard,
                        failure.exec_publication,
                        &creator,
                        &data_account,
                    );
                    let retry_region = if mremap_flags.contains(MremapFlags::MREMAP_FIXED)
                        || (mremap_flags.contains(MremapFlags::MREMAP_DONTUNMAP)
                            && new_vaddr != VirtAddr::new(0))
                    {
                        VirtRegion::new(new_vaddr, new_len)
                    } else if new_len > old_len {
                        if let Some(grow_start) = old_vaddr.data().checked_add(old_len) {
                            VirtRegion::new(VirtAddr::new(grow_start), new_len - old_len)
                        } else {
                            VirtRegion::new(old_vaddr, old_len.max(MMArch::PAGE_SIZE))
                        }
                    } else {
                        VirtRegion::new(old_vaddr, old_len.max(MMArch::PAGE_SIZE))
                    };
                    if guard
                        .mappings
                        .first_reservation_conflict(retry_region)
                        .is_some()
                    {
                        drop(guard);
                        #[cfg(target_arch = "x86_64")]
                        for change in uprobe_changes {
                            change.finish(self);
                        }
                        #[cfg(target_arch = "x86_64")]
                        exec_fallbacks.finish(self);
                        InnerAddressSpace::notify_close_notifications(failure.notifications);
                        self.wait_for_no_reservation_conflict(retry_region);
                        continue;
                    }
                    drop(guard);
                    #[cfg(target_arch = "x86_64")]
                    for change in uprobe_changes {
                        change.finish(self);
                    }
                    #[cfg(target_arch = "x86_64")]
                    exec_fallbacks.finish(self);
                    InnerAddressSpace::notify_close_notifications(failure.notifications);
                    return Err(SystemError::EAGAIN_OR_EWOULDBLOCK);
                }
                Err(failure) => {
                    #[cfg(target_arch = "x86_64")]
                    let exec_fallbacks = self.finalize_mremap_exec_publication_locked(
                        &mut guard,
                        failure.exec_publication,
                        &creator,
                        &data_account,
                    );
                    drop(guard);
                    #[cfg(target_arch = "x86_64")]
                    for change in uprobe_changes {
                        change.finish(self);
                    }
                    #[cfg(target_arch = "x86_64")]
                    exec_fallbacks.finish(self);
                    InnerAddressSpace::notify_close_notifications(failure.notifications);
                    failure.err.recover(&mut charge_recovery)?;
                    continue;
                }
            }
        }
    }

    pub fn set_brk_wait(self: &Arc<Self>, new_addr: VirtAddr) -> Result<usize, SystemError> {
        let mut charge_recovery = crate::mm::allocation::AllocationRecoveryState::new();
        loop {
            let creator = crate::cgroup::memory::object_for_task(&ProcessManager::current_pcb());
            let data_account = self.memory_account();
            let mut guard = self.write();

            if new_addr < guard.brk_start || new_addr >= MMArch::USER_END_VADDR {
                return Ok(guard.brk.data());
            }
            if new_addr == guard.brk {
                return Ok(guard.brk.data());
            }

            let change = match guard.brk_change(new_addr) {
                Ok(change) => change,
                Err(_) => return Ok(guard.brk.data()),
            };
            if let Some(region) = change.region {
                if guard.mappings.first_reservation_conflict(region).is_some() {
                    drop(guard);
                    self.wait_for_no_reservation_conflict(region);
                    continue;
                }
            }
            // Preserve brk ordering against in-flight file mmap commits, as
            // Linux does with the mmap write lock. DATA admission also counts
            // reservations for operations which do not wait.
            let data_limit = ProcessManager::current_pcb()
                .get_rlimit(RLimitID::Data)
                .rlim_cur as usize;
            if change.new_end > change.old_end
                && data_limit != usize::MAX
                && guard.mappings.first_reservation_region().is_some()
            {
                drop(guard);
                self.wait_for_no_reservations();
                continue;
            }

            unsafe {
                match guard.set_brk(new_addr, data_limit, Some(&creator), &data_account) {
                    Ok(outcome) => {
                        let current_brk = guard.brk.data();
                        let post_commit_population = outcome.post_commit_population;
                        drop(guard);
                        InnerAddressSpace::notify_close_notifications(outcome.notifications);
                        if let Some((region, expected_vma)) = post_commit_population {
                            let _ = self.populate_range_post_commit(
                                region.start(),
                                region.size(),
                                false,
                                true,
                                Some(expected_vma),
                            );
                        }
                        return Ok(current_brk);
                    }
                    // Linux brk(2) reports the current break, rather than an
                    // errno, when its requested growth cannot be committed.
                    Err(failure) => {
                        let old_brk = guard.brk.data();
                        drop(guard);
                        InnerAddressSpace::notify_close_notifications(failure.notifications);
                        if matches!(&failure.err, MemoryAllocationError::System(_)) {
                            return Ok(old_brk);
                        }
                        match failure.err.recover(&mut charge_recovery) {
                            Ok(()) => continue,
                            Err(SystemError::ENOMEM) => return Ok(old_brk),
                            Err(error) => return Err(error),
                        }
                    }
                }
            }
        }
    }

    pub fn sbrk_wait(self: &Arc<Self>, incr: isize) -> Result<VirtAddr, SystemError> {
        let mut charge_recovery = crate::mm::allocation::AllocationRecoveryState::new();
        loop {
            let creator = crate::cgroup::memory::object_for_task(&ProcessManager::current_pcb());
            let data_account = self.memory_account();
            let mut guard = self.write();
            if incr == 0 {
                return Ok(guard.brk);
            }

            let requested = VirtAddr::new(
                guard
                    .brk
                    .data()
                    .checked_add_signed(incr)
                    .ok_or(SystemError::ENOMEM)?,
            );
            let change = guard.brk_change(requested)?;
            if let Some(region) = change.region {
                if guard.mappings.first_reservation_conflict(region).is_some() {
                    drop(guard);
                    self.wait_for_no_reservation_conflict(region);
                    continue;
                }
            }
            let data_limit = ProcessManager::current_pcb()
                .get_rlimit(RLimitID::Data)
                .rlim_cur as usize;
            if change.new_end > change.old_end
                && data_limit != usize::MAX
                && guard.mappings.first_reservation_region().is_some()
            {
                drop(guard);
                self.wait_for_no_reservations();
                continue;
            }
            let outcome = match unsafe {
                guard.set_brk(requested, data_limit, Some(&creator), &data_account)
            } {
                Ok(outcome) => outcome,
                Err(failure) => {
                    drop(guard);
                    InnerAddressSpace::notify_close_notifications(failure.notifications);
                    failure.err.recover(&mut charge_recovery)?;
                    continue;
                }
            };
            let post_commit_population = outcome.post_commit_population;
            let old_brk = outcome.old_brk;
            drop(guard);
            InnerAddressSpace::notify_close_notifications(outcome.notifications);
            if let Some((region, expected_vma)) = post_commit_population {
                let _ = self.populate_range_post_commit(
                    region.start(),
                    region.size(),
                    false,
                    true,
                    Some(expected_vma),
                );
            }
            return Ok(old_brk);
        }
    }

    pub fn try_clone_wait(self: &Arc<Self>) -> Result<Arc<AddressSpace>, SystemError> {
        self.try_clone_wait_for_task(&ProcessManager::current_pcb())
    }

    pub(crate) fn try_clone_wait_for_task(
        self: &Arc<Self>,
        owner: &Arc<ProcessControlBlock>,
    ) -> Result<Arc<AddressSpace>, SystemError> {
        let mut recovery = crate::mm::allocation::AllocationRecoveryState::new();
        loop {
            match self.try_clone_for_task(owner) {
                Ok(child) => return Ok(child),
                Err(error) => error.recover(&mut recovery)?,
            }
        }
    }

    /// One allocation attempt for callers retaining an outer transaction
    /// (e.g. KVM ioctl). Never reclaim, invoke OOM or wait for memcg progress
    /// here; the failed child and mapping guard retire before returning scope.
    pub(crate) fn try_clone_for_task(
        self: &Arc<Self>,
        owner: &Arc<ProcessControlBlock>,
    ) -> Result<Arc<AddressSpace>, MemoryAllocationError> {
        loop {
            let creator = crate::cgroup::memory::object_for_task(&ProcessManager::current_pcb());
            // Like Linux dup_mm/mm_init, birth precedes taking the parent's
            // mapping lock. This owner also pins rollback until after unlock.
            let child = Self::new_for_task_with_creator(
                owner,
                false,
                self.user_ns(),
                self.dumpable(),
                &creator,
            )?;
            // Linux dup_mm copies completed registrations. Exec starts with
            // an empty mm and CLONE_VM keeps using the parent's atomic.
            #[cfg(target_arch = "x86_64")]
            child
                .membarrier_state
                .store(self.membarrier_state(), Ordering::Relaxed);
            let child_data_account = child.memory_account();
            let mut guard = self.write();
            if let Some(region) = guard.mappings.first_reservation_region() {
                drop(guard);
                drop(child);
                self.wait_for_no_reservation_conflict(region);
                continue;
            }
            let result = guard.clone_into(&child, &creator, &child_data_account);
            drop(guard);
            match result {
                Ok(()) => {
                    // A fresh child mm must fence before executing inherited code
                    // even on a hart that has never run the parent.
                    #[cfg(target_arch = "riscv64")]
                    child.sync_remote_user_icache();
                    #[cfg(target_arch = "x86_64")]
                    super::uprobe::fork_inherit_uprobes(&child);
                    return Ok(child);
                }
                Err(error) => {
                    drop(child);
                    return Err(error);
                }
            }
        }
    }
}

impl Drop for AddressSpace {
    fn drop(&mut self) {
        #[cfg(target_arch = "x86_64")]
        super::uprobe::uprobe_forget_address_space(self);

        // Assert that no CPUs still reference this mm when it is dropped in debug builds.
        // In release builds, degrade gracefully to avoid false positives (a leak is better than a panic).
        #[cfg(debug_assertions)]
        {
            let g = self.active_cpus.lock();
            debug_assert!(
                g.is_empty(),
                "AddressSpace dropped with non-empty active_cpus; id={}",
                self.id
            );
        }
    }
}

impl core::ops::Deref for AddressSpace {
    type Target = AddressSpaceData;

    fn deref(&self) -> &Self::Target {
        &self.data
    }
}

impl core::ops::DerefMut for AddressSpace {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.data
    }
}

impl core::ops::Deref for AddressSpaceData {
    type Target = ResourceRwSem<InnerAddressSpace>;

    fn deref(&self) -> &Self::Target {
        &self.inner
    }
}

impl core::ops::DerefMut for AddressSpaceData {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.inner
    }
}

struct MmapReservationGuard {
    mm: Arc<AddressSpace>,
    id: MmapReservationId,
    active: bool,
}

impl MmapReservationGuard {
    fn new(mm: Arc<AddressSpace>, id: MmapReservationId) -> Self {
        Self {
            mm,
            id,
            active: true,
        }
    }

    fn disarm(&mut self) {
        self.active = false;
    }
}

impl Drop for MmapReservationGuard {
    fn drop(&mut self) {
        if !self.active {
            return;
        }
        let mut guard = self.mm.write();
        if guard.mappings.cancel_reservation(self.id).is_some() {
            drop(guard);
            self.mm.wake_reservation_waiters();
        }
    }
}

/// Reference guard for address-space users: acquiring it increments the user count by 1,
/// and dropping it releases that count. When the release makes the count zero (all tasks
/// have exited or switched away and this guard is the last holder), the guard completes
/// the mapping teardown. While held, neither the target process's exit nor its exec
/// switching address spaces can make the mappings disappear midway.
pub struct MmUserRef {
    vm: Arc<AddressSpace>,
}

impl MmUserRef {
    /// Lend out the referenced address space.
    #[inline]
    pub fn vm(&self) -> &Arc<AddressSpace> {
        &self.vm
    }

    /// Determine whether two references point to the same address space.
    #[inline]
    pub fn is_same(&self, other: &MmUserRef) -> bool {
        Arc::ptr_eq(&self.vm, &other.vm)
    }
}

impl Drop for MmUserRef {
    fn drop(&mut self) {
        self.vm.mmput();
    }
}
