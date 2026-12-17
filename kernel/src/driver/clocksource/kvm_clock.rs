use alloc::{sync::Arc, vec::Vec};
use core::{
    cell::UnsafeCell,
    sync::atomic::{compiler_fence, fence, AtomicBool, AtomicU32, AtomicU8, Ordering},
};

use log::{info, warn};
use system_error::SystemError;

use crate::{
    arch::{
        kvm_para,
        pvclock::{self, PvclockVsyscallTimeInfo, PvclockWallClock, PVCLOCK_TSC_STABLE_BIT},
        MMArch,
    },
    libs::spinlock::SpinLock,
    mm::{
        allocator::page_frame::FrameAllocator,
        percpu::{PerCpu, PerCpuVar},
        MemoryManagementArch, PhysAddr, VirtAddr,
    },
    smp::core::smp_get_processor_id,
    smp::cpu::{smp_cpu_manager, ProcessorId},
    time::{
        clocksource::{
            Clocksource, ClocksourceData, ClocksourceFlags, ClocksourceMask, ClocksourceUpdate,
            CycleNum,
        },
        timekeeping::do_settimeofday64,
        PosixTimeSpec, NSEC_PER_SEC,
    },
};

use crate::arch::driver::tsc::TSCManager;
use crate::process::preempt::PreemptGuard;
use alloc::sync::Weak;

#[derive(Clone, Copy, Debug)]
struct KvmClockPage {
    phys: PhysAddr,
    virt: VirtAddr,
}

impl KvmClockPage {
    const fn empty() -> Self {
        Self {
            phys: PhysAddr::new(0),
            virt: VirtAddr::new(0),
        }
    }

    fn is_valid(&self) -> bool {
        self.phys.data() != 0 && self.virt.data() != 0
    }
}

static mut KVM_CLOCK_PAGES: Option<PerCpuVar<KvmClockPage>> = None;
static MSR_KVM_SYSTEM_TIME: AtomicU32 = AtomicU32::new(0);
static KVM_CLOCK_READY: AtomicBool = AtomicBool::new(false);
// Allocating an AP's page does not register it with that vCPU. Publish local
// eligibility only after its MSR is installed; pages live for the kernel's life.
const UNREGISTERED: u8 = 0;
const REGISTERED: u8 = 1;
const REGISTERED_LFENCE: u8 = 2;
static KVM_CLOCK_MODE: [AtomicU8; PerCpu::MAX_CPU_NUM as usize] =
    [const { AtomicU8::new(UNREGISTERED) }; PerCpu::MAX_CPU_NUM as usize];

// A secondary CPU can also become a timekeeper writer.
#[cfg(not(feature = "pvm"))]
static REQUIRE_TIMEKEEPER_LOCK: AtomicBool = AtomicBool::new(false);

fn publish_registration(cpu: ProcessorId) {
    let mode = registration_mode();
    #[cfg(not(feature = "pvm"))]
    if mode != REGISTERED_LFENCE {
        REQUIRE_TIMEKEEPER_LOCK.store(true, Ordering::SeqCst);
    }
    KVM_CLOCK_MODE[cpu.data() as usize].store(mode, Ordering::Release);
}

fn registration_mode() -> u8 {
    // SSE2 alone does not imply that LFENCE serializes RDTSC on every
    // vendor. Check the registering CPU and keep the old path otherwise.
    #[cfg(not(feature = "pvm"))]
    {
        let cpuid = raw_cpuid::CpuId::new();
        if cpuid
            .get_vendor_info()
            .is_some_and(|v| v.as_str() == "GenuineIntel")
            && cpuid.get_feature_info().is_some_and(|f| f.has_sse2())
        {
            return REGISTERED_LFENCE;
        }
    }
    REGISTERED
}

#[derive(Debug)]
pub struct KvmClock(SpinLock<InnerKvmClock>);

#[derive(Debug)]
struct InnerKvmClock {
    data: ClocksourceData,
    self_ref: Weak<KvmClock>,
}

impl KvmClock {
    pub fn new() -> Arc<Self> {
        let data = ClocksourceData {
            name: "kvm-clock".into(),
            rating: 400,
            mask: ClocksourceMask::new(u64::MAX),
            mult: 0,
            shift: 0,
            max_cycles: Default::default(),
            max_idle_ns: Default::default(),
            flags: ClocksourceFlags::CLOCK_SOURCE_IS_CONTINUOUS,
            watchdog_last: CycleNum::new(0),
            cs_last: CycleNum::new(0),
            uncertainty_margin: 0,
            maxadj: 0,
        };
        let kvm = Arc::new(KvmClock(SpinLock::new(InnerKvmClock {
            data,
            self_ref: Default::default(),
        })));
        kvm.0.lock().self_ref = Arc::downgrade(&kvm);
        kvm
    }
}

impl Clocksource for KvmClock {
    fn read(&self) -> CycleNum {
        let now = kvm_clock_read().expect("active kvm-clock CPU has no pvclock page");
        CycleNum::new(now)
    }

    fn enable(&self) -> Result<i32, SystemError> {
        Ok(0)
    }

    #[cfg(not(feature = "pvm"))]
    fn uses_pvclock(&self) -> bool {
        true
    }

    fn current_flags(&self) -> ClocksourceFlags {
        self.0.lock_irqsave().data.flags
    }

    fn clocksource_data(&self) -> ClocksourceData {
        self.0.lock_irqsave().data.clone()
    }

    fn clocksource(&self) -> Arc<dyn Clocksource> {
        self.0.lock_irqsave().self_ref.upgrade().unwrap()
    }

    fn update_clocksource_data(&self, update: ClocksourceUpdate) -> Result<(), SystemError> {
        update.apply(&mut self.0.lock_irqsave().data);
        Ok(())
    }
}

fn kvm_clock_pages() -> &'static PerCpuVar<KvmClockPage> {
    unsafe { KVM_CLOCK_PAGES.as_ref().unwrap() }
}

fn ensure_kvm_clock_pages() {
    unsafe {
        if KVM_CLOCK_PAGES.is_some() {
            return;
        }
    }

    let mut pages = Vec::with_capacity(PerCpu::MAX_CPU_NUM as usize);
    pages.resize_with(PerCpu::MAX_CPU_NUM as usize, KvmClockPage::empty);
    unsafe {
        KVM_CLOCK_PAGES = Some(PerCpuVar::new(pages).unwrap());
    }
}

trait ClockPageAllocator {
    fn allocate_frame(&mut self) -> Option<PhysAddr>;
    fn map_frame(&mut self, phys: PhysAddr) -> Option<VirtAddr>;
    fn clear_page(&mut self, virt: VirtAddr);
    fn release_frame(&mut self, phys: PhysAddr);
}

struct SystemClockPageAllocator;

impl ClockPageAllocator for SystemClockPageAllocator {
    fn allocate_frame(&mut self) -> Option<PhysAddr> {
        unsafe { crate::arch::mm::LockedFrameAllocator.allocate_one() }
    }

    fn map_frame(&mut self, phys: PhysAddr) -> Option<VirtAddr> {
        unsafe { MMArch::phys_2_virt(phys) }
    }

    fn clear_page(&mut self, virt: VirtAddr) {
        unsafe { MMArch::write_bytes(virt, 0, MMArch::PAGE_SIZE) };
    }

    fn release_frame(&mut self, phys: PhysAddr) {
        unsafe { crate::arch::mm::LockedFrameAllocator.free_one(phys) };
    }
}

fn alloc_clock_page_with<A: ClockPageAllocator>(
    allocator: &mut A,
) -> Result<KvmClockPage, SystemError> {
    let phys = allocator.allocate_frame().ok_or(SystemError::ENOMEM)?;
    let Some(virt) = allocator.map_frame(phys) else {
        allocator.release_frame(phys);
        return Err(SystemError::EINVAL);
    };
    allocator.clear_page(virt);
    Ok(KvmClockPage { phys, virt })
}

fn release_clock_page_with<A: ClockPageAllocator>(allocator: &mut A, page: KvmClockPage) {
    allocator.release_frame(page.phys);
}

fn allocate_missing_pages<A: ClockPageAllocator>(
    missing_cpus: &[ProcessorId],
    allocator: &mut A,
) -> Result<Vec<(ProcessorId, KvmClockPage)>, SystemError> {
    let mut staged = Vec::with_capacity(missing_cpus.len());
    for &cpu_id in missing_cpus {
        match alloc_clock_page_with(allocator) {
            Ok(page) => staged.push((cpu_id, page)),
            Err(error) => {
                for (_, page) in staged.drain(..) {
                    release_clock_page_with(allocator, page);
                }
                return Err(error);
            }
        }
    }
    Ok(staged)
}

fn alloc_clock_page() -> Result<KvmClockPage, SystemError> {
    alloc_clock_page_with(&mut SystemClockPageAllocator)
}

fn ensure_clock_page_for_cpu() -> Result<(KvmClockPage, bool), SystemError> {
    ensure_kvm_clock_pages();
    let cpu_id = smp_get_processor_id();
    let pages = kvm_clock_pages();

    let page = unsafe { pages.force_get_mut(cpu_id) };
    if page.is_valid() {
        return Ok((*page, false));
    }

    let new_page = alloc_clock_page()?;
    *page = new_page;
    Ok((new_page, true))
}

fn prepare_clock_pages_for_present_cpus() -> Result<Vec<ProcessorId>, SystemError> {
    ensure_kvm_clock_pages();
    let pages = kvm_clock_pages();
    let mut missing = Vec::new();
    for cpu_id in smp_cpu_manager().present_cpus().iter_cpu() {
        let slot = unsafe { pages.force_get_mut(cpu_id) };
        if !slot.is_valid() {
            missing.push(cpu_id);
        }
    }

    // Allocate into local staging first. No real per-CPU slot is changed until
    // every allocation and mapping has succeeded.
    let staged = allocate_missing_pages(&missing, &mut SystemClockPageAllocator)?;
    let mut committed = Vec::with_capacity(staged.len());
    for (cpu_id, page) in staged {
        let slot = unsafe { pages.force_get_mut(cpu_id) };
        debug_assert!(!slot.is_valid());
        *slot = page;
        committed.push(cpu_id);
    }
    Ok(committed)
}

fn rollback_clock_pages(cpu_ids: &[ProcessorId]) {
    let pages = kvm_clock_pages();
    let mut allocator = SystemClockPageAllocator;
    for &cpu_id in cpu_ids.iter().rev() {
        let slot = unsafe { pages.force_get_mut(cpu_id) };
        if slot.is_valid() {
            let page = *slot;
            *slot = KvmClockPage::empty();
            release_clock_page_with(&mut allocator, page);
        }
    }
}

#[inline]
fn with_pvti<T>(cpu: ProcessorId, read: impl FnOnce(&PvclockVsyscallTimeInfo) -> T) -> Option<T> {
    let page = unsafe { kvm_clock_pages().force_get(cpu) };
    if !page.is_valid() {
        return None;
    }

    // SAFETY: registration uses a page-aligned, directly mapped frame. Boot
    // rollback only releases staged pages after synchronous reads finish.
    // Published pages stay mapped. No page borrow escapes the callback.
    let ptr = page.virt.data() as *const PvclockVsyscallTimeInfo;
    Some(read(unsafe { &*ptr }))
}

fn this_cpu_tsc_khz() -> Option<u64> {
    with_pvti(smp_get_processor_id(), pvclock::pvclock_tsc_khz).flatten()
}

fn write_system_time_msr(value: u64) -> bool {
    let msr = MSR_KVM_SYSTEM_TIME.load(Ordering::SeqCst);
    msr != 0 && unsafe { kvm_para::try_write_pv_msr(msr, value) }
}

fn clear_system_time_msr() {
    let msr = MSR_KVM_SYSTEM_TIME.load(Ordering::SeqCst);
    assert_ne!(msr, 0);
    unsafe { kvm_para::clear_pv_msr(msr) };
}

#[inline]
fn read_cpu_clock(cpu: ProcessorId, mode: u8) -> Option<pvclock::PvclockSample> {
    with_pvti(cpu, |page| {
        pvclock::pvclock_clocksource_read_nowd(page, mode == REGISTERED_LFENCE)
    })
}

fn kvm_clock_read() -> Option<u64> {
    local_clock_read::<false>().map(|sample| sample.ns)
}

#[cfg(not(feature = "pvm"))]
pub(crate) fn snapshot_read() -> Option<pvclock::PvclockSample> {
    if !KVM_CLOCK_READY.load(Ordering::Acquire) || REQUIRE_TIMEKEEPER_LOCK.load(Ordering::Acquire) {
        return None;
    }
    let now = local_clock_read::<true>()?;
    (!REQUIRE_TIMEKEEPER_LOCK.load(Ordering::Acquire)).then_some(now)
}

fn local_clock_read<const SNAPSHOT: bool>() -> Option<pvclock::PvclockSample> {
    use crate::{arch::CurrentIrqArch, exception::InterruptArch};

    // With local IRQs off, the CPU lookup and pvclock retry loop cannot
    // migrate. Keep both inside the selected protection interval.
    let _guard =
        (cfg!(feature = "pvm") || CurrentIrqArch::is_irq_enabled()).then(PreemptGuard::new);
    compiler_fence(Ordering::SeqCst);
    let cpu = smp_get_processor_id();
    // Clocksource registration itself can read the page before publication.
    let mode = KVM_CLOCK_MODE[cpu.data() as usize].load(Ordering::Acquire);
    if SNAPSHOT && mode != REGISTERED_LFENCE {
        return None;
    }
    let now = read_cpu_clock(cpu, mode);
    compiler_fence(Ordering::SeqCst);
    now
}

/// Scheduler-only nanosecond read, independent of clocksource selection.
///
/// The caller keeps IRQs disabled through both this read and its local clock
/// update. Successful registration is permanent, so an initialized CPU cannot
/// silently fall back to a different raw clock epoch.
/// Use the CPU sampled with IRQs off, even when updating a remote clock.
pub(crate) fn sched_clock_read(local_cpu: ProcessorId) -> Option<u64> {
    use crate::{arch::CurrentIrqArch, exception::InterruptArch};

    debug_assert!(!CurrentIrqArch::is_irq_enabled());
    if !KVM_CLOCK_READY.load(Ordering::Acquire) {
        return None;
    }
    debug_assert_eq!(local_cpu, smp_get_processor_id());
    let mode = KVM_CLOCK_MODE[local_cpu.data() as usize].load(Ordering::Acquire);
    if mode == UNREGISTERED {
        return None;
    }
    let now = read_cpu_clock(local_cpu, mode);
    Some(
        now.expect("registered kvm-clock CPU lost its pvclock page")
            .ns,
    )
}

/// Stop host writes before this CPU terminates or old kernel RAM is reused.
/// The caller has IRQs disabled and must not resume ordinary kernel execution.
pub(crate) fn shutdown_current_cpu() {
    let mode = &KVM_CLOCK_MODE[smp_get_processor_id().data() as usize];
    if mode.load(Ordering::Acquire) != UNREGISTERED {
        clear_system_time_msr();
        mode.store(UNREGISTERED, Ordering::Release);
    }
}

// KVM retains the GPA. Alignment keeps the 12-byte ABI record within one page.
#[repr(align(16))]
struct SharedWallClock(UnsafeCell<PvclockWallClock>);

// SAFETY: only the BSP issues the wall-clock MSR write, once during boot.
// The record has static storage and is accessed through volatile raw reads.
unsafe impl Sync for SharedWallClock {}

static BOOT_WALL_CLOCK: SharedWallClock = SharedWallClock(UnsafeCell::new(PvclockWallClock {
    version: 0,
    sec: 0,
    nsec: u32::MAX,
}));

/// Seed realtime once the boot timekeeper is using its selected clocksource.
pub(crate) fn init_boot_wall_clock() {
    if !KVM_CLOCK_READY.load(Ordering::Acquire) {
        return;
    }
    if let Some((_, msr)) = kvm_para::kvm_clock_msrs() {
        if read_wall_clock(msr)
            .and_then(|time| do_settimeofday64(time).ok())
            .is_none()
        {
            warn!("kvm-clock: boot wall clock unavailable");
        }
    }
}

fn read_wall_clock(msr: u32) -> Option<PosixTimeSpec> {
    let record = BOOT_WALL_CLOCK.0.get();
    // SAFETY: the static record resides in directly mapped kernel memory.
    let phys = unsafe { MMArch::virt_2_phys(VirtAddr::new(record as usize)) }?;
    // SAFETY: the advertised wall-clock MSR takes an aligned GPA. KVM
    // publishes the boot epoch synchronously when this MSR is written.
    let (sec, nsec) = unsafe {
        if !kvm_para::try_write_pv_msr(msr, phys.data() as u64) {
            return None;
        }
        let version = (&raw const (*record).version).read_volatile();
        fence(Ordering::Acquire);
        let sec = (&raw const (*record).sec).read_volatile();
        let nsec = (&raw const (*record).nsec).read_volatile();
        fence(Ordering::Acquire);
        if version & 1 != 0 || version != (&raw const (*record).version).read_volatile() {
            return None;
        }
        (sec, nsec)
    };
    if nsec >= NSEC_PER_SEC {
        return None;
    }
    let epoch = u64::from(sec) * NSEC_PER_SEC as u64 + u64::from(nsec);
    Some(PosixTimeSpec::from_ns(
        epoch.checked_add(kvm_clock_read()?)?,
    ))
}

pub fn kvmclock_init() -> bool {
    if KVM_CLOCK_READY.load(Ordering::SeqCst) {
        return true;
    }

    if !kvm_para::kvm_para_available() {
        return false;
    }

    let Some((system_time, _)) = kvm_para::kvm_clock_msrs() else {
        return false;
    };
    MSR_KVM_SYSTEM_TIME.store(system_time, Ordering::SeqCst);

    let mut committed_pages = match prepare_clock_pages_for_present_cpus() {
        Ok(committed) => committed,
        Err(e) => {
            warn!("kvm-clock: prealloc pvclock pages failed: {:?}", e);
            return false;
        }
    };
    let (page, newly_allocated) = match ensure_clock_page_for_cpu() {
        Ok(result) => result,
        Err(e) => {
            warn!("kvm-clock: alloc clock page failed: {:?}", e);
            rollback_clock_pages(&committed_pages);
            return false;
        }
    };
    if newly_allocated {
        committed_pages.push(smp_get_processor_id());
    }

    if !write_system_time_msr(page.phys.data() as u64 | 1) {
        warn!("kvm-clock: system time MSR registration rejected");
        rollback_clock_pages(&committed_pages);
        return false;
    }

    #[cfg(feature = "pvm")]
    let tsc_khz = {
        let Some(tsc_khz) = this_cpu_tsc_khz() else {
            warn!("kvm-clock: no valid initial pvclock sample");
            clear_system_time_msr();
            rollback_clock_pages(&committed_pages);
            return false;
        };
        Some(tsc_khz)
    };

    if kvm_para::kvm_para_has_feature(kvm_para::KVM_FEATURE_CLOCKSOURCE_STABLE_BIT) {
        pvclock::pvclock_set_flags(PVCLOCK_TSC_STABLE_BIT);
    }
    let kvm_clock = KvmClock::new();
    let clock = kvm_clock.clone() as Arc<dyn Clocksource>;
    if let Err(e) = clock.register(1, NSEC_PER_SEC) {
        warn!("kvm-clock: register failed: {:?}", e);
        clear_system_time_msr();
        rollback_clock_pages(&committed_pages);
        return false;
    }

    publish_registration(smp_get_processor_id());
    KVM_CLOCK_READY.store(true, Ordering::Release);

    #[cfg(not(feature = "pvm"))]
    let tsc_khz = this_cpu_tsc_khz();
    if let Some(tsc_khz) = tsc_khz {
        TSCManager::set_khz_from_kvm(tsc_khz);
    }

    info!("kvm-clock: registered");
    true
}

pub fn kvmclock_init_secondary() -> Result<(), SystemError> {
    if !KVM_CLOCK_READY.load(Ordering::SeqCst) {
        return Ok(());
    }

    let cpu_id = smp_get_processor_id();
    let page = unsafe { *kvm_clock_pages().force_get(cpu_id) };
    if !page.is_valid() {
        return Err(SystemError::ENODEV);
    }

    if !write_system_time_msr(page.phys.data() as u64 | 1) {
        return Err(SystemError::EIO);
    }
    #[cfg(feature = "pvm")]
    if this_cpu_tsc_khz().is_none() {
        clear_system_time_msr();
        return Err(SystemError::EIO);
    }
    publish_registration(cpu_id);
    Ok(())
}

#[path = "kvm_clock_selftest.rs"]
mod selftest;

pub(crate) use selftest::run_kvm_clock_allocator_selftests;
