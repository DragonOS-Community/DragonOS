#[cfg(not(test))]
mod bsp;
mod pvcs;
mod range;
#[cfg(not(test))]
mod serial;

#[cfg(not(test))]
pub(crate) fn early_panic() -> ! {
    serial::init();
    serial::write(b"DRAGONOS_PVM reject-early-kernel-panic\r\n");
    serial::stop();
}

#[cfg(not(test))]
pub(crate) fn early_allocation_failure() -> ! {
    serial::init();
    serial::write(b"DRAGONOS_PVM reject-early-allocation\r\n");
    serial::stop();
}
