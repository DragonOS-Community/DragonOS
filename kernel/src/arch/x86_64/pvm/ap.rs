use alloc::boxed::Box;
use core::{
    hint::spin_loop,
    mem::offset_of,
    ptr::{addr_of, copy_nonoverlapping},
    sync::atomic::{fence, AtomicBool, AtomicUsize, Ordering},
};

use system_error::SystemError;

use crate::{
    arch::{
        driver::apic::{CurrentApic, LocalAPIC},
        CurrentIrqArch, CurrentSchedArch, CurrentTimeArch, MMArch,
    },
    exception::InterruptArch,
    libs::spinlock::SpinLock,
    mm::{
        allocator::{
            page_frame::{
                allocate_page_frames_below, deallocate_page_frames, PageFrameCount, PhysPageFrame,
            },
            physical::PhysicalBox,
        },
        page::{EntryFlags, PageEntry, PageTable},
        percpu::PerCpu,
        MemoryManagementArch, PhysAddr, VirtAddr, IDLE_PROCESS_ADDRESS_SPACE,
    },
    process::ProcessManager,
    sched::SchedArch,
    smp::{
        cpu::{smp_cpu_manager, CpuHpCpuState, ProcessorId},
        init::do_ap_start_stage2,
    },
    time::TimeArch,
};

use super::{
    event, io_permissions, mmu,
    pvcs::{register_early_event_entry, PvcsGpa},
    serial,
    vcpu::{self, VcpuLocal},
};

pub(super) const SIPI_LIMIT: u64 = 0x10_0000;
static SIPI_PAGE: AtomicUsize = AtomicUsize::new(0);
const AP_START_TIMEOUT_NS: usize = 1_000_000_000;
static TRAMPOLINE: SpinLock<Option<Trampoline>> = SpinLock::new(None);
static LOCAL: [SpinLock<Option<Box<Handoff>>>; PerCpu::MAX_CPU_NUM as usize] =
    [const { SpinLock::new(None) }; PerCpu::MAX_CPU_NUM as usize];

#[repr(C)]
struct TrampolineArgs {
    root: u64,
    stack: usize,
    handoff: *const Handoff,
    entry: unsafe extern "C" fn(*const Handoff) -> !,
}

struct Handoff {
    cpu: ProcessorId,
    local: PhysicalBox<VcpuLocal>,
    pvcs: PvcsGpa,
    supervisor_root: u64,
    user_root: u64,
    entered: AtomicBool,
    left_trampoline: AtomicBool,
}

core::arch::global_asm!(
    include_str!("ap.S"),
    root = const offset_of!(TrampolineArgs, root),
    stack = const offset_of!(TrampolineArgs, stack),
    handoff = const offset_of!(TrampolineArgs, handoff),
    entry = const offset_of!(TrampolineArgs, entry),
    args_size = const size_of::<TrampolineArgs>(),
    options(att_syntax),
);

extern "C" {
    static pvm_ap_trampoline: u8;
    static pvm_ap_trampoline_args: u8;
    static pvm_ap_trampoline_end: u8;
    fn pvm_bsp_event_base();
    fn pvm_bsp_event_rets();
    fn pvm_bsp_check_event();
}

struct Frames(PhysAddr, PageFrameCount);

impl Frames {
    fn below(count: usize, inclusive_limit: usize) -> Result<Self, SystemError> {
        let (physical, count) = unsafe {
            allocate_page_frames_below(PageFrameCount::new(count), PhysAddr::new(inclusive_limit))
        }
        .ok_or(SystemError::ENOMEM)?;
        Ok(Self(physical, count))
    }
}

impl Drop for Frames {
    fn drop(&mut self) {
        unsafe { deallocate_page_frames(PhysPageFrame::new(self.0), self.1) };
    }
}

struct Trampoline {
    code: PhysAddr,
    tables: Frames,
    poisoned: bool,
}

impl Trampoline {
    fn build() -> Result<Self, SystemError> {
        let code = sipi_page().ok_or(SystemError::ENOSPC)?;
        let tables = Frames::below(MMArch::PAGE_LEVELS, u32::MAX as usize)?;
        let code_va = unsafe { MMArch::phys_2_virt(code) }.ok_or(SystemError::EFAULT)?;
        let tables_va = unsafe { MMArch::phys_2_virt(tables.0) }.ok_or(SystemError::EFAULT)?;
        let template = PhysAddr::new(mmu::kernel_template().ok_or(SystemError::EFAULT)? as usize);
        let source = addr_of!(pvm_ap_trampoline);
        let length = addr_of!(pvm_ap_trampoline_end) as usize - source as usize;
        if length > MMArch::PAGE_SIZE || code.data() == 0 {
            return Err(SystemError::EINVAL);
        }

        let top = MMArch::PAGE_LEVELS - 1;
        let base = VirtAddr::new(0);
        let identity = VirtAddr::new(code.data());
        // NX is inherited through every ancestor. Only this identity branch
        // needs executable entries; the shared high slots retain their flags.
        let identity_flags = EntryFlags::<MMArch>::new()
            .set_write(true)
            .set_user(false)
            .set_execute(true);
        unsafe {
            MMArch::write_bytes(tables_va, 0, MMArch::PAGE_LEVELS * MMArch::PAGE_SIZE);
            copy_nonoverlapping(source, code_va.data() as *mut u8, length);
            let template = PageTable::<MMArch>::new(base, template, top);
            let root = PageTable::<MMArch>::new(base, tables.0, top);
            MMArch::copy_kernel_root_slots(&template, &root);
            // SIPI addresses are below 1 MiB, so the low path uses index 0
            // at every directory level and an identity leaf in the last table.
            for level in (1..=top).rev() {
                let current = tables.0 + (top - level) * MMArch::PAGE_SIZE;
                let child = current + MMArch::PAGE_SIZE;
                let table = PageTable::<MMArch>::new(base, current, level);
                table
                    .set_entry(0, PageEntry::new(child, identity_flags))
                    .unwrap();
            }
            let leaf = PageTable::<MMArch>::new(base, tables.0 + top * MMArch::PAGE_SIZE, 0);
            leaf.set_entry(
                identity.data() >> MMArch::PAGE_SHIFT,
                PageEntry::new(code, identity_flags),
            )
            .unwrap();
        }
        Ok(Self {
            code,
            tables,
            poisoned: false,
        })
    }

    unsafe fn write_args(&self, args: TrampolineArgs) {
        let offset =
            addr_of!(pvm_ap_trampoline_args) as usize - addr_of!(pvm_ap_trampoline) as usize;
        let address = MMArch::phys_2_virt(self.code).unwrap() + offset;
        (address.data() as *mut TrampolineArgs).write(args);
    }
}

pub(super) fn set_sipi_page(address: u64) {
    SIPI_PAGE.store(address as usize, Ordering::Release);
}

pub(super) fn sipi_page() -> Option<PhysAddr> {
    let address = SIPI_PAGE.load(Ordering::Acquire);
    (address != 0).then(|| PhysAddr::new(address))
}

pub(in crate::arch::x86_64) fn prepare() {
    match Trampoline::build() {
        Ok(trampoline) => *TRAMPOLINE.lock() = Some(trampoline),
        Err(error) => log::error!("Cannot prepare the PVM AP trampoline: {error:?}"),
    }
}

pub(in crate::arch::x86_64) fn finish() {
    let temporary = {
        let mut startup = TRAMPOLINE.lock();
        if LOCAL.iter().all(|slot| {
            slot.lock()
                .as_ref()
                .is_none_or(|handoff| handoff.left_trampoline.load(Ordering::Acquire))
        }) {
            startup.take()
        } else {
            None
        }
    };
    // An AP can still reference the trampoline after timeout or early rejection.
    drop(temporary);
}

pub(in crate::arch::x86_64) fn start(
    cpu: ProcessorId,
    state: &CpuHpCpuState,
) -> Result<(), SystemError> {
    let thread = state.thread().as_ref().ok_or(SystemError::EINVAL)?;
    let stack = unsafe { thread.kernel_stack_force_ref() }
        .stack_max_address()
        .data();
    let context = VcpuLocal::allocate(cpu.data())?;
    let gpa = context.phys_addr().ok_or(SystemError::EFAULT)?;
    let idle = IDLE_PROCESS_ADDRESS_SPACE();
    let handoff = Box::try_new(Handoff {
        cpu,
        local: context,
        pvcs: PvcsGpa::new(gpa.data() as u64).ok_or(SystemError::EFAULT)?,
        supervisor_root: mmu::kernel_template().ok_or(SystemError::EFAULT)?,
        user_root: idle.table_paddr().data() as u64,
        entered: AtomicBool::new(false),
        left_trampoline: AtomicBool::new(false),
    })
    .map_err(|_| SystemError::ENOMEM)?;
    let mut startup = TRAMPOLINE.lock();
    let startup = startup.as_mut().ok_or(SystemError::ENODEV)?;
    if startup.poisoned {
        return Err(SystemError::EIO);
    }
    let mut slot = LOCAL[cpu.data() as usize].lock();
    if slot.is_some() {
        return Err(SystemError::EBUSY);
    }
    let handoff = &**slot.insert(handoff);
    unsafe {
        startup.write_args(TrampolineArgs {
            root: startup.tables.0.data() as u64,
            stack,
            handoff,
            entry: ap_entry,
        });
    }
    fence(Ordering::Release);
    let vector = (startup.code.data() >> MMArch::PAGE_SHIFT) as u8;
    let end = CurrentTimeArch::cal_expire_cycles(AP_START_TIMEOUT_NS);
    if let Err(error) = super::super::smp::startup::send_startup(cpu, vector) {
        state.complete_pvm_bringup(Err(error));
    }
    let result = loop {
        if let Some(result) = state.pvm_bringup_result() {
            break result;
        }
        if CurrentTimeArch::get_cycles() >= end {
            state.complete_pvm_bringup(Err(SystemError::ETIMEDOUT));
        }
        spin_loop();
    };
    if !handoff.entered.load(Ordering::Acquire) {
        startup.poisoned = true;
    }
    if result.is_ok() {
        serial::write(b"DRAGONOS_PVM_AP_READY cpu=");
        serial::write_hex(u64::from(cpu.data()));
        serial::write(b"\r\n");
    }
    result
}

impl Handoff {
    fn reject(&self, reason: &[u8], error: SystemError) -> ! {
        serial::write(reason);
        let state = smp_cpu_manager().cpuhp_state(self.cpu);
        state.confirm_pvm_start_parked();
        state.complete_pvm_bringup(Err(error));
        serial::stop();
    }

    fn park_cancelled(&self) -> ! {
        smp_cpu_manager()
            .cpuhp_state(self.cpu)
            .confirm_pvm_start_parked();
        serial::stop();
    }
}

unsafe extern "C" fn ap_entry(handoff: *const Handoff) -> ! {
    let handoff = &*handoff;
    // The assembly no longer reads the shared SIPI arguments after this call.
    handoff.entered.store(true, Ordering::Release);
    if smp_cpu_manager()
        .cpuhp_state(handoff.cpu)
        .pvm_bringup_result()
        .is_some()
    {
        handoff.park_cancelled();
    }
    serial::write(b"DRAGONOS_PVM_AP_ENTRY cpu=");
    serial::write_hex(u64::from(handoff.cpu.data()));
    serial::write(b"\r\n");
    if super::cpuid(0x4000_0002, 0).ebx != 0x4d5650 {
        handoff.reject(
            b"DRAGONOS_PVM reject-ap-capability\r\n",
            SystemError::ENODEV,
        );
    }
    handoff.pvcs.register();
    if !handoff.pvcs.is_registered() {
        handoff.reject(b"DRAGONOS_PVM reject-ap-pvcs\r\n", SystemError::EIO);
    }
    register_early_event_entry(
        pvm_bsp_event_base as *const () as u64,
        pvm_bsp_event_rets as *const () as u64,
    );
    pvm_bsp_check_event();
    // A changed user-root readback proves LOAD_PGTBL ran. The PVM host
    // installs both roots in that hypercall before resuming the guest.
    if !vcpu::bind(core::ptr::from_ref(&*handoff.local).cast_mut())
        || mmu::user_root_matches(handoff.user_root)
        || !mmu::load_roots(handoff.supervisor_root, handoff.user_root)
    {
        handoff.reject(
            b"DRAGONOS_PVM reject-ap-root-or-gs\r\n",
            SystemError::EFAULT,
        );
    }
    handoff.left_trampoline.store(true, Ordering::Release);
    vcpu::current_irq_masked().record_roots(handoff.supervisor_root, handoff.user_root);
    if !event::init_supervisor() || CurrentIrqArch::arch_ap_early_irq_init().is_err() {
        handoff.reject(
            b"DRAGONOS_PVM reject-ap-event-or-apic\r\n",
            SystemError::ENODEV,
        );
    }
    let expected = super::super::smp::SMP_BOOT_DATA.phys_id(handoff.cpu.data() as usize);
    if CurrentApic.id().data() as usize != expected {
        CurrentApic.disable_local_apic();
        handoff.reject(b"DRAGONOS_PVM reject-ap-apic-id\r\n", SystemError::EIO);
    }
    io_permissions::bind_virtual_tr();
    finish_ap_startup(handoff);
}

fn finish_ap_startup(handoff: &Handoff) -> ! {
    let cpu = handoff.cpu;
    let state = smp_cpu_manager().cpuhp_state(cpu);
    if state.pvm_bringup_result().is_some() {
        CurrentApic.disable_local_apic();
        handoff.park_cancelled();
    }
    if let Err(error) = do_ap_start_stage2() {
        CurrentApic.disable_local_apic();
        crate::arch::kvm_para::shutdown_time();
        handoff.reject(b"DRAGONOS_PVM reject-ap-local-init\r\n", error);
    }

    // The local scheduler setup uses no ordinary RCU read-side sections.
    // Complete its timer programming before admitting this CPU to RCU.
    CurrentSchedArch::initial_setup_sched_local();
    unsafe { crate::mm::tlb::initialize_idle_root() };
    if !crate::rcu::cpu_try_starting(cpu, || state.complete_pvm_bringup(Ok(()))) {
        IDLE_PROCESS_ADDRESS_SPACE().active_cpus_clear(cpu);
        unsafe { crate::mm::tlb::tlb_state_clear_loaded_mm() };
        crate::time::deadline::cancel_local_cpu_start();
        CurrentApic.disable_local_apic();
        crate::arch::kvm_para::shutdown_time();
        handoff.park_cancelled();
    }

    CurrentSchedArch::enable_sched_local();
    ProcessManager::arch_idle_func();
}
