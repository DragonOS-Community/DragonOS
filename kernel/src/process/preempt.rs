use alloc::sync::Arc;
#[cfg(all(target_arch = "x86_64", not(feature = "pvm")))]
use core::sync::atomic::{compiler_fence, Ordering};
use core::{intrinsics::likely, ops::Deref};

use crate::process::{ProcessControlBlock, ProcessManager, __PROCESS_MANAGEMENT_INIT_DONE};

/// One preemption disable, released by the task that acquired it.
#[must_use]
pub struct PreemptGuard(());

impl !Send for PreemptGuard {}
impl !Sync for PreemptGuard {}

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
        Self(())
    }

    /// # Safety
    /// Follow the lock admission contract of ProcessManager::lock_enter:
    /// no callbacks before the atomic lock operation, and drop the guard
    /// on failure before returning or waiting.
    #[inline(always)]
    pub(crate) unsafe fn for_lock() -> Self {
        unsafe { ProcessManager::lock_enter() };
        Self(())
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
        unsafe { Self::lock_enter() };
        irq
    }

    /// # Safety
    /// Use only for lock admission. Before returning to the caller, execute
    /// a locked RMW on success or roll back with SeqCst preempt_enable on
    /// failure. Do not invoke callbacks between the pin and that operation.
    #[inline(always)]
    pub(crate) unsafe fn lock_enter() {
        Self::disable_preemption::<true>();
    }

    #[cfg(all(target_arch = "x86_64", not(feature = "pvm")))]
    #[inline(always)]
    fn with_current_preempt_count(update: impl FnOnce(&core::sync::atomic::AtomicUsize)) {
        // SAFETY: Both callers check process initialization. The run queue
        // owns the running task. During a switch, SwitchOwner holds both
        // tasks until switch_finish_hook runs on the incoming stack. A
        // suspended update resumes on the same task stack after migration.
        unsafe {
            ProcessControlBlock::arch_with_current_pcb(|task| update(&task.preempt_count));
        }
    }

    #[inline(always)]
    fn disable_preemption<const LOCK_ENTRY: bool>() {
        if likely(unsafe { __PROCESS_MANAGEMENT_INIT_DONE }) {
            #[cfg(all(target_arch = "x86_64", not(feature = "pvm")))]
            Self::with_current_preempt_count(|count| {
                if LOCK_ENTRY {
                    // Only the running task writes its depth. An interrupt
                    // between the load and store restores the original depth
                    // before returning. Preemption at depth zero resumes on
                    // the same task stack even after migration. The lock RMW
                    // or rollback supplies the x86 StoreLoad barrier.
                    let depth = count.load(Ordering::Acquire);
                    count.store(depth.wrapping_add(1), Ordering::Release);
                    compiler_fence(Ordering::SeqCst);
                } else {
                    count.fetch_add(1, Ordering::SeqCst);
                }
            });
            #[cfg(not(all(target_arch = "x86_64", not(feature = "pvm"))))]
            Self::preempt_disable_current();
        }
    }

    /// 减少当前进程的锁持有计数
    #[inline(always)]
    pub fn preempt_enable() {
        if likely(unsafe { __PROCESS_MANAGEMENT_INIT_DONE }) {
            #[cfg(all(target_arch = "x86_64", not(feature = "pvm")))]
            Self::with_current_preempt_count(|count| {
                count.fetch_sub(1, core::sync::atomic::Ordering::SeqCst);
            });
            #[cfg(not(all(target_arch = "x86_64", not(feature = "pvm"))))]
            ProcessManager::preempt_enable_current();
        }
    }
}
