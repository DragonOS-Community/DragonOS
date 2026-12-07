#[cfg(not(feature = "pvm"))]
pub(in crate::arch::x86_64) use x86::msr::{rdmsr as read, wrmsr as write};

#[cfg(feature = "pvm")]
pub(in crate::arch::x86_64) use crate::arch::x86_64::pvm::read_msr as read;

#[inline]
pub(in crate::arch::x86_64) unsafe fn try_write(index: u32, value: u64) -> bool {
    #[cfg(feature = "pvm")]
    {
        crate::arch::x86_64::pvm::write_msr(index, value)
    }
    #[cfg(not(feature = "pvm"))]
    {
        write(index, value);
        true
    }
}

#[cfg(feature = "pvm")]
#[inline]
pub(in crate::arch::x86_64) unsafe fn write(index: u32, value: u64) {
    if !try_write(index, value) {
        crate::arch::x86_64::pvm::reject_msr_write(index);
    }
}
