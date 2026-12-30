use core::{
    intrinsics::unlikely,
    sync::atomic::{AtomicBool, Ordering},
};

use alloc::{sync::Arc, vec::Vec};

use crate::{
    libs::cpumask::CpuMask,
    mm::{percpu::PerCpu, VirtAddr},
    process::KernelStack,
    sched::{cpu_rq, OnRq, IDLE_CPUS},
    smp::cpu::ProcessorId,
};

use super::{ProcessControlBlock, ProcessManager};

static mut __IDLE_PCB: Option<Vec<Arc<ProcessControlBlock>>> = None;

impl ProcessManager {
    /// 初始化每个核的idle进程
    pub fn init_idle() {
        static INIT_IDLE: AtomicBool = AtomicBool::new(false);
        if INIT_IDLE
            .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
            .is_err()
        {
            panic!("Idle process already initialized");
        }

        let boot_cpu = crate::smp::core::smp_get_processor_id();
        assert!(boot_cpu.data() < PerCpu::MAX_CPU_NUM);
        let mut v: Vec<Arc<ProcessControlBlock>> = Vec::with_capacity(PerCpu::MAX_CPU_NUM as usize);

        for i in 0..PerCpu::MAX_CPU_NUM {
            let kstack = if unlikely(i == boot_cpu.data()) {
                let stack_ptr =
                    VirtAddr::new(Self::stack_ptr().data() & (!(KernelStack::ALIGN - 1)));
                // 初始化bsp的idle进程
                let mut ks = unsafe { KernelStack::from_existed(stack_ptr) }
                    .expect("Failed to create kernel stack struct for BSP.");
                unsafe { ks.clear_pcb(true) };
                ks
            } else {
                KernelStack::new().unwrap_or_else(|e| {
                    panic!("Failed to create kernel stack struct for AP {}: {:?}", i, e)
                })
            };

            let idle_pcb = ProcessControlBlock::new_idle(i, kstack);

            assert!(idle_pcb.basic().user_vm().is_none());
            // Idle borrows the CPU-loaded root, not a counted user mm.

            assert!(idle_pcb.sched_info().on_cpu().is_none());

            // 锁序：先取 pi_lock，再取 rq_lock（禁止反向）
            let mut pi_guard = idle_pcb.sched_info().pi_lock_irqsave();
            let rq = cpu_rq(i as usize);
            let mut rq_guard = rq.self_lock();
            let rq = &mut rq_guard.locked();

            // 在双锁保护下设置 cpus_allowed 和 task_cpu
            idle_pcb
                .sched_info()
                .set_cpus_allowed_locked(&mut pi_guard, CpuMask::from_cpu(ProcessorId::new(i)));
            idle_pcb.sched_info().set_on_cpu(Some(ProcessorId::new(i)));
            assert!(
                idle_pcb.sched_info().try_mark_running(),
                "idle task must acquire its initial CPU ownership exactly once"
            );

            rq.set_current(&idle_pcb);
            rq.set_idle(Arc::downgrade(&idle_pcb));

            idle_pcb.sched_info().set_on_rq(OnRq::Queued);

            idle_pcb
                .sched_info()
                .sched_entity()
                .set_cfs(Arc::downgrade(&rq.cfs_rq()));

            debug_assert_eq!(
                idle_pcb.sched_info().sched_class(),
                crate::sched::SchedClass::Idle
            );

            // 释放顺序：先 rq_lock，再 pi_lock
            drop(rq_guard);
            drop(pi_guard);

            v.push(idle_pcb);
        }

        // Allocating idle tasks for reserved slots does not bring CPUs online.
        IDLE_CPUS.set(boot_cpu);
        unsafe {
            __IDLE_PCB = Some(v);
        }
    }

    /// 获取当前的栈指针
    ///
    /// 请注意，该函数只是于辅助bsp核心的idle进程初始化
    fn stack_ptr() -> VirtAddr {
        #[cfg(target_arch = "x86_64")]
        return VirtAddr::new(x86::current::registers::rsp() as usize);

        #[cfg(target_arch = "riscv64")]
        {
            let stack_ptr: usize;
            unsafe {
                core::arch::asm!("mv {}, sp", out(reg) stack_ptr);
            }
            return VirtAddr::new(stack_ptr);
        }

        #[cfg(target_arch = "loongarch64")]
        {
            todo!("la64: stack_ptr() not implemented yet")
        }
    }

    /// 获取idle进程数组的引用
    pub fn idle_pcb() -> &'static Vec<Arc<ProcessControlBlock>> {
        unsafe { __IDLE_PCB.as_ref().unwrap() }
    }
}
