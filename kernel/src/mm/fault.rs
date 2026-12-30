use core::{
    alloc::Layout,
    cmp::{max, min},
    intrinsics::unlikely,
    panic,
    sync::atomic::{AtomicU64, Ordering},
};

use alloc::sync::Arc;
use system_error::SystemError;

use crate::{
    arch::{mm::PageMapper, MMArch},
    cgroup::memory::{ChargeFailure, MemoryAccount, MemoryKind, MemoryStat},
    filesystem::page_cache::{PageCacheFaultInvalidateRead, PageCachePagePin},
    libs::align::align_down,
    mm::{
        page::{page_manager_lock, EntryFlags},
        percpu::PerCpu,
        ucontext::{AddressSpace, InnerAddressSpace, LockedVMA},
        PhysAddr, VirtAddr, VmFaultReason, VmFlags,
    },
    process::ProcessManager,
};

use crate::mm::MemoryManagementArch;

use super::page::{Page, PageFlags, PageType};

#[repr(align(64))]
struct FaultEventShard {
    faults: AtomicU64,
    major_faults: AtomicU64,
}

impl FaultEventShard {
    const fn new() -> Self {
        Self {
            faults: AtomicU64::new(0),
            major_faults: AtomicU64::new(0),
        }
    }
}

static FAULT_EVENTS: [FaultEventShard; PerCpu::MAX_CPU_NUM as usize] =
    [const { FaultEventShard::new() }; PerCpu::MAX_CPU_NUM as usize];

#[inline]
fn fault_event_shard_for(pcb: &crate::process::ProcessControlBlock) -> &'static FaultEventShard {
    let index = pcb
        .sched_info()
        .statistics_cpu_hint()
        .map(|cpu| cpu.data() as usize)
        .filter(|index| *index < FAULT_EVENTS.len())
        .unwrap_or(0);
    &FAULT_EVENTS[index]
}

/// Record a major-fault event at the point where backing I/O is required.
#[inline]
pub(crate) fn account_major_fault_event(account: &MemoryAccount) {
    let pcb = ProcessManager::current_pcb();
    fault_event_shard_for(&pcb)
        .major_faults
        .fetch_add(1, Ordering::Relaxed);
    account.adjust_stat(MemoryStat::PgMajFault, 1, true);
}

/// Apply Linux mm_account_fault() semantics to one final MM fault outcome.
#[inline]
pub(crate) fn account_fault_result(
    account: &MemoryAccount,
    flags: FaultFlags,
    reason: VmFaultReason,
) {
    let pcb = ProcessManager::current_pcb();
    account_fault_result_for(&pcb, account, flags, reason);
}

/// Complete admission recovery only after fault resource guards are gone.
/// RETRY did not account this attempt; terminal allocation failure records
/// PGFAULT, but an interrupted incomplete fault is not an OOM/minor/major fault.
pub(crate) fn recover_fault_charge(
    failure: ChargeFailure,
    state: &mut crate::mm::allocation::AllocationRecoveryState,
    account: &MemoryAccount,
    flags: FaultFlags,
) -> Result<(), SystemError> {
    let result = crate::mm::allocation::MemoryAllocationError::Charge(failure).recover(state);
    if let Err(error) = &result {
        account_fault_recovery_failure(account, flags, error.clone());
    }
    result
}

pub(crate) fn account_fault_recovery_failure(
    account: &MemoryAccount,
    flags: FaultFlags,
    error: SystemError,
) {
    if !matches!(error, SystemError::EINTR | SystemError::ERESTARTSYS) {
        account_fault_result(account, flags, VmFaultReason::VM_FAULT_OOM);
    }
}

#[inline]
fn account_fault_result_for(
    pcb: &crate::process::ProcessControlBlock,
    account: &MemoryAccount,
    flags: FaultFlags,
    reason: VmFaultReason,
) {
    if reason.contains(VmFaultReason::VM_FAULT_RETRY) {
        return;
    }

    fault_event_shard_for(pcb)
        .faults
        .fetch_add(1, Ordering::Relaxed);
    account.adjust_stat(MemoryStat::PgFault, 1, true);
    if reason.intersects(VmFaultReason::VM_FAULT_ERROR) {
        return;
    }

    let major = reason.contains(VmFaultReason::VM_FAULT_MAJOR)
        || flags.contains(FaultFlags::FAULT_FLAG_TRIED);
    pcb.account_page_fault(major);
}

pub fn page_fault_count() -> u64 {
    FAULT_EVENTS.iter().fold(0u64, |total, shard| {
        total.wrapping_add(shard.faults.load(Ordering::Relaxed))
    })
}

pub fn page_major_fault_count() -> u64 {
    FAULT_EVENTS.iter().fold(0u64, |total, shard| {
        total.wrapping_add(shard.major_faults.load(Ordering::Relaxed))
    })
}

pub(crate) trait FaultRetryWait: core::any::Any + core::fmt::Debug + Send + Sync {
    /// Runs after the caller releases its MM/resource guards. Preserve
    /// admission provenance so the outer fault can retry with a fresh owner,
    /// rather than mistaking a local quota failure for physical/global OOM.
    fn wait(&self) -> Result<(), crate::mm::allocation::MemoryAllocationError>;

    /// This waiter completed work that the next fault can revalidate.
    fn has_completion(&self) -> bool {
        false
    }
}

/// A completion belongs to one virtual page in the current fault loop.
#[derive(Default)]
pub(crate) struct FaultRetryContext(Option<(VirtAddr, Arc<dyn FaultRetryWait>)>);

impl FaultRetryContext {
    pub(crate) fn clear(&mut self) {
        self.0 = None;
    }

    pub(crate) fn wait(
        &mut self,
        address: VirtAddr,
        wait: Arc<dyn FaultRetryWait>,
    ) -> Result<(), crate::mm::allocation::MemoryAllocationError> {
        wait.wait()?;
        if wait.has_completion() {
            self.0 = Some((
                VirtAddr::new(crate::libs::align::page_align_down(address.data())),
                wait,
            ));
        }
        Ok(())
    }
}

#[derive(Debug)]
pub struct VmFaultOutcome {
    pub reason: VmFaultReason,
    pub(crate) retry_wait: Option<Arc<dyn FaultRetryWait>>,
    /// A memcg admission failure, distinct from physical/global allocator OOM.
    /// The caller must release its mm/resource guards before handling this.
    pub(crate) charge_failure: Option<ChargeFailure>,
}

impl VmFaultOutcome {
    pub(crate) fn from_reason(reason: VmFaultReason) -> Self {
        Self {
            reason,
            retry_wait: None,
            charge_failure: None,
        }
    }
}

bitflags! {
    pub struct FaultFlags: u64{
        const FAULT_FLAG_WRITE = 1 << 0;
        const FAULT_FLAG_MKWRITE = 1 << 1;
        const FAULT_FLAG_ALLOW_RETRY = 1 << 2;
        const FAULT_FLAG_RETRY_NOWAIT = 1 << 3;
        const FAULT_FLAG_KILLABLE = 1 << 4;
        const FAULT_FLAG_TRIED = 1 << 5;
        const FAULT_FLAG_USER = 1 << 6;
        const FAULT_FLAG_REMOTE = 1 << 7;
        const FAULT_FLAG_INSTRUCTION = 1 << 8;
        const FAULT_FLAG_INTERRUPTIBLE =1 << 9;
        const FAULT_FLAG_UNSHARE = 1 << 10;
        const FAULT_FLAG_ORIG_PTE_VALID = 1 << 11;
        const FAULT_FLAG_VMA_LOCK = 1 << 12;
    }
}

/// # 缺页异常信息结构体
/// 包含了页面错误处理的相关信息，例如出错的地址、VMA等
#[derive(Debug)]
pub struct PageFaultMessage<'a> {
    /// 产生缺页的VMA结构体
    vma: Arc<LockedVMA>,
    vm_file: Option<Arc<crate::filesystem::vfs::file::File>>,
    vm_flags: VmFlags,
    /// 缺页地址
    address: VirtAddr,
    /// 异常处理标志
    flags: FaultFlags,
    /// 页表映射器
    mapper: &'a mut PageMapper,
    /// The allocating task's object account, captured before MM locks.
    pub(crate) creator_object: Arc<crate::cgroup::memory::object::ObjectAccount>,
    pub(crate) data_account: Arc<crate::cgroup::memory::MemoryAccount>,
    /// 缺页的后备对象页在后备对象中的偏移页号（文件/共享匿名）
    backing_pgoff: Option<usize>,
    /// 缺页对应PageCache中的文件页
    page: Option<Arc<Page>>,
    /// PageCache entry pin held until the fault either installs a PTE/rmap or fails.
    page_pin: Option<PageCachePagePin>,
    /// The filesystem has already published dirtiness for this fault page.
    mkwrite_dirty_published: bool,
    /// 写时拷贝需要的页面
    cow_page: Option<Arc<Page>>,
    /// 缺页所属的地址空间。
    ///
    /// do_wp_page 等在修改 PTE 后需要走 mm-aware shootdown 的路径要依赖它（`AddressSpace::flush_tlb_range`）。
    mm: Arc<AddressSpace>,
    retry_wait: Option<Arc<dyn FaultRetryWait>>,
    completed_retry: Option<Arc<dyn FaultRetryWait>>,
    charge_failure: Option<ChargeFailure>,
    /// Set only after remote forced-private-write admission, never by ABI flags.
    remote_forced_cow: bool,
}

impl<'a> PageFaultMessage<'a> {
    /// Only the remote-access admission path may enable private forced COW.
    pub(super) fn allow_remote_forced_cow(&mut self) {
        self.remote_forced_cow = true;
    }

    pub fn new(
        vma: Arc<LockedVMA>,
        address: VirtAddr,
        flags: FaultFlags,
        mapper: &'a mut PageMapper,
        mm: Arc<AddressSpace>,
        creator_object: Arc<crate::cgroup::memory::object::ObjectAccount>,
        data_account: Arc<crate::cgroup::memory::MemoryAccount>,
    ) -> Self {
        let guard = vma.lock();
        let vm_file = guard.vm_file();
        let vm_flags = *guard.vm_flags();
        let backing_pgoff = guard.backing_page_offset().map(|backing_page_offset| {
            ((address.data() - guard.region().start().data()) >> MMArch::PAGE_SHIFT)
                + backing_page_offset
        });
        Self {
            vma: vma.clone(),
            vm_file,
            vm_flags,
            address: VirtAddr::new(crate::libs::align::page_align_down(address.data())),
            flags,
            backing_pgoff,
            page: None,
            page_pin: None,
            mkwrite_dirty_published: false,
            mapper,
            creator_object,
            data_account,
            cow_page: None,
            mm,
            retry_wait: None,
            completed_retry: None,
            charge_failure: None,
            remote_forced_cow: false,
        }
    }

    pub(crate) fn with_retry_context(mut self, context: &mut FaultRetryContext) -> Self {
        if let Some((address, wait)) = &context.0 {
            if *address == self.address {
                self.completed_retry = Some(wait.clone());
            } else {
                context.0 = None;
            }
        }
        self
    }

    pub(crate) fn completed_retry<T: FaultRetryWait>(&self) -> Option<&T> {
        let completed: &dyn core::any::Any = self.completed_retry.as_deref()?;
        completed.downcast_ref::<T>()
    }

    #[inline(always)]
    #[allow(dead_code)]
    pub fn vma(&self) -> Arc<LockedVMA> {
        self.vma.clone()
    }

    pub fn vm_file(&self) -> Option<&Arc<crate::filesystem::vfs::file::File>> {
        self.vm_file.as_ref()
    }

    pub fn vm_flags(&self) -> VmFlags {
        self.vm_flags
    }

    pub(crate) fn data_account(&self) -> &Arc<crate::cgroup::memory::MemoryAccount> {
        &self.data_account
    }

    pub(crate) fn creator_object(&self) -> &Arc<crate::cgroup::memory::object::ObjectAccount> {
        &self.creator_object
    }

    #[inline(always)]
    #[allow(dead_code)]
    pub fn address(&self) -> VirtAddr {
        self.address
    }

    #[inline(always)]
    #[allow(dead_code)]
    pub fn address_aligned_down(&self) -> VirtAddr {
        VirtAddr::new(crate::libs::align::page_align_down(self.address.data()))
    }

    #[inline(always)]
    #[allow(dead_code)]
    pub fn flags(&self) -> FaultFlags {
        self.flags
    }

    #[inline(always)]
    pub fn backing_pgoff(&self) -> Option<usize> {
        self.backing_pgoff
    }

    pub(crate) fn filemap_mkwrite_page(&self) -> Option<&Arc<Page>> {
        self.page.as_ref()
    }

    pub(crate) fn complete_filemap_mkwrite(&mut self) -> VmFaultReason {
        self.mkwrite_dirty_published = true;
        VmFaultReason::empty()
    }

    #[inline(always)]
    pub fn set_page(&mut self, page: Arc<Page>) {
        self.page = Some(page);
        self.mkwrite_dirty_published = false;
    }

    /// Keep the exact cache entry live until PTE/rmap publication or rollback.
    pub(crate) fn set_page_pinned(&mut self, pin: PageCachePagePin) {
        self.set_page(pin.page());
        self.page_pin = Some(pin);
    }

    /// 缺页所属的地址空间。
    #[inline(always)]
    pub fn mm(&self) -> &Arc<AddressSpace> {
        &self.mm
    }

    pub(crate) fn set_retry_wait(&mut self, wait: Arc<dyn FaultRetryWait>) {
        self.retry_wait = Some(wait);
    }

    /// Carry the limiting account out of the locked fault without constructing
    /// an allocated waiter or converting admission failure to global OOM.
    /// Actual charge sources and lock-free recovery are connected together in
    /// the controller integration step, not by a provisional retry callback.
    pub(crate) fn fail_charge(&mut self, failure: ChargeFailure) -> VmFaultReason {
        self.charge_failure = Some(failure);
        VmFaultReason::VM_FAULT_RETRY
    }

    pub(crate) fn allocation_failure(
        &mut self,
        error: crate::mm::allocation::MemoryAllocationError,
    ) -> VmFaultReason {
        match error {
            crate::mm::allocation::MemoryAllocationError::Charge(failure) => {
                self.fail_charge(failure)
            }
            crate::mm::allocation::MemoryAllocationError::System(SystemError::ENOMEM) => {
                VmFaultReason::VM_FAULT_OOM
            }
            crate::mm::allocation::MemoryAllocationError::Physical => {
                VmFaultReason::VM_FAULT_OOM | VmFaultReason::VM_FAULT_OOM_PHYSICAL
            }
            crate::mm::allocation::MemoryAllocationError::System(_) => {
                VmFaultReason::VM_FAULT_SIGBUS
            }
        }
    }

    #[expect(
        clippy::type_complexity,
        reason = "Return the actual new page with its architecture-specific flush obligation"
    )]
    unsafe fn map_new_anonymous_page(
        &mut self,
        address: VirtAddr,
        flags: EntryFlags<MMArch>,
    ) -> Result<
        Option<(Arc<Page>, crate::mm::page::PageFlush<MMArch>)>,
        crate::mm::allocation::MemoryAllocationError,
    > {
        let charge = self.data_account.try_charge(MemoryKind::Anon, 1)?;
        #[cfg(all(feature = "mm_frame_stats", target_arch = "x86_64"))]
        let source = {
            use crate::mm::allocator::frame_stats::Source;
            if self.flags().contains(FaultFlags::FAULT_FLAG_UNSHARE) {
                Source::Other
            } else if self.flags().contains(FaultFlags::FAULT_FLAG_REMOTE) {
                Source::RemoteFault
            } else if !self.flags().contains(FaultFlags::FAULT_FLAG_USER) {
                Source::KernelFault
            } else if self.flags().contains(FaultFlags::FAULT_FLAG_WRITE) {
                Source::AnonWrite
            } else {
                Source::AnonRead
            }
        };
        self.mapper.try_map_new_charged_page(
            address,
            flags,
            Some(&self.creator_object),
            Some(charge),
            #[cfg(all(feature = "mm_frame_stats", target_arch = "x86_64"))]
            source,
        )
    }

    fn copy_anonymous_page(
        source: &Arc<Page>,
        account: &Arc<MemoryAccount>,
    ) -> Result<Arc<Page>, crate::mm::allocation::MemoryAllocationError> {
        let charge = account.try_charge(MemoryKind::Anon, 1)?;
        crate::mm::page::copy_registered_normal_page_typed(source, charge, PageFlags::PG_COW_COPY)
    }

    /// Return the currently installed raw PFN at the fault address.
    ///
    /// Managed pages deliberately return `None`; filesystem pfn_mkwrite/COW
    /// implementations must not use this interface for page-cache pages.
    pub fn external_pfn(&mut self) -> Option<PhysAddr> {
        if !self.vma.lock().vm_flags().contains(VmFlags::VM_MIXEDMAP) {
            return None;
        }
        let (paddr, _) = self.mapper.translate(self.address_aligned_down())?;
        let mut page_manager = page_manager_lock();
        page_manager.get(&paddr).is_none().then_some(paddr)
    }

    /// Install a validated external PFN in a VM_MIXEDMAP VMA.
    ///
    /// `writable` is accepted only for a writable shared VMA. Private mappings
    /// must use `cow_external_page()` instead, so device memory can never be
    /// exposed writable through MAP_PRIVATE.
    pub unsafe fn map_external_pfn(&mut self, paddr: PhysAddr, writable: bool) -> VmFaultReason {
        if !paddr.check_aligned(MMArch::PAGE_SIZE) {
            return VmFaultReason::VM_FAULT_SIGBUS;
        }
        let (vm_flags, mut pte_flags) = {
            let guard = self.vma.lock();
            (*guard.vm_flags(), guard.flags())
        };
        if !vm_flags.contains(VmFlags::VM_MIXEDMAP)
            || (writable
                && (!vm_flags.contains(VmFlags::VM_SHARED)
                    || !vm_flags.contains(VmFlags::VM_WRITE)))
        {
            return VmFaultReason::VM_FAULT_SIGSEGV;
        }
        pte_flags = pte_flags.set_write(writable);
        let address = self.address_aligned_down();
        let mm = self.mm.clone();
        let _pt_edit = mm.page_table_edit();
        if self.mapper.get_entry(address, 0).is_some() {
            return VmFaultReason::VM_FAULT_NOPAGE;
        }
        let flush =
            match self
                .mapper
                .try_map_phys(address, paddr, pte_flags, Some(&self.creator_object))
            {
                Ok(Some(flush)) => flush,
                Ok(None) => return VmFaultReason::VM_FAULT_OOM,
                Err(failure) => return self.fail_charge(failure),
            };
        flush.flush();
        self.vma.lock().set_mapped(true);
        VmFaultReason::VM_FAULT_COMPLETED
    }

    /// Upgrade an already installed external PFN after the filesystem has
    /// successfully completed its pfn_mkwrite/layout transaction.
    pub unsafe fn upgrade_external_pfn(&mut self, expected: PhysAddr) -> VmFaultReason {
        let vm_flags = *self.vma.lock().vm_flags();
        if !vm_flags.contains(VmFlags::VM_MIXEDMAP | VmFlags::VM_SHARED | VmFlags::VM_WRITE) {
            return VmFaultReason::VM_FAULT_SIGSEGV;
        }
        let address = self.address_aligned_down();
        let mm = self.mm.clone();
        let _pt_edit = mm.page_table_edit();
        let Some(mut entry) = self.mapper.get_entry(address, 0) else {
            return VmFaultReason::VM_FAULT_NOPAGE;
        };
        if entry.address() != Ok(expected) || entry.write() {
            return VmFaultReason::VM_FAULT_NOPAGE;
        }
        let mut page_manager = page_manager_lock();
        if page_manager.get(&expected).is_some() {
            return VmFaultReason::VM_FAULT_NOPAGE;
        }
        drop(page_manager);
        let table = self.mapper.get_table(address, 0).unwrap();
        let index = table.index_of(address).unwrap();
        entry.set_flags(entry.flags().set_write(true).set_dirty(true));
        table.set_entry(index, entry);
        mm.flush_tlb_range(
            address,
            VirtAddr::new(address.data() + MMArch::PAGE_SIZE),
            MMArch::PAGE_SHIFT as u8,
            false,
        );
        VmFaultReason::VM_FAULT_COMPLETED
    }

    /// Replace an optional external PFN with a private anonymous COW page.
    /// The source bytes must come from a filesystem-validated cache-window
    /// virtual address and cover exactly one base page.
    pub unsafe fn cow_external_page(
        &mut self,
        expected: Option<PhysAddr>,
        source: &[u8],
    ) -> VmFaultReason {
        if source.len() != MMArch::PAGE_SIZE {
            return VmFaultReason::VM_FAULT_SIGBUS;
        }
        let (vm_flags, pte_flags, mlocked) = {
            let guard = self.vma.lock();
            (
                *guard.vm_flags(),
                guard
                    .flags()
                    .set_write(guard.vm_flags().contains(VmFlags::VM_WRITE))
                    .set_dirty(true),
                guard.vm_flags().contains(VmFlags::VM_LOCKED),
            )
        };
        if !vm_flags.contains(VmFlags::VM_MIXEDMAP)
            || vm_flags.contains(VmFlags::VM_SHARED)
            || !(vm_flags.contains(VmFlags::VM_WRITE)
                || (self.remote_forced_cow && vm_flags.contains(VmFlags::VM_MAYWRITE)))
        {
            return VmFaultReason::VM_FAULT_SIGSEGV;
        }

        let charge = match self.data_account.try_charge(MemoryKind::Anon, 1) {
            Ok(charge) => charge,
            Err(failure) => return self.fail_charge(failure),
        };
        let page = match crate::mm::page::allocate_registered_data_page_initialized_typed(
            PageType::Normal,
            PageFlags::empty(),
            Some(charge),
            #[cfg(all(feature = "mm_frame_stats", target_arch = "x86_64"))]
            crate::mm::allocator::frame_stats::Source::Cow,
            |paddr| {
                let destination = MMArch::phys_2_virt(paddr).ok_or(SystemError::EFAULT)?;
                (destination.data() as *mut u8)
                    .copy_from_nonoverlapping(source.as_ptr(), source.len());
                Ok(())
            },
        ) {
            Ok(page) => page,
            Err(error) => return self.allocation_failure(error),
        };

        let address = self.address_aligned_down();
        let mm = self.mm.clone();
        let _pt_edit = mm.page_table_edit();
        let current = self.mapper.translate(address).map(|(paddr, _)| paddr);
        if current != expected {
            let mut page_manager = page_manager_lock();
            page_manager.remove_page(&page.phys_address());
            return VmFaultReason::VM_FAULT_NOPAGE;
        }
        if let Some(old) = current {
            let mut page_manager = page_manager_lock();
            if page_manager.get(&old).is_some() {
                page_manager.remove_page(&page.phys_address());
                return VmFaultReason::VM_FAULT_NOPAGE;
            }
        }

        PageFaultHandler::attach_fault_mapped_page(&page, &self.vma, address, mlocked);
        if current.is_some() {
            let table = self.mapper.get_table(address, 0).unwrap();
            let index = table.index_of(address).unwrap();
            table.set_entry(
                index,
                super::page::PageEntry::new(page.phys_address(), pte_flags),
            );
            mm.flush_tlb_range(
                address,
                VirtAddr::new(address.data() + MMArch::PAGE_SIZE),
                MMArch::PAGE_SHIFT as u8,
                false,
            );
            // The replaced external PFN was not RSS-accounted; the new
            // anonymous COW page is managed guest memory and must be.
            mm.account_present_page_add();
        } else {
            match self.mapper.try_map_phys(
                address,
                page.phys_address(),
                pte_flags,
                Some(&self.creator_object),
            ) {
                Ok(Some(flush)) => {
                    flush.flush();
                    mm.account_present_page_add();
                }
                result => {
                    PageFaultHandler::detach_fault_mapped_page(&page, &self.vma);
                    let retired = { page_manager_lock().remove_page_if_same(&page) };
                    drop(retired);
                    return match result {
                        Err(failure) => self.fail_charge(failure),
                        _ => VmFaultReason::VM_FAULT_OOM,
                    };
                }
            }
        }
        self.vma.lock().set_mapped(true);
        VmFaultReason::VM_FAULT_COMPLETED | VmFaultReason::VM_FAULT_DONE_COW
    }
}

const FAULT_AROUND_PAGES: usize = 16;

// PVM pays a hypercall per invalidation. Stage only fresh entries in one
// existing leaf under the page-table edit lock. Keep each cache page pinned
// from rmap attachment through publication, including across cache misses.
#[cfg(all(target_arch = "x86_64", feature = "pvm"))]
struct FaultWindow {
    table: super::page::PageTable<MMArch>,
    first: usize,
    pending: [Option<(PhysAddr, PageCachePagePin)>; FAULT_AROUND_PAGES],
    count: usize,
}

#[cfg(all(target_arch = "x86_64", feature = "pvm"))]
impl FaultWindow {
    // All slots are known empty and stable under the caller's edit lock.
    // Nothing after attaching an rmap can fail or require a new page table.
    unsafe fn publish(&self, mm: &Arc<AddressSpace>, addr: VirtAddr, flags: EntryFlags<MMArch>) {
        use crate::{arch::CurrentIrqArch, exception::InterruptArch};

        // Stay on this CPU between checking the installed roots and flushing.
        // Cache lookups, rmap locks and pin drops stay outside this section.
        let irq = CurrentIrqArch::save_and_disable_irq();
        let pair = self.count > 1
            && crate::mm::tlb::tlb_state_local_mut().loaded_is(mm)
            && mm.has_installed_root_pair();
        for (offset, slot) in self.pending.iter().enumerate() {
            let Some((phys, _)) = slot else { continue };
            self.table.install_leaf(self.first + offset, *phys, flags);
            if !pair {
                MMArch::invalidate_page(addr + (offset << MMArch::PAGE_SHIFT));
            }
        }
        if pair {
            MMArch::invalidate_current_pair();
        }
        drop(irq);
        mm.account_present_pages_add(self.count);
    }
}

/// 缺页中断处理结构体
pub struct PageFaultHandler;

enum FilemapSize {
    FetchFromInode,
    Stable(usize),
}

impl PageFaultHandler {
    #[inline(always)]
    fn account_new_present_mapping(mm: &Arc<AddressSpace>) {
        mm.account_present_page_add();
    }

    fn mkwrite_finished(ret: VmFaultReason) -> bool {
        ret.intersects(
            VmFaultReason::VM_FAULT_ERROR
                | VmFaultReason::VM_FAULT_NOPAGE
                | VmFaultReason::VM_FAULT_RETRY
                | VmFaultReason::VM_FAULT_COMPLETED,
        )
    }

    fn mark_shared_fault_dirty(page: &Arc<Page>) -> Result<(), SystemError> {
        let page_type = page.read().page_type().clone();
        let PageType::File(info) = page_type else {
            return Ok(());
        };
        let Some(cache) = info.page_cache.upgrade() else {
            return Ok(());
        };
        let mut reservation = cache.prepare_page_dirty()?;
        let mut page_locked = page.write();
        page_locked.add_flags(PageFlags::PG_DIRTY);
        if let Err(error) =
            cache.mark_page_dirty_prepared_page_locked(info.index, &mut reservation, &page_locked)
        {
            page_locked.remove_flags(PageFlags::PG_DIRTY);
            return Err(error);
        }
        Ok(())
    }

    fn attach_fault_mapped_page(
        page: &Arc<Page>,
        vma: &Arc<LockedVMA>,
        address: VirtAddr,
        mlocked: bool,
    ) {
        let mut page_guard = page.write();
        page_guard.insert_vma(vma.clone(), address, mlocked);
    }

    fn detach_fault_mapped_page(page: &Arc<Page>, vma: &Arc<LockedVMA>) {
        let mut page_guard = page.write();
        page_guard.remove_vma(vma.as_ref());
        drop(page_guard);
        InnerAddressSpace::remove_page_unevictable_if_unneeded(page);
        // All callers have either replaced the PTE and completed shootdown,
        // or failed to publish a mapping. A last private COW mapping must also
        // release PageManager ownership; no future VMA unmap can find this page.
        super::page::retire_unmapped_page(page);
    }

    fn file_page_cache(
        pfm: &PageFaultMessage<'_>,
    ) -> Option<Arc<crate::filesystem::page_cache::PageCache>> {
        let vma = pfm.vma();
        let vma_guard = vma.lock();
        let file = vma_guard.vm_file()?;
        file.inode().page_cache()
    }

    /// 处理缺页异常
    /// ## 参数
    ///
    /// - `pfm`: 缺页异常信息
    /// - `mapper`: 页表映射器
    ///
    /// ## 返回值
    /// - VmFaultReason: 页面错误处理信息标志
    #[inline(never)]
    pub unsafe fn handle_mm_fault(mut pfm: PageFaultMessage) -> VmFaultOutcome {
        let flags = pfm.flags();
        let vma = pfm.vma();
        let current_pcb = ProcessManager::current_pcb();
        current_pcb.sched_info().restore_runnable_if_blocked();

        let reason = if (flags.contains(FaultFlags::FAULT_FLAG_WRITE) && {
            let guard = vma.lock();
            let vm_flags = *guard.vm_flags();
            !(vm_flags.contains(VmFlags::VM_WRITE)
                || (!vm_flags.contains(VmFlags::VM_SHARED)
                    && vm_flags.contains(VmFlags::VM_MAYWRITE)))
        }) || !MMArch::vma_access_permitted(
            vma.clone(),
            flags.contains(FaultFlags::FAULT_FLAG_WRITE),
            flags.contains(FaultFlags::FAULT_FLAG_INSTRUCTION),
            flags.contains(FaultFlags::FAULT_FLAG_REMOTE),
        ) {
            VmFaultReason::VM_FAULT_SIGSEGV
        } else {
            let guard = vma.lock();
            let vm_flags = *guard.vm_flags();
            let unstable_private = pfm.mm().is_oom_unstable()
                && crate::mm::ucontext::oom_reap::is_reapable_vma(
                    guard.vm_file().is_none(),
                    vm_flags,
                )
                && (!vm_flags.contains(VmFlags::VM_MIXEDMAP)
                    || flags
                        .intersects(FaultFlags::FAULT_FLAG_WRITE | FaultFlags::FAULT_FLAG_UNSHARE));
            drop(guard);
            if unstable_private {
                // Every consumer retains the target MM write guard for this
                // whole transaction; a reaper cannot change it mid-install.
                VmFaultReason::VM_FAULT_SIGBUS
            } else if unlikely(vm_flags.contains(VmFlags::VM_HUGETLB)) {
                // TODO: 添加 handle_hugetlb_fault 处理大页缺页异常。
                VmFaultReason::VM_FAULT_COMPLETED
            } else {
                Self::handle_normal_fault(&mut pfm)
            }
        };

        // A failed private COW must not retain an unpublished registered frame
        // (and its receipt) while the outer recovery waits for headroom.
        if !reason.contains(VmFaultReason::VM_FAULT_COMPLETED) {
            if let Some(page) = pfm.cow_page.take() {
                let unmapped = page.read().map_count() == 0;
                if unmapped {
                    let retired = { page_manager_lock().remove_page_if_same(&page) };
                    drop(retired);
                }
            }
        }
        account_fault_result_for(&current_pcb, pfm.data_account(), flags, reason);

        VmFaultOutcome {
            reason,
            retry_wait: pfm.retry_wait.take(),
            charge_failure: pfm.charge_failure.take(),
        }
    }

    /// 处理普通页缺页异常
    /// ## 参数
    ///
    /// - `pfm`: 缺页异常信息
    /// - `mapper`: 页表映射器
    ///
    /// ## 返回值
    /// - VmFaultReason: 页面错误处理信息标志
    pub unsafe fn handle_normal_fault(pfm: &mut PageFaultMessage) -> VmFaultReason {
        let address = pfm.address_aligned_down();
        let entry = {
            let mm = pfm.mm().clone();
            let _pt_edit = mm.page_table_edit();
            let table = match pfm.mapper.try_user_leaf_table(address, &pfm.creator_object) {
                Ok(table) => table,
                Err(error) => return pfm.allocation_failure(error),
            };
            let Some(index) = table.index_of(address) else {
                return VmFaultReason::VM_FAULT_SIGBUS;
            };
            table.entry(index).filter(|entry| !entry.empty())
        };

        // Dispatch using a snapshot. Each installer revalidates the mapping
        // under its own edit guard before publishing a replacement.
        let flags = pfm.flags;
        let vma = pfm.vma.clone();
        let mut ret = VmFaultReason::VM_FAULT_COMPLETED;
        // pte存在
        if let Some(mut entry) = entry {
            if !entry.present() {
                ret = Self::do_swap_page(pfm);
            }

            if entry.protnone() && vma.is_accessible() {
                ret = Self::do_numa_page(pfm);
            }

            if flags.intersects(FaultFlags::FAULT_FLAG_WRITE | FaultFlags::FAULT_FLAG_UNSHARE) {
                if !entry.write() {
                    ret = Self::do_wp_page(pfm);
                } else {
                    entry.set_flags(EntryFlags::from_data(MMArch::ENTRY_FLAG_DIRTY));
                }
            }
        } else if vma.is_anonymous() {
            ret = Self::do_anonymous_page(pfm);
        } else {
            ret = Self::do_fault(pfm);
        }

        if ret.intersects(
            VmFaultReason::VM_FAULT_ERROR
                | VmFaultReason::VM_FAULT_NOPAGE
                | VmFaultReason::VM_FAULT_RETRY,
        ) {
            return ret;
        }

        vma.lock().set_mapped(true);

        return ret;
    }

    /// 处理匿名映射页缺页异常
    /// ## 参数
    ///
    /// - `pfm`: 缺页异常信息
    /// - `mapper`: 页表映射器
    ///
    /// ## 返回值
    /// - VmFaultReason: 页面错误处理信息标志
    pub unsafe fn do_anonymous_page(pfm: &mut PageFaultMessage) -> VmFaultReason {
        Self::install_anonymous_page(pfm, None)
    }

    unsafe fn install_anonymous_page(
        pfm: &mut PageFaultMessage,
        replace_zero: Option<PhysAddr>,
    ) -> VmFaultReason {
        let address = pfm.address_aligned_down();
        let vm_flags = pfm.vm_flags();
        let vma = pfm.vma.clone();

        // Shared memory must have a file backing; never fall back to
        // allocating a private page for a malformed shared VMA.
        if vm_flags.contains(VmFlags::VM_SHARED) {
            return VmFaultReason::VM_FAULT_SIGBUS;
        }

        let may_unshare = vm_flags.contains(VmFlags::VM_WRITE)
            || (pfm.remote_forced_cow && vm_flags.contains(VmFlags::VM_MAYWRITE))
            || pfm.flags().contains(FaultFlags::FAULT_FLAG_UNSHARE);
        if replace_zero.is_some() && !may_unshare {
            return VmFaultReason::VM_FAULT_SIGSEGV;
        }

        // Private anonymous page.
        if crate::mm::oom::should_inject_fault_oom() {
            return VmFaultReason::VM_FAULT_OOM | VmFaultReason::VM_FAULT_OOM_INJECTED;
        }
        let mm = pfm.mm().clone();
        let _pt_edit = mm.page_table_edit();
        // try_map_phys installs a leaf unconditionally. Verify its previous
        // identity under the same edit guard that covers publication.
        match (pfm.mapper.get_entry(address, 0), replace_zero) {
            (None, None) => {}
            (Some(entry), Some(expected)) if entry.address() == Ok(expected) => {}
            _ => return VmFaultReason::VM_FAULT_NOPAGE,
        }
        if replace_zero.is_none()
            && pfm.flags().contains(FaultFlags::FAULT_FLAG_USER)
            && !pfm
                .flags()
                .intersects(FaultFlags::FAULT_FLAG_WRITE | FaultFlags::FAULT_FLAG_UNSHARE)
            && !vm_flags.intersects(
                VmFlags::VM_LOCKED
                    | VmFlags::VM_LOCKONFAULT
                    | VmFlags::VM_IO
                    | VmFlags::VM_PFNMAP
                    | VmFlags::VM_MIXEDMAP
                    | VmFlags::VM_HUGETLB,
            )
        {
            if let Some(zero) = super::page::zero_page() {
                let flags = vma.lock().flags().set_write(false).set_dirty(false);
                return match pfm.mapper.try_map_phys(
                    address,
                    zero,
                    flags,
                    Some(&pfm.creator_object),
                ) {
                    Ok(Some(flush)) => {
                        flush.flush();
                        VmFaultReason::VM_FAULT_COMPLETED
                    }
                    Ok(None) => VmFaultReason::VM_FAULT_OOM,
                    Err(failure) => pfm.fail_charge(failure),
                };
            }
        }
        let (flags, mlocked) = {
            let guard = vma.lock();
            let mut flags = guard.flags();
            // This fault installs a new private page, not a shared COW page.
            if guard.vm_flags().contains(VmFlags::VM_WRITE) {
                flags = flags.set_write(true).set_dirty(true);
            }
            (flags, guard.vm_flags().contains(VmFlags::VM_LOCKED))
        };
        let mapped = match pfm.map_new_anonymous_page(address, flags) {
            Ok(mapped) => mapped,
            Err(error) => return pfm.allocation_failure(error),
        };
        if let Some((page, flush)) = mapped {
            if replace_zero.is_some() {
                flush.ignore();
                mm.flush_tlb_range(
                    address,
                    address + MMArch::PAGE_SIZE,
                    MMArch::PAGE_SHIFT as u8,
                    false,
                );
            } else {
                flush.flush();
            }
            crate::debug::klog::mm::mm_debug_log(
                klog_types::AllocatorLogType::LazyAlloc(klog_types::AllocLogItem::new(
                    Layout::from_size_align(MMArch::PAGE_SIZE, MMArch::PAGE_SIZE).unwrap(),
                    Some(address.data()),
                    Some(page.phys_address().data()),
                )),
                klog_types::LogSource::Buddy,
            );
            Self::account_new_present_mapping(pfm.mm());
            Self::attach_fault_mapped_page(&page, &vma, address, mlocked);
            VmFaultReason::VM_FAULT_COMPLETED
        } else {
            VmFaultReason::VM_FAULT_OOM
        }
    }

    /// 处理文件映射页的缺页异常
    /// ## 参数
    ///
    /// - `pfm`: 缺页异常信息
    /// - `mapper`: 页表映射器
    ///
    /// ## 返回值
    /// - VmFaultReason: 页面错误处理信息标志
    #[inline(never)]
    pub unsafe fn do_fault(pfm: &mut PageFaultMessage) -> VmFaultReason {
        if !pfm.flags().contains(FaultFlags::FAULT_FLAG_WRITE) {
            Self::do_read_fault(pfm)
        } else if !pfm.vm_flags().contains(VmFlags::VM_SHARED) {
            Self::do_cow_fault(pfm)
        } else {
            Self::do_shared_fault(pfm)
        }
    }

    /// 处理私有文件映射的写时复制
    /// ## 参数
    ///
    /// - `pfm`: 缺页异常信息
    /// - `mapper`: 页表映射器
    ///
    /// ## 返回值
    /// - VmFaultReason: 页面错误处理信息标志
    #[inline(never)]
    pub unsafe fn do_cow_fault(pfm: &mut PageFaultMessage) -> VmFaultReason {
        let page_cache = Self::file_page_cache(pfm);
        let _invalidate = match page_cache.as_ref() {
            Some(page_cache) => match page_cache.file_fault_invalidate_read() {
                PageCacheFaultInvalidateRead::Acquired(guard) => Some(guard),
                PageCacheFaultInvalidateRead::Retry(wait) => {
                    // The architecture fault loop still owns
                    // AddressSpace::write(). Do not block behind a queued
                    // invalidate writer while holding it: writeback may hold
                    // invalidate_read and be waiting to mkclean this MM.
                    // Return the PageCache-owned retry predicate so the
                    // outer loop drops the MM guard before it waits.
                    pfm.set_retry_wait(wait);
                    return VmFaultReason::VM_FAULT_RETRY;
                }
            },
            None => None,
        };
        let file = pfm.vm_file().unwrap().clone();
        let mut ret = file.with_io_fs(|fs| fs.fault(pfm));

        if unlikely(ret.intersects(
            VmFaultReason::VM_FAULT_ERROR
                | VmFaultReason::VM_FAULT_NOPAGE
                | VmFaultReason::VM_FAULT_RETRY
                | VmFaultReason::VM_FAULT_DONE_COW,
        )) {
            return ret;
        }
        if ret.contains(VmFaultReason::VM_FAULT_COMPLETED) {
            return ret;
        }

        let cache_page = pfm.page.clone().unwrap();
        let page = match PageFaultMessage::copy_anonymous_page(&cache_page, &pfm.data_account) {
            Ok(page) => page,
            Err(error) => return pfm.allocation_failure(error),
        };
        pfm.cow_page = Some(page);
        ret = ret.union(Self::finish_fault(pfm));

        ret
    }

    /// 处理文件映射页的缺页异常
    /// ## 参数
    ///
    /// - `pfm`: 缺页异常信息
    /// - `mapper`: 页表映射器
    ///
    /// ## 返回值
    /// - VmFaultReason: 页面错误处理信息标志
    pub unsafe fn do_read_fault(pfm: &mut PageFaultMessage) -> VmFaultReason {
        let file = pfm.vm_file().unwrap().clone();
        let fault_first = file.with_io_fs(|fs| fs.fault_before_map_pages());
        let mut ret = VmFaultReason::empty();
        if fault_first {
            ret = file.with_io_fs(|fs| fs.fault(pfm));
            if ret.contains(VmFaultReason::VM_FAULT_COMPLETED)
                || ret.intersects(
                    VmFaultReason::VM_FAULT_ERROR
                        | VmFaultReason::VM_FAULT_NOPAGE
                        | VmFaultReason::VM_FAULT_RETRY,
                )
            {
                return ret;
            }
        }

        // VM_MIXEDMAP faults are owned by the filesystem: generic fault-around
        // would populate page-cache pages and bypass DAX PFN validation.
        let around = if pfm.vm_flags().contains(VmFlags::VM_MIXEDMAP) {
            VmFaultReason::empty()
        } else {
            Self::do_fault_around(pfm)
        };
        ret |= around;
        if !around.is_empty() {
            return ret;
        }
        if pfm.mapper.translate(pfm.address_aligned_down()).is_some() {
            return ret | VmFaultReason::VM_FAULT_COMPLETED;
        }

        if !fault_first {
            ret |= file.with_io_fs(|fs| fs.fault(pfm));
            if ret.contains(VmFaultReason::VM_FAULT_COMPLETED)
                || ret.intersects(
                    VmFaultReason::VM_FAULT_ERROR
                        | VmFaultReason::VM_FAULT_NOPAGE
                        | VmFaultReason::VM_FAULT_RETRY,
                )
            {
                return ret;
            }
        }

        ret = ret.union(Self::finish_fault(pfm));

        ret
    }

    /// 处理对共享文件映射区写入引起的缺页
    /// ## 参数
    ///
    /// - `pfm`: 缺页异常信息
    /// - `mapper`: 页表映射器
    ///
    /// ## 返回值
    /// - VmFaultReason: 页面错误处理信息标志
    #[inline(never)]
    pub unsafe fn do_shared_fault(pfm: &mut PageFaultMessage) -> VmFaultReason {
        let page_cache = Self::file_page_cache(pfm);
        let _invalidate = match page_cache.as_ref() {
            Some(page_cache) => match page_cache.file_fault_invalidate_read() {
                PageCacheFaultInvalidateRead::Acquired(guard) => Some(guard),
                PageCacheFaultInvalidateRead::Retry(wait) => {
                    // See do_cow_fault(): the retry is deliberately armed
                    // before entering filesystem page_mkwrite so the outer
                    // fault loop releases AddressSpace::write() first.
                    pfm.set_retry_wait(wait);
                    return VmFaultReason::VM_FAULT_RETRY;
                }
            },
            None => None,
        };
        let file = pfm.vm_file().unwrap().clone();
        let mut ret = file.with_io_fs(|fs| fs.fault(pfm));

        if ret.intersects(
            VmFaultReason::VM_FAULT_ERROR
                | VmFaultReason::VM_FAULT_NOPAGE
                | VmFaultReason::VM_FAULT_RETRY
                | VmFaultReason::VM_FAULT_COMPLETED,
        ) {
            return ret;
        }

        ret = ret.union(file.with_io_fs(|fs| fs.page_mkwrite(pfm)));
        if Self::mkwrite_finished(ret) {
            return ret;
        }

        let cache_page = pfm
            .page
            .as_ref()
            .expect("no cache_page in PageFaultMessage");
        if !pfm.mkwrite_dirty_published && Self::mark_shared_fault_dirty(cache_page).is_err() {
            return VmFaultReason::VM_FAULT_SIGBUS;
        }
        ret = ret.union(Self::finish_fault(pfm));

        ret
    }

    /// 处理被置换页面的缺页异常
    /// ## 参数
    ///
    /// - `pfm`: 缺页异常信息
    /// - `mapper`: 页表映射器
    ///
    /// ## 返回值
    /// - VmFaultReason: 页面错误处理信息标志
    #[allow(unused_variables)]
    pub unsafe fn do_swap_page(pfm: &mut PageFaultMessage) -> VmFaultReason {
        panic!(
            "do_swap_page has not yet been implemented, 
        fault message: {:?}, 
        pid: {}\n",
            pfm,
            crate::process::ProcessManager::current_pid().data()
        );
        // TODO https://code.dragonos.org.cn/xref/linux-6.6.21/mm/memory.c#do_swap_page
    }

    /// 处理NUMA的缺页异常
    /// ## 参数
    ///
    /// - `pfm`: 缺页异常信息
    /// - `mapper`: 页表映射器
    ///
    /// ## 返回值
    /// - VmFaultReason: 页面错误处理信息标志
    #[allow(unused_variables)]
    pub unsafe fn do_numa_page(pfm: &mut PageFaultMessage) -> VmFaultReason {
        panic!(
            "do_numa_page has not yet been implemented, 
        fault message: {:?}, 
        pid: {}\n",
            pfm,
            crate::process::ProcessManager::current_pid().data()
        );
        // TODO https://code.dragonos.org.cn/xref/linux-6.6.21/mm/memory.c#do_numa_page
    }

    /// 处理写保护页面的写保护异常
    /// ## 参数
    ///
    /// - `pfm`: 缺页异常信息
    /// - `mapper`: 页表映射器
    ///
    /// ## 返回值
    /// - VmFaultReason: 页面错误处理信息标志
    #[inline(never)]
    pub unsafe fn do_wp_page(pfm: &mut PageFaultMessage) -> VmFaultReason {
        let address = pfm.address_aligned_down();
        let vma = pfm.vma.clone();
        let mm = pfm.mm().clone();

        let Some((old_paddr, _old_flags)) = pfm.mapper.translate(address) else {
            return VmFaultReason::VM_FAULT_NOPAGE;
        };
        // Driver PFNs may be registered Normal pages, so this must precede
        // PageManager lookup. The specialized path revalidates backing/PFN,
        // current shared/write permissions and the installed PTE identity.
        if vma.lock().vm_flags().contains(VmFlags::VM_PFNMAP) {
            return Self::filemap_pfnmap_fault(pfm, Some(old_paddr));
        }
        if super::page::is_zero_page(old_paddr) && vma.is_anonymous() {
            return Self::install_anonymous_page(pfm, Some(old_paddr));
        }
        let mut page_manager = page_manager_lock();
        let old_page = page_manager.get(&old_paddr);
        if old_page.is_none() {
            drop(page_manager);
            if !vma.lock().vm_flags().contains(VmFlags::VM_MIXEDMAP) {
                panic!("unmanaged PFN {old_paddr:?} installed in a non-mixed VMA");
            }
            let file = vma.lock().vm_file();
            let Some(file) = file else {
                return VmFaultReason::VM_FAULT_SIGBUS;
            };
            // The filesystem owns validation of the DAX mapping identity and
            // source window. Shared mappings complete pfn_mkwrite; private
            // mappings complete COW through PageFaultMessage's guarded helper.
            return if vma.lock().vm_flags().contains(VmFlags::VM_SHARED) {
                file.with_io_fs(|fs| fs.page_mkwrite(pfm))
            } else {
                file.with_io_fs(|fs| fs.fault(pfm))
            };
        }
        let old_page = old_page.unwrap();
        let (map_count, cow_copy) = {
            let page = old_page.read();
            (
                page.map_count(),
                page.flags().contains(PageFlags::PG_COW_COPY),
            )
        };
        drop(page_manager);

        let shared = vma.lock().vm_flags().contains(VmFlags::VM_SHARED);
        let cache = if shared {
            match old_page.read().page_type() {
                PageType::File(info) => info.page_cache.upgrade(),
                _ => None,
            }
        } else {
            None
        };
        let _invalidate = match cache
            .as_ref()
            .map(|cache| cache.file_fault_invalidate_read())
        {
            Some(PageCacheFaultInvalidateRead::Acquired(guard)) => Some(guard),
            Some(PageCacheFaultInvalidateRead::Retry(wait)) => {
                pfm.set_retry_wait(wait);
                return VmFaultReason::VM_FAULT_RETRY;
            }
            None => None,
        };
        if shared {
            let file = {
                let guard = vma.lock();
                guard.vm_file()
            };
            if let Some(file) = file {
                pfm.set_page(old_page.clone());
                let ret = file.with_io_fs(|fs| fs.page_mkwrite(pfm));
                if Self::mkwrite_finished(ret) {
                    return ret;
                }
            }
        }

        let mkwrite_dirty_published = pfm.mkwrite_dirty_published
            && pfm
                .page
                .as_ref()
                .is_some_and(|page| Arc::ptr_eq(page, &old_page));
        let _pt_edit = mm.page_table_edit();
        let data_account = pfm.data_account.clone();
        let mapper = &mut pfm.mapper;
        let Some(mut entry) = mapper.get_entry(address, 0) else {
            return VmFaultReason::VM_FAULT_NOPAGE;
        };
        if entry.address() != Ok(old_paddr) {
            return VmFaultReason::VM_FAULT_NOPAGE;
        }
        let vm_flags = *vma.lock().vm_flags();
        let vma_writable = vm_flags.contains(VmFlags::VM_WRITE);
        let new_flags = entry.flags().set_write(vma_writable).set_dirty(true);

        // 统一为 do_wp_page 所有分支做 mm-aware shootdown：
        // 这里的 `mm` 可能被多个线程/CPU 共享（CLONE_VM / CLONE_THREAD），
        // 任何修改 PTE（RO -> RW 或替换物理页）的分支都必须让远端 CPU 同步失效旧 TLB。
        // 旧的本地 `invlpg` / 无 flush 写法会让其他 CPU 继续持有旧翻译，
        // 导致错误的重复写保护 fault 或访问到已被替换的旧物理页（风险 4 残留）。
        let end = VirtAddr::new(address.data() + MMArch::PAGE_SIZE);

        if vma.lock().vm_flags().contains(VmFlags::VM_SHARED) {
            // 共享映射：原地升级 PTE 为可写，并标记脏。
            let table = mapper.get_table(address, 0).unwrap();
            let i = table.index_of(address).unwrap();
            if !mkwrite_dirty_published && Self::mark_shared_fault_dirty(&old_page).is_err() {
                return VmFaultReason::VM_FAULT_SIGBUS;
            }
            entry.set_flags(new_flags);
            table.set_entry(i, entry);

            // PTE 从 RO 升级为 RW：其他 CPU 持有的 RO 缓存会导致它们访问时触发虚假写保护 fault，
            // 必须 mm-aware shootdown 让其它 CPU 重新 walk 最新 PTE。
            mm.flush_tlb_range(address, end, MMArch::PAGE_SHIFT as u8, false);
            VmFaultReason::VM_FAULT_COMPLETED
        } else if vma.is_anonymous() {
            // 私有匿名映射，根据引用计数判断是否拷贝页面
            if map_count == 1 {
                // 只剩当前 mm 引用该页：直接原地升级为可写。
                // 注意：这里 `map_count == 1` 仅代表“只有一个 VMA 在 rmap 链上映射到该物理页”，
                // 不代表“只有一个 CPU 在运行这个 mm”，所以仍然需要 mm-aware shootdown。
                let table = mapper.get_table(address, 0).unwrap();
                let i = table.index_of(address).unwrap();
                entry.set_flags(new_flags);
                table.set_entry(i, entry);

                mm.flush_tlb_range(address, end, MMArch::PAGE_SHIFT as u8, false);
                VmFaultReason::VM_FAULT_COMPLETED
            } else {
                let new_page = match PageFaultMessage::copy_anonymous_page(&old_page, &data_account)
                {
                    Ok(page) => page,
                    Err(error) => return pfm.allocation_failure(error),
                };
                let new_paddr = new_page.phys_address();

                let table = mapper.get_table(address, 0).unwrap();
                let i = table.index_of(address).unwrap();

                // Copy before publishing the writable PTE. DragonOS does not yet
                // hold a Linux-style per-PTE lock while every fault reader checks
                // the PTE, so do not create a transient empty PTE here.
                table.set_entry(i, super::page::PageEntry::new(new_paddr, new_flags));
                mm.flush_tlb_range(address, end, MMArch::PAGE_SHIFT as u8, false);

                Self::attach_fault_mapped_page(
                    &new_page,
                    &vma,
                    address,
                    vma.lock().vm_flags().contains(VmFlags::VM_LOCKED),
                );
                Self::detach_fault_mapped_page(&old_page, &vma);
                VmFaultReason::VM_FAULT_COMPLETED
            }
        } else {
            // A file VMA may already map a private anonymous copy after
            // fork. Reuse only a fault-created copy with no other owners.
            let old_page = if cow_copy
                && map_count == 1
                && vma_writable
                && !pfm.remote_forced_cow
                && pfm.flags.contains(FaultFlags::FAULT_FLAG_WRITE)
                && !pfm.flags.contains(FaultFlags::FAULT_FLAG_UNSHARE)
                && !vm_flags.intersects(
                    VmFlags::VM_MIXEDMAP | VmFlags::VM_IO | VmFlags::VM_EXEC | VmFlags::VM_UFFD_WP,
                ) {
                let manager = page_manager_lock();
                drop(old_page);
                if manager.exclusive_cow_copy(old_paddr, &vma, address) {
                    let table = mapper.get_table(address, 0).unwrap();
                    let i = table.index_of(address).unwrap();
                    entry.set_flags(new_flags);
                    table.set_entry(i, entry);
                    drop(manager);
                    mm.flush_tlb_range(address, end, MMArch::PAGE_SHIFT as u8, false);
                    return VmFaultReason::VM_FAULT_COMPLETED;
                }
                manager
                    .get_registered(&old_paddr)
                    .expect("mapped private page")
            } else {
                old_page
            };
            let new_page = match PageFaultMessage::copy_anonymous_page(&old_page, &data_account) {
                Ok(page) => page,
                Err(error) => return pfm.allocation_failure(error),
            };
            let new_paddr = new_page.phys_address();

            let table = mapper.get_table(address, 0).unwrap();
            let i = table.index_of(address).unwrap();
            table.set_entry(i, super::page::PageEntry::new(new_paddr, new_flags));
            mm.flush_tlb_range(address, end, MMArch::PAGE_SHIFT as u8, false);

            Self::attach_fault_mapped_page(
                &new_page,
                &vma,
                address,
                vma.lock().vm_flags().contains(VmFlags::VM_LOCKED),
            );
            Self::detach_fault_mapped_page(&old_page, &vma);
            VmFaultReason::VM_FAULT_COMPLETED
        }
    }

    /// 缺页附近页预读
    /// ## 参数
    ///
    /// - `pfm`: 缺页异常信息
    /// - `mapper`: 页表映射器
    ///
    /// ## 返回值
    /// - VmFaultReason: 页面错误处理信息标志
    pub unsafe fn do_fault_around(pfm: &mut PageFaultMessage) -> VmFaultReason {
        let vma = pfm.vma();
        let address = pfm.address();
        let mm = pfm.mm().clone();
        let vma_guard = vma.lock();
        let vma_region = *vma_guard.region();
        drop(vma_guard);

        // 缺页在VMA中的偏移量
        let vm_pgoff = (address.data() - vma_region.start().data()) >> MMArch::PAGE_SHIFT;

        // 缺页在PTE中的偏移量
        let pte_pgoff = (address.data() >> MMArch::PAGE_SHIFT) & MMArch::PAGE_ENTRY_MASK;

        // 缺页在文件中的偏移量
        let backing_pgoff = pfm.backing_pgoff.expect("no backing_pgoff");

        let vma_pages_count = (vma_region.end() - vma_region.start()) >> MMArch::PAGE_SHIFT;

        // 开始位置不能超出当前pte和vma头部
        let from_pte = max(
            align_down(pte_pgoff, FAULT_AROUND_PAGES),
            pte_pgoff - min(vm_pgoff, pte_pgoff),
        );

        // pte结束位置不能超过：
        // 1.最大预读上限（默认16）
        // 2.最大pte(512)
        // 3.vma结束位置(pte_pgoff + (vma_pages_count - vm_pgoff)计算出vma结束页号对当前pte开头的偏移)
        let to_pte = min(
            from_pte + FAULT_AROUND_PAGES,
            min(
                MMArch::PAGE_ENTRY_NUM,
                pte_pgoff + (vma_pages_count - vm_pgoff),
            ),
        );

        // 预先分配pte页表（如果不存在）
        {
            let _pt_edit = mm.page_table_edit();
            let mapper = &mut pfm.mapper;
            if mapper.get_table(address, 0).is_none() {
                match mapper.try_allocate_table(address, 0, Some(&pfm.creator_object)) {
                    Ok(Some(_)) => {}
                    Ok(None) => return VmFaultReason::VM_FAULT_OOM,
                    Err(failure) => return pfm.fail_charge(failure),
                }
            }
        }

        let file = pfm.vm_file().unwrap().clone();
        let start_pgoff = backing_pgoff - (pte_pgoff - from_pte);
        let end_pgoff = backing_pgoff + (to_pte - pte_pgoff);
        file.with_io_fs(|fs| fs.map_pages(pfm, start_pgoff, end_pgoff));
        if pfm.charge_failure.is_some() {
            VmFaultReason::VM_FAULT_RETRY
        } else {
            VmFaultReason::empty()
        }
    }

    /// 通用的VMA文件映射页面映射函数，将PageCache中的页面映射到进程空间
    /// ## 参数
    ///
    /// - `pfm`: 缺页异常信息
    /// - `mapper`: 页表映射器
    ///
    /// ## 返回值
    /// - VmFaultReason: 页面错误处理信息标志
    pub unsafe fn filemap_map_pages(
        pfm: &mut PageFaultMessage,

        start_pgoff: usize,
        end_pgoff: usize,
    ) -> VmFaultReason {
        let vma = pfm.vma();
        let vma_guard = vma.lock();
        let file = vma_guard.vm_file().expect("no vm_file in vma");
        let page_cache = match file.inode().page_cache() {
            Some(cache) => cache,
            None => {
                // 文件没有页面缓存，可能是不支持内存映射的设备文件
                log::warn!(
                    "filemap_map_pages: file has no page cache, inode type: {}",
                    crate::libs::name::get_type_name(&file.inode())
                );
                return VmFaultReason::VM_FAULT_SIGBUS;
            }
        };
        let mm = pfm.mm().clone();
        let _pt_edit = mm.page_table_edit();
        let mapper = &mut pfm.mapper;
        let mlocked = vma_guard.vm_flags().contains(VmFlags::VM_LOCKED);
        let vma_flags = *vma_guard.vm_flags();
        let entry_flags = vma_guard.flags();
        let region_start = vma_guard.region().start;
        let backing_page_offset = vma_guard
            .backing_page_offset()
            .expect("backing_page_offset is none");
        let is_private_file_vma =
            vma_guard.vm_file().is_some() && !vma_flags.contains(VmFlags::VM_SHARED);

        // 起始页地址
        let addr = region_start + ((start_pgoff - backing_page_offset) << MMArch::PAGE_SHIFT);
        drop(vma_guard);

        let mut flags = entry_flags;
        if is_private_file_vma || vma_flags.contains(VmFlags::VM_SHARED | VmFlags::VM_WRITE) {
            flags = flags.set_write(false);
        }

        #[cfg(all(target_arch = "x86_64", feature = "pvm"))]
        let mut window = {
            let len = end_pgoff - start_pgoff;
            if (2..=FAULT_AROUND_PAGES).contains(&len)
                && addr.check_aligned(MMArch::PAGE_SIZE)
                && addr.check_user()
                && flags.has_user()
                && !flags.has_flag(MMArch::ENTRY_FLAG_GLOBAL)
            {
                let last = addr + ((len - 1) << MMArch::PAGE_SHIFT);
                match mapper.base_page_table(addr) {
                    Ok(Some(table)) if last.check_user() && table.index_of(last).is_some() => {
                        Some(FaultWindow {
                            first: table.index_of(addr).expect("validated leaf"),
                            table,
                            pending: [const { None }; FAULT_AROUND_PAGES],
                            count: 0,
                        })
                    }
                    // Fault-around never splits a large mapping.
                    Err(_) => return VmFaultReason::empty(),
                    _ => None,
                }
            } else {
                None
            }
        };
        for pgoff in start_pgoff..end_pgoff {
            let address =
                VirtAddr::new(addr.data() + ((pgoff - start_pgoff) << MMArch::PAGE_SHIFT));
            // Fault-around must leave every nonempty PTE to its own fault path.
            #[cfg(all(target_arch = "x86_64", feature = "pvm"))]
            let occupied = match &window {
                Some(batch) => !batch
                    .table
                    .entry(batch.first + (pgoff - start_pgoff))
                    .expect("validated window")
                    .empty(),
                None => mapper.get_entry(address, 0).is_some(),
            };
            #[cfg(not(all(target_arch = "x86_64", feature = "pvm")))]
            let occupied = mapper.get_entry(address, 0).is_some();
            if occupied {
                continue;
            }
            if let Some(page_pin) = page_cache.manager().peek_page_pinned(pgoff) {
                let page = page_pin.page();
                let page_guard = page.upread();
                if !page_guard.flags().contains(PageFlags::PG_UPTODATE) {
                    continue;
                }
                let phys = page.phys_address();
                drop(page_guard);

                Self::attach_fault_mapped_page(&page, &vma, address, mlocked);
                #[cfg(all(target_arch = "x86_64", feature = "pvm"))]
                if let Some(batch) = &mut window {
                    batch.pending[pgoff - start_pgoff] = Some((phys, page_pin));
                    batch.count += 1;
                    continue;
                }
                match mapper.try_map_phys(address, phys, flags, Some(&pfm.creator_object)) {
                    Ok(Some(flush)) => {
                        flush.flush();
                        Self::account_new_present_mapping(&mm);
                    }
                    result => {
                        Self::detach_fault_mapped_page(&page, &vma);
                        if let Err(failure) = result {
                            return pfm.fail_charge(failure);
                        }
                    }
                }
            }
        }

        #[cfg(all(target_arch = "x86_64", feature = "pvm"))]
        if let Some(batch) = window.as_ref().filter(|batch| batch.count != 0) {
            batch.publish(&mm, addr, flags);
        }
        VmFaultReason::empty()
    }

    /// Install or upgrade one driver-owned PFN from a fixed anonymous-inode
    /// backing. DragonOS uses VM_PFNMAP for these mappings; unlike Linux's
    /// vm_insert_page/MIXEDMAP route, they have no ordinary rmap/RSS membership.
    ///
    /// The VMA's File owns this immutable cache through PTE teardown and the
    /// TLB barrier (including split, fork and mremap rollback). Only registered,
    /// intrinsically unevictable Normal pages of a backend-free cache qualify.
    /// `expected` is required for a write-protection upgrade, so a changed PFN
    /// can never be silently made writable.
    pub unsafe fn filemap_pfnmap_fault(
        pfm: &mut PageFaultMessage,
        expected: Option<PhysAddr>,
    ) -> VmFaultReason {
        let vma = pfm.vma();
        let (vm_flags, pte_flags, file) = {
            let guard = vma.lock();
            (*guard.vm_flags(), guard.flags(), guard.vm_file())
        };
        let write = pfm.flags().contains(FaultFlags::FAULT_FLAG_WRITE);
        if !vm_flags.contains(VmFlags::VM_PFNMAP | VmFlags::VM_SHARED)
            || vm_flags.contains(VmFlags::VM_MIXEDMAP)
            || (write && !vm_flags.contains(VmFlags::VM_WRITE))
            || (expected.is_some() && !write)
        {
            return VmFaultReason::VM_FAULT_SIGSEGV;
        }
        let (Some(file), Some(index)) = (file, pfm.backing_pgoff()) else {
            return VmFaultReason::VM_FAULT_SIGBUS;
        };
        let Some(cache) = file.inode().page_cache() else {
            return VmFaultReason::VM_FAULT_SIGBUS;
        };
        if cache.backend().is_some() {
            return VmFaultReason::VM_FAULT_SIGBUS;
        }
        let size = match file.inode().metadata() {
            Ok(metadata) => metadata.size.max(0) as usize,
            Err(_) => return VmFaultReason::VM_FAULT_SIGBUS,
        };
        if index.saturating_mul(MMArch::PAGE_SIZE) >= size {
            return VmFaultReason::VM_FAULT_SIGBUS;
        }
        // Never allocate a missing driver page: only the backing owner may
        // create these pages, establish aliases or retire their registrations.
        let Some(pin) = cache.manager().peek_page_pinned(index) else {
            return VmFaultReason::VM_FAULT_SIGBUS;
        };
        let page = pin.page();
        let page_guard = page.read();
        if !page_guard.intrinsic_unevictable()
            || !page_guard
                .flags()
                .contains(PageFlags::PG_UNEVICTABLE | PageFlags::PG_UPTODATE)
            || !matches!(page_guard.page_type(), PageType::Normal)
        {
            return VmFaultReason::VM_FAULT_SIGBUS;
        }
        let paddr = page.phys_address();
        drop(page_guard);
        let registered = page_manager_lock()
            .get(&paddr)
            .is_some_and(|registered| Arc::ptr_eq(&registered, &page));
        if !registered {
            return VmFaultReason::VM_FAULT_SIGBUS;
        }
        let address = pfm.address_aligned_down();
        let mm = pfm.mm().clone();
        let _pt_edit = mm.page_table_edit();
        let writable = vm_flags.contains(VmFlags::VM_WRITE);
        if let Some(expected) = expected {
            if expected != paddr {
                return VmFaultReason::VM_FAULT_SIGBUS;
            }
            let Some(mut entry) = pfm.mapper.get_entry(address, 0) else {
                return VmFaultReason::VM_FAULT_NOPAGE;
            };
            if entry.address() != Ok(expected) {
                return VmFaultReason::VM_FAULT_NOPAGE;
            }
            let table = pfm.mapper.get_table(address, 0).unwrap();
            let index = table.index_of(address).unwrap();
            entry.set_flags(pte_flags.set_write(writable).set_dirty(writable));
            table.set_entry(index, entry);
            mm.flush_tlb_range(
                address,
                VirtAddr::new(address.data() + MMArch::PAGE_SIZE),
                MMArch::PAGE_SHIFT as u8,
                false,
            );
        } else {
            if pfm.mapper.get_entry(address, 0).is_some() {
                return VmFaultReason::VM_FAULT_NOPAGE;
            }
            match pfm.mapper.try_map_phys(
                address,
                paddr,
                pte_flags.set_write(writable),
                Some(&pfm.creator_object),
            ) {
                Ok(Some(flush)) => flush.flush(),
                Ok(None) => return VmFaultReason::VM_FAULT_OOM,
                Err(failure) => return pfm.fail_charge(failure),
            }
        }
        vma.lock().set_mapped(true);
        VmFaultReason::VM_FAULT_COMPLETED
    }

    /// 通用的VMA文件映射错误处理函数
    /// ## 参数
    ///
    /// - `pfm`: 缺页异常信息
    /// - `mapper`: 页表映射器
    ///
    /// ## 返回值
    /// - VmFaultReason: 页面错误处理信息标志
    pub unsafe fn filemap_fault(pfm: &mut PageFaultMessage) -> VmFaultReason {
        Self::filemap_fault_inner(pfm, FilemapSize::FetchFromInode)
    }

    /// Resolve a generic page-cache fault against an internal stable backing
    /// size without exposing that size through user-visible inode metadata.
    pub unsafe fn filemap_fault_with_stable_size(
        pfm: &mut PageFaultMessage,
        stable_size: usize,
    ) -> VmFaultReason {
        Self::filemap_fault_inner(pfm, FilemapSize::Stable(stable_size))
    }

    unsafe fn filemap_fault_inner(
        pfm: &mut PageFaultMessage,
        size_source: FilemapSize,
    ) -> VmFaultReason {
        let vma = pfm.vma();
        let vma_guard = vma.lock();
        let file = vma_guard.vm_file().expect("no vm_file in vma");
        let page_cache = match file.inode().page_cache() {
            Some(cache) => cache,
            None => {
                // 文件没有页面缓存，可能是不支持内存映射的设备文件
                log::warn!(
                    "filemap_fault: file has no page cache, inode type: {}",
                    crate::libs::name::get_type_name(&file.inode())
                );
                return VmFaultReason::VM_FAULT_SIGBUS;
            }
        };
        let backing_pgoff = pfm.backing_pgoff.expect("no backing_pgoff");
        let mut ret = VmFaultReason::empty();

        let size = match size_source {
            FilemapSize::FetchFromInode => file
                .inode()
                .cached_metadata()
                .or_else(|_| file.inode().metadata())
                .ok()
                .map(|metadata| metadata.size.max(0) as usize),
            FilemapSize::Stable(size) => Some(size),
        };
        if let Some(size) = size {
            if size == 0 || backing_pgoff.saturating_mul(MMArch::PAGE_SIZE) >= size {
                return VmFaultReason::VM_FAULT_SIGBUS;
            }
        }

        // 命中快路径：单次缓存锁直接取已就绪页（同时充当命中判定），
        // 省去 fault_page_state 与 try_commit_page_pinned 的重复加锁。
        // 未命中回退完整提交路径（处理 Loading 等待与后端填充），
        // major 记账只在慢路径分支做。
        if let Some(page_pin) = page_cache.manager().peek_page_pinned(backing_pgoff) {
            pfm.set_page_pinned(page_pin);
        } else {
            if !page_cache.fault_page_state(backing_pgoff).cached {
                account_major_fault_event(pfm.data_account());
                ret = VmFaultReason::VM_FAULT_MAJOR;
                if pfm.flags.contains(FaultFlags::FAULT_FLAG_ALLOW_RETRY)
                    && !pfm.flags.intersects(
                        FaultFlags::FAULT_FLAG_TRIED | FaultFlags::FAULT_FLAG_RETRY_NOWAIT,
                    )
                    && !pfm.vm_flags.contains(VmFlags::VM_RAND_READ)
                {
                    // Only use bounds already stabilized by the fault. Backend
                    // metadata and native read admission run after RETRY drops
                    // the address-space and invalidation guards.
                    let mut window = vma_guard
                        .region()
                        .end()
                        .data()
                        .saturating_sub(pfm.address_aligned_down().data())
                        >> MMArch::PAGE_SHIFT;
                    if let Some(size) = size {
                        let eof_pages = (size >> MMArch::PAGE_SHIFT)
                            + usize::from(size & (MMArch::PAGE_SIZE - 1) != 0);
                        window = window.min(eof_pages.saturating_sub(backing_pgoff));
                    }
                    if let Some(wait) = page_cache.mmap_read_retry_wait(
                        backing_pgoff,
                        window,
                        &pfm.data_account,
                        &pfm.creator_object,
                    ) {
                        pfm.set_retry_wait(wait);
                        return ret | VmFaultReason::VM_FAULT_RETRY;
                    }
                }
            }

            match page_cache.manager().try_commit_page_pinned(
                backing_pgoff,
                &pfm.data_account,
                &pfm.creator_object,
            ) {
                Ok(page_pin) => {
                    pfm.set_page_pinned(page_pin);
                }
                Err(error) => return pfm.allocation_failure(error),
            }
        }
        ret
    }

    pub unsafe fn filemap_page_mkwrite(pfm: &mut PageFaultMessage) -> VmFaultReason {
        Self::filemap_page_mkwrite_inner(pfm, FilemapSize::FetchFromInode)
    }

    /// Prepare a shared writable file-backed page using an inode size which
    /// the filesystem has already stabilized against truncate and dirty-page
    /// admission.  Filesystems whose metadata operation can enter userspace
    /// must use this entry point from a fault critical section.
    pub unsafe fn filemap_page_mkwrite_with_stable_size(
        pfm: &mut PageFaultMessage,
        stable_size: usize,
    ) -> VmFaultReason {
        Self::filemap_page_mkwrite_inner(pfm, FilemapSize::Stable(stable_size))
    }

    unsafe fn filemap_page_mkwrite_inner(
        pfm: &mut PageFaultMessage,
        size_source: FilemapSize,
    ) -> VmFaultReason {
        let vma = pfm.vma();
        let vma_guard = vma.lock();
        let file = vma_guard.vm_file().expect("no vm_file in vma");
        drop(vma_guard);

        let page = match pfm.page.clone() {
            Some(page) => page,
            None => return VmFaultReason::VM_FAULT_SIGBUS,
        };
        let (page_cache, page_index) = match page.read().page_type().clone() {
            PageType::File(info) => match info.page_cache.upgrade() {
                Some(page_cache) => (page_cache, info.index),
                None => return VmFaultReason::VM_FAULT_SIGBUS,
            },
            _ => return VmFaultReason::VM_FAULT_SIGBUS,
        };

        let backing_pgoff = match pfm.backing_pgoff {
            Some(backing_pgoff) => backing_pgoff,
            None => return VmFaultReason::VM_FAULT_SIGBUS,
        };
        if page_index != backing_pgoff {
            return VmFaultReason::VM_FAULT_RETRY;
        }

        let size = match size_source {
            FilemapSize::FetchFromInode => file
                .inode()
                .metadata()
                .ok()
                .map(|metadata| metadata.size.max(0) as usize),
            FilemapSize::Stable(size) => Some(size),
        };
        if let Some(size) = size {
            if size == 0 || backing_pgoff.saturating_mul(MMArch::PAGE_SIZE) >= size {
                return VmFaultReason::VM_FAULT_SIGBUS;
            }
        }

        match page_cache.manager().prepare_page_mkwrite(page_index, &page) {
            Ok(()) => pfm.mkwrite_dirty_published = true,
            Err(SystemError::EAGAIN_OR_EWOULDBLOCK) => {
                if let Some(wait) = page_cache
                    .manager()
                    .page_mkwrite_retry_wait(page_index, &page)
                {
                    pfm.set_retry_wait(wait);
                }
                return VmFaultReason::VM_FAULT_RETRY;
            }
            Err(_) => return VmFaultReason::VM_FAULT_SIGBUS,
        }
        VmFaultReason::empty()
    }

    /// 纯 page-cache 后端的缺页处理（不走 pread/磁盘 IO）。
    ///
    /// 适用场景：tmpfs/ramfs 等内存文件系统，它们以 page_cache 作为唯一数据后端。
    ///
    /// 行为：
    /// - 若 inode 没有 page_cache，则返回 SIGBUS
    /// - 若缺页落在文件末尾之后（以页粒度判断），返回 SIGBUS
    /// - 若页已存在，直接使用该页
    /// - 若页不存在，则创建一个零页并插入 page_cache
    pub unsafe fn pagecache_fault_zero(pfm: &mut PageFaultMessage) -> VmFaultReason {
        let vma = pfm.vma();
        let vma_guard = vma.lock();
        let file = vma_guard.vm_file().expect("no vm_file in vma");
        drop(vma_guard);

        let inode = file.inode();
        let page_cache = match inode.page_cache() {
            Some(cache) => cache,
            None => return VmFaultReason::VM_FAULT_SIGBUS,
        };

        let backing_pgoff = pfm.backing_pgoff.expect("no backing_pgoff");

        // 以"页起始是否越过 EOF"判断 SIGBUS。
        // 特别地：size==0 时，任何访问都应 SIGBUS（符合 mmap 语义，且满足 gvisor death tests）。
        if let Ok(md) = inode.metadata() {
            let size = md.size.max(0) as usize;
            if backing_pgoff.saturating_mul(MMArch::PAGE_SIZE) >= size {
                return VmFaultReason::VM_FAULT_SIGBUS;
            }
        }

        match page_cache.manager().try_commit_overwrite_pinned(
            backing_pgoff,
            &pfm.data_account,
            &pfm.creator_object,
        ) {
            Ok(page_pin) => {
                pfm.set_page_pinned(page_pin);
                VmFaultReason::empty()
            }
            Err(error) => pfm.allocation_failure(error),
        }
    }

    /// 将文件页映射到缺页地址
    /// ## 参数
    ///
    /// - `pfm`: 缺页异常信息
    /// - `mapper`: 页表映射器
    ///
    /// ## 返回值
    /// - VmFaultReason: 页面错误处理信息标志
    pub unsafe fn finish_fault(pfm: &mut PageFaultMessage) -> VmFaultReason {
        if crate::mm::oom::should_inject_fault_oom() {
            return VmFaultReason::VM_FAULT_OOM | VmFaultReason::VM_FAULT_OOM_INJECTED;
        }
        let vma = pfm.vma();
        let vma_guard = vma.lock();
        // Mixed raw-PFN read drivers return NOPAGE/COMPLETED without Linux's
        // finish_fault. Only an ordinary private-Page fallback reaches here;
        // it must not reconstruct content already discarded by the reaper.
        if pfm.mm().is_oom_unstable()
            && vma_guard.vm_flags().contains(VmFlags::VM_MIXEDMAP)
            && crate::mm::ucontext::oom_reap::is_reapable_vma(
                vma_guard.vm_file().is_none(),
                *vma_guard.vm_flags(),
            )
        {
            return VmFaultReason::VM_FAULT_SIGBUS;
        }
        let flags = pfm.flags();
        let cache_page = pfm.page.clone();
        let cow_page = pfm.cow_page.clone();
        let address = pfm.address();
        let mm = pfm.mm().clone();
        let _pt_edit = mm.page_table_edit();
        let mapper = &mut pfm.mapper;

        let is_private_file_vma =
            vma_guard.vm_file().is_some() && !vma_guard.vm_flags().contains(VmFlags::VM_SHARED);
        let is_private_cow = flags.contains(FaultFlags::FAULT_FLAG_WRITE) && is_private_file_vma;
        let page_to_map = if is_private_cow {
            // 私有文件映射的写时复制
            cow_page.expect("no cow_page in PageFaultMessage")
        } else {
            // 直接映射到PageCache
            cache_page.expect("no cache_page in PageFaultMessage")
        };

        let page_phys = page_to_map.phys_address();
        let mlocked = vma_guard.vm_flags().contains(VmFlags::VM_LOCKED);

        let mut map_flags = vma_guard.flags();
        if flags.contains(FaultFlags::FAULT_FLAG_WRITE) {
            // Private COW or shared page_mkwrite has completed. Publish the
            // write permission now so the same store need not fault again.
            map_flags = map_flags
                .set_write(vma_guard.vm_flags().contains(VmFlags::VM_WRITE))
                .set_dirty(true);
        } else if is_private_file_vma
            || vma_guard
                .vm_flags()
                .contains(VmFlags::VM_SHARED | VmFlags::VM_WRITE)
        {
            map_flags = map_flags.set_write(false);
        }
        drop(vma_guard);

        Self::attach_fault_mapped_page(&page_to_map, &vma, address, mlocked);
        let mapped = mapper.try_map_phys(address, page_phys, map_flags, Some(&pfm.creator_object));
        let result = if let Ok(Some(flush)) = mapped {
            flush.flush();
            Self::account_new_present_mapping(pfm.mm());
            VmFaultReason::VM_FAULT_COMPLETED
        } else {
            Self::detach_fault_mapped_page(&page_to_map, &vma);
            match mapped {
                Err(failure) => pfm.fail_charge(failure),
                _ => VmFaultReason::VM_FAULT_OOM,
            }
        };
        pfm.page_pin.take();
        result
    }

    /// Map a zeroed anonymous page for /dev/zero style mappings.
    pub unsafe fn zero_fault(pfm: &mut PageFaultMessage) -> VmFaultReason {
        if crate::mm::oom::should_inject_fault_oom() {
            return VmFaultReason::VM_FAULT_OOM | VmFaultReason::VM_FAULT_OOM_INJECTED;
        }
        let address = pfm.address_aligned_down();
        let vma = pfm.vma();
        let guard = vma.lock();
        let flags = guard.flags();
        let mlocked = guard.vm_flags().contains(VmFlags::VM_LOCKED);
        drop(guard);
        let mm = pfm.mm().clone();
        let _pt_edit = mm.page_table_edit();
        let mapped = match pfm.map_new_anonymous_page(address, flags) {
            Ok(mapped) => mapped,
            Err(error) => return pfm.allocation_failure(error),
        };
        if let Some((page, flush)) = mapped {
            flush.flush();
            Self::account_new_present_mapping(pfm.mm());
            Self::attach_fault_mapped_page(&page, &vma, address, mlocked);
            VmFaultReason::VM_FAULT_COMPLETED
        } else {
            VmFaultReason::VM_FAULT_OOM
        }
    }

    /// Prefault zeroed anonymous pages for /dev/zero style mappings.
    pub unsafe fn zero_map_pages(
        pfm: &mut PageFaultMessage,
        start_pgoff: usize,
        end_pgoff: usize,
    ) -> VmFaultReason {
        if crate::mm::oom::should_inject_fault_oom() {
            return VmFaultReason::VM_FAULT_OOM | VmFaultReason::VM_FAULT_OOM_INJECTED;
        }
        let vma = pfm.vma();
        let vma_guard = vma.lock();
        let backing_pgoff = match vma_guard.backing_page_offset() {
            Some(off) => off,
            None => return VmFaultReason::VM_FAULT_SIGBUS,
        };
        let base = vma_guard.region().start();
        let flags = vma_guard.flags();
        let mlocked = vma_guard.vm_flags().contains(VmFlags::VM_LOCKED);
        drop(vma_guard);

        let mm = pfm.mm().clone();
        let _pt_edit = mm.page_table_edit();
        for pgoff in start_pgoff..end_pgoff {
            let addr = VirtAddr::new(base.data() + ((pgoff - backing_pgoff) << MMArch::PAGE_SHIFT));
            if pfm.mapper.get_entry(addr, 0).is_some() {
                continue;
            }
            let mapped = match pfm.map_new_anonymous_page(addr, flags) {
                Ok(mapped) => mapped,
                Err(error) => return pfm.allocation_failure(error),
            };
            if let Some((page, flush)) = mapped {
                flush.flush();
                Self::account_new_present_mapping(&mm);
                Self::attach_fault_mapped_page(&page, &vma, addr, mlocked);
            } else {
                return VmFaultReason::VM_FAULT_OOM;
            }
        }

        VmFaultReason::VM_FAULT_COMPLETED
    }
}
