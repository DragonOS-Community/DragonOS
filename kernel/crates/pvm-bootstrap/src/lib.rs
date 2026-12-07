#![no_std]
#![allow(dead_code)]

mod boot_tables;
mod layout;
#[path = "../../../src/arch/x86_64/pvm/range.rs"]
mod range;
mod relocs;
#[path = "../../../src/arch/x86_64/pvm/layout.rs"]
mod runtime_layout;
#[path = "../../../src/arch/x86_64/pvm/serial.rs"]
mod serial;

use core::{arch::asm, ptr::addr_of_mut, slice};

use boot_tables::{BootPageTables, PageTable, Permission};
use layout::BootImageLayout;
use range::LinearRange;
use relocs::Rela;

const PAGE_SIZE: u64 = 4096;
const PAGE_TABLE_POOL_PAGES: usize = 256;
const PVH_MAGIC: u32 = 0x336e_c578;

#[link_section = ".bss.pvm_page_table_pool"]
static mut PAGE_TABLE_POOL: [PageTable; PAGE_TABLE_POOL_PAGES] =
    [const { PageTable::empty() }; PAGE_TABLE_POOL_PAGES];
static mut SUPERVISOR_ROOT: PageTable = PageTable::empty();
static mut USER_ROOT: PageTable = PageTable::empty();

#[no_mangle]
unsafe extern "C" fn pvm_boot_main(
    start_info_gpa: u64,
    range_msr: u64,
    layout: &BootImageLayout,
    root: &mut PageTable,
) -> ! {
    if start_info_gpa == 0
        || start_info_gpa > (1 << 32) - size_of::<u32>() as u64
        || !start_info_gpa.is_multiple_of(align_of::<u32>() as u64)
        || (start_info_gpa as *const u32).read_volatile() != PVH_MAGIC
    {
        boot_failure(b"DRAGONOS_PVM reject-pvh\r\n");
    }

    let window = LinearRange::for_four_levels(range_msr, 1)
        .unwrap_or_else(|_| boot_failure(b"DRAGONOS_PVM reject-window\r\n"));
    let placement = layout
        .place(&window)
        .unwrap_or_else(|| boot_failure(b"DRAGONOS_PVM reject-layout\r\n"));
    let runtime = runtime_layout::RuntimeLayout::new(
        &window,
        placement.runtime_base
            ..placement.runtime_base + (placement.image.end - placement.image.start),
        placement.image.start,
    )
    .unwrap_or_else(|| boot_failure(b"DRAGONOS_PVM reject-runtime-layout\r\n"));

    let rela_bytes = layout
        .rela_end
        .checked_sub(layout.rela_start)
        .filter(|length| length.is_multiple_of(size_of::<Rela>() as u64))
        .filter(|_| {
            layout.rela_start != 0
                && layout.rela_start.is_multiple_of(align_of::<Rela>() as u64)
                && layout.rela_end <= placement.image.start
        })
        .unwrap_or_else(|| boot_failure(b"DRAGONOS_PVM reject-rela-table\r\n"));
    let records = slice::from_raw_parts(
        layout.rela_start as *const Rela,
        rela_bytes as usize / size_of::<Rela>(),
    );
    asm!(
        "rep stosb",
        inout("rdi") placement.bss.start => _,
        inout("rcx") placement.bss.end - placement.bss.start => _,
        in("al") 0u8,
        options(nostack),
    );
    let bytes = slice::from_raw_parts_mut(
        placement.image.start as *mut u8,
        (placement.image.end - placement.image.start) as usize,
    );
    relocs::relocate(
        bytes,
        placement.linked_base,
        placement.runtime_base,
        &placement.segments,
        records,
    )
    .unwrap_or_else(|_| boot_failure(b"DRAGONOS_PVM reject-relocation\r\n"));

    let pool = addr_of_mut!(PAGE_TABLE_POOL);
    let mut tables =
        BootPageTables::new(root, &mut *pool, pool as u64, window.start()..window.end())
            .unwrap_or_else(|_| boot_failure(b"DRAGONOS_PVM reject-page-pool\r\n"));
    for (segment, permission) in
        placement
            .segments
            .iter()
            .zip([Permission::Code, Permission::ReadOnly, Permission::Data])
    {
        for offset in segment.offset.clone().step_by(PAGE_SIZE as usize) {
            tables
                .map_page(
                    placement.runtime_base + offset as u64,
                    placement.image.start + offset as u64,
                    permission,
                )
                .unwrap_or_else(|_| boot_failure(b"DRAGONOS_PVM reject-mapping\r\n"));
        }
    }

    tables
        .install_fixmap_table(runtime.fixmap.start, layout.fixmap_pt_gpa)
        .unwrap_or_else(|_| boot_failure(b"DRAGONOS_PVM reject-fixmap-table\r\n"));

    let supervisor = addr_of_mut!(SUPERVISOR_ROOT);
    let user = addr_of_mut!(USER_ROOT);
    (*supervisor).copy_supervisor_half(root);
    asm!("rep stosq", inout("rdi") user => _, inout("rcx") 512usize => _,
         in("rax") 0u64, options(nostack));

    asm!(
        "jmp {entry}",
        entry = in(reg) placement.runtime_entry,
        in("rdi") start_info_gpa,
        in("rsi") placement.runtime_base,
        in("rdx") placement.image.start,
        in("rcx") supervisor,
        in("r8") user,
        in("r9") range_msr,
        options(noreturn),
    );
}

#[no_mangle]
extern "C" fn pvm_boot_reject() -> ! {
    boot_failure(b"DRAGONOS_PVM reject-no-pvm\r\n");
}

fn boot_failure(message: &[u8]) -> ! {
    serial::init();
    serial::write(message);
    serial::stop();
}

#[cfg(not(test))]
#[panic_handler]
fn panic(_: &core::panic::PanicInfo<'_>) -> ! {
    boot_failure(b"DRAGONOS_PVM reject-panic\r\n");
}
