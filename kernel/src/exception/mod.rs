use core::{
    ops::Add,
    sync::atomic::{compiler_fence, Ordering},
};

use system_error::SystemError;

use crate::arch::CurrentIrqArch;

pub mod bottom_half;
pub mod debug;
pub mod dummychip;
pub mod ebreak;
pub mod entry;
pub mod extable;
pub mod handle;
pub mod init;
pub mod interrupt_context;
pub mod ipi;
pub mod irqchip;
pub mod irqdata;
pub mod irqdesc;
pub mod irqdomain;
pub mod manage;
pub mod msi;
mod resend;
pub mod softirq;
pub mod sysfs;
pub mod tasklet;
#[cfg(target_arch = "x86_64")]
pub mod uprobe;
pub mod workqueue;

pub(crate) use interrupt_context::enter_hardirq;
pub use interrupt_context::{in_hardirq, in_interrupt};

/// 中断的架构相关的trait
pub trait InterruptArch: Send + Sync {
    /// 架构相关的中断初始化
    unsafe fn arch_irq_init() -> Result<(), SystemError>;
    /// 使能中断
    unsafe fn interrupt_enable();
    /// 禁止中断
    unsafe fn interrupt_disable();
    /// 检查中断是否已开启
    fn is_irq_enabled() -> bool;

    /// 保存当前中断状态，并且禁止中断
    unsafe fn save_and_disable_irq() -> IrqFlagsGuard;

    /// 检测系统支持的中断总数
    fn probe_total_irq_num() -> u32;

    fn arch_early_irq_init() -> Result<(), SystemError> {
        Ok(())
    }

    /// ap启动时的中断初始化
    fn arch_ap_early_irq_init() -> Result<(), SystemError> {
        Ok(())
    }

    /// 响应未注册的中断
    fn ack_bad_irq(irq: IrqNumber);
}

/// @brief 当前中断状态的保护器，当该对象被drop时，会恢复之前的中断状态
///
/// # Example
///
/// ```
/// use crate::arch::CurrentIrqArch;
///
/// // disable irq and save irq state （这是唯一的获取IrqFlagsGuard的方法）
/// let guard = unsafe{CurrentIrqArch::save_and_disable_irq()};
///
/// // do something
///
/// // 销毁guard时，会恢复之前的中断状态
/// drop(guard);
///
/// ```
#[derive(Debug)]
pub struct IrqFlagsGuard {
    was_enabled: bool,
}

// A saved local IRQ state must not be handed to another task.
impl !Send for IrqFlagsGuard {}
impl !Sync for IrqFlagsGuard {}

impl IrqFlagsGuard {
    /// # Safety
    /// Only the architecture save operation may construct this guard.
    /// Pass the local enable state immediately preceding the disable.
    pub(crate) unsafe fn new(was_enabled: bool) -> Self {
        Self { was_enabled }
    }
}

impl Drop for IrqFlagsGuard {
    #[inline]
    fn drop(&mut self) {
        compiler_fence(Ordering::SeqCst);
        // A nested caller may have explicitly enabled IRQs. Restore both states.
        unsafe {
            if self.was_enabled {
                CurrentIrqArch::interrupt_enable();
            } else {
                CurrentIrqArch::interrupt_disable();
            }
        }
        compiler_fence(Ordering::SeqCst);
    }
}

// 定义中断号结构体
// 用于表示软件逻辑视角的中断号，全局唯一
int_like!(IrqNumber, u32);

impl IrqNumber {
    /// 如果一个(PCI)设备中断没有被连接，我们将设置irqnumber为IRQ_NOTCONNECTED。
    /// 这导致request_irq()失败，返回-ENOTCONN，这样我们就可以区分这种情况和其他错误返回。
    pub const IRQ_NOTCONNECTED: IrqNumber = IrqNumber::new(u32::MAX);
}

// 硬件中断号
// 用于表示在某个IrqDomain中的中断号
int_like!(HardwareIrqNumber, u32);

impl Add<u32> for HardwareIrqNumber {
    type Output = HardwareIrqNumber;

    fn add(self, rhs: u32) -> HardwareIrqNumber {
        HardwareIrqNumber::new(self.0 + rhs)
    }
}

impl Add<u32> for IrqNumber {
    type Output = IrqNumber;

    fn add(self, rhs: u32) -> IrqNumber {
        IrqNumber::new(self.0 + rhs)
    }
}
