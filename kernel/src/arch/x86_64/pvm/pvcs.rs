use core::{arch::asm, cell::UnsafeCell, mem::offset_of};

const VCPU_STRUCT_MSR: u32 = 0x4b56_4df1;
const SUPERVISOR_REDZONE_MSR: u32 = 0x4b56_4df3;
const EVENT_ENTRY_MSR: u32 = 0x4b56_4df4;
const RETS_RIP_MSR: u32 = 0x4b56_4df6;
const SUPERVISOR_REDZONE_BYTES: u64 = 16;
const PAGE_SIZE: usize = 4096;
const PHYSICAL_PAGE_MASK: u64 = 0x000f_ffff_ffff_f000;

#[repr(C)]
struct PvcsFields {
    event_flags: u64,
    event_errcode: u32,
    event_vector: u32,
    cr2: u64,
    reserved0: [u64; 5],
    user_cs: u16,
    user_ss: u16,
    reserved1: u32,
    reserved2: u64,
    user_gsbase: u64,
    eflags: u32,
    pkru: u32,
    rip: u64,
    rsp: u64,
    rcx: u64,
    r11: u64,
}

#[repr(C, align(4096))]
pub(super) struct PvcsPage {
    fields: UnsafeCell<PvcsFields>,
    reserved: [u8; PAGE_SIZE - size_of::<PvcsFields>()],
}

impl PvcsPage {
    pub(super) const fn zeroed() -> Self {
        unsafe { core::mem::zeroed() }
    }
}

const _: () = {
    assert!(size_of::<PvcsFields>() == 128);
    assert!(offset_of!(PvcsFields, event_flags) == 0);
    assert!(offset_of!(PvcsFields, cr2) == 16);
    assert!(offset_of!(PvcsFields, user_cs) == 64);
    assert!(offset_of!(PvcsFields, rip) == 96);
    assert!(size_of::<PvcsPage>() == PAGE_SIZE);
    assert!(align_of::<PvcsPage>() == PAGE_SIZE);
};

#[derive(Clone, Copy)]
pub(super) struct PvcsGpa(u64);

impl PvcsGpa {
    pub(super) const fn new(gpa: u64) -> Option<Self> {
        if gpa == 0 || gpa & !PHYSICAL_PAGE_MASK != 0 {
            None
        } else {
            Some(Self(gpa))
        }
    }

    #[inline]
    pub(super) unsafe fn register(self) {
        write_pvm_msr(VCPU_STRUCT_MSR, self.0);
    }

    #[inline]
    pub(super) unsafe fn is_registered(self) -> bool {
        read_pvm_msr(VCPU_STRUCT_MSR) == self.0
    }
}

#[inline]
pub(super) unsafe fn read_pvm_msr(msr: u32) -> u64 {
    let low: u32;
    let high: u32;
    asm!("rdmsr",
        in("ecx") msr,
        lateout("eax") low,
        lateout("edx") high,
        options(nostack, preserves_flags),
    );
    (u64::from(high) << 32) | u64::from(low)
}

#[inline]
pub(super) unsafe fn register_early_event_entry(event_base: u64, rets_rip: u64) {
    write_pvm_msr(SUPERVISOR_REDZONE_MSR, SUPERVISOR_REDZONE_BYTES);
    write_pvm_msr(RETS_RIP_MSR, rets_rip);
    write_pvm_msr(EVENT_ENTRY_MSR, event_base);
}

#[inline]
unsafe fn write_pvm_msr(msr: u32, value: u64) {
    asm!("wrmsr",
        in("ecx") msr,
        in("eax") value as u32,
        in("edx") (value >> 32) as u32,
        options(nostack, preserves_flags),
    );
}

#[cfg(test)]
mod tests {
    use super::PvcsGpa;

    #[test]
    fn rejects_zero_unaligned_and_out_of_width_gpas() {
        for gpa in [0, 0x800, 0x12_3001, 1 << 52, 0xffff_8000_0123_4000] {
            assert!(PvcsGpa::new(gpa).is_none());
        }
        for gpa in [0x1000, 0x12_3000, 0x000f_ffff_ffff_f000] {
            assert!(PvcsGpa::new(gpa).is_some());
        }
    }
}
