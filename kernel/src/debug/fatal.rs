//! Terminal kernel failures that cannot unwind into a syscall or task exit.

use core::{
    alloc::Layout,
    fmt::Write,
    sync::atomic::{AtomicU32, Ordering},
};

use crate::{arch::CurrentIrqArch, exception::InterruptArch};

// The first failure remains inspectable even if the diagnostic UART is absent.
// Native x86 publishes the TR selector in the high word with the reason.
// An NMI interrupting the owner must let it finish the stop broadcast.
pub(crate) static FATAL_REASON: AtomicU32 = AtomicU32::new(0);

#[repr(u8)]
enum Reason {
    Allocation = 1,
    InitExit = 2,
    #[cfg(all(target_arch = "x86_64", not(feature = "pvm"), target_os = "none"))]
    KernelPanic = 3,
    #[cfg(target_arch = "x86_64")]
    DoubleFault = 4,
    #[cfg(all(target_arch = "x86_64", not(feature = "pvm")))]
    Nmi = 5,
}

/// Honor a terminal stop before touching task state, locks or pending requests.
#[cfg(target_arch = "x86_64")]
pub(crate) fn halt_if_active() {
    if FATAL_REASON.load(Ordering::Acquire) != 0 {
        halt_current_cpu();
    }
}

/// Publish before attempting any output. Only the first CPU requests a peer
/// stop and emits a diagnostic. Other CPUs cannot replace its reason.
#[cold]
fn begin_fatal(reason: Reason) {
    unsafe { CurrentIrqArch::interrupt_disable() };
    let state = reason as u32;
    #[cfg(all(target_arch = "x86_64", not(feature = "pvm")))]
    let state = state | (u32::from(unsafe { x86::task::tr() }.bits()) << 16);
    if FATAL_REASON
        .compare_exchange(0, state, Ordering::AcqRel, Ordering::Acquire)
        .is_err()
    {
        halt_current_cpu();
    }
    #[cfg(target_arch = "x86_64")]
    crate::arch::driver::apic::try_fatal_stop_others();
}

#[cfg(all(target_arch = "x86_64", not(feature = "pvm"), target_os = "none"))]
#[cold]
pub(crate) fn terminal_panic(info: &core::panic::PanicInfo<'_>) -> ! {
    begin_fatal(Reason::KernelPanic);
    // Panic arguments can invoke arbitrary Display implementations.
    report_bytes(b"[emergency-stop] Kernel Panic Occurred");
    if let Some(location) = info.location() {
        let mut record = crate::libs::printk::BoundedLogRecord::new();
        let _ = write!(record, " at {}:{}", location.file(), location.line());
        report_bytes(record.as_bytes());
    }
    report_bytes(b"\n");
    halt_current_cpu()
}

#[cfg(all(target_arch = "x86_64", not(feature = "pvm")))]
pub(crate) const NMI_REASON: u32 = Reason::Nmi as u32;

/// Only the CPU that won the native NMI entry election can use this stack.
#[cfg(all(target_arch = "x86_64", not(feature = "pvm")))]
#[cold]
pub(crate) extern "C" fn terminal_nmi(rip: u64) -> ! {
    crate::arch::driver::apic::try_fatal_stop_others();
    report_bytes(b"[emergency-stop] NMI rip=");
    crate::libs::printk::emergency_print_hex_noalloc(rip);
    report_bytes(b" -- halted\n");
    halt_current_cpu()
}

/// The double-fault IST handler owns the hardware frame and raw diagnostics.
/// Stop peers first, without unwinding or consulting the current task.
#[cfg(target_arch = "x86_64")]
#[cold]
pub(crate) fn begin_double_fault() {
    begin_fatal(Reason::DoubleFault);
}

/// Only the last thread of global init reaches this point. On x86 the
/// membership lock is still held, so only the emergency UART may be used.
#[cold]
pub(crate) fn init_exit(status: usize) -> ! {
    #[cfg(target_arch = "x86_64")]
    begin_fatal(Reason::InitExit);
    let mut record = crate::libs::printk::BoundedLogRecord::new();
    let _ = writeln!(
        record,
        "[emergency-stop] Kernel Panic Occurred. Attempted to kill init! exitcode=0x{status:08x}"
    );
    #[cfg(target_arch = "x86_64")]
    report_bytes(record.as_bytes());
    // Preserve console output on platforms without a bounded raw sink.
    #[cfg(not(target_arch = "x86_64"))]
    {
        print!("{}", record.as_str());
        begin_fatal(Reason::InitExit);
    }
    halt_current_cpu()
}

/// The caller may hold arbitrary locks. Do not reclaim, unwind, schedule, or
/// enter the normal logging, clock, console, or shutdown infrastructure here.
#[cold]
pub(crate) fn allocation_failure(layout: Layout) -> ! {
    begin_fatal(Reason::Allocation);
    let mut record = crate::libs::printk::BoundedLogRecord::new();
    let _ = writeln!(
        record,
        "[emergency-stop] [fatal-alloc] infallible allocation failed: size={} align={}; kernel terminating",
        layout.size(),
        layout.align()
    );
    report_bytes(record.as_bytes());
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
            let status = unsafe { x86::io::inb(0x3fd) };
            if status == 0xff {
                return;
            }
            if status & 0x20 != 0 {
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
