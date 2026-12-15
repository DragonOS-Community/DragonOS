//! Bottom-half (softirq/tasklet) 屏蔽机制（BH）
//!
//! 目标：提供类似 Linux `local_bh_disable/enable` 与 `*_bh` 锁语义的最小实现。
//!
//! ## 设计要点（对齐 Linux，适配 DragonOS 现状）
//! - DragonOS 会在最外层 IRQ 退出或 task context BH enable 时补跑 pending softirq，
//!   且 softirq 回调期间会重新打开本地中断。
//! - 如果进程上下文持有普通自旋锁/读写锁时被中断打断，IRQ 退出或 BH enable 触发 softirq
//!   再取同一把锁，会发生经典死锁。
//! - 因此，我们引入"本 CPU 的 BH 禁用计数"，在 IRQ 退出路径检测到 BH disabled 时跳过 softirq 执行；
//!   在 BH enable（计数归零）且处于 task context 时补跑 pending softirq。
//!
//! ## 重要边界
//! - `lock_bh` 只解决"进程态 vs softirq/tasklet"并发。
//! - 若同一把锁也会在 hardirq 中获取，仍必须使用 `*_irqsave`（`lock_bh` 不关硬中断）。
//! - `local_bh_disable()` 同 Linux 一样同时禁止抢占，确保 per-CPU BH 状态不会迁移。

use core::{marker::PhantomData, sync::atomic::Ordering};

use system_error::SystemError;

use crate::{
    arch::CurrentIrqArch,
    exception::{in_hardirq, softirq, tasklet, InterruptArch},
    process::ProcessManager,
    smp::core::smp_get_processor_id,
};

#[inline]
pub fn is_local_bh_disabled() -> bool {
    softirq::bh_depth(smp_get_processor_id()).load(Ordering::SeqCst) != 0
}

/// 初始化中断下半部（bottom half）子系统。
///
/// 该函数按正确顺序依次初始化：
/// 1. softirq：软中断核心机制
/// 3. tasklet：基于 softirq 的 tasklet 机制
///
/// # Returns
///
/// 成功返回 `Ok(())`，失败返回相应错误。
#[inline(never)]
pub fn irq_bottom_half_init() -> Result<(), SystemError> {
    softirq::softirq_init()?;
    tasklet::tasklet_init()?;
    Ok(())
}

/// 一个"禁用本 CPU bottom half"的 RAII 守卫
///
/// - 构造时：`bh_disable_cnt++`
/// - Drop 时：`bh_disable_cnt--`；若归零且处于 task context（当前约束为：本地 IRQ enabled），则补跑 pending softirq。
///
/// ## 注意
/// 与 Linux 一致，该 guard 同时禁止抢占，确保计数的 CPU 归属在整个作用域内稳定。
pub struct LocalBhDisableGuard {
    _not_send: PhantomData<*mut ()>,
}

/// 禁用本 CPU bottom half，返回 RAII 守卫。
///
/// 注意：该接口不关闭硬中断，但会禁止抢占以固定 per-CPU 状态的 CPU 归属。
#[inline(always)]
pub fn local_bh_disable() -> LocalBhDisableGuard {
    ProcessManager::preempt_disable();
    softirq::bh_depth(smp_get_processor_id()).fetch_add(1, Ordering::SeqCst);
    LocalBhDisableGuard {
        _not_send: PhantomData,
    }
}

impl Drop for LocalBhDisableGuard {
    fn drop(&mut self) {
        // 计数归零时，尝试在当前线程上下文补跑 pending softirq。
        //
        // 约束：只有在本地 IRQ enabled 时才做补跑；若此时 IRQ disabled（例如持有 irqsave 锁），
        // 则只负责降低计数，pending 会在之后的 IRQ 退出点或未来某次 enable 点处理。
        // 注意：
        // - 必须在 IRQ-off 区间完成“递减 + 是否归零”的判定，避免硬中断退出路径观察到中间态。
        // - 不能允许计数下溢；release 下也必须安全，因此用 checked decrement。
        let irq_guard = unsafe { CurrentIrqArch::save_and_disable_irq() };

        let cpu = smp_get_processor_id();
        let prev = softirq::bh_depth(cpu)
            .fetch_update(Ordering::SeqCst, Ordering::SeqCst, |x| x.checked_sub(1));

        match prev {
            Ok(1) if irq_guard.was_enabled && !in_hardirq() => {
                // An active softirq rejects recursion at the shared admission check.
                // SAFETY: IRQs are masked and preemption remains disabled.
                unsafe { softirq::do_softirq(cpu, &mut None) };
            }
            Ok(_) => {}
            Err(_old /* == 0 */) => panic!("local_bh_enable underflow"),
        }

        drop(irq_guard);
        ProcessManager::preempt_enable();
    }
}
