use alloc::sync::Arc;
#[cfg(all(target_arch = "x86_64", not(feature = "pvm")))]
use core::sync::atomic::{compiler_fence, Ordering};
use core::{intrinsics::likely, ops::Deref};

use crate::process::{ProcessControlBlock, ProcessManager, __PROCESS_MANAGEMENT_INIT_DONE};

#[cfg(all(target_arch = "x86_64", not(feature = "pvm")))]
mod slots;
#[cfg(all(target_arch = "x86_64", not(feature = "pvm")))]
pub(super) use slots::Count;
#[cfg(not(all(target_arch = "x86_64", not(feature = "pvm"))))]
pub(super) type Count = core::sync::atomic::AtomicUsize;

pub struct PreemptGuard;

/// Pair a nofault access with its entry task, including nested fixups.
/// Early boot has no task to charge and must not decrement one on exit.
#[must_use]
pub struct PageFaultDisabledGuard<T: Deref<Target = ProcessControlBlock> = Arc<ProcessControlBlock>>(
    Option<T>,
);

impl<T: Deref<Target = ProcessControlBlock>> !Send for PageFaultDisabledGuard<T> {}

impl PreemptGuard {
    pub fn new() -> Self {
        ProcessManager::preempt_disable();
        Self
    }
}

impl PageFaultDisabledGuard {
    pub fn new() -> Self {
        Self::enter(ProcessManager::initialized().then(ProcessManager::current_pcb))
    }

    pub(crate) fn for_current(
        current: &super::CurrentTask,
    ) -> PageFaultDisabledGuard<&ProcessControlBlock> {
        PageFaultDisabledGuard::enter(Some(current.pcb().as_ref()))
    }
}

impl<T: Deref<Target = ProcessControlBlock>> PageFaultDisabledGuard<T> {
    fn enter(task: Option<T>) -> Self {
        if let Some(task) = &task {
            task.pagefault_disable();
        }
        Self(task)
    }
}

impl Drop for PreemptGuard {
    fn drop(&mut self) {
        ProcessManager::preempt_enable();
    }
}

impl<T: Deref<Target = ProcessControlBlock>> Drop for PageFaultDisabledGuard<T> {
    fn drop(&mut self) {
        if let Some(task) = &self.0 {
            task.pagefault_enable();
        }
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
}
