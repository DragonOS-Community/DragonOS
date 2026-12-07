use core::arch::asm;

pub(super) const SPECIAL_BASE: u32 = 0x1708_8200;
const IRQ_HALT: u32 = SPECIAL_BASE + 2;
const LOAD_GS: u32 = SPECIAL_BASE + 6;
const RDMSR: u32 = SPECIAL_BASE + 7;
const WRMSR: u32 = SPECIAL_BASE + 8;

#[inline]
pub(super) unsafe fn call(operation: u32, first: u64, second: u64, third: u64) -> u64 {
    let result;
    asm!(
        "push rbx",
        "mov rbx, rsi",
        "syscall",
        "pop rbx",
        inlateout("rax") u64::from(operation) => result,
        in("rsi") first,
        in("r10") second,
        in("rdx") third,
        lateout("rcx") _,
        lateout("r11") _,
    );
    result
}

#[inline]
pub(in crate::arch::x86_64) unsafe fn read_msr(index: u32) -> u64 {
    call(RDMSR, u64::from(index), 0, 0)
}

#[inline]
pub(in crate::arch::x86_64) unsafe fn write_msr(index: u32, value: u64) -> bool {
    call(WRMSR, u64::from(index), value, 0) == 0
}

#[inline]
pub(in crate::arch::x86_64) unsafe fn load_gs_selector(selector: u16) {
    let selector = if selector & 4 == 0 { selector } else { 0 };
    call(LOAD_GS, u64::from(selector), 0, 0);
}

#[inline]
pub(in crate::arch::x86_64) unsafe fn halt_with_interrupts() {
    debug_assert!(!super::pvcs::interrupts_enabled());
    call(IRQ_HALT, 0, 0, 0);
}
