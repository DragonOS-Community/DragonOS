use core::{arch::asm, cell::UnsafeCell, mem::offset_of, sync::atomic::AtomicU64};

#[cfg(not(test))]
use super::{hypercall, vcpu};
#[cfg(test)]
use core::sync::atomic::Ordering;

const VCPU_STRUCT_MSR: u32 = 0x4b56_4df1;
const SUPERVISOR_REDZONE_MSR: u32 = 0x4b56_4df3;
const EVENT_ENTRY_MSR: u32 = 0x4b56_4df4;
const RETU_RIP_MSR: u32 = 0x4b56_4df5;
const RETS_RIP_MSR: u32 = 0x4b56_4df6;
const LSTAR_MSR: u32 = 0xc000_0082;
const SUPERVISOR_REDZONE_BYTES: u64 = 16;
const PAGE_SIZE: usize = 4096;
const PHYSICAL_PAGE_MASK: u64 = 0x000f_ffff_ffff_f000;
const INTERRUPT_PENDING: u64 = 1 << 8;
const INTERRUPT_ENABLED: u64 = 1 << 9;
const USER_STATUS_FLAGS: u64 = 0x25_0dd5;
const RFLAGS_FIXED: u32 = 1 << 1;

#[repr(C)]
struct PvcsFields {
    event_flags: AtomicU64,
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

pub(super) struct UserReturn {
    pub(super) rip: u64,
    pub(super) rsp: u64,
    pub(super) rcx: u64,
    pub(super) r11: u64,
    pub(super) cs: u16,
    pub(super) ss: u16,
    pub(super) rflags: u64,
    pub(super) gsbase: u64,
}

impl UserReturn {
    fn flags(&self) -> u32 {
        (self.rflags & USER_STATUS_FLAGS) as u32 | RFLAGS_FIXED | INTERRUPT_ENABLED as u32
    }

    pub(super) fn is_valid(&self, user_end: u64, user_cs: u16, user_ss: u16) -> bool {
        let canonical = |address: u64| (((address << 16) as i64) >> 16) as u64 == address;
        self.rip < user_end
            && canonical(self.rsp)
            && self.cs == user_cs
            && self.ss == user_ss
            && canonical(self.gsbase)
    }

    unsafe fn write(&self, fields: *mut PvcsFields) {
        use core::ptr::addr_of_mut;

        addr_of_mut!((*fields).rip).write_volatile(self.rip);
        addr_of_mut!((*fields).rsp).write_volatile(self.rsp);
        addr_of_mut!((*fields).rcx).write_volatile(self.rcx);
        addr_of_mut!((*fields).r11).write_volatile(self.r11);
        addr_of_mut!((*fields).user_cs).write_volatile(self.cs);
        addr_of_mut!((*fields).user_ss).write_volatile(self.ss);
        addr_of_mut!((*fields).eflags).write_volatile(self.flags());
        addr_of_mut!((*fields).user_gsbase).write_volatile(self.gsbase);
    }

    #[cfg(not(test))]
    pub(super) unsafe fn publish(&self) {
        debug_assert!(!interrupts_enabled());
        self.write(vcpu::current_irq_masked().pvcs.fields.get());
    }

    unsafe fn read(fields: *const PvcsFields) -> Self {
        use core::ptr::addr_of;

        Self {
            rip: addr_of!((*fields).rip).read_volatile(),
            rsp: addr_of!((*fields).rsp).read_volatile(),
            rcx: addr_of!((*fields).rcx).read_volatile(),
            r11: addr_of!((*fields).r11).read_volatile(),
            cs: addr_of!((*fields).user_cs).read_volatile(),
            ss: addr_of!((*fields).user_ss).read_volatile(),
            rflags: u64::from(addr_of!((*fields).eflags).read_volatile()),
            gsbase: addr_of!((*fields).user_gsbase).read_volatile(),
        }
    }

    #[cfg(not(test))]
    pub(super) fn snapshot() -> Self {
        debug_assert!(!interrupts_enabled());
        unsafe { Self::read(vcpu::current_irq_masked().pvcs.fields.get()) }
    }
}

pub(super) struct SupervisorInterrupt {
    pub(super) vector: u32,
    pub(super) rip: u64,
    pub(super) rsp: u64,
    pub(super) rcx: u64,
    pub(super) r11: u64,
    pub(super) rflags: u64,
}

impl SupervisorInterrupt {
    unsafe fn read(fields: *const PvcsFields) -> Self {
        use core::ptr::addr_of;

        Self {
            vector: addr_of!((*fields).event_vector).read_volatile(),
            rip: addr_of!((*fields).rip).read_volatile(),
            rsp: addr_of!((*fields).rsp).read_volatile(),
            rcx: addr_of!((*fields).rcx).read_volatile(),
            r11: addr_of!((*fields).r11).read_volatile(),
            rflags: u64::from(addr_of!((*fields).eflags).read_volatile()),
        }
    }

    #[cfg(not(test))]
    pub(super) fn snapshot() -> Self {
        debug_assert!(!interrupts_enabled());
        unsafe { Self::read(vcpu::current_irq_masked().pvcs.fields.get()) }
    }
}

#[cfg(not(test))]
pub(super) fn fault_address() -> u64 {
    unsafe {
        core::ptr::addr_of!((*vcpu::current_irq_masked().pvcs.fields.get()).cr2).read_volatile()
    }
}

#[cfg(not(test))]
pub(super) fn event_vector() -> u32 {
    unsafe {
        core::ptr::addr_of!((*vcpu::current_irq_masked().pvcs.fields.get()).event_vector)
            .read_volatile()
    }
}

#[cfg(not(test))]
pub(super) fn event_error() -> u32 {
    unsafe {
        core::ptr::addr_of!((*vcpu::current_irq_masked().pvcs.fields.get()).event_errcode)
            .read_volatile()
    }
}

#[cfg(test)]
fn mask_interrupts(flags: &AtomicU64) -> usize {
    (flags.fetch_and(!INTERRUPT_ENABLED, Ordering::SeqCst) & INTERRUPT_ENABLED) as usize
}

#[cfg(test)]
fn unmask_interrupts(flags: &AtomicU64) -> bool {
    flags.fetch_or(INTERRUPT_ENABLED, Ordering::SeqCst) & INTERRUPT_PENDING != 0
}

// GS points to the vCPU's PVCS. In paths callable with virtual IRQs enabled,
// a GS-relative instruction must select the vCPU and access the field together.
// A task could otherwise migrate between loading a pointer and updating IF.
#[cfg(not(test))]
const EVENT_FLAGS_OFFSET: usize = offset_of!(PvcsFields, event_flags);
const INTERRUPT_ENABLED_BIT: usize = INTERRUPT_ENABLED.trailing_zeros() as usize;

#[cfg(not(test))]
pub(in crate::arch::x86_64) fn interrupts_enabled() -> bool {
    let enabled: u8;
    unsafe {
        asm!(
            "bt qword ptr gs:[{offset}], {bit}",
            "setc {enabled}",
            offset = const EVENT_FLAGS_OFFSET,
            bit = const INTERRUPT_ENABLED_BIT,
            enabled = out(reg_byte) enabled,
            options(nostack, readonly),
        );
    }
    enabled != 0
}

#[cfg(not(test))]
pub(in crate::arch::x86_64) fn save_and_disable_interrupts() -> usize {
    let enabled: u8;
    unsafe {
        asm!(
            "lock btr qword ptr gs:[{offset}], {bit}",
            "setc {enabled}",
            offset = const EVENT_FLAGS_OFFSET,
            bit = const INTERRUPT_ENABLED_BIT,
            enabled = out(reg_byte) enabled,
            options(nostack),
        );
    }
    usize::from(enabled) << INTERRUPT_ENABLED_BIT
}

#[cfg(not(test))]
pub(in crate::arch::x86_64) fn enable_interrupts() {
    // Keep the pending indication and IRQ-window hypercall on one vCPU,
    // even if enabling interrupts immediately admits scheduler activity.
    let _preempt = crate::process::preempt::PreemptGuard::new();
    let previous: u64;
    unsafe {
        asm!(
            "mov rax, gs:[{offset}]",
            "2:",
            "mov {enabled}, rax",
            "or {enabled}, {if_mask}",
            "lock cmpxchg gs:[{offset}], {enabled}",
            "jnz 2b",
            offset = const EVENT_FLAGS_OFFSET,
            if_mask = const INTERRUPT_ENABLED,
            enabled = out(reg) _,
            out("rax") previous,
            options(nostack),
        );
        if previous & INTERRUPT_PENDING != 0 {
            hypercall::call(hypercall::SPECIAL_BASE + 1, 0, 0, 0);
        }
    }
}

#[cfg(not(test))]
pub(in crate::arch::x86_64) fn restore_interrupts(flags: usize) {
    if flags as u64 & INTERRUPT_ENABLED != 0 {
        enable_interrupts();
    } else {
        save_and_disable_interrupts();
    }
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

#[cfg(not(test))]
pub(super) unsafe fn register_runtime_event_entries(
    event_base: u64,
    retu_rip: u64,
    syscall_entry: u64,
) -> bool {
    use crate::arch::x86_64::process::table::{KERNEL_CS, USER_CS};

    let star_msr = 0xc000_0081;
    let star = (u64::from(KERNEL_CS.bits()) << 32) | (u64::from(USER_CS.bits() - 16) << 48);
    [
        (star_msr, star),
        (RETU_RIP_MSR, retu_rip),
        (LSTAR_MSR, syscall_entry),
        (EVENT_ENTRY_MSR, event_base),
    ]
    .into_iter()
    .all(|(index, value)| super::write_msr(index, value) && super::read_msr(index) == value)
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
    use super::*;

    const USER_LIMIT: u64 = (1 << 47) - 4096;

    fn return_state() -> UserReturn {
        UserReturn {
            rip: 0x401000,
            rsp: 0x7fff_ffff_0000,
            rcx: 0x1357_2468,
            r11: 0x1234_5678,
            cs: 0x33,
            ss: 0x2b,
            rflags: u64::MAX,
            gsbase: 0xffff_8123_4567_8000,
        }
    }

    #[test]
    fn validates_four_level_userspace_and_exact_selectors() {
        let state = return_state();
        assert!(state.is_valid(USER_LIMIT, 0x33, 0x2b));
        for rsp in [USER_LIMIT, (1 << 47) - 1, 0xffff_8000_0000_0000] {
            assert!(UserReturn {
                rsp,
                ..return_state()
            }
            .is_valid(USER_LIMIT, 0x33, 0x2b));
        }
        for invalid in [
            UserReturn {
                rip: USER_LIMIT,
                ..return_state()
            },
            UserReturn {
                rsp: 1 << 47,
                ..return_state()
            },
            UserReturn {
                cs: 0x23,
                ..return_state()
            },
            UserReturn {
                ss: 0x10,
                ..return_state()
            },
            UserReturn {
                gsbase: 1 << 47,
                ..return_state()
            },
        ] {
            assert!(!invalid.is_valid(USER_LIMIT, 0x33, 0x2b));
        }
    }

    #[test]
    fn publishes_user_state_without_touching_host_event_fields() {
        let page = PvcsPage::zeroed();
        let fields = page.fields.get();
        unsafe {
            (*fields)
                .event_flags
                .store(INTERRUPT_PENDING, Ordering::Relaxed);
            (*fields).event_vector = 14;
            (*fields).event_errcode = 6;
            (*fields).cr2 = 0x1234_0000;
            let state = return_state();
            state.write(fields);
            assert_eq!(
                (*fields).event_flags.load(Ordering::Relaxed),
                INTERRUPT_PENDING
            );
            assert_eq!(
                (
                    (*fields).event_vector,
                    (*fields).event_errcode,
                    (*fields).cr2
                ),
                (14, 6, 0x1234_0000)
            );
            assert_eq!(
                ((*fields).rip, (*fields).rsp, (*fields).rcx, (*fields).r11),
                (state.rip, state.rsp, state.rcx, state.r11)
            );
            assert_eq!(
                ((*fields).user_cs, (*fields).user_ss, (*fields).user_gsbase),
                (state.cs, state.ss, state.gsbase)
            );
            assert_eq!((*fields).eflags, 0x25_0fd7);
            assert_eq!((*fields).eflags & ((3 << 12) | (1 << 14) | (1 << 17)), 0);
            let snapshot = UserReturn::read(fields);
            assert_eq!(
                (snapshot.rip, snapshot.rsp, snapshot.rcx, snapshot.r11),
                (state.rip, state.rsp, state.rcx, state.r11)
            );
            assert_eq!(
                (snapshot.cs, snapshot.ss, snapshot.gsbase),
                (state.cs, state.ss, state.gsbase)
            );
            assert_eq!(snapshot.rflags, u64::from(state.flags()));
        }
    }

    #[test]
    fn snapshots_supervisor_interrupt_independently_of_user_and_fault_fields() {
        let page = PvcsPage::zeroed();
        let fields = page.fields.get();
        unsafe {
            let state = return_state();
            state.write(fields);
            (*fields).event_vector = 0xee;
            (*fields).event_errcode = 0xffff;
            (*fields).cr2 = 0x1234_0000;
            (*fields).eflags = 0x602;
            let interrupt = SupervisorInterrupt::read(fields);
            (*fields).event_vector = 0xfe;
            (*fields).rip = 0;
            (*fields).eflags = 2;
            assert_eq!(interrupt.vector, 0xee);
            assert_eq!(interrupt.rflags, 0x602);
            assert_eq!(
                (interrupt.rip, interrupt.rsp, interrupt.rcx, interrupt.r11),
                (state.rip, state.rsp, state.rcx, state.r11)
            );
        }
    }

    #[test]
    fn virtual_interrupt_flags_preserve_pending_and_nested_masks() {
        const OTHER_BITS: u64 = 1 << 21;
        let flags = AtomicU64::new(OTHER_BITS);
        assert!(!unmask_interrupts(&flags));
        flags.fetch_or(INTERRUPT_PENDING, Ordering::SeqCst);
        assert_eq!(mask_interrupts(&flags), INTERRUPT_ENABLED as usize);
        assert_eq!(mask_interrupts(&flags), 0);
        assert_eq!(
            flags.load(Ordering::Relaxed),
            OTHER_BITS | INTERRUPT_PENDING
        );
        assert!(unmask_interrupts(&flags));
        assert_eq!(
            flags.load(Ordering::Relaxed),
            OTHER_BITS | INTERRUPT_PENDING | INTERRUPT_ENABLED
        );
    }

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
