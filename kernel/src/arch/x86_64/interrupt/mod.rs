pub(super) mod entry;
mod handle;
#[cfg(feature = "pvm")]
pub(super) use handle::{check_fatal_stop, dispatch_irq as dispatch_pvm_irq};
pub mod ipi;
pub mod msi;
pub mod trap;

use core::any::Any;
#[cfg(not(feature = "pvm"))]
use core::arch::asm;
use core::sync::atomic::{compiler_fence, Ordering};
use kprobe::ProbeArgs;
use log::error;
use system_error::SystemError;

use crate::{
    arch::CurrentIrqArch,
    exception::{InterruptArch, IrqFlagsGuard, IrqNumber},
    process::ProcessManager,
};

use super::{
    asm::irqflags::local_irq_save,
    driver::apic::{lapic_vector::arch_early_irq_init, CurrentApic, LocalAPIC},
};

/// 中断独立栈（IST）。
///
/// Linux 用 IST 保证 `#DF`/NMI/MCE 等在任务栈不可用时仍有可用栈。
/// DragonOS 的 `current_pcb()` 从“栈底 PCB 槽”取当前任务，因此 IST 栈上
/// 不能调用任何依赖 `current_pcb()` 的设施——使用 IST 的处理函数必须走
/// 零分配通道（`emergency_print_*`）并直接停机。
pub mod ist {
    use crate::mm::percpu::PerCpu;

    // Match Linux x86_64 EXCEPTION_STKSZ without KASAN. Native #DF only
    // broadcasts a stop and writes a bounded diagnostic on this stack.
    #[cfg(not(feature = "pvm"))]
    pub(super) const EXCEPTION_STACK_SIZE: usize = 0x2000;
    #[cfg(feature = "pvm")]
    const EXCEPTION_STACK_SIZE: usize = 0x4000;

    #[repr(C, align(16))]
    pub(super) struct IstStack([u8; EXCEPTION_STACK_SIZE]);

    static mut DOUBLE_FAULT_STACKS: [IstStack; PerCpu::MAX_CPU_NUM as usize] =
        [const { IstStack([0; EXCEPTION_STACK_SIZE]) }; PerCpu::MAX_CPU_NUM as usize];

    #[cfg(not(feature = "pvm"))]
    pub(super) static mut NMI_STACKS: [IstStack; PerCpu::MAX_CPU_NUM as usize] =
        [const { IstStack([0; EXCEPTION_STACK_SIZE]) }; PerCpu::MAX_CPU_NUM as usize];

    #[cfg(all(target_os = "none", not(feature = "pvm")))]
    pub(crate) fn on_exception_stack(rsp: usize) -> bool {
        let size = EXCEPTION_STACK_SIZE * PerCpu::MAX_CPU_NUM as usize;
        rsp.wrapping_sub(core::ptr::addr_of!(DOUBLE_FAULT_STACKS) as usize) < size
            || rsp.wrapping_sub(core::ptr::addr_of!(NMI_STACKS) as usize) < size
    }

    /// Install the exception stacks together before this CPU loads its TSS.
    pub(in crate::arch::x86_64) fn install(
        tss: &mut crate::arch::process::table::DragonOsTss,
        cpu: u32,
    ) {
        let cpu = cpu as usize;
        if cpu >= PerCpu::MAX_CPU_NUM as usize {
            return;
        }
        // Hardware IST numbers start at one, while TSS slots start at zero.
        let df = unsafe { core::ptr::addr_of!(DOUBLE_FAULT_STACKS[cpu]) };
        tss.set_ist(0, df as u64 + EXCEPTION_STACK_SIZE as u64);
        #[cfg(not(feature = "pvm"))]
        {
            let nmi = unsafe { core::ptr::addr_of!(NMI_STACKS[cpu]) };
            tss.set_ist(1, nmi as u64 + EXCEPTION_STACK_SIZE as u64);
        }
    }
}

/// @brief 关闭中断
#[inline]
pub fn cli() {
    #[cfg(feature = "pvm")]
    super::pvm::pvcs::save_and_disable_interrupts();
    #[cfg(not(feature = "pvm"))]
    unsafe {
        asm!("cli");
    }
}

/// @brief 开启中断
#[inline]
pub fn sti() {
    #[cfg(feature = "pvm")]
    super::pvm::pvcs::enable_interrupts();
    #[cfg(not(feature = "pvm"))]
    unsafe {
        asm!("sti");
    }
}

const RFLAGS_IF: usize = 1 << 9;

pub struct X86_64InterruptArch;

impl InterruptArch for X86_64InterruptArch {
    #[inline(never)]
    unsafe fn arch_irq_init() -> Result<(), SystemError> {
        CurrentIrqArch::interrupt_disable();

        return Ok(());
    }
    unsafe fn interrupt_enable() {
        sti();
    }

    unsafe fn interrupt_disable() {
        cli();
    }

    fn is_irq_enabled() -> bool {
        #[cfg(feature = "pvm")]
        {
            super::pvm::pvcs::interrupts_enabled()
        }
        #[cfg(not(feature = "pvm"))]
        {
            let rflags: usize;
            unsafe {
                asm!("pushfq; pop {}", out(reg) rflags, options(nomem, preserves_flags));
            }
            return (rflags & RFLAGS_IF) != 0;
        }
    }

    unsafe fn save_and_disable_irq() -> IrqFlagsGuard {
        compiler_fence(Ordering::SeqCst);
        let rflags = local_irq_save();
        let guard = IrqFlagsGuard::new(rflags & RFLAGS_IF != 0);
        compiler_fence(Ordering::SeqCst);
        return guard;
    }

    fn probe_total_irq_num() -> u32 {
        // todo: 从APIC获取
        // 参考 https://code.dragonos.org.cn/xref/linux-6.1.9/arch/x86/kernel/apic/vector.c?r=&mo=19514&fi=704#704
        256
    }

    fn ack_bad_irq(irq: IrqNumber) {
        error!("Unexpected IRQ trap at vector {}", irq.data());
        CurrentApic.send_eoi();
    }

    fn arch_early_irq_init() -> Result<(), SystemError> {
        arch_early_irq_init()
    }

    fn arch_ap_early_irq_init() -> Result<(), SystemError> {
        if !CurrentApic.init_current_cpu() {
            return Err(SystemError::ENODEV);
        }

        Ok(())
    }
}

/// 中断栈帧结构体
#[repr(C)]
#[derive(Debug, Copy, Clone)]
pub struct TrapFrame {
    pub r15: ::core::ffi::c_ulong,
    pub r14: ::core::ffi::c_ulong,
    pub r13: ::core::ffi::c_ulong,
    pub r12: ::core::ffi::c_ulong,
    pub r11: ::core::ffi::c_ulong,
    pub r10: ::core::ffi::c_ulong,
    pub r9: ::core::ffi::c_ulong,
    pub r8: ::core::ffi::c_ulong,
    pub rbx: ::core::ffi::c_ulong,
    pub rcx: ::core::ffi::c_ulong,
    pub rdx: ::core::ffi::c_ulong,
    pub rsi: ::core::ffi::c_ulong,
    pub rdi: ::core::ffi::c_ulong,
    pub rbp: ::core::ffi::c_ulong,
    pub ds: ::core::ffi::c_ulong,
    pub es: ::core::ffi::c_ulong,
    pub rax: ::core::ffi::c_ulong,
    pub func: ::core::ffi::c_ulong,
    /// - 该字段在异常发生时，保存的是错误码
    /// - 在系统调用时，由系统调用入口函数将其设置为系统调用号
    pub errcode: ::core::ffi::c_ulong,
    pub rip: ::core::ffi::c_ulong,
    pub cs: ::core::ffi::c_ulong,
    pub rflags: ::core::ffi::c_ulong,
    pub rsp: ::core::ffi::c_ulong,
    pub ss: ::core::ffi::c_ulong,
}

impl Default for TrapFrame {
    fn default() -> Self {
        Self::new()
    }
}

impl TrapFrame {
    pub fn new() -> Self {
        Self {
            r15: 0,
            r14: 0,
            r13: 0,
            r12: 0,
            r11: 0,
            r10: 0,
            r9: 0,
            r8: 0,
            rbx: 0,
            rcx: 0,
            rdx: 0,
            rsi: 0,
            rdi: 0,
            rbp: 0,
            ds: 0,
            es: 0,
            rax: 0,
            func: 0,
            errcode: 0,
            rip: 0,
            cs: 0,
            rflags: 0,
            rsp: 0,
            ss: 0,
        }
    }

    /// 设置中断栈帧返回值
    pub fn set_return_value(&mut self, value: usize) {
        self.rax = value as u64;
    }

    /// Reads the syscall return-value register (rax on x86_64).
    #[inline]
    pub fn get_syscall_return(&self) -> usize {
        self.rax as usize
    }

    /// 判断当前中断是否来自用户模式
    pub fn is_from_user(&self) -> bool {
        return (self.cs & 0x3) != 0;
    }
    /// 设置当前的程序计数器
    pub fn set_pc(&mut self, pc: usize) {
        self.rip = pc as u64;
    }

    /// 获取当前的程序计数器（指令指针）
    #[inline]
    pub fn rip(&self) -> usize {
        self.rip as usize
    }

    /// 设置指令指针
    #[inline]
    pub fn set_rip(&mut self, rip: usize) {
        self.rip = rip as u64;
    }

    /// 返回当前 TrapFrame 对应的用户态栈指针。
    #[inline(always)]
    pub fn stack_pointer(&self) -> usize {
        self.rsp as usize
    }

    /// 获取系统调用号
    ///
    /// # Safety
    /// 该函数只能在系统调用上下文中调用，
    /// 在其他上下文中，该函数返回值未定义
    pub unsafe fn syscall_nr(&self) -> Option<usize> {
        if self.errcode == u64::MAX {
            return None;
        }
        Some(self.errcode as usize)
    }

    /// 获取系统调用错误码
    ///
    /// # Safety
    /// 该函数只能在系统调用上下文中调用，
    /// 在其他上下文中，该函数返回值未定义
    ///
    /// # Returns
    /// 返回一个 `Option<SystemError>`，表示系统调用的错误码。
    pub unsafe fn syscall_error(&self) -> Option<SystemError> {
        // A successful 64-bit result may have an errno in its low word.
        let result = self.rax as i64;
        if !SystemError::is_valid_posix_errno(result) {
            return None;
        }
        SystemError::from_posix_errno(result as i32)
    }

    /// On x86_64, rax is both the syscall-number input and the return value
    #[inline]
    pub fn get_orig_syscall_nr(&self) -> i64 {
        // Linux's syscall_get_nr() returns int: only the low 32 bits of
        // orig_rax are meaningful, and comparisons use their sign extension.
        (self.errcode as u32 as i32) as i64
    }
}

impl ProbeArgs for TrapFrame {
    fn as_any(&self) -> &dyn Any {
        self
    }
    fn break_address(&self) -> usize {
        (self.rip - 1) as usize
    }

    fn debug_address(&self) -> usize {
        self.rip as usize
    }
}

// uprobe's ProbeArgs has the same signature as kprobe's (a separate trait, low coupling); TrapFrame implements both,
// so user-mode #BP/#DB dispatch can pass the same trapframe to uprobe's pre/post/event callback.
impl uprobe::ProbeArgs for TrapFrame {
    fn as_any(&self) -> &dyn Any {
        self
    }
    fn break_address(&self) -> usize {
        (self.rip - 1) as usize
    }

    fn debug_address(&self) -> usize {
        self.rip as usize
    }
}

impl crate::process::rseq::RseqTrapFrame for TrapFrame {
    #[inline]
    fn rseq_effective_ip(&self) -> usize {
        ProcessManager::current_pcb()
            .uprobe
            .active_probe_vaddr()
            .unwrap_or(self.rip as usize)
    }

    #[inline]
    fn redirect_rseq_ip(&mut self, ip: usize) {
        // rseq owns the final redirect. Consume an active XOL first so its
        // later #DB completion cannot restore return_addr over abort_ip.
        crate::exception::uprobe::abort_current_xol(self);
        self.rip = ip as u64;
    }
}
