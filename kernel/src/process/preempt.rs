use core::intrinsics::likely;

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
        if likely(unsafe { __PROCESS_MANAGEMENT_INIT_DONE }) {
            #[cfg(all(target_arch = "x86_64", not(feature = "pvm")))]
            if slots::try_with_current(|count| {
                count.fetch_add(1, core::sync::atomic::Ordering::SeqCst);
            }) {
                return;
            }
            ProcessManager::current_pcb().preempt_disable();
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
            ProcessManager::current_pcb().preempt_enable();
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
