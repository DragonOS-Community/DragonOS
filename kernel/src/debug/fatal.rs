//! Terminal kernel failures that cannot unwind into a syscall or task exit.

use core::{
    alloc::Layout,
    fmt::Write,
    sync::atomic::{AtomicBool, Ordering},
};

use crate::{arch::CurrentIrqArch, exception::InterruptArch};

static FATAL_ACTIVE: AtomicBool = AtomicBool::new(false);

/// Honor a terminal stop before touching task state, locks or pending requests.
#[cfg(target_arch = "x86_64")]
pub(crate) fn halt_if_active() {
    if FATAL_ACTIVE.load(Ordering::Acquire) {
        halt_current_cpu();
    }
}

/// Disable interrupts and let only the first CPU request a peer stop.
#[cold]
fn begin_fatal() -> bool {
    unsafe { CurrentIrqArch::interrupt_disable() };
    if FATAL_ACTIVE.swap(true, Ordering::AcqRel) {
        return false;
    }
    #[cfg(target_arch = "x86_64")]
    crate::arch::driver::apic::try_fatal_stop_others();
    true
}

/// Unlike a recoverable Rust panic, a kernel panic cannot return through
/// catch_unwind. Print before stopping peers that may own console locks.
#[cold]
pub(crate) fn kernel_panic(message: core::fmt::Arguments<'_>) -> ! {
    let mut record = crate::libs::printk::BoundedLogRecord::new();
    let _ = writeln!(record, "Kernel Panic Occurred. {message}");
    print!("{}", record.as_str());
    // Asynchronous consoles may still have pending output when CPUs halt.
    if begin_fatal() {
        report_bytes(record.as_bytes());
    }
    halt_current_cpu()
}

/// The caller may hold arbitrary locks. Do not reclaim, unwind, schedule, or
/// enter the normal logging, clock, console, or shutdown infrastructure here.
/// Only the first CPU attempts a bounded diagnostic and peer-stop request.
#[cold]
pub(crate) fn allocation_failure(layout: Layout) -> ! {
    if begin_fatal() {
        // Only static text and integer formatting: arbitrary Display code is
        // intentionally excluded from this emergency reporting contract.
        let mut record = crate::libs::printk::BoundedLogRecord::new();
        let _ = writeln!(
            record,
            "[fatal-alloc] infallible allocation failed: size={} align={}; kernel terminating",
            layout.size(),
            layout.align()
        );
        report_bytes(record.as_bytes());
    }
    halt_current_cpu()
}

/// No scheduler state transition, locks, allocation, or normal stop handler.
/// IRQs remain disabled permanently; this CPU never resumes the failed task.
#[cold]
fn halt_current_cpu() -> ! {
    unsafe { CurrentIrqArch::interrupt_disable() };
    loop {
        #[cfg(all(target_arch = "x86_64", not(feature = "pvm")))]
        unsafe {
            core::arch::asm!("hlt", options(nomem, nostack))
        };
        #[cfg(any(not(target_arch = "x86_64"), feature = "pvm"))]
        core::hint::spin_loop();
    }
}

#[cfg(target_arch = "x86_64")]
fn report_bytes(bytes: &[u8]) {
    // COM1 is the bootstrap diagnostic UART. Bypass driver ownership and
    // clocks: terminal diagnostics may be lost/interleaved, never block on
    // a lock held by the failed allocation. An absent UART is harmless.
    for &byte in bytes {
        let mut ready = false;
        for _ in 0..1024 {
            if unsafe { x86::io::inb(0x3fd) } & 0x20 != 0 {
                ready = true;
                break;
            }
            core::hint::spin_loop();
        }
        if !ready {
            return;
        }
        unsafe { x86::io::outb(0x3f8, byte) };
    }
}

#[cfg(not(target_arch = "x86_64"))]
fn report_bytes(_bytes: &[u8]) {
    // No bounded raw firmware/UART sink is available on these backends.
    // Do not substitute a potentially blocking firmware call or normal logger.
}
