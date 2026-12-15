use crate::{
    arch::x86_64::{
        interrupt::{
            check_fatal_stop, dispatch_pvm_irq,
            trap::{
                dispatch_pvm_user_exception, do_debug, do_general_protection, handle_page_fault,
                try_fixup_kernel_exception,
            },
            TrapFrame,
        },
        process::{
            table::{KERNEL_CS, KERNEL_DS, USER_CS, USER_DS},
            ArchPCBInfo,
        },
        syscall::syscall_handler,
    },
    exception::entry::{exit_to_user_mode_prepare, finish_user_mode_exit},
    mm::{ucontext::AddressSpace, MemoryManagementArch, VirtAddr},
    process::ProcessManager,
};

use super::{io_permissions, pvcs, serial, vcpu};
use core::{convert::Infallible, mem::offset_of};
use system_error::SystemError;

core::arch::global_asm!(
    include_str!("event.S"),
    rax = const offset_of!(TrapFrame, rax),
    rbx = const offset_of!(TrapFrame, rbx),
    rbp = const offset_of!(TrapFrame, rbp),
    rdx = const offset_of!(TrapFrame, rdx),
    rsi = const offset_of!(TrapFrame, rsi),
    rdi = const offset_of!(TrapFrame, rdi),
    r8 = const offset_of!(TrapFrame, r8),
    r9 = const offset_of!(TrapFrame, r9),
    r10 = const offset_of!(TrapFrame, r10),
    r12 = const offset_of!(TrapFrame, r12),
    r13 = const offset_of!(TrapFrame, r13),
    r14 = const offset_of!(TrapFrame, r14),
    r15 = const offset_of!(TrapFrame, r15),
    rcx = const offset_of!(TrapFrame, rcx),
    r11 = const offset_of!(TrapFrame, r11),
    ds = const offset_of!(TrapFrame, ds),
    es = const offset_of!(TrapFrame, es),
    func = const offset_of!(TrapFrame, func),
    errcode = const offset_of!(TrapFrame, errcode),
    rip = const offset_of!(TrapFrame, rip),
    cs = const offset_of!(TrapFrame, cs),
    rflags = const offset_of!(TrapFrame, rflags),
    rsp = const offset_of!(TrapFrame, rsp),
    ss = const offset_of!(TrapFrame, ss),
    frame_size = const size_of::<TrapFrame>(),
    task_stack = const vcpu::TASK_STACK_OFFSET,
    options(att_syntax),
);

extern "C" {
    fn pvm_runtime_event_base();
    fn pvm_user_retu();
    fn pvm_user_lstar();
    fn pvm_restore_user_registers(regs: *const TrapFrame, entry_stack: usize) -> !;
}

#[repr(C)]
struct SupervisorEvent {
    vector_error: u64,
    rip: u64,
    cs: u64,
    rflags: u64,
    rsp: u64,
    ss: u64,
    rcx: u64,
    r11: u64,
}

#[repr(C)]
struct SupervisorContext {
    r15: u64,
    r14: u64,
    r13: u64,
    r12: u64,
    r10: u64,
    r9: u64,
    r8: u64,
    rbx: u64,
    rdx: u64,
    rsi: u64,
    rdi: u64,
    rbp: u64,
    rax: u64,
    event: SupervisorEvent,
}

const _: () = {
    assert!(size_of::<SupervisorEvent>() == 64);
    assert!(core::mem::offset_of!(SupervisorContext, event) == 13 * 8);
};

pub(super) unsafe fn init_supervisor() -> bool {
    !pvcs::interrupts_enabled()
        && pvcs::register_runtime_event_entries(
            pvm_runtime_event_base as *const () as u64,
            pvm_user_retu as *const () as u64,
            pvm_user_lstar as *const () as u64,
        )
}

/// The caller must finish schedulable exit work on the task stack and keep
/// virtual interrupts masked until the return.
pub(super) unsafe fn return_to_user(regs: &TrapFrame) -> Result<Infallible, SystemError> {
    assert!(!pvcs::interrupts_enabled());
    let (task_stack, gsbase, io_bitmap) = {
        let pcb = ProcessManager::current_pcb();
        let stack = pcb.kernel_stack().stack_max_address().data();
        let arch = pcb.arch_info_irqsave();
        (stack, arch.gsbase() as u64, arch.io_bitmap())
    };
    let state = pvcs::UserReturn {
        rip: regs.rip,
        rsp: regs.rsp,
        rcx: regs.rcx,
        r11: regs.r11,
        cs: u16::try_from(regs.cs).map_err(|_| SystemError::EINVAL)?,
        ss: u16::try_from(regs.ss).map_err(|_| SystemError::EINVAL)?,
        rflags: regs.rflags,
        gsbase,
    };
    if !state.is_valid(
        crate::arch::MMArch::USER_END_VADDR.data() as u64,
        USER_CS.bits(),
        USER_DS.bits(),
    ) {
        return Err(SystemError::EINVAL);
    }
    if !AddressSpace::current()?.has_installed_root_pair() {
        return Err(SystemError::EFAULT);
    }
    let data_selector = |value: u64| {
        let Ok(selector) = u16::try_from(value) else {
            return 0;
        };
        let descriptor = selector & !3;
        if descriptor == 0 || descriptor == USER_DS.bits() & !3 || descriptor == USER_CS.bits() & !3
        {
            selector
        } else {
            0
        }
    };
    ArchPCBInfo::load_ds_selector_with_fixup(data_selector(regs.ds));
    ArchPCBInfo::load_es_selector_with_fixup(data_selector(regs.es));
    io_permissions::refresh_bitmap(io_bitmap);
    assert_eq!(task_stack % 16, 0);
    let local = vcpu::current_irq_masked();
    local.publish_task_stack(task_stack);
    state.publish();
    finish_user_mode_exit();
    pvm_restore_user_registers(regs, local.entry_stack_top())
}

#[unsafe(naked)]
pub(in crate::arch::x86_64) unsafe extern "sysv64" fn first_user_return() -> ! {
    core::arch::naked_asm!(
        "mov rdi, rsp",
        "and rsp, -16",
        "call {finish}",
        "ud2",
        finish = sym finish_user_event,
    );
}

unsafe extern "sysv64" fn finish_user_event(regs: &mut TrapFrame) -> ! {
    pvcs::save_and_disable_interrupts();
    loop {
        exit_to_user_mode_prepare(regs);
        match return_to_user(regs) {
            Err(SystemError::EINVAL) => {
                regs.errcode = u64::MAX;
                do_general_protection(regs, 0);
                pvcs::save_and_disable_interrupts();
            }
            Err(_) => pvm_unhandled_runtime_event(),
            Ok(never) => match never {},
        }
    }
}

#[no_mangle]
unsafe extern "C" fn pvm_dispatch_user_event(regs: &mut TrapFrame, syscall: u32) -> ! {
    let snapshot = pvcs::UserReturn::snapshot();
    if vcpu::current_irq_masked().take_task_stack() == 0
        || snapshot.cs != USER_CS.bits()
        || snapshot.ss != USER_DS.bits()
    {
        pvm_unhandled_runtime_event();
    }
    regs.cs = u64::from(snapshot.cs);
    regs.ss = u64::from(snapshot.ss);
    regs.rip = snapshot.rip;
    regs.rsp = snapshot.rsp;
    regs.rflags = snapshot.rflags;
    regs.rcx = snapshot.rcx;
    regs.r11 = snapshot.r11;

    let vector = (syscall == 0).then(pvcs::event_vector);
    if let Some(vector) = vector {
        check_fatal_stop(vector);
    }
    let error = if matches!(vector, Some(11..=14 | 17)) {
        u64::from(pvcs::event_error())
    } else {
        0
    };
    let fault_address = (vector == Some(14)).then(pvcs::fault_address);
    crate::rcu::user_exit();
    ProcessManager::current_pcb()
        .arch_info_irqsave()
        .set_gsbase(snapshot.gsbase as usize);
    match vector {
        None => syscall_handler(regs),
        Some(14) => handle_page_fault(regs, error, VirtAddr::new(fault_address.unwrap() as usize)),
        Some(0x80) => do_general_protection(regs, 0),
        Some(vector @ 32..=255) => dispatch_pvm_irq(regs, vector, true),
        Some(vector) => {
            if !dispatch_pvm_user_exception(regs, vector, error) {
                pvm_unhandled_runtime_event();
            }
        }
    }
    finish_user_event(regs);
}

#[no_mangle]
unsafe extern "C" fn pvm_dispatch_supervisor_event(
    context: &mut SupervisorContext,
    interrupt: u32,
) {
    let event = &mut context.event;
    if interrupt != 0 {
        let snapshot = pvcs::SupervisorInterrupt::snapshot();
        check_fatal_stop(snapshot.vector);
        if !(32..=255).contains(&snapshot.vector) {
            pvm_unhandled_runtime_event();
        }
        *event = SupervisorEvent {
            vector_error: u64::from(snapshot.vector) << 32,
            rip: snapshot.rip,
            cs: u64::from(KERNEL_CS.bits()),
            rflags: snapshot.rflags,
            rsp: snapshot.rsp,
            ss: u64::from(KERNEL_DS.bits()),
            rcx: snapshot.rcx,
            r11: snapshot.r11,
        };
    }
    if event.cs != u64::from(KERNEL_CS.bits()) || event.ss != u64::from(KERNEL_DS.bits()) {
        pvm_unhandled_runtime_event();
    }
    let mut regs = TrapFrame {
        r15: context.r15,
        r14: context.r14,
        r13: context.r13,
        r12: context.r12,
        r11: event.r11,
        r10: context.r10,
        r9: context.r9,
        r8: context.r8,
        rbx: context.rbx,
        rcx: event.rcx,
        rdx: context.rdx,
        rsi: context.rsi,
        rdi: context.rdi,
        rbp: context.rbp,
        ds: event.ss,
        es: event.ss,
        rax: context.rax,
        func: 0,
        errcode: u64::MAX,
        rip: event.rip,
        cs: event.cs,
        rflags: event.rflags,
        rsp: event.rsp,
        ss: event.ss,
    };
    let vector = (event.vector_error >> 32) as u32;
    if interrupt != 0 {
        dispatch_pvm_irq(&mut regs, vector, false);
        if vector == crate::arch::driver::apic::apic_timer::APIC_TIMER_IRQ_NUM.data() {
            super::bsp::note_timer_event();
        }
    } else {
        match vector {
            1 => do_debug(&mut regs, 0),
            14 => {
                let address = VirtAddr::new(pvcs::fault_address() as usize);
                handle_page_fault(&mut regs, u64::from(event.vector_error as u32), address);
            }
            11 | 13 if try_fixup_kernel_exception(&mut regs) => {}
            _ => pvm_unhandled_runtime_event(),
        }
    }
    pvcs::save_and_disable_interrupts();
    event.rip = regs.rip;
    event.rflags = regs.rflags;
    event.rsp = regs.rsp;
    event.rcx = regs.rcx;
    event.r11 = regs.r11;
    context.r15 = regs.r15;
    context.r14 = regs.r14;
    context.r13 = regs.r13;
    context.r12 = regs.r12;
    context.r10 = regs.r10;
    context.r9 = regs.r9;
    context.r8 = regs.r8;
    context.rbx = regs.rbx;
    context.rdx = regs.rdx;
    context.rsi = regs.rsi;
    context.rdi = regs.rdi;
    context.rbp = regs.rbp;
    context.rax = regs.rax;
}

#[no_mangle]
extern "C" fn pvm_unhandled_runtime_event() -> ! {
    serial::write(b"DRAGONOS_PVM reject-runtime-event\r\n");
    serial::stop();
}
