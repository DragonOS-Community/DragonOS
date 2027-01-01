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
    if bulk_copy(dst, src.as_ptr(), src.len()) {
        return;
    }
    for (i, &byte) in src.iter().enumerate() {
        AtomicU8::from_ptr(dst.add(i)).store(byte, Ordering::Relaxed);
    }
}

/// Read shared bytes into a kernel buffer. Concurrent changes can be
/// observed independently in different parts of the result.
///
/// # Safety
/// The source must be readable, coherent, directly mapped RAM for the
/// entire transfer. It must not overlap the destination or an exclusive
/// reference. Neither range may require fault recovery.
#[inline]
pub(crate) unsafe fn read(src: *const u8, dst: &mut [u8]) {
    if bulk_copy(dst.as_mut_ptr(), src, dst.len()) {
        return;
    }
    for (i, byte) in dst.iter_mut().enumerate() {
        *byte = AtomicU8::from_ptr(src.add(i).cast_mut()).load(Ordering::Relaxed);
    }
}

// The caller provides valid non-overlapping ranges, one of which can be
// shared. Preserve the memory clobber for surrounding publication barriers.
#[inline]
unsafe fn bulk_copy(dst: *mut u8, src: *const u8, len: usize) -> bool {
    #[cfg(all(target_arch = "x86_64", not(miri)))]
    if len >= 32 {
        core::arch::asm!(
            "rep movsb",
            inout("rdi") dst => _,
            inout("rsi") src => _,
            inout("rcx") len => _,
            options(nostack, preserves_flags),
        );
        return true;
    }
    #[cfg(not(all(target_arch = "x86_64", not(miri))))]
    let _ = (dst, src, len);
    false
}
