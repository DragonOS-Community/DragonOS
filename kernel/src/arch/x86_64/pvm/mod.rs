#[cfg(not(test))]
pub(super) mod ap;
mod boot_allocator;
mod boot_memory;
mod boot_paging;
mod boot_reader;
#[cfg(not(test))]
mod cpuid;
#[cfg(not(test))]
pub(super) use cpuid::cpuid;
#[cfg(not(test))]
mod bsp;
#[cfg(not(test))]
pub(super) use bsp::idle_halt;
mod direct_map;
pub(crate) use direct_map::DIRECT_RAM_FLAGS;
#[cfg(not(test))]
mod event;
#[cfg(not(test))]
pub(super) use event::first_user_return;
#[cfg(not(test))]
mod hypercall;
#[cfg(not(test))]
pub(super) use hypercall::{load_gs_selector, read_msr, write_msr};
#[cfg(not(test))]
pub(crate) mod io_permissions;
mod layout;
#[cfg(not(test))]
pub(super) mod memory;
#[cfg(not(test))]
pub(super) mod mmu;
pub(crate) mod pvcs;
mod range;
#[cfg(not(test))]
mod serial;
#[cfg(not(test))]
pub(super) mod vcpu;

#[cfg(not(test))]
pub(super) fn reject_msr_write(index: u32) -> ! {
    serial::write(b"DRAGONOS_PVM reject-msr-write index=");
    serial::write_hex(u64::from(index));
    serial::write(b"\r\n");
    serial::stop();
}

#[cfg(not(test))]
pub(crate) fn early_panic(info: &core::panic::PanicInfo<'_>) -> ! {
    serial::init();
    serial::write(b"DRAGONOS_PVM reject-early-kernel-panic");
    if let Some(location) = info.location() {
        serial::write(b" file=");
        serial::write(location.file().as_bytes());
        serial::write(b" line-hex=");
        serial::write_hex(u64::from(location.line()));
    }
    if let Some(message) = info.message().as_str() {
        serial::write(b" message=");
        serial::write(message.as_bytes());
    }
    serial::write(b"\r\n");
    serial::stop();
}

#[cfg(not(test))]
pub(super) fn report_kernel_fault(
    regs: &super::interrupt::TrapFrame,
    error_code: u64,
    address: crate::mm::VirtAddr,
) {
    serial::write(b"DRAGONOS_PVM_KERNEL_FAULT addr=");
    serial::write_hex(address.data() as u64);
    serial::write(b" rip=");
    serial::write_hex(regs.rip);
    serial::write(b" rsp=");
    serial::write_hex(regs.rsp);
    serial::write(b" error=");
    serial::write_hex(error_code);
    serial::write(b" rsi=");
    serial::write_hex(regs.rsi);
    serial::write(b" rdi=");
    serial::write_hex(regs.rdi);
    serial::write(b"\r\n");
}

#[cfg(not(test))]
pub(crate) fn early_allocation_failure() -> ! {
    serial::init();
    serial::write(b"DRAGONOS_PVM reject-early-allocation\r\n");
    serial::stop();
}
