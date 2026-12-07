#[cfg(feature = "pvm")]
use crate::arch::x86_64::pvm::pvcs;
#[cfg(not(feature = "pvm"))]
use core::arch::asm;

#[inline]
#[cfg(not(feature = "pvm"))]
pub fn local_irq_save() -> usize {
    let x: usize;
    // x86_64::registers::rflags::
    unsafe {
        asm!("pushfq; pop {}; cli", out(reg) x, options(nomem, preserves_flags));
    }
    x
}

#[inline]
// 恢复先前保存的rflags的值x
#[cfg(not(feature = "pvm"))]
pub fn local_irq_restore(x: usize) {
    unsafe {
        // POPFQ restores arithmetic flags too. It must clobber condition codes
        // so the compiler cannot reuse a comparison made before this restore.
        asm!("push {}; popfq", in(reg) x, options(nomem));
    }
}

#[inline]
#[cfg(feature = "pvm")]
pub fn local_irq_save() -> usize {
    pvcs::save_and_disable_interrupts()
}

#[inline]
#[cfg(feature = "pvm")]
pub fn local_irq_restore(flags: usize) {
    pvcs::restore_interrupts(flags);
}
