#![allow(dead_code)]
use core::cell::UnsafeCell;
use core::hint::spin_loop;
use core::ops::{Deref, DerefMut};

use core::sync::atomic::{AtomicBool, Ordering};

use crate::exception::bottom_half::{local_bh_disable, LocalBhDisableGuard};
use crate::exception::IrqFlagsGuard;
use crate::process::ProcessManager;
use system_error::SystemError;

/// 实现了守卫的SpinLock, 能够支持内部可变性
///
#[derive(Debug)]
pub struct SpinLock<T> {
    lock: AtomicBool,
    /// 自旋锁保护的数据
    data: UnsafeCell<T>,
}

/// SpinLock的守卫
/// 该守卫没有构造器，并且其信息均为私有的。我们只能通过SpinLock的lock()方法获得一个守卫。
/// 因此我们可以认为，只要能够获得一个守卫，那么数据就在自旋锁的保护之下。
pub struct SpinLockGuard<'a, T: 'a> {
    lock: &'a SpinLock<T>,
    irq_flag: Option<IrqFlagsGuard>,
}

impl<T: core::fmt::Debug> core::fmt::Debug for SpinLockGuard<'_, T> {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("SpinLockGuard")
            .field("lock", self.lock)
            .field("data", &self.lock.data.get())
            .field("irq_flag", &self.irq_flag)
            .finish()
    }
}

/// `spin_lock_bh` 风格的守卫：持锁期间屏蔽本 CPU 的 softirq/tasklet 执行（不关硬中断）。
///
/// Drop 顺序：先解锁(guard)，再恢复 BH。等价于 Linux 的 `spin_unlock_bh`。
/// Rust 按字段声明顺序 drop，因此 guard 必须在 bh 前面。
pub struct SpinLockBhGuard<'a, T: 'a> {
    guard: SpinLockGuard<'a, T>,
    bh: LocalBhDisableGuard,
}

/// 向编译器保证，SpinLock在线程之间是安全的.
/// 其中要求类型T实现了Send这个Trait
unsafe impl<T> Sync for SpinLock<T> where T: Send {}

impl<T> SpinLock<T> {
    pub const fn new(value: T) -> Self {
        return Self {
            lock: AtomicBool::new(false),
            data: UnsafeCell::new(value),
        };
    }

    #[inline(always)]
    pub fn lock(&self) -> SpinLockGuard<'_, T> {
        self.lock_with(Self::try_lock)
    }

    pub fn lock_irqsave(&self) -> SpinLockGuard<'_, T> {
        self.lock_with(Self::try_lock_irqsave)
    }

    /// # Safety
    /// The caller must keep local IRQs masked through all retries and unlock.
    #[inline]
    pub(crate) unsafe fn lock_irq_disabled(&self) -> SpinLockGuard<'_, T> {
        self.lock_with(|lock| {
            // SAFETY: The caller masks IRQs. Each attempt executes a CAS
            // and rolls back preemption before retrying on failure.
            unsafe { ProcessManager::lock_enter() };
            lock.try_lock_pinned(None)
        })
    }

    /// Acquire a context lock for a stack switch without creating a
    /// task-local guard. The incoming stack releases it in the switch tail.
    ///
    /// # Safety
    /// Both tasks must be owned by the switch. Keep IRQs masked, do not
    /// schedule, and stop using the pointer before exactly one force_unlock.
    #[cfg(any(target_arch = "x86_64", target_arch = "riscv64"))]
    #[inline]
    pub(crate) unsafe fn lock_for_switch(&self) -> *mut T {
        self.lock_with(Self::try_acquire);
        self.data.get()
    }

    #[inline(always)]
    fn lock_with<'a, R>(&'a self, attempt: impl Fn(&'a Self) -> Result<R, SystemError>) -> R {
        let mut spins: u32 = 0;
        loop {
            if let Ok(result) = attempt(self) {
                return result;
            }
            spins = spins.wrapping_add(1);
            if spins & 0x3ff == 0 {
                crate::libs::spinlock_hook::run(self as *const _ as usize);
            }
            spin_loop();
        }
    }

    /// `spin_lock_bh()`：禁用本 CPU BH 后获取锁。
    ///
    /// 注意：该接口不关硬中断；若同一把锁也会在 hardirq 获取，则必须用 `lock_irqsave()`。
    pub fn lock_bh(&self) -> SpinLockBhGuard<'_, T> {
        let bh = local_bh_disable();
        let guard = self.lock();
        SpinLockBhGuard { bh, guard }
    }

    pub fn try_lock(&self) -> Result<SpinLockGuard<'_, T>, SystemError> {
        // SAFETY: Success requires a CAS and failure rolls back the pin.
        unsafe { ProcessManager::lock_enter() };
        self.try_lock_pinned(None)
    }

    pub fn try_lock_irqsave(&self) -> Result<SpinLockGuard<'_, T>, SystemError> {
        // SAFETY: Acquisition executes a CAS. Failure rolls back before IRQ restore.
        let irq = unsafe { ProcessManager::irq_lock_enter() };
        self.try_lock_pinned(Some(irq))
    }

    #[inline]
    fn try_acquire(&self) -> Result<(), SystemError> {
        self.lock
            .compare_exchange(false, true, Ordering::Acquire, Ordering::Relaxed)
            .map(|_| ())
            .map_err(|_| SystemError::EAGAIN_OR_EWOULDBLOCK)
    }

    #[inline]
    fn try_lock_pinned(
        &self,
        irq_flag: Option<IrqFlagsGuard>,
    ) -> Result<SpinLockGuard<'_, T>, SystemError> {
        if let Err(error) = self.try_acquire() {
            ProcessManager::preempt_enable();
            drop(irq_flag);
            return Err(error);
        }
        Ok(SpinLockGuard {
            lock: self,
            irq_flag,
        })
    }

    /// 强制解锁，并且不更改preempt count
    ///
    /// ## Safety
    ///
    /// 由于这样做可能导致preempt count不正确，因此必须小心的手动维护好preempt count。
    /// 如非必要，请不要使用这个函数。
    pub unsafe fn force_unlock(&self) {
        self.lock.store(false, Ordering::Release);
    }

    fn unlock(&self) {
        self.lock.store(false, Ordering::Release);
    }

    pub fn is_locked(&self) -> bool {
        self.lock.load(Ordering::Relaxed)
    }
}

/// 实现Deref trait，支持通过获取SpinLockGuard来获取临界区数据的不可变引用
impl<T> SpinLockGuard<'_, T> {
    /// Check the protecting lock before accessing state stored outside it.
    pub(crate) fn holds(&self, lock: *const SpinLock<T>) -> bool {
        core::ptr::eq(self.lock, lock)
    }
}

impl<T> Deref for SpinLockGuard<'_, T> {
    type Target = T;

    fn deref(&self) -> &Self::Target {
        return unsafe { &*self.lock.data.get() };
    }
}

/// 实现DerefMut trait，支持通过获取SpinLockGuard来获取临界区数据的可变引用
impl<T> DerefMut for SpinLockGuard<'_, T> {
    fn deref_mut(&mut self) -> &mut Self::Target {
        return unsafe { &mut *self.lock.data.get() };
    }
}

/// @brief 为SpinLockGuard实现Drop方法，那么，一旦守卫的生命周期结束，就会自动释放自旋锁，避免了忘记放锁的情况
impl<T> Drop for SpinLockGuard<'_, T> {
    fn drop(&mut self) {
        self.lock.unlock();
        // 先恢复中断，再启用抢占
        self.irq_flag.take();
        ProcessManager::preempt_enable();
    }
}

impl<T> Deref for SpinLockBhGuard<'_, T> {
    type Target = T;
    fn deref(&self) -> &Self::Target {
        self.guard.deref()
    }
}

impl<T> DerefMut for SpinLockBhGuard<'_, T> {
    fn deref_mut(&mut self) -> &mut Self::Target {
        self.guard.deref_mut()
    }
}
