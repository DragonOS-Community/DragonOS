//! x86-64 runtime text patching.
//!
//! All maskable remote CPUs are parked before the first byte of a five-byte
//! jump instruction is changed. Writes use two reserved RW+NX, non-global
//! fixmap slots; the executable mapping remains read-only.

use alloc::{boxed::Box, sync::Arc, vec::Vec};
use core::{
    arch::x86_64::{__cpuid, _rdtsc},
    sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering},
};

use crate::arch::MMArch;
use crate::{
    arch::{driver::tsc::TSCManager, mm::X86_64MMArch, CurrentIrqArch},
    exception::{bottom_half::local_bh_disable, InterruptArch},
    libs::{spinlock::SpinLock, wait_queue::Waker},
    mm::{
        kernel_mapper::KernelMapper,
        page::{EntryFlags, PageEntry, PageTable},
        tlb::service_pending_inbound_flush,
        MemoryManagementArch, PageTableKind, PhysAddr, VirtAddr,
    },
    process::{
        kthread::{KernelThreadClosure, KernelThreadMechanism},
        preempt::PreemptGuard,
        ProcessManager,
    },
    smp::{
        core::smp_get_processor_id,
        cpu::{smp_cpu_manager, ProcessorId},
    },
    text_patch::{PreparedTextPatch, TextPatchError},
};

const STATE_REQUESTED: u64 = 1;
const STATE_PARKED: u64 = 2;
const STATE_SYNCED: u64 = 3;
const STATE_RELEASED: u64 = 4;
const STATE_CANCELLED: u64 = 5;
const STATE_PREPARED: u64 = 6;
const STATE_IRQ_OFF: u64 = 7;

const PHASE_PREPARE: u64 = 0;
const PHASE_PARK: u64 = 1;
const PHASE_SYNC: u64 = 2;
const PHASE_RELEASE: u64 = 3;
const PHASE_CANCEL: u64 = 4;
const PHASE_DISABLE_IRQ: u64 = 5;

const STATE_BITS: u32 = 3;
const PARK_TIMEOUT_MS: u64 = 1_000;

static GENERATION: AtomicU64 = AtomicU64::new(0);
static PHASE: AtomicU64 = AtomicU64::new(0);
static MAILBOX: [AtomicU64; crate::mm::percpu::PerCpu::MAX_CPU_NUM as usize] =
    [const { AtomicU64::new(0) }; crate::mm::percpu::PerCpu::MAX_CPU_NUM as usize];
static DOORBELL: [SpinLock<Option<Arc<Waker>>>; crate::mm::percpu::PerCpu::MAX_CPU_NUM as usize] =
    [const { SpinLock::new(None) }; crate::mm::percpu::PerCpu::MAX_CPU_NUM as usize];
// Only used to retire workers when boot admission fails, before the backend is Live.
static RETIRE: AtomicBool = AtomicBool::new(false);
static ALIAS_PTE: [AtomicUsize; 2] = [const { AtomicUsize::new(0) }; 2];

#[inline]
const fn tagged(generation: u64, value: u64) -> u64 {
    (generation << STATE_BITS) | value
}

#[inline]
fn tag_generation(value: u64) -> u64 {
    value >> STATE_BITS
}

#[inline]
fn tag_value(value: u64) -> u64 {
    value & ((1 << STATE_BITS) - 1)
}

#[inline]
fn serialize_core() {
    // SAFETY: CPUID is available in long mode and is the architectural serializing
    // instruction Linux uses for `sync_core()` on ordinary x86 CPUs.
    __cpuid(0);
}

#[inline]
fn alias(index: usize) -> VirtAddr {
    debug_assert!(index < MMArch::FIXMAP_RESERVED_TOP_PAGES);
    let offset = (MMArch::FIXMAP_RESERVED_TOP_PAGES - index) * MMArch::PAGE_SIZE;
    VirtAddr::new(MMArch::fixmap_range().end - offset)
}

fn alias_flags() -> EntryFlags<MMArch> {
    EntryFlags::new()
        .set_user(false)
        .set_write(true)
        .set_execute(false)
        .set_page_global(false)
}

/// Prepare the two permanent page-table paths and prove the executable mapping
/// is RX before making the backend visible to consumers.
pub(crate) fn init() -> Result<(), TextPatchError> {
    let has_tsc = raw_cpuid::CpuId::new()
        .get_feature_info()
        .is_some_and(|features| features.has_tsc());
    if X86_64MMArch::is_xd_reserved() || !has_tsc || TSCManager::tsc_khz() == 0 {
        return Err(TextPatchError::Unavailable);
    }

    extern "C" {
        fn _text();
    }
    let text_page = VirtAddr::new((_text as *const () as usize) & MMArch::PAGE_MASK);
    let _preempt = PreemptGuard::new();
    let mut mapper = KernelMapper::lock();
    let mapper_mut = mapper.as_mut().ok_or(TextPatchError::Architecture)?;
    let (text_phys, text_flags) = mapper_mut
        .translate(text_page)
        .ok_or(TextPatchError::Architecture)?;
    if text_flags.has_write() || !text_flags.has_execute() {
        return Err(TextPatchError::Unavailable);
    }

    for (slot, alias_pte) in ALIAS_PTE.iter().enumerate() {
        if mapper_mut.translate(alias(slot)).is_some() {
            return Err(TextPatchError::Architecture);
        }
        let flush = unsafe { mapper_mut.map_phys(alias(slot), text_phys, alias_flags()) }
            .ok_or(TextPatchError::Architecture)?;
        flush.flush();
        let (_, flags, flush) = unsafe { mapper_mut.unmap_phys_preserve_tables(alias(slot)) }
            .ok_or(TextPatchError::Architecture)?;
        if !flags.has_write() || flags.has_execute() {
            return Err(TextPatchError::Architecture);
        }
        flush.flush();
        let pte = alias_leaf_pte(alias(slot)).ok_or(TextPatchError::Architecture)?;
        if unsafe { MMArch::read::<usize>(pte) } != 0 {
            return Err(TextPatchError::Architecture);
        }
        alias_pte.store(pte.data(), Ordering::Release);
    }
    drop(mapper);
    drop(_preempt);

    let mut workers = Vec::new();
    let result = (|| {
        for cpu in smp_cpu_manager()
            .present_cpus()
            .iter_cpu()
            .filter(|cpu| smp_cpu_manager().is_online_cpu(*cpu))
        {
            let entry = KernelThreadClosure::EmptyClosure((Box::new(move || stopper(cpu)), ()));
            let worker =
                KernelThreadMechanism::create_stopper_on_cpu(entry, "text-patch".into(), cpu)
                    .ok_or(TextPatchError::Unavailable)?;
            workers.push((cpu, worker.clone()));
            let waker = Waker::try_new_for(&worker).map_err(|_| TextPatchError::Unavailable)?;
            *DOORBELL[cpu.data() as usize].lock_irqsave() = Some(waker);
            ProcessManager::wakeup(&worker).map_err(|_| TextPatchError::Unavailable)?;
        }
        rendezvous_probe()
    })();
    if result.is_err() {
        RETIRE.store(true, Ordering::Release);
        for (cpu, _) in &workers {
            let waker = DOORBELL[cpu.data() as usize].lock_irqsave().clone();
            if let Some(waker) = waker {
                waker.wake();
            }
        }
        for (cpu, worker) in workers {
            KernelThreadMechanism::stop(&worker).expect("text patch worker must exit");
            DOORBELL[cpu.data() as usize].lock_irqsave().take();
        }
    }
    result
}

struct PhysicalPatch<'a> {
    patch: &'a PreparedTextPatch,
    first_page: PhysAddr,
    second_page: Option<PhysAddr>,
}

pub(crate) fn commit(patches: &[PreparedTextPatch]) -> Result<(), TextPatchError> {
    let mut physical = Vec::with_capacity(patches.len());
    let _bh = local_bh_disable();
    let targets = online_remote_cpus();
    {
        let mut mapper = KernelMapper::lock();
        let mapper_mut = mapper.as_mut().ok_or(TextPatchError::Architecture)?;
        for patch in patches {
            if patch.replacement().len() != 5 {
                return Err(TextPatchError::InvalidLength);
            }
            let start = patch.target().data();
            let first_va = VirtAddr::new(start & MMArch::PAGE_MASK);
            let (first_page, first_flags) = mapper_mut
                .translate(first_va)
                .ok_or(TextPatchError::InvalidTarget)?;
            validate_text_page_flags(first_flags)?;
            let crosses_page =
                (start & MMArch::PAGE_OFFSET_MASK) + patch.replacement().len() > MMArch::PAGE_SIZE;
            let second_page = if crosses_page {
                let (page, flags) = mapper_mut
                    .translate(first_va + MMArch::PAGE_SIZE)
                    .ok_or(TextPatchError::InvalidTarget)?;
                validate_text_page_flags(flags)?;
                Some(page)
            } else {
                None
            };
            physical.push(PhysicalPatch {
                patch,
                first_page,
                second_page,
            });
        }
    }
    if !alias_slots_empty() {
        return Err(TextPatchError::Architecture);
    }

    let generation = prepare_rendezvous(&targets, None)?;
    let irq_guard = unsafe { CurrentIrqArch::save_and_disable_irq() };
    park_rendezvous(generation, &targets);

    // Commit point: no recoverable operation follows. Parent page tables and
    // physical translations were prepared while remote CPUs were still running.
    for item in &physical {
        unsafe { write_via_alias(item) };
    }
    serialize_core();
    finish_rendezvous(generation, &targets);
    drop(irq_guard);
    Ok(())
}

fn rendezvous_probe() -> Result<(), TextPatchError> {
    let _bh = local_bh_disable();
    let targets = online_remote_cpus();
    let timeout_cycles = TSCManager::tsc_khz().saturating_mul(PARK_TIMEOUT_MS);
    let generation = prepare_rendezvous(&targets, Some(timeout_cycles))?;
    let irq_guard = unsafe { CurrentIrqArch::save_and_disable_irq() };
    park_rendezvous(generation, &targets);
    serialize_core();
    finish_rendezvous(generation, &targets);
    drop(irq_guard);
    Ok(())
}

fn online_remote_cpus() -> Vec<ProcessorId> {
    let current = smp_get_processor_id();
    smp_cpu_manager()
        .present_cpus()
        .iter_cpu()
        .filter(|cpu| *cpu != current && smp_cpu_manager().is_online_cpu(*cpu))
        .collect()
}

fn prepare_rendezvous(
    targets: &[ProcessorId],
    timeout_cycles: Option<u64>,
) -> Result<u64, TextPatchError> {
    let generation = GENERATION.fetch_add(1, Ordering::Relaxed).wrapping_add(1);
    PHASE.store(tagged(generation, PHASE_PREPARE), Ordering::Release);
    for cpu in targets {
        MAILBOX[cpu.data() as usize].store(tagged(generation, STATE_REQUESTED), Ordering::Release);
    }
    for cpu in targets {
        let waker = worker_waker(*cpu);
        waker.wake();
    }

    let start = unsafe { _rdtsc() };
    loop {
        if targets.iter().all(|cpu| {
            MAILBOX[cpu.data() as usize].load(Ordering::Acquire)
                == tagged(generation, STATE_PREPARED)
        }) {
            return Ok(generation);
        }
        if timeout_cycles.is_some_and(|timeout| unsafe { _rdtsc() }.wrapping_sub(start) > timeout) {
            abort_rendezvous(generation, targets);
            return Err(TextPatchError::RendezvousTimeout);
        }
        core::hint::spin_loop();
    }
}

fn park_rendezvous(generation: u64, targets: &[ProcessorId]) {
    // A hard IRQ just before a peer disables interrupts can drop the last
    // task reference and synchronously invalidate its kernel stack mapping.
    // Drain inbound shootdowns until all peers have left such handlers.
    PHASE.store(tagged(generation, PHASE_DISABLE_IRQ), Ordering::Release);
    while !targets.iter().all(|cpu| {
        MAILBOX[cpu.data() as usize].load(Ordering::Acquire) == tagged(generation, STATE_IRQ_OFF)
    }) {
        service_pending_inbound_flush();
        core::hint::spin_loop();
    }
    // PARKED acknowledges that even the last in-flight drain has returned.

    PHASE.store(tagged(generation, PHASE_PARK), Ordering::Release);
    while !targets.iter().all(|cpu| {
        MAILBOX[cpu.data() as usize].load(Ordering::Acquire) == tagged(generation, STATE_PARKED)
    }) {
        core::hint::spin_loop();
    }
}

fn abort_rendezvous(generation: u64, targets: &[ProcessorId]) {
    PHASE.store(tagged(generation, PHASE_CANCEL), Ordering::Release);
    for cpu in targets {
        let mailbox = &MAILBOX[cpu.data() as usize];
        let _ = mailbox.compare_exchange(
            tagged(generation, STATE_REQUESTED),
            tagged(generation, STATE_CANCELLED),
            Ordering::AcqRel,
            Ordering::Acquire,
        );
    }
    while !targets.iter().all(|cpu| {
        let state = MAILBOX[cpu.data() as usize].load(Ordering::Acquire);
        tag_generation(state) == generation
            && matches!(tag_value(state), STATE_CANCELLED | STATE_RELEASED)
    }) {
        core::hint::spin_loop();
    }
}

fn finish_rendezvous(generation: u64, targets: &[ProcessorId]) {
    PHASE.store(tagged(generation, PHASE_SYNC), Ordering::Release);
    while !targets.iter().all(|cpu| {
        MAILBOX[cpu.data() as usize].load(Ordering::Acquire) == tagged(generation, STATE_SYNCED)
    }) {
        core::hint::spin_loop();
    }
    PHASE.store(tagged(generation, PHASE_RELEASE), Ordering::Release);
    while !targets.iter().all(|cpu| {
        MAILBOX[cpu.data() as usize].load(Ordering::Acquire) == tagged(generation, STATE_RELEASED)
    }) {
        core::hint::spin_loop();
    }
}

unsafe fn write_via_alias(item: &PhysicalPatch<'_>) {
    unsafe { set_alias_pte(0, PageEntry::new(item.first_page, alias_flags())) };
    if let Some(second) = item.second_page {
        unsafe { set_alias_pte(1, PageEntry::new(second, alias_flags())) };
    }

    let offset = item.patch.target().data() & MMArch::PAGE_OFFSET_MASK;
    let destination = (alias(0).data() + offset) as *mut u8;
    unsafe {
        core::ptr::copy_nonoverlapping(
            item.patch.replacement().as_ptr(),
            destination,
            item.patch.replacement().len(),
        );
    }
    core::sync::atomic::fence(Ordering::SeqCst);
    let written = unsafe {
        core::slice::from_raw_parts(destination.cast_const(), item.patch.replacement().len())
    };
    if written != item.patch.replacement() {
        fatal_after_commit();
    }

    unsafe { clear_alias_pte(0) };
    if item.second_page.is_some() {
        unsafe { clear_alias_pte(1) };
    }
}

fn validate_text_page_flags(flags: EntryFlags<MMArch>) -> Result<(), TextPatchError> {
    if flags.has_write() || !flags.has_execute() {
        return Err(TextPatchError::Architecture);
    }
    Ok(())
}

fn alias_leaf_pte(virt: VirtAddr) -> Option<VirtAddr> {
    let mut table = unsafe { PageTable::<MMArch>::top_level_table(PageTableKind::Kernel) };
    while table.level() > 0 {
        let index = table.index_of(virt)?;
        let entry = unsafe { table.entry(index)? };
        if !entry.present() || MMArch::entry_is_leaf(table.level(), entry.flags().data()) {
            return None;
        }
        table = unsafe { table.next_level_table(index)? };
    }
    unsafe { table.entry_virt(table.index_of(virt)?) }
}

fn alias_pte(index: usize) -> VirtAddr {
    let address = ALIAS_PTE[index].load(Ordering::Acquire);
    if address == 0 {
        fatal_after_commit();
    }
    VirtAddr::new(address)
}

fn alias_slots_empty() -> bool {
    (0..2).all(|index| {
        let address = ALIAS_PTE[index].load(Ordering::Acquire);
        address != 0 && unsafe { MMArch::read::<usize>(VirtAddr::new(address)) } == 0
    })
}

unsafe fn set_alias_pte(index: usize, entry: PageEntry<MMArch>) {
    let pte = alias_pte(index);
    if unsafe { MMArch::read::<usize>(pte) } != 0 {
        fatal_after_commit();
    }
    unsafe { MMArch::write::<usize>(pte, entry.data()) };
    core::sync::atomic::fence(Ordering::SeqCst);
    unsafe { MMArch::invalidate_page(alias(index)) };
}

unsafe fn clear_alias_pte(index: usize) {
    let pte = alias_pte(index);
    let entry = PageEntry::<MMArch>::from_usize(unsafe { MMArch::read::<usize>(pte) });
    let flags = entry.flags();
    if entry.address().is_err() || !flags.has_write() || flags.has_execute() {
        fatal_after_commit();
    }
    unsafe { MMArch::write::<usize>(pte, 0) };
    core::sync::atomic::fence(Ordering::SeqCst);
    unsafe { MMArch::invalidate_page(alias(index)) };
    if unsafe { MMArch::read::<usize>(pte) } != 0 {
        fatal_after_commit();
    }
}

#[cold]
fn fatal_after_commit() -> ! {
    loop {
        unsafe { core::arch::asm!("cli; hlt", options(nomem, nostack)) };
    }
}

#[cfg(feature = "static_keys_lock_test")]
pub(crate) fn stop_requested_for_test(cpu: ProcessorId) -> bool {
    tag_value(MAILBOX[cpu.data() as usize].load(Ordering::Acquire)) == STATE_REQUESTED
}

fn worker_waker(cpu: ProcessorId) -> Arc<Waker> {
    DOORBELL[cpu.data() as usize]
        .lock_irqsave()
        .as_ref()
        .expect("online CPU has a text patch worker")
        .clone()
}

fn stopper(cpu: ProcessorId) -> i32 {
    let waker = worker_waker(cpu);
    while !RETIRE.load(Ordering::Acquire) {
        participate(cpu);
        waker.wait_current_idle().expect("bound text patch worker");
    }
    0
}

/// Entered on the bound stopper stack, after the scheduler and wait queue
/// have dropped their locks. Hard IRQs can acknowledge inbound IPIs until
/// every CPU is ready. Keep softirq callbacks out of the transition: a timer
/// callback dropping the last task reference can require a remote TLB flush.
#[unsafe(link_section = ".text.no_patch")]
fn participate(cpu: ProcessorId) {
    let _bh = local_bh_disable();
    let mailbox = &MAILBOX[cpu.data() as usize];
    let requested = mailbox.load(Ordering::Acquire);
    if tag_value(requested) != STATE_REQUESTED {
        return;
    }
    let generation = tag_generation(requested);
    if mailbox
        .compare_exchange(
            requested,
            tagged(generation, STATE_PREPARED),
            Ordering::AcqRel,
            Ordering::Acquire,
        )
        .is_err()
    {
        return;
    }

    loop {
        match PHASE.load(Ordering::Acquire) {
            phase if phase == tagged(generation, PHASE_DISABLE_IRQ) => break,
            phase if phase == tagged(generation, PHASE_CANCEL) => {
                mailbox.store(tagged(generation, STATE_CANCELLED), Ordering::Release);
                return;
            }
            _ => core::hint::spin_loop(),
        }
    }
    let _irq = unsafe { CurrentIrqArch::save_and_disable_irq() };
    #[cfg(feature = "static_keys_lock_test")]
    crate::debug::jump_label::lock_test::before_irq_off_ack(cpu, || {
        MAILBOX
            .iter()
            .any(|peer| peer.load(Ordering::Acquire) == tagged(generation, STATE_IRQ_OFF))
    });
    mailbox.store(tagged(generation, STATE_IRQ_OFF), Ordering::Release);
    while PHASE.load(Ordering::Acquire) != tagged(generation, PHASE_PARK) {
        service_pending_inbound_flush();
        core::hint::spin_loop();
    }
    mailbox.store(tagged(generation, STATE_PARKED), Ordering::Release);
    while PHASE.load(Ordering::Acquire) != tagged(generation, PHASE_SYNC) {
        core::hint::spin_loop();
    }
    serialize_core();
    mailbox.store(tagged(generation, STATE_SYNCED), Ordering::Release);

    loop {
        let phase = PHASE.load(Ordering::Acquire);
        if tag_generation(phase) == generation && tag_value(phase) == PHASE_RELEASE {
            mailbox.store(tagged(generation, STATE_RELEASED), Ordering::Release);
            return;
        }
        core::hint::spin_loop();
    }
}
