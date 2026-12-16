use core::intrinsics::likely;
#[cfg(all(target_arch = "x86_64", not(feature = "pvm")))]
use core::sync::atomic::{compiler_fence, Ordering};

use crate::process::{ProcessManager, __PROCESS_MANAGEMENT_INIT_DONE};

#[cfg(all(target_arch = "x86_64", not(feature = "pvm")))]
mod slots;
#[cfg(all(target_arch = "x86_64", not(feature = "pvm")))]
pub(super) use slots::Count;
#[cfg(not(all(target_arch = "x86_64", not(feature = "pvm"))))]
pub(super) type Count = core::sync::atomic::AtomicUsize;

pub struct PreemptGuard;

pub struct PageFaultDisabledGuard;

impl PreemptGuard {
    pub fn new() -> Self {
        ProcessManager::preempt_disable();
        Self
    }
}

impl PageFaultDisabledGuard {
    pub fn new() -> Self {
        ProcessManager::pagefault_disable();
        Self
    }
}

impl Drop for PreemptGuard {
    fn drop(&mut self) {
        ProcessManager::preempt_enable();
    }
}

impl Drop for PageFaultDisabledGuard {
    fn drop(&mut self) {
        ProcessManager::pagefault_enable();
    }
}

impl ProcessManager {
    /// 增加当前进程的锁持有计数
    #[inline(always)]
    pub fn preempt_disable() {
        Self::disable_preemption::<false>();
    }

    /// Mask interrupts and pin the current task for lock acquisition.
    ///
    /// # Safety
    /// Keep IRQs masked until a successful atomic lock operation or the
    /// SeqCst preempt_enable rollback. The native x86 fast path relies on
    /// that RMW for StoreLoad ordering before returning to the caller.
    #[inline(always)]
    pub(crate) unsafe fn irq_lock_enter() -> crate::exception::IrqFlagsGuard {
        use crate::exception::InterruptArch;
        let irq = unsafe { crate::arch::CurrentIrqArch::save_and_disable_irq() };
        // SAFETY: IRQs are masked and the caller supplies the lock operation.
        unsafe { Self::irq_lock_enter_disabled() };
        irq
    }

    /// # Safety
    /// Local IRQs must already be masked. The ordering and rollback
    /// requirements of irq_lock_enter apply here as well.
    #[inline(always)]
    pub(crate) unsafe fn irq_lock_enter_disabled() {
        Self::disable_preemption::<true>();
    }

    #[inline(always)]
    fn disable_preemption<const IRQ_LOCK: bool>() {
        if likely(unsafe { __PROCESS_MANAGEMENT_INIT_DONE }) {
            #[cfg(all(target_arch = "x86_64", not(feature = "pvm")))]
            if slots::try_with_current(|count| {
                if IRQ_LOCK {
                    // Only this stack writes the slot. IRQ masking keeps the
                    // update local while atomic accesses allow remote sampling.
                    // The lock operation supplies the x86 StoreLoad barrier.
                    let depth = count.load(Ordering::Acquire);
                    count.store(depth.wrapping_add(1), Ordering::Release);
                    compiler_fence(Ordering::SeqCst);
                } else {
                    count.fetch_add(1, Ordering::SeqCst);
                }
            }) {
                return;
            }
            Self::preempt_disable_current();
        }
    }

    /// 减少当前进程的锁持有计数
    #[inline(always)]
    pub fn preempt_enable() {
        if likely(unsafe { __PROCESS_MANAGEMENT_INIT_DONE }) {
            #[cfg(all(target_arch = "x86_64", not(feature = "pvm")))]
            if slots::try_with_current(|count| {
                count.fetch_sub(1, core::sync::atomic::Ordering::SeqCst);
            }) {
                return;
            }
            ProcessManager::preempt_enable_current();
        }
    }

    /// Disable sleepable page-fault handling for kernel user-access fixup sections.
    #[inline(always)]
    pub fn pagefault_disable() {
        if likely(unsafe { __PROCESS_MANAGEMENT_INIT_DONE }) {
            ProcessManager::current_pcb().pagefault_disable();
        }
    }

    /// Re-enable sleepable page-fault handling.
    #[inline(always)]
    pub fn pagefault_enable() {
        if likely(unsafe { __PROCESS_MANAGEMENT_INIT_DONE }) {
            ProcessManager::current_pcb().pagefault_enable();
        }
    }
}
