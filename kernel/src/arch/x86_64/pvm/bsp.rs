use core::{
    ptr::{addr_of, addr_of_mut},
    sync::atomic::{AtomicU8, AtomicUsize, Ordering},
};

use crate::{
    arch::{
        fpu::FpState,
        x86_64::mm::{set_inner_allocator, LockedFrameAllocator},
        CurrentIrqArch, CurrentSMPArch, CurrentSchedArch, MMArch,
    },
    driver::serial::serial_early_init,
    exception::{bottom_half::irq_bottom_half_init, init::irq_init, InterruptArch},
    init::{
        boot::{BootParams, BootloaderAcpiArg},
        boot_params,
        cmdline::kenrel_cmdline_param_manager,
        init::{init_bootstrap_task, init_kernel_services, init_platform_after_mm},
    },
    libs::{lib_ui::screen_manager::scm_init, printk::early_init_logging},
    mm::{
        allocator::{
            buddy::BuddyAllocator,
            page_frame::{FrameAllocator, PageFrameCount},
        },
        memblock::{
            mem_block_manager, MemoryAreaAttr, INITIAL_MEMORY_REGIONS_NUM, PVM_MAX_BOOT_MODULES,
            PVM_MAX_BOOT_RESERVATIONS,
        },
        page::PageMapper,
        MemoryManagementArch, PageTableKind, PhysAddr, PhysMemoryArea, VirtAddr,
    },
    process::{preempt::PageFaultDisabledGuard, KernelStack, ProcessManager},
    sched::SchedArch,
    smp::{early_smp_init, SMPArch},
    time::{
        clocksource::clocksource_boot_finish, timekeeping::timekeeping_init, timer::timer_init,
    },
};

use super::super::init::pvh::{
    param::{HvmMemmapTableEntry, HvmStartInfo},
    register_pvm_pvh,
};
use super::{
    ap,
    boot_allocator::BootFrames,
    boot_memory::{split_ram, BootReservations},
    boot_paging::{ArenaTables, DirectArena},
    boot_reader::{
        fixmap_leaf_address, read_command_line, read_phys, read_start_info, visit_module_payloads,
        BootMemoryMap, PAGE_SIZE,
    },
    direct_map::{build_roots, pin_kernel_slots, ArenaFrames, BootRoots, DirectTables},
    event, io_permissions,
    layout::RuntimeLayout,
    memory::{self, BootMemory},
    mmu::{load_roots, publish_boot_roots},
    pvcs::{register_early_event_entry, PvcsGpa, PvcsPage},
    range::LinearRange,
    serial, vcpu,
};

static TIMER_CHECK_REMAINING: AtomicU8 = AtomicU8::new(0);
static TIMER_EVENTS: AtomicUsize = AtomicUsize::new(0);

pub(in crate::arch::x86_64) fn note_timer_event() {
    if TIMER_CHECK_REMAINING.load(Ordering::Relaxed) != 0 {
        TIMER_EVENTS.fetch_add(1, Ordering::Relaxed);
    }
}

pub(in crate::arch::x86_64) unsafe fn idle_halt() {
    let remaining = TIMER_CHECK_REMAINING.load(Ordering::Relaxed);
    let before = TIMER_EVENTS.load(Ordering::Relaxed);
    super::hypercall::halt_with_interrupts();
    CurrentIrqArch::interrupt_disable();
    if remaining != 0 && TIMER_EVENTS.load(Ordering::Relaxed) != before {
        TIMER_CHECK_REMAINING.store(remaining - 1, Ordering::Relaxed);
        if remaining == 1 {
            serial::write(b"DRAGONOS_PVM_TIMER verified=repeated-apic-idle-wake\r\n");
        }
    }
}

core::arch::global_asm!(
    include_str!("bsp.S"),
    stack_align = const KernelStack::ALIGN,
    stack_size = const KernelStack::SIZE,
    options(att_syntax),
);

static mut ARENA_TABLES: ArenaTables = ArenaTables::zeroed();

extern "C" {
    static _end: u8;
    static pvm_boot_extent_base: u64;
    static pvm_bsp_stack_base: u8;
    fn pvm_bsp_event_base();
    fn pvm_bsp_event_rets();
    fn pvm_bsp_check_event();
}

struct PreparedMemory {
    roots: BootRoots,
    frame_pool: core::ops::Range<u64>,
    arena_start: u64,
    window: LinearRange,
}

#[no_mangle]
unsafe extern "C" fn pvm_bsp_main(
    start_info_gpa: u64,
    image_va: u64,
    image_gpa: u64,
    supervisor: u64,
    user: u64,
    range_msr: u64,
) -> ! {
    let memory = prepare_memory(
        start_info_gpa,
        image_va,
        image_gpa,
        supervisor,
        user,
        range_msr,
    );
    if init_buddy(memory.frame_pool, memory.arena_start).is_none() {
        reject(b"DRAGONOS_PVM reject-bsp-buddy\r\n");
    }
    if io_permissions::publish_user_subtree(memory.roots.user).is_none() {
        reject(b"DRAGONOS_PVM reject-io-permission-mapping\r\n");
    }
    let irq = CurrentIrqArch::save_and_disable_irq();
    let user = MMArch::table(PageTableKind::User);
    let supervisor = MMArch::table(PageTableKind::Kernel);
    drop(irq);
    if user.data() as u64 != memory.roots.user
        || supervisor.data() as u64 != memory.roots.supervisor
        || MMArch::initial_page_table() != supervisor
        || CurrentIrqArch::is_irq_enabled()
    {
        reject(b"DRAGONOS_PVM reject-bsp-root-state\r\n");
    }
    serial::write(b"DRAGONOS_PVM_RUNTIME_ROOTS verified=distinct-irq-masked\r\n");
    pvm_bsp_check_event();
    crate::mm::init::mm_init();
    serial::write(b"DRAGONOS_PVM_COMMON_MM_READY\r\n");
    serial_early_init().expect("PVM serial init failed");
    scm_init(false);
    early_init_logging();
    kenrel_cmdline_param_manager().early_init();
    init_platform_after_mm();
    crate::mm::early_ioremap::EarlyIoRemap::seal().expect("PVM early I/O mappings still active");
    serial::write(b"DRAGONOS_PVM_PLATFORM_READY\r\n");
    let params = boot_params().read();
    let boot_check = params
        .boot_cmdline_str()
        .split_ascii_whitespace()
        .any(|argument| argument == "pvm_boot_check=1");
    serial::write(b"DRAGONOS_PVM_BOOT_PARAMS cmdline-size=");
    serial::write_hex(params.boot_cmdline_str().len() as u64);
    serial::write(b" rsdp=");
    let rsdp = match params.acpi {
        BootloaderAcpiArg::Rsdp(address) => address.data() as u64,
        _ => 0,
    };
    serial::write_hex(rsdp);
    serial::write(b"\r\n");
    drop(params);

    FpState::init_xsave_support();
    init_bootstrap_task();
    let idle = ProcessManager::current_pcb();
    let idle_stack = idle.kernel_stack();
    if idle.raw_pid().data() != 0
        || idle_stack.start_address().data() != addr_of!(pvm_bsp_stack_base) as usize
        || MMArch::table(PageTableKind::Kernel).data() as u64 == memory.roots.supervisor
        || MMArch::table(PageTableKind::User).data() as u64 == memory.roots.user
        || CurrentIrqArch::is_irq_enabled()
    {
        reject(b"DRAGONOS_PVM reject-bootstrap-task\r\n");
    }
    drop(idle);
    if !event::init_supervisor() {
        reject(b"DRAGONOS_PVM reject-runtime-event-setup\r\n");
    }
    io_permissions::bind_virtual_tr();
    if boot_check {
        let mut byte = 0x5a;
        let remaining = {
            let _guard = PageFaultDisabledGuard::new();
            MMArch::copy_with_exception_table(&mut byte, 0x10000 as *const u8, 1)
        };
        if remaining != 1 || byte != 0x5a || CurrentIrqArch::is_irq_enabled() {
            reject(b"DRAGONOS_PVM reject-supervisor-fault-check\r\n");
        }
        serial::write(b"DRAGONOS_PVM_SUPERVISOR_FAULT verified=extable-rets-irq-masked\r\n");
    }
    serial::write(b"DRAGONOS_PVM_TASK_READY verified=idle-stack-paired-root-irq-masked\r\n");

    if early_smp_init().is_err()
        || irq_init().is_err()
        || CurrentSMPArch::prepare_cpus().is_err()
        || irq_bottom_half_init().is_err()
        || CurrentIrqArch::is_irq_enabled()
    {
        reject(b"DRAGONOS_PVM reject-irq-domain\r\n");
    }
    serial::write(b"DRAGONOS_PVM_IRQ_DOMAIN_READY verified=irq-masked\r\n");

    crate::process::pid::init_pid_limits();
    crate::filesystem::procfs::kmsg::kmsg_notification_init();

    timekeeping_init();
    timer_init();
    if crate::arch::init::setup_arch_post().is_err() {
        reject(b"DRAGONOS_PVM reject-clock-initialization\r\n");
    }
    clocksource_boot_finish();
    crate::driver::clocksource::kvm_clock::init_boot_wall_clock();
    crate::process::kthread::kthread_init();
    init_kernel_services();
    CurrentSchedArch::initial_setup_sched_local();
    if CurrentIrqArch::is_irq_enabled() {
        reject(b"DRAGONOS_PVM reject-clock-irq-state\r\n");
    }
    if boot_check {
        TIMER_CHECK_REMAINING.store(2, Ordering::Relaxed);
    }

    serial::write(b"DRAGONOS_PVM_BSP_READY image=");
    serial::write_hex(image_va);
    serial::write(b" range-start=");
    serial::write_hex(memory.window.start());
    serial::write(b" range-end=");
    serial::write_hex(memory.window.end());
    serial::write(b" supervisor=");
    serial::write_hex(memory.roots.supervisor);
    serial::write(b" start-info=");
    serial::write_hex(start_info_gpa);
    serial::write(b"\r\n");
    CurrentSchedArch::enable_sched_local();
    ProcessManager::arch_idle_func();
}

#[inline(never)]
unsafe fn prepare_memory(
    start_info_gpa: u64,
    image_va: u64,
    image_gpa: u64,
    supervisor: u64,
    user: u64,
    range_msr: u64,
) -> PreparedMemory {
    serial::init();
    let Ok(window) = LinearRange::for_four_levels(range_msr, 1) else {
        reject(b"DRAGONOS_PVM reject-bsp-window\r\n");
    };
    let Some(layout) = RuntimeLayout::new(&window, image_va..addr_of!(_end) as u64, image_gpa)
    else {
        reject(b"DRAGONOS_PVM reject-bsp-layout\r\n");
    };
    let Some(pvcs_gpa) = layout
        .image_gpa(
            addr_of_mut!((*vcpu::bsp()).pvcs) as u64,
            size_of::<PvcsPage>() as u64,
        )
        .and_then(PvcsGpa::new)
    else {
        reject(b"DRAGONOS_PVM reject-bsp-pvcs-gpa\r\n");
    };
    pvcs_gpa.register();
    if !pvcs_gpa.is_registered() {
        reject(b"DRAGONOS_PVM reject-bsp-pvcs-registration\r\n");
    }
    register_early_event_entry(
        pvm_bsp_event_base as *const () as u64,
        pvm_bsp_event_rets as *const () as u64,
    );

    if !load_roots(supervisor, user) {
        reject(b"DRAGONOS_PVM reject-bsp-root-switch\r\n");
    }
    pvm_bsp_check_event();
    if !vcpu::bind_bsp() {
        reject(b"DRAGONOS_PVM reject-bsp-supervisor-gs\r\n");
    }

    let read = |gpa, output: &mut [u8]| read_phys(layout.fixmap.start, gpa, output);
    let Some(start_info) = read_start_info(start_info_gpa, read) else {
        reject(b"DRAGONOS_PVM reject-bsp-start-info\r\n");
    };
    let direct_limit = layout.direct.end - layout.direct.start;
    let Some(memory_map) =
        BootMemoryMap::<INITIAL_MEMORY_REGIONS_NUM>::read(&start_info, direct_limit, read)
    else {
        reject(b"DRAGONOS_PVM reject-bsp-memmap\r\n");
    };
    let image_end = image_gpa + (addr_of!(_end) as u64 - image_va);
    let Some((regions, cmdline_len)) = publish_boot_memory(
        &start_info,
        start_info_gpa,
        pvm_boot_extent_base..image_end,
        &memory_map,
        read,
    ) else {
        reject(b"DRAGONOS_PVM reject-bsp-boot-memory\r\n");
    };
    let Some((_, arena)) = install_boot_arena(&layout, supervisor, user) else {
        reject(b"DRAGONOS_PVM reject-bsp-boot-arena\r\n");
    };
    serial::write(b"DRAGONOS_PVM_PVH version=");
    serial::write_hex(start_info.version as u64);
    serial::write(b" memmap-entries=");
    serial::write_hex(start_info.memmap_entries as u64);
    serial::write(b" normalized=");
    serial::write_hex(memory_map.entries().len() as u64);
    serial::write(b"\r\n");
    serial::write(b"DRAGONOS_PVM_MEMBLOCK regions=");
    serial::write_hex(regions as u64);
    serial::write(b" cmdline-size=");
    serial::write_hex(cmdline_len.saturating_sub(1) as u64);
    serial::write(b"\r\n");
    serial::write(b"DRAGONOS_PVM_ARENA base=");
    serial::write_hex(arena.physical.start);
    serial::write(b" end=");
    serial::write_hex(arena.physical.end);
    serial::write(b" verified=rw\r\n");
    let (roots, frame_pool) =
        finish_memory_handoff(&layout, supervisor, &arena, image_va, image_gpa);
    PreparedMemory {
        roots,
        frame_pool,
        arena_start: arena.physical.start,
        window,
    }
}

#[inline(never)]
unsafe fn finish_memory_handoff(
    layout: &RuntimeLayout,
    supervisor: u64,
    arena: &DirectArena,
    image_va: u64,
    image_gpa: u64,
) -> (BootRoots, core::ops::Range<u64>) {
    let Some(memory) = memory::prepare(
        layout.clone(),
        mem_block_manager().to_iter().filter_map(|region| {
            let start = region.base.data() as u64;
            let end = start + region.size as u64;
            if region.flags.is_empty() {
                return Some(start..end);
            }
            // The startup page is owned by the AP trampoline. Its direct
            // alias lets the BSP populate it without an early I/O remap.
            let sipi = ap::sipi_page()?.data() as u64;
            (start <= sipi && sipi < end).then_some(sipi..sipi + PAGE_SIZE as u64)
        }),
    ) else {
        reject(b"DRAGONOS_PVM reject-bsp-direct-ranges\r\n");
    };
    let Some((roots, consumed, probe)) = install_direct_map(memory, supervisor, arena) else {
        reject(b"DRAGONOS_PVM reject-bsp-direct-map\r\n");
    };
    serial::write(b"DRAGONOS_PVM_DIRECT pages=");
    serial::write_hex((consumed.end - consumed.start) / PAGE_SIZE as u64);
    serial::write(b" probe=");
    serial::write_hex(probe);
    serial::write(b" verified=rw\r\n");

    let probe_va = layout.direct.start + probe;
    serial::write(b"DRAGONOS_PVM_LAYOUT direct=");
    serial::write_hex(layout.direct.start);
    serial::write(b" fixmap=");
    serial::write_hex(layout.fixmap.start);
    serial::write(b" vmalloc=");
    serial::write_hex(layout.vmalloc.start);
    serial::write(b" mmio=");
    serial::write_hex(layout.mmio.start);
    serial::write(b"\r\n");
    if !memory::publish(memory)
        || MMArch::phys_2_virt(PhysAddr::new(probe as usize))
            != Some(VirtAddr::new(probe_va as usize))
        || MMArch::virt_2_phys(VirtAddr::new(probe_va as usize))
            != Some(PhysAddr::new(probe as usize))
        || MMArch::phys_2_virt(PhysAddr::new(image_gpa as usize))
            != Some(VirtAddr::new(image_va as usize))
        || MMArch::phys_2_virt(PhysAddr::new(0)).is_some()
    {
        reject(b"DRAGONOS_PVM reject-bsp-address-translation\r\n");
    }
    serial::write(b"DRAGONOS_PVM_ADDRESS_TRANSLATION verified=ram-image-hole\r\n");
    if !verify_root_walk(roots, image_va, image_gpa, layout) {
        reject(b"DRAGONOS_PVM reject-bsp-root-walk\r\n");
    }
    if !publish_boot_roots(roots.supervisor, roots.user) {
        reject(b"DRAGONOS_PVM reject-bsp-kernel-template\r\n");
    }
    serial::write(b"DRAGONOS_PVM_ROOTS supervisor=");
    serial::write_hex(roots.supervisor);
    serial::write(b" user=");
    serial::write_hex(roots.user);
    serial::write(b" verified=image-empty-user\r\n");
    serial::write(b"DRAGONOS_PVM_KERNEL_TEMPLATE verified=pinned-supervisor-slots\r\n");
    (roots, consumed.end..arena.physical.end)
}

#[inline(never)]
unsafe fn init_buddy(pool: core::ops::Range<u64>, arena_start: u64) -> Option<()> {
    let blocks = mem_block_manager();
    let mut frames = BootFrames::new(pool)?;
    let mut buddy = BuddyAllocator::<MMArch>::from_boot_source(&mut frames)?;
    let metadata = frames.consumed();
    let metadata_bytes = (metadata.end - metadata.start) as usize;
    blocks
        .reserve_block(PhysAddr::new(metadata.start as usize), metadata_bytes)
        .ok()?;
    let free = buddy.usage().free().data();
    let (probe, count) = buddy.allocate(PageFrameCount::ONE)?;
    let unreserved = !blocks.is_overlapped_with_reserved(probe, PAGE_SIZE);
    buddy.free(probe, count);
    if !unreserved || buddy.usage().free().data() != free {
        return None;
    }
    let lower_pages = blocks
        .to_iter_available()
        .map(|area| {
            let start = area.base.data() as u64;
            ((start + area.size as u64)
                .min(arena_start)
                .saturating_sub(start))
                / PAGE_SIZE as u64
        })
        .sum::<u64>();
    set_inner_allocator(buddy);
    serial::write(b"DRAGONOS_PVM_BUDDY metadata-pages=");
    serial::write_hex((metadata_bytes / PAGE_SIZE) as u64);
    serial::write(b" free-pages=");
    serial::write_hex(free as u64);
    serial::write(b" available-below-arena=");
    serial::write_hex(lower_pages);
    serial::write(b" probe=");
    serial::write_hex(probe.data() as u64);
    serial::write(b"\r\n");
    Some(())
}

#[inline(never)]
unsafe fn verify_root_walk(
    roots: BootRoots,
    image_va: u64,
    image_gpa: u64,
    layout: &RuntimeLayout,
) -> bool {
    let supervisor = PageMapper::<MMArch, _>::new(
        PageTableKind::Kernel,
        PhysAddr::new(roots.supervisor as usize),
        LockedFrameAllocator,
    );
    let user = PageMapper::<MMArch, _>::new(
        PageTableKind::User,
        PhysAddr::new(roots.user as usize),
        LockedFrameAllocator,
    );
    let image_gpa = PhysAddr::new(image_gpa as usize);
    let Some((gpa, flags)) = supervisor.translate(VirtAddr::new(image_va as usize)) else {
        return false;
    };
    let forbidden =
        MMArch::ENTRY_FLAG_READWRITE | MMArch::ENTRY_FLAG_NO_EXEC | MMArch::ENTRY_FLAG_USER;
    gpa == image_gpa
        && flags.present()
        && flags.data() & forbidden == 0
        && supervisor
            .translate(VirtAddr::new(layout.fixmap.start as usize))
            .is_none()
        && supervisor.has_existing_top_level_subtrees(
            VirtAddr::new(layout.vmalloc.start as usize),
            VirtAddr::new(layout.mmio.end as usize),
        )
        && (0..MMArch::PAGE_ENTRY_NUM)
            .all(|index| user.table().entry(index).is_some_and(|entry| entry.empty()))
}

#[inline(never)]
unsafe fn install_boot_arena(
    layout: &RuntimeLayout,
    supervisor: u64,
    user: u64,
) -> Option<(u64, DirectArena)> {
    let arena = DirectArena::select(
        &layout.direct,
        mem_block_manager().to_iter_available().map(|area| {
            let start = area.base.data() as u64;
            start..start + area.size as u64
        }),
    )?;
    let tables = addr_of_mut!(ARENA_TABLES);
    let root = layout.image_gpa(tables as u64, size_of::<ArenaTables>() as u64)?;
    (&mut *tables).prepare(&arena, supervisor, root, |gpa, table| {
        let bytes = core::slice::from_raw_parts_mut(table.as_mut_ptr().cast::<u8>(), PAGE_SIZE);
        read_phys(layout.fixmap.start, gpa, bytes)
    })?;
    if !load_roots(root, user) {
        return None;
    }

    let last_word = arena.physical.end - size_of::<u64>() as u64;
    for gpa in [arena.physical.start, last_word] {
        probe_ram(layout, gpa)?;
    }
    Some((root, arena))
}

unsafe fn probe_ram(layout: &RuntimeLayout, gpa: u64) -> Option<()> {
    let mapped = (layout.direct.start + gpa) as *mut u64;
    let original = mapped.read_volatile();
    let pattern = !original;
    mapped.write_volatile(pattern);
    let mut through_fixmap = [0u8; size_of::<u64>()];
    let sample = read_phys(layout.fixmap.start, gpa, &mut through_fixmap);
    mapped.write_volatile(original);
    sample?;
    (u64::from_le_bytes(through_fixmap) == pattern).then_some(())
}

#[inline(never)]
unsafe fn install_direct_map(
    memory: &BootMemory,
    boot_root: u64,
    arena: &DirectArena,
) -> Option<(BootRoots, core::ops::Range<u64>, u64)> {
    let layout = &memory.layout;
    let blocks = mem_block_manager();
    let frames = ArenaFrames::new(arena.physical.clone())?;
    let mut tables = DirectTables::new(frames, layout.direct.start, layout.fixmap.start);
    let leaf = layout.image_gpa(fixmap_leaf_address(), PAGE_SIZE as u64)?;
    let roots = build_roots(
        &mut tables,
        boot_root,
        leaf,
        &layout.direct,
        memory.ram().iter().cloned(),
    )?;
    pin_kernel_slots(
        &mut tables,
        roots.supervisor,
        layout.vmalloc.start..layout.mmio.end,
    )?;
    let consumed = tables.consumed();
    blocks
        .reserve_block(
            PhysAddr::new(consumed.start as usize),
            (consumed.end - consumed.start) as usize,
        )
        .ok()?;
    if !load_roots(roots.supervisor, roots.user) {
        return None;
    }
    let probe = blocks.to_iter_available().next()?.base.data() as u64;
    probe_ram(layout, probe)?;
    Some((roots, consumed, probe))
}

#[inline(never)]
fn publish_boot_memory(
    info: &HvmStartInfo,
    info_gpa: u64,
    image: core::ops::Range<u64>,
    memory_map: &BootMemoryMap<INITIAL_MEMORY_REGIONS_NUM>,
    mut read: impl FnMut(u64, &mut [u8]) -> Option<()>,
) -> Option<(usize, usize)> {
    const RSDP_KNOWN_PREFIX_SIZE: u64 = 36;
    let mut reservations = BootReservations::<PVM_MAX_BOOT_RESERVATIONS>::new();
    reservations.push(0, PAGE_SIZE as u64)?;
    reservations.push(0xa0000, 0x60000)?;
    reservations.push(image.start, image.end.checked_sub(image.start)?)?;
    reservations.push(info_gpa, size_of::<HvmStartInfo>() as u64)?;
    reservations.push(
        info.memmap_paddr,
        u64::from(info.memmap_entries) * size_of::<HvmMemmapTableEntry>() as u64,
    )?;
    let mut command_line = [0u8; BootParams::BOOT_COMMAND_LINE_SIZE];
    let cmdline_len = read_command_line(info.cmdline_paddr, &mut command_line, &mut read)?;
    reservations.push(info.cmdline_paddr, cmdline_len as u64)?;
    if info.rsdp_paddr != 0 {
        reservations.push(info.rsdp_paddr, RSDP_KNOWN_PREFIX_SIZE)?;
    }
    let modlist_bytes = visit_module_payloads(info, PVM_MAX_BOOT_MODULES, read, |start, len| {
        reservations.push(start, len)
    })?;
    reservations.push(info.modlist_paddr, modlist_bytes)?;
    let available = reservations.finish();
    let sipi = memory_map
        .ram_ranges()
        .take_while(|ram| ram.start < ap::SIPI_LIMIT)
        .flat_map(|ram| split_ram(ram, available))
        .filter(|region| !region.reserved)
        .filter_map(|region| {
            let limit = region.extent.end.min(ap::SIPI_LIMIT);
            let start = limit.checked_sub(PAGE_SIZE as u64)?;
            (start >= region.extent.start).then_some(start)
        })
        .last();
    if let Some(address) = sipi {
        reservations.push(address, PAGE_SIZE as u64)?;
        ap::set_sipi_page(address);
    }
    let reservations = reservations.finish();
    let regions = memory_map
        .ram_ranges()
        .flat_map(|ram| split_ram(ram, reservations))
        .map(|region| {
            let flags = if region.reserved {
                MemoryAreaAttr::RESERVED
            } else {
                MemoryAreaAttr::empty()
            };
            PhysMemoryArea::new(
                PhysAddr::new(region.extent.start as usize),
                (region.extent.end - region.extent.start) as usize,
                flags,
            )
        });
    let count = mem_block_manager().publish_boot_regions(regions).ok()?;
    boot_params()
        .write_irqsave()
        .boot_cmdline_append(&command_line[..cmdline_len.saturating_sub(1)]);
    unsafe { register_pvm_pvh(*info, memory_map.entries(), reservations) };
    Some((count, cmdline_len))
}

#[no_mangle]
extern "C" fn pvm_bsp_event_failure() -> ! {
    reject(b"DRAGONOS_PVM reject-bsp-event\r\n");
}

fn reject(message: &[u8]) -> ! {
    serial::write(message);
    serial::stop();
}
