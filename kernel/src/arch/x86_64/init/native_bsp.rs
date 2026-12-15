use core::ptr::addr_of;
#[cfg(not(feature = "pvm"))]
use core::{
    hint::spin_loop,
    sync::atomic::{compiler_fence, Ordering},
};

#[cfg(not(feature = "pvm"))]
use x86::dtables::DescriptorTablePointer;

#[cfg(not(feature = "pvm"))]
use crate::init::init::start_kernel;
use crate::{
    arch::MMArch,
    mm::{MemoryManagementArch, PhysAddr, VirtAddr},
};

#[cfg(not(feature = "pvm"))]
use super::boot::early_boot_init;

extern "C" {
    static mut GDT_Table: [u64; crate::arch::process::table::GDT_ENTRY_COUNT];
    static GDT_END: u8;
    static mut IDT_Table: u64;
    static head_stack_start: u64;
}

#[inline]
pub(in crate::arch::x86_64) fn gdt_vaddr() -> VirtAddr {
    VirtAddr::new(core::ptr::addr_of_mut!(GDT_Table) as usize + MMArch::PHYS_OFFSET)
}

#[inline]
pub(in crate::arch::x86_64) fn gdt_entries() -> usize {
    let start = addr_of!(GDT_Table) as usize;
    let end = addr_of!(GDT_END) as usize;
    let bytes = end.checked_sub(start).expect("GDT_END precedes GDT_Table");
    assert_eq!(bytes % size_of::<u64>(), 0);
    bytes / size_of::<u64>()
}

#[inline]
pub(in crate::arch::x86_64) fn idt_vaddr() -> VirtAddr {
    unsafe { MMArch::phys_2_virt(PhysAddr::new(addr_of!(IDT_Table) as usize)).unwrap() }
}

pub(super) fn bsp_stack_top() -> usize {
    unsafe { head_stack_start as usize }
}

#[no_mangle]
#[cfg(not(feature = "pvm"))]
unsafe extern "C" fn kernel_main(
    mb2_info: u64,
    mb2_magic: u64,
    bsp_gdt_size: u64,
    bsp_idt_size: u64,
    boot_entry_type: u64,
) -> ! {
    let gdtp = DescriptorTablePointer::<usize> {
        base: gdt_vaddr().data() as *const usize,
        limit: bsp_gdt_size as u16 - 1,
    };
    let idtp = DescriptorTablePointer::<usize> {
        base: idt_vaddr().data() as *const usize,
        limit: bsp_idt_size as u16 - 1,
    };

    x86::dtables::lgdt(&gdtp);
    x86::dtables::lidt(&idtp);

    compiler_fence(Ordering::SeqCst);
    if early_boot_init(boot_entry_type, mb2_magic, mb2_info).is_err() {
        loop {
            spin_loop();
        }
    }
    compiler_fence(Ordering::SeqCst);

    start_kernel();
}
