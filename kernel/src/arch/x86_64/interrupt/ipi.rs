use alloc::sync::Arc;
use core::sync::atomic::{fence, AtomicBool, Ordering};
use log::error;
use system_error::SystemError;
use x86::apic::ApicId;

use crate::{
    arch::{
        driver::apic::{lapic_vector::local_apic_chip, CurrentApic, LocalAPIC},
        process::stop_this_cpu,
        smp::SMP_BOOT_DATA,
    },
    exception::{
        interrupt_context::IrqContext,
        ipi::{FlushTLBIpiHandler, IpiKind, IpiTarget, KickCpuIpiHandler},
        irqdata::{IrqData, IrqLineStatus},
        irqdesc::{irq_desc_manager, IrqFlow, IrqHandler},
        HardwareIrqNumber, IrqNumber,
    },
    libs::mutex::Mutex,
    mm::percpu::PerCpu,
    process::preempt::PreemptGuard,
    smp::{
        core::smp_get_processor_id,
        cpu::{smp_cpu_manager, ProcessorId},
    },
};

pub const IPI_NUM_KICK_CPU: IrqNumber = IrqNumber::new(200);
pub const IPI_NUM_FLUSH_TLB: IrqNumber = IrqNumber::new(201);
pub const IPI_NUM_STOP_CPU: IrqNumber = IrqNumber::new(202);
pub const IPI_NUM_LOADED_VMCS_CLEAR: IrqNumber = IrqNumber::new(203);
const IPI_NUM_MEMBARRIER: IrqNumber = IrqNumber::new(204);
pub const IPI_NUM_CLOCKEVENT: IrqNumber = IrqNumber::new(205);
const IPI_NUM_RESCHEDULE: IrqNumber = IrqNumber::new(206);

/// These vectors are owned by the local APIC, including during IOAPIC setup.
pub(crate) const LOCAL_IPI_IRQS: &[IrqNumber] = &[
    IPI_NUM_KICK_CPU,
    IPI_NUM_FLUSH_TLB,
    IPI_NUM_STOP_CPU,
    IPI_NUM_LOADED_VMCS_CLEAR,
    IPI_NUM_MEMBARRIER,
    IPI_NUM_CLOCKEVENT,
    IPI_NUM_RESCHEDULE,
];
/// IPI的种类(架构相关，指定了向量号)
#[derive(Debug, Copy, Clone, Eq, PartialEq)]
#[repr(u32)]
pub enum ArchIpiKind {
    KickCpu = IPI_NUM_KICK_CPU.data(),
    FlushTLB = IPI_NUM_FLUSH_TLB.data(),
    StopCpu = IPI_NUM_STOP_CPU.data(),
    SpecVector(HardwareIrqNumber),
}

impl From<IpiKind> for ArchIpiKind {
    fn from(kind: IpiKind) -> Self {
        match kind {
            IpiKind::KickCpu => ArchIpiKind::KickCpu,
            IpiKind::FlushTLB => ArchIpiKind::FlushTLB,
            IpiKind::StopCpu => ArchIpiKind::StopCpu,
            IpiKind::SpecVector(vec) => ArchIpiKind::SpecVector(vec),
        }
    }
}

impl From<ArchIpiKind> for u8 {
    fn from(value: ArchIpiKind) -> Self {
        match value {
            ArchIpiKind::KickCpu => IPI_NUM_KICK_CPU.data() as u8,
            ArchIpiKind::FlushTLB => IPI_NUM_FLUSH_TLB.data() as u8,
            ArchIpiKind::StopCpu => IPI_NUM_STOP_CPU.data() as u8,
            ArchIpiKind::SpecVector(vec) => (vec.data() & 0xFF) as u8,
        }
    }
}

/// IPI投递目标
#[derive(Debug, Copy, Clone, Eq, PartialEq)]
pub enum ArchIpiTarget {
    /// 当前CPU
    Current,
    /// 所有CPU
    All,
    /// 除了当前CPU以外的所有CPU
    Other,
    /// 指定的CPU
    Specified(x86::apic::ApicId),
}

impl From<IpiTarget> for ArchIpiTarget {
    fn from(target: IpiTarget) -> Self {
        match target {
            IpiTarget::Current => ArchIpiTarget::Current,
            IpiTarget::All => ArchIpiTarget::All,
            IpiTarget::Other => ArchIpiTarget::Other,
            IpiTarget::Specified(cpu_id) => {
                ArchIpiTarget::Specified(Self::cpu_id_to_apic_id(cpu_id))
            }
        }
    }
}

impl From<ArchIpiTarget> for ApicId {
    fn from(val: ArchIpiTarget) -> Self {
        if let ArchIpiTarget::Specified(id) = val {
            return id;
        } else if CurrentApic.x2apic_enabled() {
            return x86::apic::ApicId::X2Apic(0);
        } else {
            return x86::apic::ApicId::XApic(0);
        }
    }
}

impl ArchIpiTarget {
    #[allow(dead_code)]
    pub fn shorthand(&self) -> u8 {
        match self {
            ArchIpiTarget::Specified(_) => 0,
            ArchIpiTarget::Current => 1,
            ArchIpiTarget::All => 2,
            ArchIpiTarget::Other => 3,
        }
    }

    #[inline(always)]
    fn cpu_id_to_apic_id(cpu_id: ProcessorId) -> x86::apic::ApicId {
        let apic_id = SMP_BOOT_DATA.phys_id(cpu_id.data() as usize) as u32;
        if CurrentApic.x2apic_enabled() {
            x86::apic::ApicId::X2Apic(apic_id)
        } else {
            x86::apic::ApicId::XApic(apic_id as u8)
        }
    }
}

impl From<ArchIpiTarget> for x86::apic::DestinationShorthand {
    fn from(val: ArchIpiTarget) -> Self {
        match val {
            ArchIpiTarget::Specified(_) => x86::apic::DestinationShorthand::NoShorthand,
            ArchIpiTarget::Current => x86::apic::DestinationShorthand::Myself,
            ArchIpiTarget::All => x86::apic::DestinationShorthand::AllIncludingSelf,
            ArchIpiTarget::Other => x86::apic::DestinationShorthand::AllExcludingSelf,
        }
    }
}

// One broadcast at a time, so each target has at most one outstanding IPI.
// The interrupt handler never needs the sender's mutex.
static MEMBARRIER_IPI_LOCK: Mutex<()> = Mutex::new(());
static MEMBARRIER_PENDING: [AtomicBool; PerCpu::MAX_CPU_NUM as usize] =
    [const { AtomicBool::new(false) }; PerCpu::MAX_CPU_NUM as usize];

/// Order the caller's accesses against every CPU that can run userspace.
/// Keep IRQs enabled while acquiring the sleeping mutex and awaiting replies.
pub(crate) fn membarrier_sync() {
    let manager = smp_cpu_manager();
    if manager.present_cpus_count() <= 1 {
        fence(Ordering::SeqCst);
        return;
    }

    let _serialize = MEMBARRIER_IPI_LOCK.lock();
    let _preempt = PreemptGuard::new();
    // Syscall entry and return do not themselves provide full barriers.
    fence(Ordering::SeqCst);
    let mut targets = manager.online_cpus();
    targets.set(smp_get_processor_id(), false);
    let vector = HardwareIrqNumber::new(IPI_NUM_MEMBARRIER.data());
    for cpu in targets.iter_cpu() {
        MEMBARRIER_PENDING[cpu.data() as usize].store(true, Ordering::Release);
        send_ipi(IpiKind::SpecVector(vector), IpiTarget::Specified(cpu));
    }
    for cpu in targets.iter_cpu() {
        let pending = &MEMBARRIER_PENDING[cpu.data() as usize];
        // An online CPU can only leave via irreversible local shutdown.
        while pending.load(Ordering::Acquire) && manager.is_online_cpu(cpu) {
            core::hint::spin_loop();
        }
    }
    fence(Ordering::SeqCst);
}

/// Notify the target of a reschedule request already published under its rq lock.
#[inline]
pub(crate) fn send_reschedule(cpu: ProcessorId) {
    send_ipi(
        IpiKind::SpecVector(HardwareIrqNumber::new(IPI_NUM_RESCHEDULE.data())),
        IpiTarget::Specified(cpu),
    );
}

#[inline(always)]
pub fn send_ipi(kind: IpiKind, target: IpiTarget) {
    // debug!("send_ipi: {:?} {:?}", kind, target);

    let ipi_vec = ArchIpiKind::from(kind).into();
    let target = ArchIpiTarget::from(target);
    let shorthand: x86::apic::DestinationShorthand = target.into();
    let destination: x86::apic::ApicId = target.into();
    let icr = if CurrentApic.x2apic_enabled() {
        // debug!("send_ipi: x2apic");
        x86::apic::Icr::for_x2apic(
            ipi_vec,
            destination,
            shorthand,
            x86::apic::DeliveryMode::Fixed,
            x86::apic::DestinationMode::Physical,
            x86::apic::DeliveryStatus::Idle,
            x86::apic::Level::Assert,
            x86::apic::TriggerMode::Edge,
        )
    } else {
        // debug!("send_ipi: xapic");
        x86::apic::Icr::for_xapic(
            ipi_vec,
            destination,
            shorthand,
            x86::apic::DeliveryMode::Fixed,
            x86::apic::DestinationMode::Physical,
            x86::apic::DeliveryStatus::Idle,
            x86::apic::Level::Assert,
            x86::apic::TriggerMode::Edge,
        )
    };

    CurrentApic.write_icr(icr);
}

pub(in crate::arch::x86_64) fn send_ap_init(
    cpu: ProcessorId,
    level: x86::apic::Level,
) -> Result<(), SystemError> {
    send_ap_ipi(
        cpu,
        0,
        x86::apic::DeliveryMode::Init,
        level,
        x86::apic::TriggerMode::Level,
    )
}

pub(in crate::arch::x86_64) fn send_ap_startup(
    cpu: ProcessorId,
    vector: u8,
) -> Result<(), SystemError> {
    send_ap_ipi(
        cpu,
        vector,
        x86::apic::DeliveryMode::StartUp,
        x86::apic::Level::Assert,
        x86::apic::TriggerMode::Edge,
    )
}

fn send_ap_ipi(
    cpu: ProcessorId,
    vector: u8,
    delivery: x86::apic::DeliveryMode,
    level: x86::apic::Level,
    trigger: x86::apic::TriggerMode,
) -> Result<(), SystemError> {
    if cpu.data() as usize >= SMP_BOOT_DATA.cpu_count() {
        return Err(SystemError::EINVAL);
    }
    let target: ArchIpiTarget = IpiTarget::Specified(cpu).into();
    let icr = if CurrentApic.x2apic_enabled() {
        x86::apic::Icr::for_x2apic(
            vector,
            target.into(),
            x86::apic::DestinationShorthand::NoShorthand,
            delivery,
            x86::apic::DestinationMode::Physical,
            x86::apic::DeliveryStatus::Idle,
            level,
            trigger,
        )
    } else {
        x86::apic::Icr::for_xapic(
            vector,
            target.into(),
            x86::apic::DestinationShorthand::NoShorthand,
            delivery,
            x86::apic::DestinationMode::Physical,
            x86::apic::DeliveryStatus::Idle,
            level,
            trigger,
        )
    };
    #[cfg(feature = "pvm")]
    {
        crate::arch::x86_64::driver::apic::write_startup_icr(icr)
    }
    #[cfg(not(feature = "pvm"))]
    {
        CurrentApic.write_icr(icr);
        Ok(())
    }
}

/// 初始化IPI处理函数
pub fn arch_ipi_handler_init() {
    for &irq in LOCAL_IPI_IRQS {
        do_init_irq_handler(irq);
    }
}

fn do_init_irq_handler(irq: IrqNumber) {
    let desc = irq_desc_manager().lookup(irq).unwrap();
    let irq_data: Arc<IrqData> = desc.irq_data();
    let mut chip_info_guard = irq_data.chip_info_write_irqsave();
    chip_info_guard.set_chip(Some(local_apic_chip().clone()));

    desc.modify_status(IrqLineStatus::IRQ_LEVEL, IrqLineStatus::empty());
    drop(chip_info_guard);
    desc.set_handler(IrqFlow::Ipi);
}

pub(crate) fn dispatch_ipi(irq: IrqNumber, context: &IrqContext) {
    let rearmed = context.outermost() && crate::time::deadline::exit_idle(context.cpu());
    match irq {
        IPI_NUM_RESCHEDULE => {
            // The target may have scheduled before delivery. IRQ exit checks
            // the outstanding request without marking a replacement task.
            CurrentApic.send_eoi();
            #[cfg(feature = "fifo_demo")]
            crate::sched::fifo_demo::note_reschedule_ipi();
        }
        IPI_NUM_KICK_CPU => {
            KickCpuIpiHandler.handle(irq, None, None).ok();
        }
        IPI_NUM_FLUSH_TLB => {
            FlushTLBIpiHandler.handle(irq, None, None).ok();
            CurrentApic.send_eoi();
        }
        IPI_NUM_STOP_CPU => {
            CurrentApic.send_eoi();
            stop_this_cpu();
        }
        IPI_NUM_LOADED_VMCS_CLEAR => {
            crate::arch::vm::vmx::VmxKvmFunc::handle_remote_loaded_vmcs_clear();
            CurrentApic.send_eoi();
        }
        IPI_NUM_MEMBARRIER => {
            // A locked exchange is both a full x86 memory barrier and
            // the acknowledgement of the sender's published request.
            MEMBARRIER_PENDING[context.cpu().data() as usize].swap(false, Ordering::SeqCst);
            CurrentApic.send_eoi();
        }
        IPI_NUM_CLOCKEVENT => {
            if !rearmed {
                crate::time::deadline::reprogram_local();
            }
            CurrentApic.send_eoi();
        }
        _ => {
            error!("Unknown IPI: {}", irq.data());
            CurrentApic.send_eoi();
        }
    }
}

/// Exercise real NMI delivery while ordinary interrupts are masked.
#[cfg(all(feature = "nmi_selftest", not(feature = "pvm")))]
pub(crate) fn nmi_selftest() {
    use crate::{arch::CurrentIrqArch, exception::InterruptArch};
    use x86::apic::{
        DeliveryMode, DeliveryStatus, DestinationMode, DestinationShorthand, Icr, Level,
        TriggerMode,
    };

    let _irq = unsafe { CurrentIrqArch::save_and_disable_irq() };
    let cpu = crate::smp::core::smp_get_processor_id();
    let icr = if CurrentApic.x2apic_enabled() {
        Icr::for_x2apic
    } else {
        Icr::for_xapic
    };
    CurrentApic.write_icr(icr(
        0,
        ArchIpiTarget::cpu_id_to_apic_id(cpu),
        DestinationShorthand::NoShorthand,
        DeliveryMode::NMI,
        DestinationMode::Physical,
        DeliveryStatus::Idle,
        Level::Assert,
        TriggerMode::Edge,
    ));
    loop {
        core::hint::spin_loop();
    }
}
