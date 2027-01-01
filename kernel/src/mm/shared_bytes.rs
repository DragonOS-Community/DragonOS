//! Byte transfers to memory concurrently accessible through a user mapping.

use core::sync::atomic::{AtomicU8, Ordering};

/// Copy kernel bytes without creating a Rust reference to shared storage.
/// This is neither a snapshot nor a publication barrier. Callers must order
/// their metadata updates separately.
///
/// # Safety
/// The destination must be writable, coherent, directly mapped RAM for the
/// entire transfer. It must not overlap the source or any Rust reference
/// requiring exclusive access. Neither range may require fault recovery.
#[inline]
pub(crate) unsafe fn write(dst: *mut u8, src: &[u8]) {
    // Avoid a byte-at-a-time loop for bulk transfers. Keep the normal memory
    // clobber so a later cursor publication cannot move above the stores.
    #[cfg(all(target_arch = "x86_64", not(miri)))]
    if src.len() >= 32 {
        core::arch::asm!(
            "rep movsb",
            inout("rdi") dst => _,
            inout("rsi") src.as_ptr() => _,
            inout("rcx") src.len() => _,
            options(nostack, preserves_flags),
        );
        return;
    }

    for (i, &byte) in src.iter().enumerate() {
        AtomicU8::from_ptr(dst.add(i)).store(byte, Ordering::Relaxed);
    }
}
