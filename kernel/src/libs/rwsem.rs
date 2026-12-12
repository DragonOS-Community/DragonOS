// SPDX-License-Identifier: GPL-2.0-or-later
//
// Sleepable Read-Write Semaphore (RwSem)

use core::{
    cell::UnsafeCell,
    marker::PhantomData,
    ops::{Deref, DerefMut},
    sync::atomic::{
        fence, AtomicUsize,
        Ordering::{AcqRel, Acquire, Relaxed, Release, SeqCst},
    },
};

use alloc::rc::Rc;
use system_error::SystemError;

use crate::process::ProcessManager;

use super::wait_queue::{WaitQueue, Waiter};

/// A mutex that provides data access to either one writer or many readers.
///
/// # Overview
///
/// This mutex allows for multiple readers, or at most one writer to access
/// at any point in time. The writer of this mutex has exclusive access to
/// modify the underlying data, while the readers are allowed shared and
/// read-only access.
///
/// The writing and reading portions cannot be active simultaneously, when
/// one portion is in progress, the other portion will sleep. This is
/// suitable for scenarios where the mutex is expected to be held for a
/// period of time, which can avoid wasting CPU resources.
///
/// # Implementation Details
///
/// The internal representation of the mutex state is as follows:
/// - **Bit 63:** Writer mutex.
/// - **Bit 62:** Upgradeable reader mutex.
/// - **Bit 61:** Indicates if an upgradeable reader is being upgraded.
/// - **Bit 60:** Reader overflow detection (set when count reaches 2^60).
/// - **Bits 59-0:** Reader mutex count.
///
/// # Safety
///
/// Avoid using `RwSem` in an interrupt context, as it may result in sleeping
/// and never being awakened.
#[derive(Debug)]
pub struct RwSem<T: ?Sized, const N: usize = 1> {
    lock: AtomicUsize,
    waiters: AtomicUsize,
    writer_waiters: AtomicUsize,
    // Ordinary locks embed one queue. Resource locks use the external
    // wait protocol keyed by this lock and need no per-instance queue.
    queue: [WaitQueue; N],
    val: UnsafeCell<T>,
}

const READER: usize = 1;
const WRITER: usize = 1 << (usize::BITS - 1);
const UPGRADEABLE_READER: usize = 1 << (usize::BITS - 2);
const BEING_UPGRADED: usize = 1 << (usize::BITS - 3);
const MAX_READER: usize = 1 << (usize::BITS - 4);

/// Read guard for [`RwSem`].
#[derive(Debug)]
pub struct RwSemReadGuard<'a, T: ?Sized + 'a, const N: usize = 1> {
    inner: &'a RwSem<T, N>,
    // Mark as !Send
    _nosend: PhantomData<Rc<()>>,
}

/// Write guard for [`RwSem`].
#[derive(Debug)]
pub struct RwSemWriteGuard<'a, T: ?Sized + 'a, const N: usize = 1> {
    inner: &'a RwSem<T, N>,
    // Mark as !Send
    _nosend: PhantomData<Rc<()>>,
}

/// Upgradeable read guard for [`RwSem`].
#[derive(Debug)]
pub struct RwSemUpgradeableGuard<'a, T: ?Sized + 'a, const N: usize = 1> {
    inner: &'a RwSem<T, N>,
    // Mark as !Send
    _nosend: PhantomData<Rc<()>>,
}

struct RwSemWriterWaiter<'a, T: ?Sized + 'a, const N: usize> {
    inner: &'a RwSem<T, N>,
    active: bool,
}

// SAFETY: T must be Sync because multiple readers can access &T concurrently.
unsafe impl<T: ?Sized + Send, const N: usize> Send for RwSem<T, N> {}
unsafe impl<T: ?Sized + Send + Sync, const N: usize> Sync for RwSem<T, N> {}

unsafe impl<T: ?Sized + Sync, const N: usize> Sync for RwSemWriteGuard<'_, T, N> {}
unsafe impl<T: ?Sized + Sync, const N: usize> Sync for RwSemReadGuard<'_, T, N> {}
unsafe impl<T: ?Sized + Sync, const N: usize> Sync for RwSemUpgradeableGuard<'_, T, N> {}

pub type ResourceRwSem<T> = RwSem<T, 0>;
pub type ResourceReadGuard<'a, T> = RwSemReadGuard<'a, T, 0>;
pub type ResourceWriteGuard<'a, T> = RwSemWriteGuard<'a, T, 0>;
pub type ResourceUpgradeableGuard<'a, T> = RwSemUpgradeableGuard<'a, T, 0>;

impl<T> RwSem<T> {
    pub const fn new(val: T) -> Self {
        Self::with_queue(val, [WaitQueue::default()])
    }

    /// Lifecycle locks must not allocate a waiter on contention.
    pub(crate) const fn new_resource(val: T) -> ResourceRwSem<T> {
        ResourceRwSem::with_queue(val, [])
    }
}

impl<T, const N: usize> RwSem<T, N> {
    const fn with_queue(val: T, queue: [WaitQueue; N]) -> Self {
        Self {
            val: UnsafeCell::new(val),
            lock: AtomicUsize::new(0),
            waiters: AtomicUsize::new(0),
            writer_waiters: AtomicUsize::new(0),
            queue,
        }
    }
}

impl<T: ?Sized, const N: usize> RwSem<T, N> {
    fn resource_key(&self) -> usize {
        self as *const Self as *const () as usize
    }

    fn wake_waiters(&self) {
        if let Some(queue) = self.queue.first() {
            queue.wake_all();
        } else {
            // Pair the released lock/preference state with the waiter's
            // register -> SeqCst fence -> final predicate check. Neither side
            // may miss both the waiter count and the newly available resource.
            fence(SeqCst);
            if self.waiters.load(Acquire) == 0 {
                return;
            }
            super::resource_wait::notify_resource_all(self.resource_key());
        }
    }

    #[cfg(feature = "mm_selftest")]
    pub(crate) fn resource_key_for_test(&self) -> usize {
        self.resource_key()
    }

    /// Acquires a read mutex and sleep until it can be acquired.
    ///
    /// The calling thread will sleep until there are no writers or upgrading
    /// upreaders present.
    #[track_caller]
    pub fn read(&self) -> RwSemReadGuard<'_, T, N> {
        if let Some(guard) = self.try_read() {
            return guard;
        }

        self.wait_read(false).unwrap()
    }

    /// Acquires a write mutex and sleep until it can be acquired.
    ///
    /// The calling thread will sleep until there are no writers, upreaders,
    /// or readers present.
    #[track_caller]
    pub fn write(&self) -> RwSemWriteGuard<'_, T, N> {
        if self.waiters.load(Acquire) == 0 || ProcessManager::current_pcb().preempt_count() != 0 {
            if let Some(guard) = self.try_write() {
                return guard;
            }
        }

        self.wait_write(false).unwrap()
    }

    /// Acquires a upread mutex and sleep until it can be acquired.
    ///
    /// The calling thread will sleep until there are no writers or upreaders present.
    #[track_caller]
    pub fn upread(&self) -> RwSemUpgradeableGuard<'_, T, N> {
        if let Some(guard) = self.try_upread() {
            return guard;
        }

        self.wait_upread(false).unwrap()
    }

    /// Blocking read acquire (interruptible).
    pub fn read_interruptible(&self) -> Result<RwSemReadGuard<'_, T, N>, SystemError> {
        if let Some(guard) = self.try_read() {
            return Ok(guard);
        }

        self.wait_read(true)
    }

    /// Blocking write acquire (interruptible).
    pub fn write_interruptible(&self) -> Result<RwSemWriteGuard<'_, T, N>, SystemError> {
        if self.waiters.load(Acquire) == 0 || ProcessManager::current_pcb().preempt_count() != 0 {
            if let Some(guard) = self.try_write() {
                return Ok(guard);
            }
        }

        self.wait_write(true)
    }

    /// Attempts to acquire a read lock.
    ///
    /// This function will never sleep and will return immediately.
    pub fn try_read(&self) -> Option<RwSemReadGuard<'_, T, N>> {
        if self.writer_waiters.load(Acquire) != 0 {
            return None;
        }

        let lock = self.lock.fetch_add(READER, Acquire);
        if lock & (WRITER | BEING_UPGRADED | MAX_READER) == 0
            && self.writer_waiters.load(Acquire) == 0
        {
            Some(RwSemReadGuard {
                inner: self,
                _nosend: PhantomData,
            })
        } else {
            // Rollback the transient READER increment. If this was the last
            // active reader (lock transitions to 0), wake all waiters so a
            // pending writer is not missed — same rationale as ReadGuard::drop.
            if self.lock.fetch_sub(READER, Release) == READER {
                self.wake_waiters();
            }
            None
        }
    }

    /// Attempts to acquire a write lock.
    ///
    /// This function will never sleep and will return immediately.
    pub fn try_write(&self) -> Option<RwSemWriteGuard<'_, T, N>> {
        if self
            .lock
            .compare_exchange(0, WRITER, Acquire, Relaxed)
            .is_ok()
        {
            Some(RwSemWriteGuard {
                inner: self,
                _nosend: PhantomData,
            })
        } else {
            None
        }
    }

    /// Attempts to acquire a upread mutex.
    ///
    /// This function will never sleep and will return immediately.
    pub fn try_upread(&self) -> Option<RwSemUpgradeableGuard<'_, T, N>> {
        if self.writer_waiters.load(Acquire) != 0 {
            return None;
        }

        let lock = self.lock.fetch_or(UPGRADEABLE_READER, Acquire) & (WRITER | UPGRADEABLE_READER);
        if lock == 0 && self.writer_waiters.load(Acquire) == 0 {
            return Some(RwSemUpgradeableGuard {
                inner: self,
                _nosend: PhantomData,
            });
        } else if (lock == 0 || lock == WRITER)
            && self.lock.fetch_sub(UPGRADEABLE_READER, Release) == UPGRADEABLE_READER
        {
            self.wake_waiters();
        }
        None
    }

    /// Returns a mutable reference to the underlying data.
    ///
    /// This method is zero-cost: By holding a mutable reference to the lock, the compiler has
    /// already statically guaranteed that access to the data is exclusive.
    pub fn get_mut(&mut self) -> &mut T {
        self.val.get_mut()
    }

    fn wait_read(&self, interruptible: bool) -> Result<RwSemReadGuard<'_, T, N>, SystemError> {
        self.waiters.fetch_add(1, AcqRel);
        let Some(queue) = self.queue.first() else {
            let result =
                super::resource_wait::wait_for_resource(self.resource_key(), interruptible, || {
                    self.try_read()
                });
            self.waiters.fetch_sub(1, Release);
            return result;
        };
        let (waiter, waker) = Waiter::new_pair();

        loop {
            if let Err(e) = queue.register_waker(waker.clone()) {
                self.waiters.fetch_sub(1, Release);
                return Err(e);
            }

            if let Some(guard) = self.try_read() {
                queue.remove_waker(&waker);
                self.waiters.fetch_sub(1, Release);
                return Ok(guard);
            }

            if let Err(e) = waiter.wait(interruptible) {
                queue.remove_waker(&waker);
                self.waiters.fetch_sub(1, Release);
                return Err(e);
            }
        }
    }

    fn wait_write(&self, interruptible: bool) -> Result<RwSemWriteGuard<'_, T, N>, SystemError> {
        let writer_waiter = self.begin_writer_wait();
        self.waiters.fetch_add(1, AcqRel);
        let Some(queue) = self.queue.first() else {
            let result =
                super::resource_wait::wait_for_resource(self.resource_key(), interruptible, || {
                    self.try_write()
                });
            self.waiters.fetch_sub(1, Release);
            if result.is_ok() {
                writer_waiter.finish();
            }
            return result;
        };
        let (waiter, waker) = Waiter::new_pair();

        loop {
            if let Err(e) = queue.register_waker(waker.clone()) {
                self.waiters.fetch_sub(1, Release);
                return Err(e);
            }

            if let Some(guard) = self.try_write() {
                queue.remove_waker(&waker);
                self.waiters.fetch_sub(1, Release);
                writer_waiter.finish();
                return Ok(guard);
            }

            if let Err(e) = waiter.wait(interruptible) {
                queue.remove_waker(&waker);
                self.waiters.fetch_sub(1, Release);
                return Err(e);
            }
        }
    }

    fn begin_writer_wait(&self) -> RwSemWriterWaiter<'_, T, N> {
        self.writer_waiters.fetch_add(1, AcqRel);
        RwSemWriterWaiter {
            inner: self,
            active: true,
        }
    }

    fn end_writer_wait(&self) {
        if self.writer_waiters.fetch_sub(1, Release) == 1 {
            self.wake_waiters();
        }
    }

    fn wait_upread(
        &self,
        interruptible: bool,
    ) -> Result<RwSemUpgradeableGuard<'_, T, N>, SystemError> {
        self.waiters.fetch_add(1, AcqRel);
        let Some(queue) = self.queue.first() else {
            let result =
                super::resource_wait::wait_for_resource(self.resource_key(), interruptible, || {
                    self.try_upread()
                });
            self.waiters.fetch_sub(1, Release);
            return result;
        };
        let (waiter, waker) = Waiter::new_pair();

        loop {
            if let Err(e) = queue.register_waker(waker.clone()) {
                self.waiters.fetch_sub(1, Release);
                return Err(e);
            }

            if let Some(guard) = self.try_upread() {
                queue.remove_waker(&waker);
                self.waiters.fetch_sub(1, Release);
                return Ok(guard);
            }

            if let Err(e) = waiter.wait(interruptible) {
                queue.remove_waker(&waker);
                self.waiters.fetch_sub(1, Release);
                return Err(e);
            }
        }
    }
}

impl<T: ?Sized, const N: usize> Deref for RwSemReadGuard<'_, T, N> {
    type Target = T;

    fn deref(&self) -> &T {
        unsafe { &*self.inner.val.get() }
    }
}

impl<T: ?Sized, const N: usize> Drop for RwSemReadGuard<'_, T, N> {
    fn drop(&mut self) {
        // When the last reader releases, wake ALL waiters (both readers and
        // writers). Using wake_all() instead of wake_one() prevents a
        // lost-wakeup deadlock: if a writer is queued (writer_waiters > 0),
        // wake_one() might wake a different reader who then fails try_read()
        // and goes back to sleep, leaving the writer permanently un-woken.
        if self.inner.lock.fetch_sub(READER, Release) == READER {
            self.inner.wake_waiters();
        }
    }
}

impl<T: ?Sized, const N: usize> Deref for RwSemWriteGuard<'_, T, N> {
    type Target = T;

    fn deref(&self) -> &T {
        unsafe { &*self.inner.val.get() }
    }
}

impl<T: ?Sized, const N: usize> DerefMut for RwSemWriteGuard<'_, T, N> {
    fn deref_mut(&mut self) -> &mut Self::Target {
        unsafe { &mut *self.inner.val.get() }
    }
}

impl<'a, T, const N: usize> RwSemWriteGuard<'a, T, N> {
    /// Atomically downgrades a write guard to an upgradeable reader guard.
    ///
    /// This method always succeeds because the lock is exclusively held by the writer.
    pub fn downgrade(mut self) -> RwSemUpgradeableGuard<'a, T, N> {
        loop {
            self = match self.try_downgrade() {
                Ok(guard) => return guard,
                Err(e) => e,
            };
        }
    }

    /// This is not exposed as a public method to prevent intermediate lock states from affecting the
    /// downgrade process.
    fn try_downgrade(self) -> Result<RwSemUpgradeableGuard<'a, T, N>, Self> {
        let inner = self.inner;
        let res = self
            .inner
            .lock
            .compare_exchange(WRITER, UPGRADEABLE_READER, AcqRel, Relaxed);
        if res.is_ok() {
            core::mem::forget(self);
            // A writer->upread transition makes readers runnable again.
            inner.wake_waiters();
            Ok(RwSemUpgradeableGuard {
                inner,
                _nosend: PhantomData,
            })
        } else {
            Err(self)
        }
    }
}

impl<T: ?Sized, const N: usize> Drop for RwSemWriteGuard<'_, T, N> {
    fn drop(&mut self) {
        self.inner.lock.fetch_and(!WRITER, Release);

        // When the current writer releases, wake up all the sleeping threads.
        // All awakened threads may include readers and writers.
        // Thanks to the `wait_until` method, either all readers
        // continue to execute or one writer continues to execute.
        self.inner.wake_waiters();
    }
}

impl<T: ?Sized, const N: usize> Deref for RwSemUpgradeableGuard<'_, T, N> {
    type Target = T;

    fn deref(&self) -> &T {
        unsafe { &*self.inner.val.get() }
    }
}

impl<'a, T, const N: usize> RwSemUpgradeableGuard<'a, T, N> {
    /// Upgrades this upread guard to a write guard atomically.
    ///
    /// After calling this method, subsequent readers will be blocked
    /// while previous readers remain unaffected.
    ///
    /// The calling thread will not sleep, but spin to wait for the existing
    /// reader to be released.
    pub fn upgrade(mut self) -> RwSemWriteGuard<'a, T, N> {
        self.inner.lock.fetch_or(BEING_UPGRADED, Acquire);
        loop {
            self = match self.try_upgrade() {
                Ok(guard) => return guard,
                Err(e) => e,
            };
        }
    }

    /// Attempts to upgrade this upread guard to a write guard atomically.
    ///
    /// This function will return immediately.
    pub fn try_upgrade(self) -> Result<RwSemWriteGuard<'a, T, N>, Self> {
        let res = self.inner.lock.compare_exchange(
            UPGRADEABLE_READER | BEING_UPGRADED,
            WRITER | UPGRADEABLE_READER,
            AcqRel,
            Relaxed,
        );
        if res.is_ok() {
            let inner = self.inner;
            // Drop the upgradeable guard to clear the UPGRADEABLE_READER bit,
            // matching the asterinas semantics and avoiding a phantom upreader.
            core::mem::drop(self);
            Ok(RwSemWriteGuard {
                inner,
                _nosend: PhantomData,
            })
        } else {
            Err(self)
        }
    }
}

impl<T: ?Sized, const N: usize> Drop for RwSemUpgradeableGuard<'_, T, N> {
    fn drop(&mut self) {
        let res = self.inner.lock.fetch_sub(UPGRADEABLE_READER, Release);
        if res == UPGRADEABLE_READER {
            self.inner.wake_waiters();
        }
    }
}

impl<T: ?Sized, const N: usize> RwSemWriterWaiter<'_, T, N> {
    fn finish(mut self) {
        // The writer holds the semaphore. Unlock or downgrade wakes waiters.
        self.inner.writer_waiters.fetch_sub(1, Release);
        self.active = false;
    }
}

impl<T: ?Sized, const N: usize> Drop for RwSemWriterWaiter<'_, T, N> {
    fn drop(&mut self) {
        if self.active {
            self.inner.end_writer_wait();
        }
    }
}

#[cfg(feature = "mm_selftest")]
pub(crate) fn wait_mode_selftest() -> bool {
    fn check<const N: usize>(lock: RwSem<usize, N>) -> bool {
        let first = lock.begin_writer_wait();
        let last = lock.begin_writer_wait();
        drop(first);
        if lock.try_read().is_some() {
            return false;
        }
        drop(last);
        let Some(read) = lock.try_read() else {
            return false;
        };
        if lock.try_write().is_some() {
            return false;
        }
        drop(read);
        let mut writer = lock.upread().upgrade();
        *writer += 1;
        if lock.try_read().is_some() {
            return false;
        }
        let reader = writer.downgrade();
        let shared = lock.try_read().is_some_and(|other| *other == 1);
        drop(reader);
        shared && lock.try_write().is_some()
    }
    core::mem::size_of::<ResourceRwSem<()>>() + core::mem::size_of::<WaitQueue>()
        == core::mem::size_of::<RwSem<()>>()
        && check(RwSem::new(0))
        && check(RwSem::new_resource(0))
}
