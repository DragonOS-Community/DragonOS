#![allow(function_casts_as_integer)]

#[cfg(not(feature = "pvm"))]
use self::table::{switch_fs_and_gs, TSSManager, USER_DS};
use core::sync::atomic::AtomicBool;
use core::{
    arch::asm,
    intrinsics::unlikely,
    mem::ManuallyDrop,
    sync::atomic::{compiler_fence, AtomicU64, Ordering},
};

use alloc::sync::{Arc, Weak};

use kdepends::memoffset::offset_of;
use log::warn;
use system_error::SystemError;
use x86::segmentation::SegmentSelector;

use crate::{
    exception::InterruptArch,
    libs::spinlock::SpinLock,
    mm::{percpu::PerCpu, VirtAddr},
    process::{
        fork::{CloneFlags, KernelCloneArgs},
        KernelStack, ProcessControlBlock, ProcessFlags, ProcessManager, SwitchOwner, SwitchTarget,
    },
    smp::cpu::smp_cpu_manager,
    syscall::Syscall,
};

use self::{
    io_bitmap::TaskIoBitmap, kthread::kernel_thread_bootstrap_stage1, syscall::ARCH_SET_FS,
    table::KERNEL_DS,
};

use super::{
    cpu::current_cpu_id, driver::apic::CurrentApic, fpu::FpState, interrupt::TrapFrame,
    syscall::X86_64GSData, CurrentIrqArch,
};

pub mod idle;
pub mod io_bitmap;
pub mod kthread;
pub mod syscall;
pub mod table;

#[cfg(not(feature = "pvm"))]
extern "C" {
    /// 从中断返回
    fn ret_from_intr();
}

fn user_return_entry() -> usize {
    #[cfg(not(feature = "pvm"))]
    return ret_from_intr as usize;
    #[cfg(feature = "pvm")]
    return super::pvm::first_user_return as usize;
}

/// x86 debug register primitives (ptrace hardware breakpoints).
///
/// DR0-3/DR7 are loaded per task by the context switch.
pub mod debugreg {
    /// Write the given debug register (DR0-3/DR7 only).
    #[inline]
    pub unsafe fn write_dr(n: usize, val: u64) {
        match n {
            0 => unsafe { core::arch::asm!("mov dr0, {0}", in(reg) val, options(nomem, nostack)) },
            1 => unsafe { core::arch::asm!("mov dr1, {0}", in(reg) val, options(nomem, nostack)) },
            2 => unsafe { core::arch::asm!("mov dr2, {0}", in(reg) val, options(nomem, nostack)) },
            3 => unsafe { core::arch::asm!("mov dr3, {0}", in(reg) val, options(nomem, nostack)) },
            7 => unsafe { core::arch::asm!("mov dr7, {0}", in(reg) val, options(nomem, nostack)) },
            _ => {}
        }
    }
    /// Write DR7. The write is serializing; call only when necessary.
    #[inline]
    pub unsafe fn write_dr7(val: u64) {
        unsafe { core::arch::asm!("mov dr7, {0}", in(reg) val, options(nomem, nostack)) }
    }
}

/// Per-CPU shadow of the current hardware DR7
static CPU_DR7: [AtomicU64; PerCpu::MAX_CPU_NUM as usize] =
    [const { AtomicU64::new(0) }; PerCpu::MAX_CPU_NUM as usize];
// The boot CPU and APs must install a known hardware state once before relying
// on the zero shadow; firmware/bootloader debug state is not part of our ABI.
static CPU_DR7_INITIALIZED: [AtomicBool; PerCpu::MAX_CPU_NUM as usize] =
    [const { AtomicBool::new(false) }; PerCpu::MAX_CPU_NUM as usize];
static CPU_DEBUG_OWNER_GENERATION: [AtomicU64; PerCpu::MAX_CPU_NUM as usize] =
    [const { AtomicU64::new(0) }; PerCpu::MAX_CPU_NUM as usize];

/// Per-CPU DR7 shadow slot; accessed only with IRQs off on the local CPU.
#[inline]
pub(crate) fn cpu_dr7() -> &'static AtomicU64 {
    &CPU_DR7[crate::smp::core::smp_get_processor_id().data() as usize]
}

#[inline]
pub(crate) fn cpu_debug_owner_generation() -> &'static AtomicU64 {
    &CPU_DEBUG_OWNER_GENERATION[crate::smp::core::smp_get_processor_id().data() as usize]
}

/// Restore the current task's latest debug-register state immediately before
/// returning to userspace. The pending flag keeps context switch from arming
/// DR7 while signal/ptrace work may schedule.
pub(crate) fn restore_current_debug_regs() {
    let _irq = unsafe { CurrentIrqArch::save_and_disable_irq() };
    let current = ProcessManager::current_pcb();
    current.flags().remove(ProcessFlags::PENDING_DEBUG);
    unsafe { load_task_debug_regs(&current) };
}

/// Clear local hardware state while exec replaces the current task image.
/// The saved task state and pending record have already been cleared.
pub(crate) fn clear_current_debug_regs(task: &ProcessControlBlock) {
    let _irq = unsafe { CurrentIrqArch::save_and_disable_irq() };
    unsafe { debugreg::write_dr7(0) };
    cpu_dr7().store(0, Ordering::Relaxed);
    cpu_debug_owner_generation().store(task.ptrace_session_generation(), Ordering::Relaxed);
}

pub(crate) unsafe fn load_task_debug_regs(task: &ProcessControlBlock) {
    debug_assert!(!CurrentIrqArch::is_irq_enabled());
    let initialized =
        &CPU_DR7_INITIALIZED[crate::smp::core::smp_get_processor_id().data() as usize];
    let generation = task.ptrace_session_generation();
    cpu_debug_owner_generation().store(generation, Ordering::Relaxed);
    let should_load = task.flags().contains(ProcessFlags::HW_DEBUG_REGS)
        && !task.flags().contains(ProcessFlags::PENDING_DEBUG);
    if should_load {
        let mut dr = task.ptrace_debug_regs_snapshot();
        dr[6] = 0;
        dr[7] &= !crate::process::ptrace::DR_CONTROL_RESERVED;
        if cpu_dr7().load(Ordering::Relaxed) != 0 {
            unsafe { debugreg::write_dr7(0) };
        }
        cpu_dr7().store(dr[7], Ordering::Relaxed);
        compiler_fence(Ordering::SeqCst);
        unsafe {
            debugreg::write_dr(0, dr[0]);
            debugreg::write_dr(1, dr[1]);
            debugreg::write_dr(2, dr[2]);
            debugreg::write_dr(3, dr[3]);
            debugreg::write_dr(7, dr[7]);
        }
        initialized.store(true, Ordering::Relaxed);
    } else if !initialized.load(Ordering::Relaxed) || cpu_dr7().load(Ordering::Relaxed) != 0 {
        // Avoid a debug-register VM exit when an ordinary task follows another
        // ordinary task. A previous breakpoint owner must still be disarmed.
        unsafe { debugreg::write_dr7(0) };
        cpu_dr7().store(0, Ordering::Relaxed);
        initialized.store(true, Ordering::Relaxed);
    }
}

#[inline]
fn task_fsgsbase_enabled() -> bool {
    #[cfg(feature = "pvm")]
    {
        true
    }
    #[cfg(not(feature = "pvm"))]
    {
        unsafe { x86::controlregs::cr4() }.contains(x86::controlregs::Cr4::CR4_ENABLE_FSGSBASE)
    }
}

/// PCB中与架构相关的信息
#[derive(Debug)]
#[allow(dead_code)]
pub struct ArchPCBInfo {
    rflags: usize,
    rbx: usize,
    r12: usize,
    r13: usize,
    r14: usize,
    r15: usize,
    rbp: usize,
    rsp: usize,
    rip: usize,
    cr2: usize,
    fsbase: usize,
    gsbase: usize,
    fs: SegmentSelector,
    gs: SegmentSelector,
    /// 存储PCB系统调用栈以及在syscall过程中暂存用户态rsp的结构体
    gsdata: X86_64GSData,
    /// 浮点寄存器的状态
    fp_state: Option<FpState>,
    /// x86 I/O permission bitmap shared with forked user tasks.
    io_bitmap: Option<Arc<SpinLock<TaskIoBitmap>>>,
}

#[allow(dead_code)]
impl ArchPCBInfo {
    pub fn kernel_rsp(&self) -> usize {
        self.rsp
    }
    /// 创建一个新的ArchPCBInfo
    ///
    /// ## 参数
    ///
    /// - `kstack`：内核栈的引用，如果为None，则不会设置rsp和rbp。如果为Some，则会设置rsp和rbp为内核栈的最高地址。
    ///
    /// ## 返回值
    ///
    /// 返回一个新的ArchPCBInfo
    #[inline(never)]
    pub fn new(kstack: &KernelStack) -> Self {
        let mut r = Self {
            rflags: 0,
            rbx: 0,
            r12: 0,
            r13: 0,
            r14: 0,
            r15: 0,
            rbp: 0,
            rsp: 0,
            rip: 0,
            cr2: 0,
            fsbase: 0,
            gsbase: 0,
            gsdata: X86_64GSData {
                kaddr: VirtAddr::new(0),
                uaddr: VirtAddr::new(0),
            },
            fs: KERNEL_DS,
            gs: KERNEL_DS,
            fp_state: None,
            io_bitmap: None,
        };

        r.rsp = kstack.stack_max_address().data() - 8;
        r.rbp = kstack.stack_max_address().data();

        return r;
    }

    pub fn set_stack(&mut self, stack: VirtAddr) {
        self.rsp = stack.data();
    }

    pub fn set_stack_base(&mut self, stack_base: VirtAddr) {
        self.rbp = stack_base.data();
    }

    pub fn rbp(&self) -> usize {
        self.rbp
    }

    pub unsafe fn push_to_stack(&mut self, value: usize) {
        self.rsp -= core::mem::size_of::<usize>();
        *(self.rsp as *mut usize) = value;
    }

    pub unsafe fn pop_from_stack(&mut self) -> usize {
        let value = *(self.rsp as *const usize);
        self.rsp += core::mem::size_of::<usize>();
        value
    }

    pub fn save_fp_state(&mut self) {
        if self.fp_state.is_none() {
            self.fp_state = Some(FpState::new());
        }

        self.fp_state.as_mut().unwrap().save();
    }

    pub fn restore_fp_state(&mut self) {
        // Linux 语义：新建线程/进程在首次运行用户态前必须拥有确定的初始 FPU 状态
        // （x87 控制字 / MXCSR 等），不能继承上一个任务的寄存器状态。
        if self.fp_state.is_none() {
            self.fp_state = Some(FpState::new());
        }

        self.fp_state.as_ref().unwrap().restore();
    }

    /// 返回浮点寄存器结构体的副本
    pub fn fp_state(&self) -> &Option<FpState> {
        &self.fp_state
    }

    // 清空浮点寄存器
    pub fn clear_fp_state(&mut self) {
        if unlikely(self.fp_state.is_none()) {
            warn!("fp_state is none");
            return;
        }

        self.fp_state.as_mut().unwrap().clear();
    }
    pub unsafe fn save_fsbase(&mut self) {
        self.save_fsbase_with_mode(task_fsgsbase_enabled());
    }

    unsafe fn save_fsbase_with_mode(&mut self, fsgsbase: bool) {
        if fsgsbase {
            self.fsbase = x86::current::segmentation::rdfsbase() as usize;
        } else if self.fs.bits() != 0 {
            // Without FSGSBASE a non-null selector supplies the hidden base
            // from its descriptor. Linux does not preserve a stale MSR base
            // for this legacy state.
            self.fsbase = 0;
        } else {
            self.fsbase = x86::msr::rdmsr(x86::msr::IA32_FS_BASE) as usize;
        }
    }

    pub(crate) unsafe fn save_fs_selector(&mut self) {
        let selector: u16;
        core::arch::asm!("mov {0:x}, fs", out(reg) selector, options(nostack, preserves_flags));
        self.fs = SegmentSelector::from_raw(selector);
    }

    pub(crate) unsafe fn save_gs_selector(&mut self) {
        let selector: u16;
        core::arch::asm!("mov {0:x}, gs", out(reg) selector, options(nostack, preserves_flags));
        self.gs = SegmentSelector::from_raw(selector);
    }

    /// Load a user-controlled selector with an exception-table fallback.
    /// Linux accepts any selector whose low 16 bits are zero or have RPL 3;
    /// a missing GDT/LDT descriptor is therefore handled at load time by
    /// clearing the hardware selector instead of faulting in kernel mode.
    pub(crate) unsafe fn restore_fs_selector(&mut self) {
        let selector = Self::load_fs_selector_with_fixup(self.fs.bits());
        self.fs = SegmentSelector::from_raw(selector);
    }

    pub(crate) unsafe fn restore_gs_selector(&mut self) {
        let selector = Self::load_gs_selector_with_fixup(self.gs.bits());
        self.gs = SegmentSelector::from_raw(selector);
    }

    pub(crate) unsafe fn load_fs_selector_with_fixup(mut selector: u16) -> u16 {
        core::arch::asm!(
            "2: mov fs, {selector:x}",
            "jmp 3f",
            "4: mov {selector:x}, 0",
            "mov fs, {selector:x}",
            "3:",
            ".pushsection __ex_table, \"a\"",
            ".balign 8",
            ".quad 2b - .",
            ".quad 4b - . + 8",
            ".popsection",
            selector = inout(reg) selector,
            options(nostack, preserves_flags)
        );
        selector
    }

    pub(crate) unsafe fn load_gs_selector_with_fixup(mut selector: u16) -> u16 {
        core::arch::asm!(
            "2: mov gs, {selector:x}",
            "jmp 3f",
            "4: mov {selector:x}, 0",
            "mov gs, {selector:x}",
            "3:",
            ".pushsection __ex_table, \"a\"",
            ".balign 8",
            ".quad 2b - .",
            ".quad 4b - . + 8",
            ".popsection",
            selector = inout(reg) selector,
            options(nostack, preserves_flags)
        );
        selector
    }

    /// Restore the user GS selector while kernel GS is active.
    ///
    /// `mov gs, selector` changes the active hidden GS base. Kernel entry code
    /// runs with the per-CPU GS base active, so mirror Linux's load_gs_index()
    /// and modify the inactive user side between a balanced swapgs pair.
    pub(crate) unsafe fn load_user_gs_selector_with_fixup(selector: u16) -> u16 {
        let irq_guard = CurrentIrqArch::save_and_disable_irq();
        core::arch::asm!("swapgs", options(nostack, preserves_flags));
        let selector = Self::load_gs_selector_with_fixup(selector);
        core::arch::asm!("swapgs", options(nostack, preserves_flags));
        drop(irq_guard);
        selector
    }

    pub(crate) unsafe fn load_ds_selector_with_fixup(mut selector: u16) -> u16 {
        core::arch::asm!(
            "2: mov ds, {selector:x}",
            "jmp 3f",
            "4: mov {selector:x}, 0",
            "mov ds, {selector:x}",
            "3:",
            ".pushsection __ex_table, \"a\"",
            ".balign 8",
            ".quad 2b - .",
            ".quad 4b - . + 8",
            ".popsection",
            selector = inout(reg) selector,
            options(nostack, preserves_flags)
        );
        selector
    }

    pub(crate) unsafe fn load_es_selector_with_fixup(mut selector: u16) -> u16 {
        core::arch::asm!(
            "2: mov es, {selector:x}",
            "jmp 3f",
            "4: mov {selector:x}, 0",
            "mov es, {selector:x}",
            "3:",
            ".pushsection __ex_table, \"a\"",
            ".balign 8",
            ".quad 2b - .",
            ".quad 4b - . + 8",
            ".popsection",
            selector = inout(reg) selector,
            options(nostack, preserves_flags)
        );
        selector
    }

    #[cfg(not(feature = "pvm"))]
    #[inline(always)]
    unsafe fn save_gsbase(&mut self, fsgsbase: bool) {
        if fsgsbase {
            self.gsbase = x86::current::segmentation::rdgsbase() as usize;
        } else if self.gs.bits() != 0 {
            self.gsbase = 0;
        } else {
            self.gsbase = x86::msr::rdmsr(x86::msr::IA32_GS_BASE) as usize;
        }
    }

    /// Save user GS base while in kernel context (after swapgs)
    pub unsafe fn save_user_gsbase(&mut self) {
        #[cfg(not(feature = "pvm"))]
        if !task_fsgsbase_enabled() && self.gs.bits() != 0 {
            self.gsbase = 0;
        } else {
            self.gsbase = x86::msr::rdmsr(x86::msr::IA32_KERNEL_GSBASE) as usize;
        }
    }

    /// Write user GS base from kernel context: goes to IA32_KERNEL_GSBASE
    pub unsafe fn restore_user_gsbase(&mut self) {
        #[cfg(not(feature = "pvm"))]
        x86::msr::wrmsr(x86::msr::IA32_KERNEL_GSBASE, self.gsbase as u64);
    }

    pub unsafe fn restore_fsbase(&mut self) {
        self.restore_fsbase_with_mode(task_fsgsbase_enabled());
    }

    unsafe fn restore_fsbase_with_mode(&mut self, fsgsbase: bool) {
        if fsgsbase {
            x86::current::segmentation::wrfsbase(self.fsbase as u64);
        } else {
            x86::msr::wrmsr(x86::msr::IA32_FS_BASE, self.fsbase as u64);
        }
    }

    /// Clear the FS segment selector (hardware register and field)
    pub unsafe fn load_fs_selector_zero(&mut self) {
        self.fs = SegmentSelector::new(0, x86::Ring::Ring0);
        unsafe {
            core::arch::asm!("mov fs, {0:x}", in(reg) 0u16, options(nostack, preserves_flags))
        };
    }

    /// Clear the GS segment selector
    pub unsafe fn load_gs_selector_zero(&mut self) {
        self.gs = SegmentSelector::new(0, x86::Ring::Ring0);
        #[cfg(not(feature = "pvm"))]
        {
            Self::load_user_gs_selector_with_fixup(0);
        }
        #[cfg(feature = "pvm")]
        super::pvm::load_gs_selector(0);
    }

    #[cfg(not(feature = "pvm"))]
    #[inline(always)]
    unsafe fn restore_gsbase(&mut self, fsgsbase: bool) {
        if fsgsbase {
            x86::current::segmentation::wrgsbase(self.gsbase as u64);
        } else {
            x86::msr::wrmsr(x86::msr::IA32_GS_BASE, self.gsbase as u64);
        }
    }

    /// 将gsdata写入KernelGsbase寄存器
    pub unsafe fn store_kernel_gsbase(&self) {
        x86::msr::wrmsr(
            x86::msr::IA32_KERNEL_GSBASE,
            &self.gsdata as *const X86_64GSData as u64,
        );
    }

    /// ### 初始化系统调用栈，不得与PCB内核栈冲突(即传入的应该是一个新的栈，避免栈损坏)
    pub fn init_syscall_stack(&mut self, stack: &KernelStack) {
        self.gsdata.set_kstack(stack.stack_max_address() - 8);
    }

    pub fn fsbase(&self) -> usize {
        self.fsbase
    }

    pub fn gsbase(&self) -> usize {
        self.gsbase
    }

    /// Base exposed for a stopped task through ptrace. On legacy CPUs a
    /// non-null selector owns the hidden base; DragonOS has no per-task TLS
    /// GDT or LDT descriptors, so every such descriptor base is zero.
    pub(crate) fn ptrace_fsbase(&self) -> usize {
        if task_fsgsbase_enabled() || self.fs.bits() == 0 {
            self.fsbase
        } else {
            0
        }
    }

    pub(crate) fn ptrace_gsbase(&self) -> usize {
        if task_fsgsbase_enabled() || self.gs.bits() == 0 {
            self.gsbase
        } else {
            0
        }
    }

    pub(crate) fn fs_selector(&self) -> u16 {
        self.fs.bits()
    }

    pub(crate) fn gs_selector(&self) -> u16 {
        self.gs.bits()
    }

    /// Set user FS base (ptrace SETREGS write path).
    pub fn set_fsbase(&mut self, base: usize) {
        self.fsbase = base;
    }

    /// Set user GS base (same semantics as set_fsbase).
    pub fn set_gsbase(&mut self, base: usize) {
        self.gsbase = base;
    }

    pub(crate) fn set_fs_selector(&mut self, selector: u16) {
        self.fs = SegmentSelector::from_raw(selector);
    }

    pub(crate) fn set_gs_selector(&mut self, selector: u16) {
        self.gs = SegmentSelector::from_raw(selector);
    }

    pub fn cr2_mut(&mut self) -> &mut usize {
        &mut self.cr2
    }

    pub fn fp_state_mut(&mut self) -> &mut Option<FpState> {
        &mut self.fp_state
    }

    pub(in crate::arch::x86_64) fn io_bitmap(&self) -> Option<Arc<SpinLock<TaskIoBitmap>>> {
        self.io_bitmap.clone()
    }

    fn io_bitmap_ref(&self) -> Option<&Arc<SpinLock<TaskIoBitmap>>> {
        self.io_bitmap.as_ref()
    }

    fn set_io_bitmap(&mut self, bitmap: Option<Arc<SpinLock<TaskIoBitmap>>>) {
        self.io_bitmap = bitmap;
    }

    /// ### 克隆ArchPCBInfo,需要注意gsdata也是对应clone的
    pub fn clone_all(&self) -> Self {
        Self {
            rflags: self.rflags,
            rbx: self.rbx,
            r12: self.r12,
            r13: self.r13,
            r14: self.r14,
            r15: self.r15,
            rbp: self.rbp,
            rsp: self.rsp,
            rip: self.rip,
            cr2: self.cr2,
            fsbase: self.fsbase,
            gsbase: self.gsbase,
            fs: self.fs,
            gs: self.gs,
            fp_state: self.fp_state,
            gsdata: self.gsdata.clone(),
            io_bitmap: self.io_bitmap.clone(),
        }
    }

    pub fn sync_current_state_before_fork(&mut self) {
        unsafe {
            self.save_fs_selector();
            self.save_fsbase();
            self.save_gs_selector();
            // fork runs in syscall context (after swapgs), so the true user gsbase
            // lives in IA32_KERNEL_GSBASE; save_user_gsbase is required.
            self.save_user_gsbase();
        }
    }

    // ### 从另一个ArchPCBInfo处clone,gsdata会被保留
    pub fn clone_from(&mut self, from: &Self) {
        let gsdata = self.gsdata.clone();
        *self = from.clone_all();
        self.gsdata = gsdata;
    }
}

impl ProcessControlBlock {
    /// Both task stacks are bound before the task can run. The pointer
    /// belongs to the executing stack and must not escape its lifetime.
    #[inline(always)]
    fn stack_pcb_slot() -> *const Self {
        let stack = x86::current::registers::rsp() as usize & !(KernelStack::ALIGN - 1);
        // SAFETY: KernelStack::set_pcb reserves the first word of each
        // active stack. Only stack destruction clears the binding.
        unsafe { *(stack as *const *const Self) }
    }

    #[inline(always)]
    fn arch_current_pcb_ptr() -> *const Self {
        let pcb = Self::stack_pcb_slot();
        if unlikely(pcb.is_null()) {
            Self::missing_current_pcb();
        }
        pcb
    }

    #[cold]
    #[inline(never)]
    fn missing_current_pcb() -> ! {
        // Logging here would take a lock and look up the missing PCB again.
        panic!("current_pcb is null");
    }

    /// Borrow the executing task without transferring ownership.
    ///
    /// # Safety
    /// Only call on a bound task stack after process initialization. The
    /// running task or the switch handoff must own a strong reference.
    #[cfg(not(feature = "pvm"))]
    #[inline(always)]
    pub(crate) unsafe fn arch_with_current_pcb(f: impl FnOnce(&Self)) {
        // SAFETY: The caller guarantees the stack binding and task lifetime.
        f(unsafe { &*Self::arch_current_pcb_ptr() });
    }

    /// The stack owns a weak reference. Leave it in place when upgrading.
    unsafe fn upgrade_stack_pcb(pcb: *const Self) -> Option<Arc<Self>> {
        let weak = ManuallyDrop::new(unsafe { Weak::from_raw(pcb) });
        weak.upgrade()
    }

    pub fn arch_current_pcb() -> Arc<Self> {
        unsafe { Self::upgrade_stack_pcb(Self::arch_current_pcb_ptr()) }.unwrap()
    }

    /// Panic diagnostics must not recursively panic on a missing binding.
    #[cfg(all(target_os = "none", not(feature = "pvm")))]
    pub(crate) fn panic_task() -> Option<Arc<Self>> {
        let pcb = Self::stack_pcb_slot();
        if pcb.is_null() {
            return None;
        }
        // SAFETY: The panic handler excluded non-task stacks with IRQs off.
        unsafe { Self::upgrade_stack_pcb(pcb) }
    }
}

impl ProcessManager {
    pub fn arch_init() {
        // do nothing
    }
    /// fork的过程中复制线程
    ///
    /// 由于这个过程与具体的架构相关，所以放在这里
    pub fn copy_thread(
        current_pcb: &Arc<ProcessControlBlock>,
        new_pcb: &Arc<ProcessControlBlock>,
        clone_args: &KernelCloneArgs,
        current_trapframe: &TrapFrame,
    ) -> Result<(), SystemError> {
        let clone_flags = clone_args.flags;
        let mut child_trapframe = *current_trapframe;

        // 子进程的返回值为0
        child_trapframe.set_return_value(0);

        // 设置子进程的栈基址（开始执行中断返回流程时的栈基址）
        let mut new_arch_guard = unsafe { new_pcb.arch_info() };
        let kernel_stack = new_pcb.kernel_stack();

        // 设置子进程在内核态开始执行时的rsp、rbp
        new_arch_guard.set_stack_base(kernel_stack.stack_max_address());

        let trap_frame_vaddr: VirtAddr =
            kernel_stack.stack_max_address() - core::mem::size_of::<TrapFrame>();
        new_arch_guard.set_stack(trap_frame_vaddr);

        // 拷贝栈帧
        unsafe {
            if clone_args.stack != 0 {
                // stack 是栈的顶部（低地址），栈底需要加上 stack_size
                // 注意：x86_64 栈向下增长，所以 rsp 应该指向高地址
                let stack_top = clone_args.stack + clone_args.stack_size;
                child_trapframe.rsp = stack_top as u64;
            }
            let trap_frame_ptr = trap_frame_vaddr.data() as *mut TrapFrame;
            *trap_frame_ptr = child_trapframe;
        }

        let mut current_arch_guard = current_pcb.arch_info_irqsave();

        // Copy the parent's arch info
        // Note: the guard must be mut to save FP state
        current_arch_guard.sync_current_state_before_fork();

        // 在拷贝FP状态之前，先从硬件寄存器保存当前的FP状态
        // 这样确保即使在信号处理函数中fork，子进程也能继承fork时刻的真实FP寄存器状态
        current_arch_guard.save_fp_state();

        new_arch_guard.fsbase = current_arch_guard.fsbase;
        new_arch_guard.gsbase = current_arch_guard.gsbase;
        new_arch_guard.fs = current_arch_guard.fs;
        new_arch_guard.gs = current_arch_guard.gs;
        new_arch_guard.fp_state = current_arch_guard.fp_state;
        new_arch_guard.io_bitmap = current_arch_guard.io_bitmap.clone();

        // 拷贝浮点寄存器的状态
        if let Some(fp_state) = current_arch_guard.fp_state.as_ref() {
            new_arch_guard.fp_state = Some(*fp_state);
        }
        drop(current_arch_guard);

        // 设置返回地址（子进程开始执行的指令地址）
        if new_pcb.flags().contains(ProcessFlags::KTHREAD) {
            new_arch_guard.io_bitmap = None;
            let kthread_bootstrap_stage1_func_addr = kernel_thread_bootstrap_stage1 as usize;
            new_arch_guard.rip = kthread_bootstrap_stage1_func_addr;
        } else {
            new_arch_guard.rip = user_return_entry();
        }

        // 设置tls
        if clone_flags.contains(CloneFlags::CLONE_SETTLS) {
            drop(new_arch_guard);
            Syscall::do_arch_prctl_64(new_pcb, ARCH_SET_FS, clone_args.tls, true)?;
        }

        return Ok(());
    }

    /// 切换进程
    ///
    /// ## 参数
    ///
    /// - `prev`：上一个进程的pcb
    /// - `next`：下一个进程的pcb
    pub unsafe fn switch_process(
        prev: Arc<ProcessControlBlock>,
        next: Arc<ProcessControlBlock>,
        migrate_prev_to: Option<crate::smp::cpu::ProcessorId>,
    ) {
        assert!(!CurrentIrqArch::is_irq_enabled());

        // Disarm the old owner before switching address spaces. The switch
        // tail installs the next owner's state on its own kernel stack.
        if cpu_dr7().load(Ordering::Relaxed) != 0 {
            unsafe { debugreg::write_dr7(0) };
            cpu_dr7().store(0, Ordering::Relaxed);
        }

        Self::switch_address_space(&prev, &next);
        compiler_fence(Ordering::SeqCst);
        // 切换内核栈

        let (prev_arch, next_arch) = Self::lock_switch_contexts(&prev, &next);
        // The stack handoff already owns both contexts. Keep the register
        // transfer under those locks, after all address-space work is done.
        Self::switch_registers(&mut *prev_arch, &mut *next_arch);
        (*prev_arch).rip = switch_back as usize;

        // 切换tss
        #[cfg(not(feature = "pvm"))]
        {
            let stack = next.kernel_stack().stack_max_address().data() as u64;
            let tss = TSSManager::current_tss();
            tss.set_rsp(x86::Ring::Ring0, stack);
            tss.prepare_io_bitmap((*next_arch).io_bitmap.is_some());
        }
        let target = SwitchTarget::new(migrate_prev_to);
        let prev = SwitchOwner::new(prev);
        let next = SwitchOwner::new(next);
        compiler_fence(Ordering::SeqCst);
        // 正式切换上下文
        switch_to_inner(prev, next, target, prev_arch, next_arch);
    }

    /// Called on the outgoing stack with local interrupts disabled. The
    /// per-CPU TLB state pins the installed root even across kernel tasks.
    unsafe fn switch_address_space(prev: &ProcessControlBlock, next: &ProcessControlBlock) {
        use crate::mm::tlb;

        let (cpu, target) = {
            let basic = next.basic();
            let Some(mm) = basic.user_vm_ref() else {
                // Keep the borrowed root active for remote shootdowns.
                return;
            };
            let cpu = crate::smp::core::smp_get_processor_id();
            if tlb::tlb_state_force(cpu).loaded_is(mm) {
                // No hardware invalidation, so preserve the recorded generation.
                return;
            }
            (cpu, mm.clone())
        };

        // Pin the actual displaced root through replacement. The outgoing
        // task may have no user address space or may already have detached it.
        let old = tlb::tlb_state_loaded_mm();
        compiler_fence(Ordering::SeqCst);
        // Publish the target before installing it. Keep both CPU masks
        // populated across the hardware switch so neither flush can miss us.
        target.active_cpus_set(cpu);
        target.make_current();
        compiler_fence(Ordering::SeqCst);
        if let Some(mm) = &old {
            mm.active_cpus_clear(cpu);
        }
        tlb::tlb_state_set_loaded_mm(target);

        if let Some(mm) = old {
            // Only the running task can detach its own address space. If it
            // does not pin this root, defer a potentially final release to
            // the memory worker before abandoning the outgoing stack.
            let owned = prev
                .basic()
                .user_vm_ref()
                .is_some_and(|vm| Arc::ptr_eq(vm, &mm));
            if !owned {
                crate::mm::lazy_mm_drop::enqueue(mm);
            }
        }
    }

    unsafe fn switch_registers(prev: &mut ArchPCBInfo, next: &mut ArchPCBInfo) {
        prev.save_fp_state();
        next.restore_fp_state();

        // Loading a selector can replace its hidden base. Install the
        // selector before restoring the next task's explicit base.
        let fsgsbase = task_fsgsbase_enabled();
        prev.save_fs_selector();
        prev.save_fsbase_with_mode(fsgsbase);
        let selector = next.fs_selector();
        if prev.fs_selector() != 0 || selector != 0 {
            next.restore_fs_selector();
        }
        if fsgsbase || selector <= 3 {
            next.restore_fsbase_with_mode(fsgsbase);
        }

        Self::switch_gsbase(prev, next, fsgsbase);
    }

    #[cfg(not(feature = "pvm"))]
    unsafe fn switch_gsbase(prev: &mut ArchPCBInfo, next: &mut ArchPCBInfo, fsgsbase: bool) {
        asm!("swapgs", options(nostack, preserves_flags));
        prev.save_gs_selector();
        prev.save_gsbase(fsgsbase);
        let selector = next.gs_selector();
        if prev.gs_selector() != 0 || selector != 0 {
            next.restore_gs_selector();
        }
        if fsgsbase || selector <= 3 {
            next.restore_gsbase(fsgsbase);
        }
        next.store_kernel_gsbase();
        asm!("swapgs", options(nostack, preserves_flags));
    }

    #[cfg(feature = "pvm")]
    unsafe fn switch_gsbase(prev: &mut ArchPCBInfo, next: &mut ArchPCBInfo, _fsgsbase: bool) {
        prev.save_gs_selector();
        let selector = next.gs_selector();
        if prev.gs_selector() != selector {
            super::pvm::load_gs_selector(selector);
        }
    }
}

/// Save the outgoing context and invoke the switch hook on the incoming stack.
#[unsafe(naked)]
unsafe extern "sysv64" fn switch_to_inner(
    _prev: SwitchOwner,
    _next: SwitchOwner,
    _target: SwitchTarget,
    prev: *mut ArchPCBInfo,
    next: *mut ArchPCBInfo,
) {
    core::arch::naked_asm!(
        // rdi, rsi and rdx pass straight through to the hook on the
        // incoming stack. Only rcx and r8 address the architecture state.
        concat!("
        // Save old registers, and load new ones
        mov [rcx + {off_rbx}], rbx
        mov rbx, [r8 + {off_rbx}]

        mov [rcx + {off_r12}], r12
        mov r12, [r8 + {off_r12}]

        mov [rcx + {off_r13}], r13
        mov r13, [r8 + {off_r13}]

        mov [rcx + {off_r14}], r14
        mov r14, [r8 + {off_r14}]

        mov [rcx + {off_r15}], r15
        mov r15, [r8 + {off_r15}]

        mov [rcx + {off_rbp}], rbp
        mov rbp, [r8 + {off_rbp}]

        mov [rcx + {off_rsp}], rsp
        mov rsp, [r8 + {off_rsp}]

        .if {native_flags}
        // // push RFLAGS (can only be modified via stack)
        pushfq
        // // pop RFLAGS into `self.rflags`
        pop QWORD PTR [rcx + {off_rflags}]

        // // push `next.rflags`
        push QWORD PTR [r8 + {off_rflags}]
        // // pop into RFLAGS
        popfq
        .endif

        // push next rip to stack
        push QWORD PTR [r8 + {off_rip}]


        // Fresh and resumed stacks can differ in alignment. Preserve the
        // restored stack and r12 across an ABI-aligned call in both modes.
        push r12
        mov r12, rsp
        and rsp, -16
        call {switch_hook}
        mov rsp, r12
        pop r12
        ret
        "),

        off_rflags = const(offset_of!(ArchPCBInfo, rflags)),
        native_flags = const(!cfg!(feature = "pvm") as usize),

        off_rbx = const(offset_of!(ArchPCBInfo, rbx)),
        off_r12 = const(offset_of!(ArchPCBInfo, r12)),
        off_r13 = const(offset_of!(ArchPCBInfo, r13)),
        off_r14 = const(offset_of!(ArchPCBInfo, r14)),
        off_rbp = const(offset_of!(ArchPCBInfo, rbp)),
        off_rsp = const(offset_of!(ArchPCBInfo, rsp)),
        off_r15 = const(offset_of!(ArchPCBInfo, r15)),
        off_rip = const(offset_of!(ArchPCBInfo, rip)),
        switch_hook = sym crate::process::switch_finish_hook,
    );
}

#[unsafe(naked)]
unsafe extern "sysv64" fn switch_back() -> ! {
    core::arch::naked_asm!("ret");
}

pub unsafe fn arch_switch_to_user(trap_frame: TrapFrame) -> ! {
    // 以下代码不能发生中断
    CurrentIrqArch::interrupt_disable();

    // 确保在返回用户态之前，当前任务的 FPU/SSE 状态已被恢复。
    // 这对于“第一次进入用户态但还没发生过一次调度切换”的任务尤为关键。
    ProcessManager::current_pcb()
        .arch_info_irqsave()
        .restore_fp_state();

    let current_pcb = ProcessManager::current_pcb();
    let trap_frame_vaddr = VirtAddr::new(
        current_pcb.kernel_stack().stack_max_address().data() - core::mem::size_of::<TrapFrame>(),
    );
    // debug!("trap_frame_vaddr: {:?}", trap_frame_vaddr);

    assert!(
        (x86::current::registers::rsp() as usize) < trap_frame_vaddr.data(),
        "arch_switch_to_user(): current_rsp >= fake trap 
        frame vaddr, this may cause some illegal access to memory! 
        rsp: {:#x}, trap_frame_vaddr: {:#x}",
        x86::current::registers::rsp() as usize,
        trap_frame_vaddr.data()
    );

    let new_rip = user_return_entry();
    let mut arch_guard = current_pcb.arch_info_irqsave();
    arch_guard.rsp = trap_frame_vaddr.data();

    #[cfg(not(feature = "pvm"))]
    {
        arch_guard.fs = USER_DS;
        arch_guard.gs = USER_DS;
        arch_guard.store_kernel_gsbase();
        switch_fs_and_gs(arch_guard.fs, arch_guard.gs);
    }
    #[cfg(feature = "pvm")]
    {
        arch_guard.load_fs_selector_zero();
        arch_guard.set_fsbase(0);
        arch_guard.restore_fsbase();
        arch_guard.load_gs_selector_zero();
        arch_guard.set_gsbase(0);
    }
    arch_guard.rip = new_rip;

    drop(arch_guard);

    drop(current_pcb);
    compiler_fence(Ordering::SeqCst);

    // 重要！在这里之后，一定要保证上面的引用计数变量、动态申请的变量、锁的守卫都被drop了，否则可能导致内存安全问题！

    compiler_fence(Ordering::SeqCst);
    #[cfg(not(feature = "pvm"))]
    TSSManager::update_io_bitmap_from_current();
    ready_to_switch_to_user(trap_frame, trap_frame_vaddr.data(), new_rip);
}

/// 由于需要依赖ret来切换到用户态，所以不能inline
#[inline(never)]
unsafe extern "sysv64" fn ready_to_switch_to_user(
    trap_frame: TrapFrame,
    trapframe_vaddr: usize,
    new_rip: usize,
) -> ! {
    *(trapframe_vaddr as *mut TrapFrame) = trap_frame;
    compiler_fence(Ordering::SeqCst);
    #[cfg(not(feature = "pvm"))]
    asm!(
        "swapgs",
        "mov rsp, {trapframe_vaddr}",
        "push {new_rip}",
        "ret",
        trapframe_vaddr = in(reg) trapframe_vaddr,
        new_rip = in(reg) new_rip,
        options(noreturn),
    );
    #[cfg(feature = "pvm")]
    asm!(
        "mov rsp, {trapframe_vaddr}",
        "jmp {new_rip}",
        trapframe_vaddr = in(reg) trapframe_vaddr,
        new_rip = in(reg) new_rip,
        options(noreturn),
    );
}

// bitflags! {
//     pub struct ProcessThreadFlags: u32 {
//     /*
//     * thread information flags
//     * - these are process state flags that various assembly files
//     *   may need to access
//     */
//     const TIF_NOTIFY_RESUME	= 1 << 1;	/* callback before returning to user */
//     const TIF_SIGPENDING	=	1 << 2;	/* signal pending */
//     const TIF_NEED_RESCHED	= 1 << 3;	/* rescheduling necessary */
//     const TIF_SINGLESTEP	=	1 << 4;	/* reenable singlestep on user return*/
//     const TIF_SSBD		= 1 << 5;	/* Speculative store bypass disable */
//     const TIF_SPEC_IB		= 1 << 9;	/* Indirect branch speculation mitigation */
//     const TIF_SPEC_L1D_FLUSH	= 1 << 10;	/* Flush L1D on mm switches (processes) */
//     const TIF_USER_RETURN_NOTIFY	= 1 << 11;	/* notify kernel of userspace return */
//     const TIF_UPROBE		= 1 << 12;	/* breakpointed or singlestepping */
//     const TIF_PATCH_PENDING	= 1 << 13;	/* pending live patching update */
//     const TIF_NEED_FPU_LOAD	= 1 << 14;	/* load FPU on return to userspace */
//     const TIF_NOCPUID		= 1 << 15;	/* CPUID is not accessible in userland */
//     const TIF_NOTSC		= 1 << 16;	/* TSC is not accessible in userland */
//     const TIF_NOTIFY_SIGNAL	= 1 << 17;	/* signal notifications exist */
//     const TIF_MEMDIE		= 1 << 20;	/* is terminating due to OOM killer */
//     const TIF_POLLING_NRFLAG	= 1 << 21;	/* idle is polling for TIF_NEED_RESCHED */
//     const TIF_IO_BITMAP		= 1 << 22;	/* uses I/O bitmap */
//     const TIF_SPEC_FORCE_UPDATE	= 1 << 23;	/* Force speculation MSR update in context switch */
//     const TIF_FORCED_TF		= 1 << 24;	/* true if TF in eflags artificially */
//     const TIF_BLOCKSTEP		= 1 << 25;	/* set when we want DEBUGCTLMSR_BTF */
//     const TIF_LAZY_MMU_UPDATES	= 1 << 27;	/* task is updating the mmu lazily */
//     const TIF_ADDR32		= 1 << 29;	/* 32-bit address space on 64 bits */
//     }
// }

/// # 功能
///
/// 停止当前CPU的运行，系统进入最终的停机状态
pub(crate) fn stop_this_cpu() -> ! {
    let cpu_id = current_cpu_id();

    unsafe {
        CurrentIrqArch::interrupt_disable();
    }

    smp_cpu_manager().begin_shutdown_current_cpu(cpu_id);
    crate::arch::kvm_para::shutdown_time();
    CurrentApic.disable_local_apic();
    smp_cpu_manager().complete_shutdown_current_cpu(cpu_id);

    // The halt loop must be instruction-only: this function may be entered
    // from the panic path, including memory exhaustion with interrupts
    // disabled. Every wakeup must not print or allocate memory again.
    loop {
        #[cfg(not(feature = "pvm"))]
        unsafe {
            asm!("hlt", options(nomem, nostack, preserves_flags));
        }
        #[cfg(feature = "pvm")]
        core::hint::spin_loop();
    }
}
