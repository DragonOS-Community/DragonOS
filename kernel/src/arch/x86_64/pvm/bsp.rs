use core::{arch::asm, ptr::addr_of_mut};

use super::{
    pvcs::{read_pvm_msr, register_early_event_entry, PvcsGpa, PvcsPage},
    range::LinearRange,
    serial,
};

core::arch::global_asm!(include_str!("bsp.S"), options(att_syntax));

const LOAD_PGTBL: u32 = 0x1708_8200;
const FLUSH_CURRENT_ROOTS: u32 = 1;
const SWITCH_CR3_MSR: u32 = 0x4b56_4df7;

static mut EARLY_PVCS: PvcsPage = PvcsPage::zeroed();

extern "C" {
    fn pvm_bsp_event_base();
    fn pvm_bsp_event_rets();
    fn pvm_bsp_check_event();
}

#[no_mangle]
unsafe extern "C" fn pvm_bsp_main(
    start_info_gpa: u64,
    image_va: u64,
    image_gpa: u64,
    supervisor: u64,
    user: u64,
    range_msr: u64,
) -> ! {
    serial::init();
    let Some(pvcs_gpa) = (addr_of_mut!(EARLY_PVCS) as u64)
        .checked_sub(image_va)
        .and_then(|offset| image_gpa.checked_add(offset))
        .and_then(PvcsGpa::new)
    else {
        reject(b"DRAGONOS_PVM reject-bsp-pvcs-gpa\r\n");
    };
    pvcs_gpa.register();
    if !pvcs_gpa.is_registered() {
        reject(b"DRAGONOS_PVM reject-bsp-pvcs-registration\r\n");
    }
    register_early_event_entry(
        pvm_bsp_event_base as *const () as u64,
        pvm_bsp_event_rets as *const () as u64,
    );

    asm!(
        "push rbx",
        "mov ebx, {flags}",
        "syscall",
        "pop rbx",
        flags = const FLUSH_CURRENT_ROOTS,
        inlateout("eax") LOAD_PGTBL => _,
        in("r10") supervisor,
        in("rdx") user,
        lateout("rcx") _,
        lateout("r11") _,
    );
    if read_pvm_msr(SWITCH_CR3_MSR) != user {
        reject(b"DRAGONOS_PVM reject-bsp-root-switch\r\n");
    }
    pvm_bsp_check_event();

    let Ok(window) = LinearRange::for_four_levels(range_msr, 1) else {
        reject(b"DRAGONOS_PVM reject-bsp-window\r\n");
    };
    serial::write(b"DRAGONOS_PVM_BSP_READY image=");
    serial::write_hex(image_va);
    serial::write(b" range-start=");
    serial::write_hex(window.start());
    serial::write(b" range-end=");
    serial::write_hex(window.end());
    serial::write(b" supervisor=");
    serial::write_hex(supervisor);
    serial::write(b" start-info=");
    serial::write_hex(start_info_gpa);
    serial::write(b"\r\n");
    serial::stop();
}

#[no_mangle]
extern "C" fn pvm_bsp_event_failure() -> ! {
    reject(b"DRAGONOS_PVM reject-bsp-event\r\n");
}

fn reject(message: &[u8]) -> ! {
    serial::write(message);
    serial::stop();
}
