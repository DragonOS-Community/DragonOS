//! Linux `membarrier(2)` system call (`kernel/sched/membarrier.c`).

use alloc::vec::Vec;
use core::sync::atomic::{fence, Ordering};
use system_error::SystemError;

use crate::{
    arch::{interrupt::TrapFrame, syscall::nr::SYS_MEMBARRIER},
    process::ProcessManager,
    syscall::table::{FormattedSyscallParam, Syscall},
};

// Linux <uapi/linux/membarrier.h> commands.
const MEMBARRIER_CMD_QUERY: i32 = 0;
const MEMBARRIER_CMD_GLOBAL: i32 = 1 << 0;
const MEMBARRIER_CMD_GLOBAL_EXPEDITED: i32 = 1 << 1;
const MEMBARRIER_CMD_REGISTER_GLOBAL_EXPEDITED: i32 = 1 << 2;
const MEMBARRIER_CMD_PRIVATE_EXPEDITED: i32 = 1 << 3;
const MEMBARRIER_CMD_REGISTER_PRIVATE_EXPEDITED: i32 = 1 << 4;

const MEMBARRIER_CMD_BITMASK: usize = (MEMBARRIER_CMD_GLOBAL
    | MEMBARRIER_CMD_GLOBAL_EXPEDITED
    | MEMBARRIER_CMD_REGISTER_GLOBAL_EXPEDITED
    | MEMBARRIER_CMD_PRIVATE_EXPEDITED
    | MEMBARRIER_CMD_REGISTER_PRIVATE_EXPEDITED) as usize;

// Per-mm registration bits stored in `AddressSpace::membarrier_state`.
const MEMBARRIER_STATE_PRIVATE_EXPEDITED: u32 = 1 << 0;
const MEMBARRIER_STATE_GLOBAL_EXPEDITED: u32 = 1 << 2;

#[cfg(target_arch = "x86_64")]
mod x86_ipi {
    use core::sync::atomic::{fence, AtomicU64, Ordering};

    use crate::{
        arch::interrupt::ipi::{send_ipi, IPI_NUM_MEMBARRIER},
        exception::{
            ipi::{IpiKind, IpiTarget},
            HardwareIrqNumber,
        },
        libs::mutex::Mutex,
        mm::percpu::PerCpu,
        process::preempt::PreemptGuard,
        smp::{
            core::smp_get_processor_id,
            cpu::{smp_cpu_manager, smp_cpu_manager_initialized, ProcessorId},
        },
    };

    const MAX_CPU_NUM: usize = PerCpu::MAX_CPU_NUM as usize;

    /// Serializes cross-CPU membarrier broadcasts while keeping IRQs enabled so
    /// concurrent callers can sleep and still service incoming IPIs without deadlock.
    static MEMBARRIER_IPI_LOCK: Mutex<()> = Mutex::new(());
    static MEMBARRIER_EPOCH: AtomicU64 = AtomicU64::new(0);
    static MEMBARRIER_ACK: [AtomicU64; MAX_CPU_NUM] = [const { AtomicU64::new(0) }; MAX_CPU_NUM];

    /// Dedicated x86_64 APIC IPI handler: issues a full memory barrier and
    /// acknowledges the latest broadcast epoch. Lock-free and IRQ-safe.
    pub(crate) fn handle_membarrier_ipi() {
        fence(Ordering::SeqCst);
        let cpu = smp_get_processor_id().data() as usize;
        if let Some(slot) = MEMBARRIER_ACK.get(cpu) {
            let epoch = MEMBARRIER_EPOCH.load(Ordering::Acquire);
            slot.store(epoch, Ordering::Release);
        }
    }

    pub(super) fn sync_other_cpus() {
        fence(Ordering::SeqCst);
        if !smp_cpu_manager_initialized() {
            return;
        }

        let _serialize = MEMBARRIER_IPI_LOCK.lock();
        let _preempt = PreemptGuard::new();
        let my_cpu = smp_get_processor_id();

        let mut targets = [false; MAX_CPU_NUM];
        let mut has_target = false;
        for cpu in smp_cpu_manager().present_cpus().iter_cpu() {
            if cpu == my_cpu || !smp_cpu_manager().is_online_cpu(cpu) {
                continue;
            }
            let idx = cpu.data() as usize;
            if idx < MAX_CPU_NUM {
                targets[idx] = true;
                has_target = true;
            }
        }

        if !has_target {
            return;
        }

        let target_epoch = MEMBARRIER_EPOCH.fetch_add(1, Ordering::SeqCst) + 1;
        let vec = HardwareIrqNumber::new(IPI_NUM_MEMBARRIER.data());
        for (idx, &selected) in targets.iter().enumerate() {
            if selected {
                send_ipi(
                    IpiKind::SpecVector(vec),
                    IpiTarget::Specified(ProcessorId::new(idx as u32)),
                );
            }
        }

        for (idx, &selected) in targets.iter().enumerate() {
            if !selected {
                continue;
            }
            let cpu = ProcessorId::new(idx as u32);
            let mut spins = 0u64;
            while MEMBARRIER_ACK[idx].load(Ordering::Acquire) < target_epoch {
                spins += 1;
                if spins & 1023 == 0 && !smp_cpu_manager().is_online_cpu(cpu) {
                    break;
                }
                core::hint::spin_loop();
            }
        }

        fence(Ordering::SeqCst);
    }
}

#[cfg(target_arch = "x86_64")]
pub(crate) use x86_ipi::handle_membarrier_ipi;

fn membarrier_sync_all_cpus() {
    #[cfg(target_arch = "x86_64")]
    {
        x86_ipi::sync_other_cpus();
    }

    #[cfg(target_arch = "riscv64")]
    {
        use crate::smp::{
            core::smp_get_processor_id,
            cpu::{smp_cpu_manager, smp_cpu_manager_initialized},
        };
        fence(Ordering::SeqCst);
        if smp_cpu_manager_initialized() {
            let my_cpu = smp_get_processor_id();
            let mut mask = 0usize;
            for cpu in smp_cpu_manager().present_cpus().iter_cpu() {
                if cpu != my_cpu && smp_cpu_manager().is_online_cpu(cpu) {
                    let bit = cpu.data() as usize;
                    if bit < usize::BITS as usize {
                        mask |= 1usize << bit;
                    }
                }
            }
            if mask != 0 {
                let _ = sbi_rt::remote_fence_i(sbi_rt::HartMask::from_mask_base(mask, 0));
            }
        }
        fence(Ordering::SeqCst);
    }

    #[cfg(not(any(target_arch = "x86_64", target_arch = "riscv64")))]
    {
        fence(Ordering::SeqCst);
    }
}

pub struct SysMembarrier;

impl Syscall for SysMembarrier {
    fn num_args(&self) -> usize {
        3
    }

    fn handle(&self, args: &[usize], _frame: &mut TrapFrame) -> Result<usize, SystemError> {
        let cmd = args[0] as i32;
        let flags = args[1] as u32;

        // Only MEMBARRIER_CMD_PRIVATE_EXPEDITED_RSEQ (not yet advertised) accepts flags.
        if flags != 0 {
            return Err(SystemError::EINVAL);
        }

        match cmd {
            MEMBARRIER_CMD_QUERY => Ok(MEMBARRIER_CMD_BITMASK),
            MEMBARRIER_CMD_GLOBAL | MEMBARRIER_CMD_GLOBAL_EXPEDITED => {
                membarrier_sync_all_cpus();
                Ok(0)
            }
            MEMBARRIER_CMD_REGISTER_GLOBAL_EXPEDITED => {
                let pcb = ProcessManager::current_pcb();
                if let Some(mm) = pcb.basic().user_vm() {
                    let prev = mm.register_membarrier_state(MEMBARRIER_STATE_GLOBAL_EXPEDITED);
                    if (prev & MEMBARRIER_STATE_GLOBAL_EXPEDITED) == 0 {
                        membarrier_sync_all_cpus();
                    }
                } else {
                    fence(Ordering::SeqCst);
                }
                Ok(0)
            }
            MEMBARRIER_CMD_REGISTER_PRIVATE_EXPEDITED => {
                let pcb = ProcessManager::current_pcb();
                if let Some(mm) = pcb.basic().user_vm() {
                    let prev = mm.register_membarrier_state(MEMBARRIER_STATE_PRIVATE_EXPEDITED);
                    if (prev & MEMBARRIER_STATE_PRIVATE_EXPEDITED) == 0 {
                        membarrier_sync_all_cpus();
                    }
                } else {
                    fence(Ordering::SeqCst);
                }
                Ok(0)
            }
            MEMBARRIER_CMD_PRIVATE_EXPEDITED => {
                let pcb = ProcessManager::current_pcb();
                let registered = pcb.basic().user_vm().is_some_and(|mm| {
                    (mm.membarrier_state() & MEMBARRIER_STATE_PRIVATE_EXPEDITED) != 0
                });
                if !registered {
                    return Err(SystemError::EPERM);
                }
                membarrier_sync_all_cpus();
                Ok(0)
            }
            _ => Err(SystemError::EINVAL),
        }
    }

    fn entry_format(&self, args: &[usize]) -> Vec<FormattedSyscallParam> {
        vec![
            FormattedSyscallParam::new("cmd", format!("{:#x}", args[0] as i32)),
            FormattedSyscallParam::new("flags", format!("{:#x}", args[1] as u32)),
            FormattedSyscallParam::new("cpu_id", format!("{}", args[2] as i32)),
        ]
    }
}

syscall_table_macros::declare_syscall!(SYS_MEMBARRIER, SysMembarrier);
