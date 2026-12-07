use alloc::sync::Arc;
use system_error::SystemError;

use crate::libs::cpumask::CpuMask;
use crate::{
    arch::{
        interrupt::TrapFrame,
        process::table::{KERNEL_CS, KERNEL_DS},
    },
    process::{
        fork::{CloneFlags, KernelCloneArgs},
        kthread::{kernel_thread_bootstrap_stage2, KernelThreadCreateInfo, KernelThreadMechanism},
        ProcessManager, RawPid,
    },
};

impl KernelThreadMechanism {
    /// 伪造trapframe，创建内核线程
    ///
    /// ## 返回值
    ///
    /// 返回创建的内核线程的pid
    pub fn __inner_create(
        info: &Arc<KernelThreadCreateInfo>,
        clone_flags: CloneFlags,
    ) -> Result<RawPid, SystemError> {
        // WARNING: If create failed, we must drop the info manually or it will cause memory leak. (refcount will not decrease when create failed)
        let create_info: *const KernelThreadCreateInfo =
            KernelThreadCreateInfo::generate_unsafe_arc_ptr(info.clone());

        let mut frame = TrapFrame::new();
        frame.rbx = create_info as usize as u64;
        frame.ds = KERNEL_DS.bits() as u64;
        frame.es = KERNEL_DS.bits() as u64;
        frame.cs = KERNEL_CS.bits() as u64;
        frame.ss = KERNEL_DS.bits() as u64;

        // 使能中断
        frame.rflags |= 1 << 9;

        frame.rip = kernel_thread_bootstrap_stage1 as usize as u64;

        // fork失败的话，子线程不会执行。否则将导致内存安全问题。
        // Kernel threads must not be traced by ptrace, nor report
        // fork/clone ptrace events.
        let mut clone_args = KernelCloneArgs::new();
        clone_args.flags = clone_flags | CloneFlags::CLONE_UNTRACED;
        clone_args.kthread = true;
        clone_args.kthread_flags = info.flags();
        if info
            .flags()
            .contains(crate::process::kthread::KernelThreadFlags::IS_PER_CPU)
        {
            let cpu = info
                .bound_cpu()
                .expect("kthread create: per-cpu thread missing target cpu");
            clone_args.target_cpu = Some(cpu);
            clone_args.cpus_allowed = Some(CpuMask::from_cpu(cpu));
        }

        let pid = ProcessManager::fork_with_args(&frame, clone_args).inspect_err(|_e| {
            unsafe { KernelThreadCreateInfo::parse_unsafe_arc_ptr(create_info) };
        })?;

        return Ok(pid);
    }
}

/// 内核线程引导函数的第一阶段
///
/// 当内核线程开始执行时，会先执行这个函数，这个函数会将伪造的trapframe中的数据弹出，然后跳转到第二阶段
///
/// 跳转之后，指向Box<KernelThreadClosure>的指针将传入到stage2的函数
#[unsafe(naked)]
#[cfg(not(feature = "pvm"))]
pub(super) unsafe extern "sysv64" fn kernel_thread_bootstrap_stage1() {
    core::arch::naked_asm!(
        concat!(
            "

            pop r15
            pop r14
            pop r13
            pop r12
            pop r11
            pop r10
            pop r9
            pop r8
            pop rbx
            pop rcx
            pop rdx
            pop rsi
            pop rdi
            pop rbp
            pop rax
            mov ds, ax
            pop rax
            mov es, ax
            pop rax
            add rsp, 0x20
            popfq
            add rsp, 0x10
            mov rdi, rbx
            jmp {stage2_func}
            "
        ),
        stage2_func = sym kernel_thread_bootstrap_stage2,
    )
}

#[unsafe(naked)]
#[cfg(feature = "pvm")]
pub(super) unsafe extern "sysv64" fn kernel_thread_bootstrap_stage1() {
    core::arch::naked_asm!(
        "mov rdi, [rsp + {info_offset}]",
        "add rsp, {frame_size}",
        "call {stage2}",
        "ud2",
        info_offset = const(core::mem::offset_of!(TrapFrame, rbx)),
        frame_size = const(core::mem::size_of::<TrapFrame>()),
        stage2 = sym pvm_kernel_thread_bootstrap_stage2,
    );
}

#[cfg(feature = "pvm")]
unsafe extern "sysv64" fn pvm_kernel_thread_bootstrap_stage2(
    info: *const KernelThreadCreateInfo,
) -> ! {
    use crate::{arch::CurrentIrqArch, exception::InterruptArch};

    debug_assert!(!CurrentIrqArch::is_irq_enabled());
    CurrentIrqArch::interrupt_enable();
    kernel_thread_bootstrap_stage2(info)
}
