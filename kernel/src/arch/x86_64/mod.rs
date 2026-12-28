#[macro_use]
pub mod asm;
mod acpi;
pub mod cpu;
pub mod driver;
pub mod elf;
pub mod filesystem;
pub mod fpu;
pub mod init;
pub mod interrupt;
pub mod ipc;
#[cfg(not(feature = "pvm"))]
pub mod kexec;
pub mod kprobe;
pub mod kvm_para;
pub mod libs;
pub mod mm;
pub mod msi;
pub(crate) mod paging;
pub mod pci;
pub mod process;
pub mod pvclock;
#[cfg(feature = "pvm")]
#[allow(dead_code)]
pub(crate) mod pvm;
pub mod rand;
pub mod reboot;
pub mod sched;
pub mod smp;
pub mod syscall;
pub mod text_patch;
pub mod time;
pub mod vm;

pub use self::pci::pci::X86_64PciArch as PciArch;

/// 导出内存管理的Arch结构体
pub use self::mm::X86_64MMArch as MMArch;

pub use interrupt::X86_64InterruptArch as CurrentIrqArch;

pub use crate::arch::asm::pio::X86_64PortIOArch as CurrentPortIOArch;

#[allow(unused_imports)]
pub use crate::arch::ipc::signal::X86_64SignalArch as CurrentSignalArch;
pub use crate::arch::time::X86_64TimeArch as CurrentTimeArch;

pub use crate::arch::ipc::signal::X86SigStack as SigStackArch;

pub use crate::arch::elf::X86_64ElfArch as CurrentElfArch;

pub use crate::arch::smp::X86_64SMPArch as CurrentSMPArch;

pub use crate::arch::sched::X86_64SchedArch as CurrentSchedArch;

pub use crate::arch::vm::KvmArchManager as CurrentKvmManager;

pub use crate::arch::vm::kvm_host::X86KvmArch as KvmArch;

pub use crate::arch::vm::x86_kvm_ops as kvm_arch_ops;

pub use crate::arch::vm::kvm_host::vcpu::X86VcpuArch as VirtCpuArch;
pub use crate::arch::vm::kvm_host::KvmVcpuStat as VirtCpuStat;

#[cfg(not(feature = "pvm"))]
pub use crate::arch::kexec as KexecArch;

/// Check non-task contexts without reading the PCB slot on an unknown stack.
#[cfg(all(target_os = "none", not(feature = "pvm")))]
pub(crate) fn panic_requires_stop() -> bool {
    use crate::process::ProcessManager;

    if !ProcessManager::initialized() {
        return true;
    }
    // An AP can start on a temporary stack before loading its task register.
    let Some(cpu) = process::table::TSSManager::current_cpu_from_tr() else {
        return true;
    };
    let rsp = x86::current::registers::rsp() as usize;
    if interrupt::ist::on_double_fault_stack(rsp)
        || crate::exception::interrupt_context::in_interrupt()
    {
        return true;
    }
    // The idle stacks are permanent and published before process initialization.
    let stack = ProcessManager::idle_pcb()[cpu.data() as usize].kernel_stack();
    (stack.start_address().data()..stack.stack_max_address().data()).contains(&rsp)
}

pub fn panic_pre_work() {}
pub fn panic_post_work() {}
