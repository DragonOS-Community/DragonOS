#![allow(function_casts_as_integer)]

use crate::mm::VirtAddr;

use super::super::init::native_bsp;

#[cfg(not(feature = "pvm"))]
pub unsafe fn arch_setup_interrupt_gate() {
    unsafe extern "C" {
        static native_irq_entries: u8;
        static native_irq_entries_end: u8;
    }

    const FIRST: usize = 32;
    const STRIDE: usize = 8;
    let start = core::ptr::addr_of!(native_irq_entries) as usize;
    let end = core::ptr::addr_of!(native_irq_entries_end) as usize;
    assert_eq!(end - start, (256 - FIRST) * STRIDE);

    for vector in FIRST..256 {
        // The compatibility syscall gate has a separate entry and privilege level.
        if vector != 128 {
            let entry = start + (vector - FIRST) * STRIDE;
            set_intr_gate(vector as u32, 0, VirtAddr::new(entry));
        }
    }
}

/// 设置中断门(DPL=0)
#[allow(dead_code)]
pub unsafe fn set_intr_gate(irq: u32, ist: u8, vaddr: VirtAddr) {
    let idt_entry = get_idt_entry(irq);
    set_gate(idt_entry, 0x8E, ist, vaddr);
}

/// 设置陷阱门(DPL=0)
#[allow(dead_code)]
pub unsafe fn set_trap_gate(irq: u32, ist: u8, vaddr: VirtAddr) {
    let idt_entry = get_idt_entry(irq);
    set_gate(idt_entry, 0x8F, ist, vaddr);
}

/// 设置系统调用门(DPL=3)
#[allow(dead_code)]
pub unsafe fn set_system_trap_gate(irq: u32, ist: u8, vaddr: VirtAddr) {
    let idt_entry = get_idt_entry(irq);
    set_gate(idt_entry, 0xEF, ist, vaddr);
}

/// Set an interrupt gate (DPL=3)
#[allow(dead_code)]
pub unsafe fn set_system_intr_gate(irq: u32, ist: u8, vaddr: VirtAddr) {
    let idt_entry = get_idt_entry(irq);
    set_gate(idt_entry, 0xEE, ist, vaddr);
}

/// APs load the shared IDT before LTR. Keep the same handler on the
/// bootstrap stack until every present CPU has an IST2 stack. Only the
/// IST byte changes, so a concurrent delivery can use either stack.
#[cfg(not(feature = "pvm"))]
pub(in crate::arch::x86_64) fn enable_nmi_ist() {
    let idt = native_bsp::idt_vaddr().data() as *mut u8;
    unsafe { idt.add(2 * 16 + 4).write_volatile(2) };
}

unsafe fn get_idt_entry(irq: u32) -> &'static mut [u64] {
    assert!(irq < 256);
    let mut idt_vaddr = native_bsp::idt_vaddr();

    idt_vaddr += irq as usize * 16;

    let idt_entry = core::slice::from_raw_parts_mut(idt_vaddr.data() as *mut u64, 2);

    idt_entry
}
unsafe fn set_gate(gate: &mut [u64], attr: u8, ist: u8, handler: VirtAddr) {
    assert_eq!(gate.len(), 2);
    let mut d0: u64 = 0;
    let mut d1: u64 = 0;

    // 设置P、DPL、GateType
    d0 |= (attr as u64) << 40;
    // 设置IST
    d0 |= ((ist & 0x7) as u64) << 32;
    // 设置段选择子为0x10 ????
    d0 |= 0x8 << 16;

    let mut handler = handler.data() as u64;
    // 设置偏移地址[0:15]

    d0 |= handler & 0xFFFF;
    // 设置偏移地址[16:31]
    handler >>= 16;
    d0 |= (0xffff & handler) << 48;

    // 设置偏移地址[32:63]
    handler >>= 16;
    d1 |= handler & 0xFFFFFFFF;

    gate[0] = d0;
    gate[1] = d1;
}
