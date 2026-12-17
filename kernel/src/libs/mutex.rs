use core::{
    cell::UnsafeCell,
    ops::{Deref, DerefMut},
    sync::atomic::{AtomicU32, Ordering},
};

use system_error::SystemError;

use crate::libs::wait_queue::WaitQueue;

// Bit zero is ownership. Each task can have at most one outstanding
// blocking acquisition of a given mutex, counted in the remaining bits.
const LOCKED: u32 = 1;
const WAITER: u32 = 2;
const _: () = assert!(crate::process::pid::PID_MAX_LIMIT < (u32::MAX / WAITER) as usize);

/// The ownership bit and slow acquisitions share a modification order.
/// Queue policy stays with the mutex that owns the protected data.
#[derive(Debug)]
pub(super) struct MutexState(AtomicU32);

impl MutexState {
    pub(super) const fn new() -> Self {
        Self(AtomicU32::new(0))
    }

    #[inline]
    pub(super) fn try_acquire(&self) -> bool {
        self.0.fetch_or(LOCKED, Ordering::Acquire) & LOCKED == 0
    }

    pub(super) fn with_waiter<R>(&self, wait: impl FnOnce() -> R) -> R {
        // Retry after registration to cover an earlier unlock. Stay counted
        // across retries so a barging owner also notifies on release.
        self.0.fetch_add(WAITER, Ordering::Relaxed);
        defer::defer!({
            self.0.fetch_sub(WAITER, Ordering::Relaxed);
        });
        wait()
    }

    /// Only the owner releases. Return whether a slow acquisition may
    /// need a notification, including one still registering on its queue.
    #[inline]
    pub(super) fn release(&self) -> bool {
        self.0.fetch_sub(LOCKED, Ordering::Release) != LOCKED
    }

    #[cfg(feature = "mm_selftest")]
    pub(super) fn waiters(&self) -> u32 {
        self.0.load(Ordering::Acquire) / WAITER
    }
}

/// @brief Mutex互斥量结构体
/// 请注意！由于Mutex属于休眠锁，因此，如果您的代码可能在中断上下文内执行，请勿采用Mutex！
#[derive(Debug)]
pub struct Mutex<T> {
    /// 该Mutex保护的数据
    data: UnsafeCell<T>,
    state: MutexState,
    /// 等待队列（Waiter/Waker 机制避免唤醒丢失）
    wait_queue: WaitQueue,
}
unsafe impl<T> Sync for Mutex<T> where T: Send {}

/// @brief Mutex的守卫
#[must_use]
#[derive(Debug)]
pub struct MutexGuard<'a, T: 'a> {
    lock: &'a Mutex<T>,
}
impl<T: ?Sized> !Send for MutexGuard<'_, T> {}
unsafe impl<T: Sync> Sync for MutexGuard<'_, T> {}

impl<T> Mutex<T> {
    /// @brief 初始化一个新的Mutex对象
    #[allow(dead_code)]
    pub const fn new(value: T) -> Self {
        return Self {
            data: UnsafeCell::new(value),
            state: MutexState::new(),
            wait_queue: WaitQueue::default(),
        };
    }

    /// @brief 对Mutex加锁
    /// @return MutexGuard<T> 返回Mutex的守卫，您可以使用这个守卫来操作被保护的数据
    #[inline(always)]
    #[allow(dead_code)]
    pub fn lock(&self) -> MutexGuard<'_, T> {
        self.try_lock().unwrap_or_else(|_| self.lock_slow())
    }

    #[cold]
    #[inline(never)]
    fn lock_slow(&self) -> MutexGuard<'_, T> {
        self.state
            .with_waiter(|| self.wait_queue.wait_until(|| self.try_lock().ok()))
    }

    /// @brief 尝试对Mutex加锁。如果加锁失败，不会将当前进程加入等待队列。
    /// @return Ok 加锁成功，返回Mutex的守卫
    /// @return Err 如果Mutex当前已经上锁，则返回Err.
    #[inline(always)]
    #[allow(dead_code)]
    pub fn try_lock(&self) -> Result<MutexGuard<'_, T>, SystemError> {
        if self.state.try_acquire() {
            return Ok(MutexGuard { lock: self });
        }
        Err(SystemError::EBUSY)
    }

    /// @brief 放锁。
    ///
    /// 本函数只能是私有的，且只能被守卫的drop方法调用，否则将无法保证并发安全。
    fn unlock(&self) {
        if self.state.release() {
            self.wait_queue.wake_one();
        }
    }
}

/// 实现Deref trait，支持通过获取MutexGuard来获取临界区数据的不可变引用
impl<T> Deref for MutexGuard<'_, T> {
    type Target = T;

    fn deref(&self) -> &Self::Target {
        return unsafe { &*self.lock.data.get() };
    }
}

/// 实现DerefMut trait，支持通过获取MutexGuard来获取临界区数据的可变引用
impl<T> DerefMut for MutexGuard<'_, T> {
    fn deref_mut(&mut self) -> &mut Self::Target {
        return unsafe { &mut *self.lock.data.get() };
    }
}

/// @brief 为MutexGuard实现Drop方法，那么，一旦守卫的生命周期结束，就会自动释放自旋锁，避免了忘记放锁的情况
impl<T> Drop for MutexGuard<'_, T> {
    fn drop(&mut self) {
        self.lock.unlock();
    }
}

#[cfg(feature = "mm_selftest")]
#[path = "mutex_selftest.rs"]
mod selftest;

#[cfg(feature = "mm_selftest")]
pub(crate) use selftest::mutex_wake_selftest;
