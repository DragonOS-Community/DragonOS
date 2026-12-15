// SPDX-License-Identifier: GPL-2.0-or-later
//
// Wait Queue implementation with wait_until as the core primitive.
//
// The wait_until family returns Option<R>, allowing direct return of acquired resources.
// The wait_event family (returning bool) is implemented on top of wait_until for compatibility.

use core::{
    intrinsics::unlikely,
    marker::PhantomData,
    mem,
    sync::atomic::{AtomicU8, AtomicUsize, Ordering},
};

use alloc::{
    boxed::Box,
    collections::{BTreeMap, VecDeque},
    rc::Rc,
    sync::{Arc, Weak},
    vec::Vec,
};
use log::warn;
use system_error::SystemError;

use crate::{
    arch::{ipc::signal::Signal, CurrentIrqArch},
    exception::InterruptArch,
    libs::mutex::MutexGuard,
    process::{ProcessControlBlock, ProcessManager, ProcessState},
    sched::{io_schedule, schedule_prepared},
    time::{
        absolute_timer::{AbsoluteClock, AbsoluteTimer},
        timer::{clock, Timer},
        Duration, PosixTimeSpec,
    },
};

use super::spinlock::{SpinLock, SpinLockGuard};

#[derive(Copy, Clone, Debug, Eq, PartialEq)]
enum WaitSignalMode {
    Uninterruptible,
    Interruptible,
    Killable,
}

const DEFAULT_WAIT_TAG: usize = usize::MAX;
const EMPTY_TAG_CACHE_LIMIT: usize = 8;

#[derive(Debug)]
struct InnerWaitQueue {
    dead: bool,
    waiters: BTreeMap<usize, VecDeque<Arc<Waker>>>,
    empty_tag_count: usize,
}

/// 等待队列：基于一次性 Waiter/Waker，避免唤醒丢失
#[derive(Debug)]
pub struct WaitQueue {
    inner: SpinLock<InnerWaitQueue>,
    // Zero until the first registration after a drain, then one plus
    // the entry count. An empty queue can still own cached tag buffers.
    queue_state: AtomicUsize,
}

/// 属于当前线程的等待者，不可跨线程共享
pub struct Waiter {
    waker: Arc<Waker>,
    _nosend: PhantomData<Rc<()>>,
}

/// 可跨 CPU/线程共享的唤醒器
#[derive(Debug)]
pub struct Waker {
    body: WakerStorage,
}
#[derive(Debug)]
enum WakerStorage {
    // Keep ordinary waiters' original single-Arc allocation. The accounted
    // identity shell has enum padding, not another copy of these fields.
    Bootstrap(WakerData),
    Accounted(crate::cgroup::memory::owned::OwnedBox<WakerData>),
}
#[derive(Debug)]
struct WakerData {
    state: AtomicU8,
    tag: usize,
    target: Weak<ProcessControlBlock>,
}

#[allow(dead_code)]
impl WaitQueue {
    pub const fn default() -> Self {
        WaitQueue {
            inner: SpinLock::new(InnerWaitQueue::INIT),
            queue_state: AtomicUsize::new(0),
        }
    }

    pub fn register_waker(&self, waker: Arc<Waker>) -> Result<(), SystemError> {
        let mut guard = self.inner.lock_irqsave();
        if guard.dead {
            return Err(SystemError::ECHILD);
        }
        if waker.data().tag != DEFAULT_WAIT_TAG
            && guard
                .waiters
                .get(&waker.data().tag)
                .is_some_and(VecDeque::is_empty)
        {
            guard.empty_tag_count -= 1;
        }
        guard
            .waiters
            .entry(waker.data().tag)
            .or_default()
            .push_back(waker);
        // Only the lock holder can change the value. Acquire pairs with
        // empty wakeups before the waiter rechecks its predicate.
        let first = self.queue_state.load(Ordering::Relaxed) == 0;
        self.queue_state
            .fetch_add(1 + usize::from(first), Ordering::AcqRel);
        Ok(())
    }

    pub fn remove_waker(&self, target: &Arc<Waker>) {
        let mut guard = self.inner.lock_irqsave();
        let (removed, became_empty) =
            if let Some(waiters) = guard.waiters.get_mut(&target.data().tag) {
                let before = waiters.len();
                waiters.retain(|w| !Arc::ptr_eq(w, target));
                let removed = before - waiters.len();
                (removed, removed > 0 && waiters.is_empty())
            } else {
                (0, false)
            };
        if removed > 0 {
            self.queue_state.fetch_sub(removed, Ordering::AcqRel);
        }
        let evicted = became_empty
            .then(|| guard.cache_or_evict_empty_tag(target.data().tag))
            .flatten();
        drop(guard);
        drop(evicted);
    }

    /// Returns a transient, lockless snapshot of whether the queue is empty.
    ///
    /// This is only an advisory hint. A negative result must not be used to
    /// skip a correctness-critical, one-shot wakeup without an independent
    /// synchronization protocol.
    pub fn is_empty(&self) -> bool {
        self.queue_state.load(Ordering::Acquire) <= 1
    }

    /// Test-only exact registration evidence. SLEEPING is published only by
    /// prepare_sleep(), after the queued waiter's predicate returned None.
    /// This does not imply the target PCB has reached mark_sleep().
    #[cfg(feature = "sched_selftest")]
    pub(crate) fn has_sleeping_waiter(&self, tag: usize) -> bool {
        self.inner
            .lock_irqsave()
            .waiters
            .get(&tag)
            .is_some_and(|waiters| {
                waiters.iter().any(|waker| {
                    waker.data().state.load(Ordering::Acquire) == Waker::STATE_SLEEPING
                })
            })
    }

    // ==================== Core API: wait_until family ====================

    /// Waits until condition returns `Some(R)` (signals are ignored; use
    /// `wait_until_interruptible` for signal-aware waits).
    ///
    /// This is the core waiting primitive. The condition closure is called repeatedly
    /// until it returns `Some(_)`. The waker is registered BEFORE checking the condition
    /// to avoid missed wakeups.
    ///
    /// # Example
    /// ```ignore
    /// // Directly acquire a lock guard without race condition
    /// let guard = queue.wait_until(|| mutex.try_lock());
    /// ```
    #[track_caller]
    pub fn wait_until<F, R>(&self, cond: F) -> R
    where
        F: FnMut() -> Option<R>,
    {
        self.wait_until_impl(
            cond,
            WaitSignalMode::Uninterruptible,
            None,
            None,
            None::<fn()>,
            false,
        )
        .unwrap()
    }

    /// Wait uninterruptibly for a caller-defined class. Reuses the same
    /// register-before-check protocol as wait_until; wake_one_tagged selects
    /// this class without waking waiters for unrelated completion sources.
    pub(crate) fn wait_until_tagged<F, R>(&self, tag: usize, cond: F) -> R
    where
        F: FnMut() -> Option<R>,
    {
        assert_ne!(tag, DEFAULT_WAIT_TAG);
        self.wait_until_impl_tagged(
            cond,
            WaitSignalMode::Uninterruptible,
            None,
            None,
            None::<fn()>,
            (false, tag),
        )
        .unwrap()
    }

    /// 等待 IO 操作完成（不可中断）
    ///
    /// 与 wait_until 类似，但会正确标记进程在等待 IO，用于 iowait 统计
    #[track_caller]
    pub fn wait_until_io<F, R>(&self, cond: F) -> R
    where
        F: FnMut() -> Option<R>,
    {
        self.wait_until_impl(
            cond,
            WaitSignalMode::Uninterruptible,
            None,
            None,
            None::<fn()>,
            true,
        )
        .unwrap()
    }

    /// Waits until condition returns `Some(R)` (interruptible by signals).
    ///
    /// Returns `Err(ERESTARTSYS)` if interrupted by a signal.
    #[track_caller]
    pub fn wait_until_interruptible<F, R>(&self, cond: F) -> Result<R, SystemError>
    where
        F: FnMut() -> Option<R>,
    {
        self.wait_until_impl(
            cond,
            WaitSignalMode::Interruptible,
            None,
            None,
            None::<fn()>,
            false,
        )
    }

    /// 等待 IO 操作完成（可被信号中断）
    ///
    /// 与 wait_until_interruptible 类似，但会正确标记进程在等待 IO
    #[track_caller]
    pub fn wait_until_io_interruptible<F, R>(&self, cond: F) -> Result<R, SystemError>
    where
        F: FnMut() -> Option<R>,
    {
        self.wait_until_impl(
            cond,
            WaitSignalMode::Interruptible,
            None,
            None,
            None::<fn()>,
            true,
        )
    }

    #[track_caller]
    pub fn wait_until_killable<F, R>(&self, cond: F) -> Result<R, SystemError>
    where
        F: FnMut() -> Option<R>,
    {
        self.wait_until_impl(
            cond,
            WaitSignalMode::Killable,
            None,
            None,
            None::<fn()>,
            false,
        )
    }

    /// Waits until condition returns `Some(R)` with timeout (interruptible).
    ///
    /// Returns:
    /// - `Ok(R)` if condition satisfied
    /// - `Err(ERESTARTSYS)` if interrupted by signal
    /// - `Err(EAGAIN_OR_EWOULDBLOCK)` if timeout
    #[track_caller]
    pub fn wait_until_timeout<F, R>(&self, cond: F, timeout: Duration) -> Result<R, SystemError>
    where
        F: FnMut() -> Option<R>,
    {
        self.wait_until_impl(
            cond,
            WaitSignalMode::Interruptible,
            Some(timeout),
            None,
            None::<fn()>,
            false,
        )
    }

    /// Waits with a timeout expressed in scheduler ticks.
    ///
    /// This preserves timeout ranges that cannot be represented by `Duration`'s
    /// microsecond storage and is useful for Linux socket timeout semantics.
    #[track_caller]
    pub fn wait_until_timeout_ticks<F, R>(
        &self,
        cond: F,
        timeout_ticks: u64,
    ) -> Result<R, SystemError>
    where
        F: FnMut() -> Option<R>,
    {
        self.wait_until_impl(
            cond,
            WaitSignalMode::Interruptible,
            None,
            Some(timeout_ticks),
            None::<fn()>,
            false,
        )
    }

    /// IO-accounted interruptible wait with a full-width scheduler-tick budget.
    pub fn wait_event_io_interruptible_timeout_ticks<F>(
        &self,
        mut condition: F,
        timeout_ticks: u64,
    ) -> Result<(), SystemError>
    where
        F: FnMut() -> bool,
    {
        self.wait_until_impl(
            || condition().then_some(()),
            WaitSignalMode::Interruptible,
            None,
            Some(timeout_ticks),
            None::<fn()>,
            true,
        )
    }

    /// Core implementation for all wait_until variants.
    ///
    /// Key design:
    /// - Create only ONE waiter/waker pair
    /// - Enqueue the waker BEFORE each condition check
    /// - This ensures no wakeup is lost between check and sleep
    fn wait_until_impl<F, R, B>(
        &self,
        cond: F,
        mode: WaitSignalMode,
        timeout: Option<Duration>,
        timeout_ticks: Option<u64>,
        before_sleep: Option<B>,
        is_io: bool,
    ) -> Result<R, SystemError>
    where
        F: FnMut() -> Option<R>,
        B: FnMut(),
    {
        self.wait_until_impl_tagged(
            cond,
            mode,
            timeout,
            timeout_ticks,
            before_sleep,
            (is_io, DEFAULT_WAIT_TAG),
        )
    }

    fn wait_until_impl_tagged<F, R, B>(
        &self,
        mut cond: F,
        mode: WaitSignalMode,
        timeout: Option<Duration>,
        timeout_ticks: Option<u64>,
        mut before_sleep: Option<B>,
        wait_class: (bool, usize),
    ) -> Result<R, SystemError>
    where
        F: FnMut() -> Option<R>,
        B: FnMut(),
    {
        let (is_io, tag) = wait_class;
        // Fast path: check condition first
        if let Some(res) = cond() {
            return Ok(res);
        }

        // Compute one fixed deadline for the whole wait. Reusing it across wakeups
        // prevents timer re-registration or preemption from extending the budget.
        let deadline_ticks = timeout_ticks.map(|ticks| clock().saturating_add(ticks));
        let deadline = if timeout_ticks.is_none() {
            timeout.map(WaitTimeout::deadline_after)
        } else {
            None
        };
        // Prepared only after the original before_sleep hook has released any
        // caller-owned lock. Kept across notifications for this operation.
        let mut highres_timer: Option<WaitTimeout> = None;

        // Create only ONE waiter/waker pair (key difference from old implementation)
        let (waiter, waker) = Waiter::new_pair_tagged(tag);

        fn cancel_or_timeout<F, R>(
            cond: &mut F,
            waker: &Arc<Waker>,
            err: SystemError,
        ) -> Result<R, SystemError>
        where
            F: FnMut() -> Option<R>,
        {
            // Close to prevent a concurrent wake from being lost.
            waker.close();
            if let Some(res) = cond() {
                return Ok(res);
            }
            Err(err)
        }

        loop {
            // Check timeout
            if deadline_ticks.is_some_and(|deadline| clock() >= deadline)
                || deadline.is_some_and(WaitDeadline::reached)
                || highres_timer.as_ref().is_some_and(WaitTimeout::fired)
            {
                self.remove_waker(&waker);
                return cancel_or_timeout(&mut cond, &waker, SystemError::EAGAIN_OR_EWOULDBLOCK);
            }

            // Enqueue waker BEFORE checking condition (critical for correctness!)
            // This ensures that if condition becomes true after our check,
            // the subsequent wake_one() will find our waker in the queue.
            if self.register_waker(waker.clone()).is_err() {
                // Preserve the existing dead-queue behavior, but retire this
                // operation's timer before entering that path.
                drop(highres_timer.take());
                // Queue is dead, spin until condition is met
                loop {
                    if let Some(res) = cond() {
                        return Ok(res);
                    }
                    core::hint::spin_loop();
                }
            }

            // Check condition AFTER enqueuing
            if let Some(res) = cond() {
                // Condition satisfied, remove waker and return
                self.remove_waker(&waker);
                return Ok(res);
            }

            let has_pending = match mode {
                WaitSignalMode::Uninterruptible => false,
                WaitSignalMode::Interruptible => {
                    Signal::signal_pending_state(true, false, &ProcessManager::current_pcb())
                }
                WaitSignalMode::Killable => {
                    Signal::signal_pending_state(false, true, &ProcessManager::current_pcb())
                }
            };
            if has_pending {
                self.remove_waker(&waker);
                return cancel_or_timeout(&mut cond, &waker, SystemError::ERESTARTSYS);
            }

            // Execute before_sleep hook (e.g., release a lock)
            if let Some(ref mut hook) = before_sleep {
                hook();
            }

            // A Duration timeout uses one timer for the entire operation.
            // Allocation stays after before_sleep, as in the original path.
            if highres_timer.is_none() {
                if let Some(deadline) = deadline {
                    match WaitTimeout::start(deadline, &waker) {
                        Ok(timer) => highres_timer = Some(timer),
                        Err(error) => {
                            self.remove_waker(&waker);
                            return cancel_or_timeout(&mut cond, &waker, error);
                        }
                    }
                }
            }
            if highres_timer.as_ref().is_some_and(WaitTimeout::fired)
                || deadline.is_some_and(WaitDeadline::reached)
            {
                self.remove_waker(&waker);
                return cancel_or_timeout(&mut cond, &waker, SystemError::EAGAIN_OR_EWOULDBLOCK);
            }

            // Explicit scheduler-tick APIs retain their original coarse path.
            let timer = if let Some(deadline) = deadline_ticks {
                if clock() >= deadline {
                    self.remove_waker(&waker);
                    return cancel_or_timeout(
                        &mut cond,
                        &waker,
                        SystemError::EAGAIN_OR_EWOULDBLOCK,
                    );
                }
                let t: Arc<Timer> = Timer::new(TimeoutWaker::new(waker.clone()), deadline);
                t.activate();
                Some(t)
            } else {
                None
            };

            // Wait to be woken
            let wait_result = match (mode, is_io) {
                (WaitSignalMode::Uninterruptible, false) => waiter.wait(false),
                (WaitSignalMode::Uninterruptible, true) => waiter.wait_io(false),
                (WaitSignalMode::Interruptible, false) => waiter.wait(true),
                (WaitSignalMode::Interruptible, true) => waiter.wait_io(true),
                (WaitSignalMode::Killable, _) => waiter.wait_killable(),
            };

            // Timer cleanup
            let was_timeout = timer.as_ref().map(|t| t.timeout()).unwrap_or(false);
            if !was_timeout {
                if let Some(t) = timer {
                    t.cancel();
                }
            }

            // Handle wait error (signal interruption)
            if let Err(e) = wait_result {
                self.remove_waker(&waker);
                return cancel_or_timeout(&mut cond, &waker, e);
            }

            // Note: We do NOT check condition here without re-enqueuing!
            // The loop will re-enqueue the waker and check condition again.
            // This is critical: if we checked condition here and it returned None,
            // and then someone called wake_one(), the wakeup would be lost because
            // our waker was already popped by the previous wake.
        }
    }

    // ==================== Compatibility API: wait_event family ====================
    // These are implemented on top of wait_until for backward compatibility.

    /// 可中断等待条件成立；`before_sleep` 在入队后、睡眠前执行（用于解锁等操作）
    pub fn wait_event_interruptible<F, B>(
        &self,
        mut cond: F,
        before_sleep: Option<B>,
    ) -> Result<(), SystemError>
    where
        F: FnMut() -> bool,
        B: FnMut(),
    {
        self.wait_until_impl(
            || if cond() { Some(()) } else { None },
            WaitSignalMode::Interruptible,
            None,
            None,
            before_sleep,
            false,
        )
    }

    /// Wait interruptibly while publishing a caller-defined class tag on the
    /// waiter. The tag lets a wakeup source select one eligible class without
    /// disturbing unrelated waiters on the same queue.
    pub fn wait_event_interruptible_tagged<F>(
        &self,
        tag: usize,
        mut cond: F,
    ) -> Result<(), SystemError>
    where
        F: FnMut() -> bool,
    {
        if tag == DEFAULT_WAIT_TAG {
            return Err(SystemError::EINVAL);
        }
        self.wait_until_impl_tagged(
            || if cond() { Some(()) } else { None },
            WaitSignalMode::Interruptible,
            None,
            None,
            None::<fn()>,
            (false, tag),
        )
    }

    /// 可中断等待 IO 操作完成；正确标记为 IO 等待以用于 iowait 统计
    ///
    /// 用于块设备 IO、网络 IO 等场景。会设置 IN_IOWAIT 标志，使得 CPU 空闲时间
    /// 能够正确区分 iowait 和 pure idle。
    pub fn wait_event_io_interruptible<F, B>(
        &self,
        mut cond: F,
        before_sleep: Option<B>,
    ) -> Result<(), SystemError>
    where
        F: FnMut() -> bool,
        B: FnMut(),
    {
        self.wait_until_impl(
            || if cond() { Some(()) } else { None },
            WaitSignalMode::Interruptible,
            None,
            None,
            before_sleep,
            true,
        )
    }

    pub fn wait_event_killable<F, B>(
        &self,
        mut cond: F,
        before_sleep: Option<B>,
    ) -> Result<(), SystemError>
    where
        F: FnMut() -> bool,
        B: FnMut(),
    {
        self.wait_until_impl(
            || if cond() { Some(()) } else { None },
            WaitSignalMode::Killable,
            None,
            None,
            before_sleep,
            false,
        )
    }

    /// 不可中断等待条件成立
    pub fn wait_event_uninterruptible<F, B>(
        &self,
        mut cond: F,
        before_sleep: Option<B>,
    ) -> Result<(), SystemError>
    where
        F: FnMut() -> bool,
        B: FnMut(),
    {
        self.wait_until_impl(
            || if cond() { Some(()) } else { None },
            WaitSignalMode::Uninterruptible,
            None,
            None,
            before_sleep,
            false,
        )
    }

    /// 可中断等待条件成立，支持可选超时。
    ///
    /// - `timeout == None`：无限等待，直到条件成立或收到信号（返回 `ERESTARTSYS`）
    /// - `timeout == Some(d)`：超时返回 `EAGAIN_OR_EWOULDBLOCK`
    pub fn wait_event_interruptible_timeout<F>(
        &self,
        mut cond: F,
        timeout: Option<Duration>,
    ) -> Result<(), SystemError>
    where
        F: FnMut() -> bool,
    {
        self.wait_until_impl(
            || if cond() { Some(()) } else { None },
            WaitSignalMode::Interruptible,
            timeout,
            None,
            None::<fn()>,
            false,
        )
    }

    /// 可中断等待 IO 操作完成，支持可选超时
    ///
    /// 用于块设备、网络 socket 等 IO 操作。正确标记为 IO 等待以用于 iowait 统计。
    pub fn wait_event_io_interruptible_timeout<F>(
        &self,
        mut cond: F,
        timeout: Option<Duration>,
    ) -> Result<(), SystemError>
    where
        F: FnMut() -> bool,
    {
        self.wait_until_impl(
            || if cond() { Some(()) } else { None },
            WaitSignalMode::Interruptible,
            timeout,
            None,
            None::<fn()>,
            true,
        )
    }

    /// 不可中断等待条件成立，支持可选超时。
    ///
    /// - `timeout == None`：无限等待，直到条件成立。
    /// - `timeout == Some(d)`：超时返回 `EAGAIN_OR_EWOULDBLOCK`。
    pub fn wait_event_uninterruptible_timeout<F>(
        &self,
        mut cond: F,
        timeout: Option<Duration>,
    ) -> Result<(), SystemError>
    where
        F: FnMut() -> bool,
    {
        self.wait_until_impl(
            || if cond() { Some(()) } else { None },
            WaitSignalMode::Uninterruptible,
            timeout,
            None,
            None::<fn()>,
            false,
        )
    }

    /// `wait_event_interruptible_timeout` 的扩展版本：提供 `before_sleep` 钩子。
    ///
    /// 典型用途：入队后、睡眠前释放锁（避免持锁睡眠）。
    pub fn wait_event_interruptible_timeout_with<F, B>(
        &self,
        mut cond: F,
        timeout: Option<Duration>,
        before_sleep: Option<B>,
    ) -> Result<(), SystemError>
    where
        F: FnMut() -> bool,
        B: FnMut(),
    {
        self.wait_until_impl(
            || if cond() { Some(()) } else { None },
            WaitSignalMode::Interruptible,
            timeout,
            None,
            before_sleep,
            false,
        )
    }

    // ==================== Wakeup API ====================

    /// 唤醒一个等待者
    pub fn wakeup(&self, _state: Option<ProcessState>) -> bool {
        self.wake_one()
    }

    pub fn wake_one(&self) -> bool {
        self.wake_one_with_hint(false)
    }

    /// A successful RMW publishes preceding condition changes to the
    /// next registration. Every modification, including a drain, must
    /// remain an RMW to preserve this release sequence. If registration
    /// won the race, take the lock as usual. Also take it for cached
    /// queues so wake_all still retires their storage.
    #[inline]
    fn publish_if_unused(&self) -> bool {
        self.queue_state
            .compare_exchange(0, 0, Ordering::AcqRel, Ordering::Relaxed)
            .is_ok()
    }

    /// A synchronous waker expects to block as soon as publication completes.
    pub(crate) fn wake_one_with_hint(&self, sync: bool) -> bool {
        if self.publish_if_unused() {
            return false;
        }
        loop {
            let next = {
                let mut guard = self.inner.lock_irqsave();
                let tagged_waker = guard
                    .waiters
                    .iter_mut()
                    .find_map(|(tag, waiters)| waiters.pop_front().map(|waker| (*tag, waker)));
                let waker = tagged_waker.as_ref().map(|(_, waker)| waker);
                if waker.is_some() {
                    self.queue_state.fetch_sub(1, Ordering::AcqRel);
                }
                let evicted = tagged_waker
                    .as_ref()
                    .filter(|(tag, _)| guard.waiters.get(tag).is_some_and(VecDeque::is_empty))
                    .and_then(|(tag, _)| guard.cache_or_evict_empty_tag(*tag));
                drop(guard);
                drop(evicted);
                tagged_waker.map(|(_, waker)| waker)
            };

            let Some(waker) = next else { return false };
            if waker.wake_with_hint(sync) {
                return true;
            }
        }
    }

    /// Wake the first live waiter in an exact caller-defined class.
    pub fn wake_one_tagged(&self, tag: usize) -> bool {
        if tag == DEFAULT_WAIT_TAG {
            return false;
        }
        loop {
            let next = {
                let mut guard = self.inner.lock_irqsave();
                let waker = guard.waiters.get_mut(&tag).and_then(VecDeque::pop_front);
                let Some(waker) = waker else { return false };
                self.queue_state.fetch_sub(1, Ordering::AcqRel);
                let evicted = guard
                    .waiters
                    .get(&tag)
                    .is_some_and(VecDeque::is_empty)
                    .then(|| guard.cache_or_evict_empty_tag(tag))
                    .flatten();
                drop(guard);
                drop(evicted);
                waker
            };

            if next.wake() {
                return true;
            }
        }
    }

    /// 唤醒队列中全部等待者
    pub fn wakeup_all(&self, _state: Option<ProcessState>) {
        self.wake_all();
    }

    pub fn wake_all(&self) -> usize {
        self.wake_all_with_hint(false)
    }

    pub(crate) fn wake_all_with_hint(&self, sync: bool) -> usize {
        if self.publish_if_unused() {
            return 0;
        }
        let drained;
        {
            let mut guard = self.inner.lock_irqsave();
            drained = mem::take(&mut guard.waiters);
            guard.empty_tag_count = 0;
            self.queue_state.swap(0, Ordering::AcqRel);
        }

        let mut woken = 0;
        let single = sync && drained.len() == 1;
        for (_, wakers) in drained {
            let single = single && wakers.len() == 1;
            for waker in wakers {
                let hint = single
                    && waker.data().target.upgrade().is_some_and(|pcb| {
                        !pcb.flags().contains(crate::process::ProcessFlags::KTHREAD)
                    });
                if waker.wake_with_hint(hint) {
                    woken += 1;
                }
            }
        }
        woken
    }

    /// 标记等待队列失效，清空并唤醒剩余等待者
    pub fn mark_dead(&self) {
        let drained;
        {
            let mut guard = self.inner.lock_irqsave();
            guard.dead = true;
            drained = mem::take(&mut guard.waiters);
            guard.empty_tag_count = 0;
            self.queue_state.swap(0, Ordering::AcqRel);
        }
        for (_, wakers) in drained {
            for waker in wakers {
                waker.wake();
                waker.close();
            }
        }
    }

    pub fn len(&self) -> usize {
        self.queue_state
            .fetch_add(0, Ordering::Acquire)
            .saturating_sub(1)
    }

    // ==================== Sleep with lock release ====================

    pub fn sleep_unlock_spinlock<T>(&self, to_unlock: SpinLockGuard<T>) -> Result<(), SystemError> {
        before_sleep_check(1);
        let mut to_unlock = Some(to_unlock);
        self.wait_event_interruptible(
            || false,
            Some(move || {
                if let Some(lock) = to_unlock.take() {
                    drop(lock);
                }
            }),
        )
    }

    pub fn sleep_unlock_mutex<T>(&self, to_unlock: MutexGuard<T>) -> Result<(), SystemError> {
        before_sleep_check(1);
        let mut to_unlock = Some(to_unlock);
        self.wait_event_interruptible(
            || false,
            Some(move || {
                if let Some(lock) = to_unlock.take() {
                    drop(lock);
                }
            }),
        )
    }

    pub fn sleep_uninterruptible_unlock_spinlock<T>(&self, to_unlock: SpinLockGuard<T>) {
        before_sleep_check(1);
        let mut to_unlock = Some(to_unlock);
        let _ = self.wait_event_uninterruptible(
            || false,
            Some(move || {
                if let Some(lock) = to_unlock.take() {
                    drop(lock);
                }
            }),
        );
    }

    pub fn sleep_uninterruptible_unlock_mutex<T>(&self, to_unlock: MutexGuard<T>) {
        before_sleep_check(1);
        let mut to_unlock = Some(to_unlock);
        let _ = self.wait_event_uninterruptible(
            || false,
            Some(move || {
                if let Some(lock) = to_unlock.take() {
                    drop(lock);
                }
            }),
        );
    }
}

impl InnerWaitQueue {
    pub const INIT: InnerWaitQueue = InnerWaitQueue {
        dead: false,
        waiters: BTreeMap::new(),
        empty_tag_count: 0,
    };

    fn cache_or_evict_empty_tag(&mut self, tag: usize) -> Option<VecDeque<Arc<Waker>>> {
        if tag == DEFAULT_WAIT_TAG {
            return None;
        }
        if self.empty_tag_count < EMPTY_TAG_CACHE_LIMIT {
            self.empty_tag_count += 1;
            None
        } else {
            self.waiters.remove(&tag)
        }
    }
}

impl Waiter {
    /// Prepare a waiter for allocation-constrained recovery paths. Queue
    /// registration, if needed, is a separate operation owned by the caller.
    pub(crate) fn try_new_pair() -> Result<(Self, Arc<Waker>), SystemError> {
        let waker = Waker::try_new_current()?;
        Ok((
            Self {
                waker: waker.clone(),
                _nosend: PhantomData,
            },
            waker,
        ))
    }

    /// CPU-clock wait metadata: prepare before queue/rq/resource guards.
    pub(crate) fn try_new_pair_for(
        creator: &Arc<crate::cgroup::memory::object::ObjectAccount>,
    ) -> Result<(Self, Arc<Waker>), crate::mm::allocation::MemoryAllocationError> {
        use crate::cgroup::memory::{accounting::KernelByteKind, owned::OwnedBox};
        let task = ProcessManager::current_pcb();
        let body = OwnedBox::prepare(creator, KernelByteKind::SlabUnreclaimable)?
            .try_init(WakerData {
                state: AtomicU8::new(Waker::STATE_IDLE),
                tag: DEFAULT_WAIT_TAG,
                target: Arc::downgrade(&task),
            })
            .map_err(|_| SystemError::ENOMEM)?;
        let waker = Arc::try_new(Waker {
            body: WakerStorage::Accounted(body),
        })
        .map_err(|_| SystemError::ENOMEM)?;
        Ok((
            Self {
                waker: waker.clone(),
                _nosend: PhantomData,
            },
            waker,
        ))
    }

    pub fn new_pair() -> (Self, Arc<Waker>) {
        Self::new_pair_tagged(DEFAULT_WAIT_TAG)
    }

    fn new_pair_tagged(tag: usize) -> (Self, Arc<Waker>) {
        let waker = Arc::new(Waker {
            body: WakerStorage::Bootstrap(WakerData {
                state: AtomicU8::new(Waker::STATE_IDLE),
                tag,
                target: Arc::downgrade(&ProcessManager::current_pcb()),
            }),
        });
        let waiter = Waiter {
            waker: waker.clone(),
            _nosend: PhantomData,
        };
        (waiter, waker)
    }

    pub fn wait(&self, interruptible: bool) -> Result<(), SystemError> {
        block_current(self, WaitMode::Normal(interruptible))
    }
    /// Wait without contributing to system load average.
    pub fn wait_idle(&self) -> Result<(), SystemError> {
        block_current(self, WaitMode::Idle)
    }
    pub fn wait_io(&self, interruptible: bool) -> Result<(), SystemError> {
        block_current(self, WaitMode::Io(interruptible))
    }

    pub fn wait_killable(&self) -> Result<(), SystemError> {
        block_current_killable(self)
    }

    pub fn waker(&self) -> Arc<Waker> {
        self.waker.clone()
    }
}

impl Drop for Waiter {
    fn drop(&mut self) {
        self.waker.close();
    }
}

impl Waker {
    fn data(&self) -> &WakerData {
        match &self.body {
            WakerStorage::Bootstrap(data) => data,
            WakerStorage::Accounted(data) => data,
        }
    }
    pub(crate) fn try_new_current() -> Result<Arc<Self>, SystemError> {
        Self::try_new_for(&ProcessManager::current_pcb())
    }

    /// Bind prepared storage to an unpublished task without retaining it.
    pub(crate) fn try_new_for(task: &Arc<ProcessControlBlock>) -> Result<Arc<Self>, SystemError> {
        Arc::try_new(Self {
            body: WakerStorage::Bootstrap(WakerData {
                state: AtomicU8::new(Self::STATE_IDLE),
                tag: DEFAULT_WAIT_TAG,
                target: Arc::downgrade(task),
            }),
        })
        .map_err(|_| SystemError::ENOMEM)
    }

    /// Reusable task-bound waiting without moving the !Send Waiter into a PCB.
    /// A different logical task cannot borrow this waker to block itself.
    pub(crate) fn wait_current_killable(&self) -> Result<(), SystemError> {
        let current = ProcessManager::current_pcb();
        if self.data().target.as_ptr() != Arc::as_ptr(&current) {
            return Err(SystemError::EINVAL);
        }
        drop(current);
        block_current_waker_killable(self)
    }

    /// Sleep on a permanent task-bound notification without adding to loadavg.
    pub(crate) fn wait_current_idle(&self) -> Result<(), SystemError> {
        if self.data().target.as_ptr() != Arc::as_ptr(&ProcessManager::current_pcb()) {
            return Err(SystemError::EINVAL);
        }
        block_current_waker(self, WaitMode::Idle)
    }

    const STATE_IDLE: u8 = 0;
    const STATE_SLEEPING: u8 = 1;
    const STATE_NOTIFIED: u8 = 2;
    const STATE_CLOSED: u8 = 3;

    pub fn wake(&self) -> bool {
        self.wake_with_hint(false)
    }

    fn wake_with_hint(&self, sync: bool) -> bool {
        loop {
            let state = self.data().state.load(Ordering::Acquire);
            match state {
                Self::STATE_CLOSED | Self::STATE_NOTIFIED => return false,
                Self::STATE_IDLE => {
                    if self
                        .data()
                        .state
                        .compare_exchange(
                            Self::STATE_IDLE,
                            Self::STATE_NOTIFIED,
                            Ordering::AcqRel,
                            Ordering::Acquire,
                        )
                        .is_ok()
                    {
                        if let Some(pcb) = self.data().target.upgrade() {
                            let _ = ProcessManager::wakeup_with_hint(&pcb, sync);
                        }
                        return true;
                    }
                }
                Self::STATE_SLEEPING => {
                    if self
                        .data()
                        .state
                        .compare_exchange(
                            Self::STATE_SLEEPING,
                            Self::STATE_NOTIFIED,
                            Ordering::AcqRel,
                            Ordering::Acquire,
                        )
                        .is_ok()
                    {
                        if let Some(pcb) = self.data().target.upgrade() {
                            let _ = ProcessManager::wakeup_with_hint(&pcb, sync);
                        }
                        return true;
                    }
                }
                _ => core::hint::spin_loop(),
            }
        }
    }

    #[inline]
    pub fn close(&self) {
        self.data()
            .state
            .store(Self::STATE_CLOSED, Ordering::Release);
    }

    #[inline]
    pub fn is_closed(&self) -> bool {
        self.data().state.load(Ordering::Acquire) == Self::STATE_CLOSED
    }

    fn consume_notification(&self) -> bool {
        loop {
            let state = self.data().state.load(Ordering::Acquire);
            match state {
                Self::STATE_NOTIFIED => {
                    if self
                        .data()
                        .state
                        .compare_exchange(
                            Self::STATE_NOTIFIED,
                            Self::STATE_IDLE,
                            Ordering::AcqRel,
                            Ordering::Acquire,
                        )
                        .is_ok()
                    {
                        return true;
                    }
                }
                Self::STATE_CLOSED => return true,
                _ => return false,
            }
        }
    }

    fn prepare_sleep(&self) -> WakerSleepState {
        loop {
            let state = self.data().state.load(Ordering::Acquire);
            match state {
                Self::STATE_IDLE => {
                    if self
                        .data()
                        .state
                        .compare_exchange(
                            Self::STATE_IDLE,
                            Self::STATE_SLEEPING,
                            Ordering::AcqRel,
                            Ordering::Acquire,
                        )
                        .is_ok()
                    {
                        return WakerSleepState::Sleeping;
                    }
                }
                Self::STATE_SLEEPING => return WakerSleepState::Sleeping,
                Self::STATE_NOTIFIED => return WakerSleepState::Notified,
                Self::STATE_CLOSED => return WakerSleepState::Closed,
                _ => core::hint::spin_loop(),
            }
        }
    }
}

#[derive(Copy, Clone, Debug, Eq, PartialEq)]
enum WakerSleepState {
    Sleeping,
    Notified,
    Closed,
}

fn before_sleep_check(max_preempt: usize) {
    let pcb = ProcessManager::current_pcb();
    if unlikely(pcb.preempt_count() > max_preempt) {
        warn!(
            "Process {:?}: Try to sleep when preempt count is {}",
            pcb.raw_pid().data(),
            pcb.preempt_count()
        );
    }
}

#[derive(Clone, Copy)]
enum WaitMode {
    Normal(bool),
    Io(bool),
    Idle,
}

/// 统一封装"标记阻塞 + 调度 + 信号检查"，避免各调用点重复逻辑
fn block_current(waiter: &Waiter, mode: WaitMode) -> Result<(), SystemError> {
    block_current_waker(&waiter.waker, mode)
}

fn block_current_waker(waker: &Waker, mode: WaitMode) -> Result<(), SystemError> {
    let interruptible = match mode {
        WaitMode::Normal(interruptible) | WaitMode::Io(interruptible) => interruptible,
        WaitMode::Idle => false,
    };
    loop {
        // 快路径：被提前唤醒
        if waker.consume_notification() {
            return Ok(());
        }

        let irq_guard = unsafe { CurrentIrqArch::save_and_disable_irq() };

        // Build a waiter/waker handshake to avoid lost wakeups.
        match waker.prepare_sleep() {
            WakerSleepState::Notified | WakerSleepState::Closed => {
                drop(irq_guard);
                return Ok(());
            }
            WakerSleepState::Sleeping => {}
        }

        match mode {
            WaitMode::Idle => ProcessManager::mark_sleep_idle()?,
            WaitMode::Normal(_) | WaitMode::Io(_) => ProcessManager::mark_sleep(interruptible)?,
        }

        // Handle a wake racing between prepare_sleep and mark_sleep.
        if waker.consume_notification() {
            ProcessManager::undo_mark_sleep();
            drop(irq_guard);
            return Ok(());
        }
        // A signal sender may have seen Runnable just before mark_sleep and
        // only kicked the task. Recheck after publishing Blocked, as in the
        // killable handshake, so an infinite wait needs no polling timer.
        if interruptible
            && Signal::signal_pending_state(true, false, &ProcessManager::current_pcb())
        {
            ProcessManager::undo_mark_sleep();
            drop(irq_guard);
            return Err(SystemError::ERESTARTSYS);
        }
        // 根据是否是 IO 等待选择不同的调度函数
        if matches!(mode, WaitMode::Io(_)) {
            io_schedule(irq_guard);
        } else {
            schedule_prepared(irq_guard);
        }

        if interruptible
            && Signal::signal_pending_state(true, false, &ProcessManager::current_pcb())
        {
            return Err(SystemError::ERESTARTSYS);
        }
    }
}

fn block_current_killable(waiter: &Waiter) -> Result<(), SystemError> {
    block_current_waker_killable(&waiter.waker)
}

fn block_current_waker_killable(waker: &Waker) -> Result<(), SystemError> {
    loop {
        if Signal::oom_fatal_signal_pending(&ProcessManager::current_pcb()) {
            return Err(SystemError::ERESTARTSYS);
        }
        if waker.consume_notification() {
            return Ok(());
        }

        let irq_guard = unsafe { CurrentIrqArch::save_and_disable_irq() };

        match waker.prepare_sleep() {
            WakerSleepState::Notified | WakerSleepState::Closed => {
                drop(irq_guard);
                return Ok(());
            }
            WakerSleepState::Sleeping => {}
        }

        ProcessManager::mark_sleep_killable()?;

        // A sender can queue SIGKILL and observe Runnable just before the
        // blocked-state publication. Rechecking after mark_sleep pairs with
        // its wakeup and prevents sleeping past an already committed kill.
        if Signal::oom_fatal_signal_pending(&ProcessManager::current_pcb()) {
            ProcessManager::undo_mark_sleep();
            drop(irq_guard);
            return Err(SystemError::ERESTARTSYS);
        }

        if waker.consume_notification() {
            ProcessManager::undo_mark_sleep();
            drop(irq_guard);
            return Ok(());
        }
        schedule_prepared(irq_guard);

        if Signal::oom_fatal_signal_pending(&ProcessManager::current_pcb()) {
            return Err(SystemError::ERESTARTSYS);
        }
    }
}

/// 事件等待队列：按事件掩码唤醒
#[derive(Debug)]
pub struct EventWaitQueue {
    wait_list: SpinLock<Vec<(u64, Arc<Waker>)>>,
}

impl Default for EventWaitQueue {
    fn default() -> Self {
        Self::new()
    }
}

#[allow(dead_code)]
impl EventWaitQueue {
    pub fn new() -> Self {
        Self {
            wait_list: SpinLock::new(Default::default()),
        }
    }

    fn register_waker(&self, events: u64, waker: Arc<Waker>) {
        let mut entry = Some((events, waker));
        let mut spare: Vec<(u64, Arc<Waker>)> = Vec::new();

        loop {
            let needed_capacity;
            {
                let mut guard = self.wait_list.lock_irqsave();
                if guard.len() < guard.capacity() {
                    guard.push(entry.take().unwrap());
                    return;
                }

                needed_capacity = (guard.len() + 1).next_power_of_two().max(4);
                if spare.capacity() >= needed_capacity {
                    spare.extend(guard.drain(..));
                    spare = mem::replace(&mut *guard, spare);
                    continue;
                }
            }

            spare = Vec::with_capacity(needed_capacity);
        }
    }

    fn remove_waker(&self, target: &Arc<Waker>) {
        let mut guard = self.wait_list.lock_irqsave();
        guard.retain(|(_, waker)| !Arc::ptr_eq(waker, target));
    }

    pub fn wait_event_interruptible<F>(&self, events: u64, mut cond: F) -> Result<(), SystemError>
    where
        F: FnMut() -> bool,
    {
        before_sleep_check(0);
        if cond() {
            return Ok(());
        }

        let (waiter, waker) = Waiter::new_pair();
        loop {
            self.register_waker(events, waker.clone());

            if cond() {
                self.remove_waker(&waker);
                return Ok(());
            }

            if Signal::signal_pending_state(true, false, &ProcessManager::current_pcb()) {
                self.remove_waker(&waker);
                waker.close();
                if cond() {
                    return Ok(());
                }
                return Err(SystemError::ERESTARTSYS);
            }

            if let Err(err) = waiter.wait(true) {
                self.remove_waker(&waker);
                waker.close();
                if cond() {
                    return Ok(());
                }
                return Err(err);
            }
        }
    }

    pub fn wait_event_interruptible_timeout<F>(
        &self,
        events: u64,
        mut cond: F,
        timeout: Duration,
    ) -> Result<(), SystemError>
    where
        F: FnMut() -> bool,
    {
        before_sleep_check(0);
        if cond() {
            return Ok(());
        }

        let deadline = WaitTimeout::deadline_after(timeout);
        let (waiter, waker) = Waiter::new_pair();
        let mut timer: Option<WaitTimeout> = None;
        loop {
            if WaitDeadline::reached(deadline) || timer.as_ref().is_some_and(WaitTimeout::fired) {
                self.remove_waker(&waker);
                waker.close();
                if cond() {
                    return Ok(());
                }
                return Err(SystemError::EAGAIN_OR_EWOULDBLOCK);
            }

            self.register_waker(events, waker.clone());

            if cond() {
                self.remove_waker(&waker);
                return Ok(());
            }

            if Signal::signal_pending_state(true, false, &ProcessManager::current_pcb()) {
                self.remove_waker(&waker);
                waker.close();
                if cond() {
                    return Ok(());
                }
                return Err(SystemError::ERESTARTSYS);
            }

            if timer.is_none() {
                match WaitTimeout::start(deadline, &waker) {
                    Ok(started) => timer = Some(started),
                    Err(error) => {
                        self.remove_waker(&waker);
                        waker.close();
                        return if cond() { Ok(()) } else { Err(error) };
                    }
                }
            }
            // A timer notification can be consumed by an earlier iteration;
            // its sticky state must prevent sleeping again after expiry.
            if timer.as_ref().is_some_and(WaitTimeout::fired) || WaitDeadline::reached(deadline) {
                self.remove_waker(&waker);
                waker.close();
                return if cond() {
                    Ok(())
                } else {
                    Err(SystemError::EAGAIN_OR_EWOULDBLOCK)
                };
            }

            let wait_result = waiter.wait(true);
            let was_timeout = timer.as_ref().is_some_and(WaitTimeout::fired);

            if was_timeout {
                self.remove_waker(&waker);
                waker.close();
                if cond() {
                    return Ok(());
                }
                return Err(SystemError::EAGAIN_OR_EWOULDBLOCK);
            }

            if let Err(err) = wait_result {
                self.remove_waker(&waker);
                waker.close();
                if cond() {
                    return Ok(());
                }
                return Err(err);
            }
        }
    }

    pub fn sleep(&self, events: u64) {
        before_sleep_check(0);
        let (waiter, waker) = Waiter::new_pair();
        self.register_waker(events, waker);
        let _ = waiter.wait(true);
    }

    pub fn sleep_unlock_spinlock<T>(&self, events: u64, to_unlock: SpinLockGuard<T>) {
        before_sleep_check(1);
        let (waiter, waker) = Waiter::new_pair();
        self.register_waker(events, waker);
        drop(to_unlock);
        let _ = waiter.wait(true);
    }

    pub fn wakeup_any(&self, events: u64) -> usize {
        let mut ret = 0;
        let mut guard = self.wait_list.lock_irqsave();
        guard.retain(|(es, waker)| {
            if *es & events > 0 {
                if waker.wake() {
                    ret += 1;
                }
                false
            } else {
                true
            }
        });
        ret
    }

    pub fn wakeup(&self, events: u64) -> usize {
        let mut ret = 0;
        let mut guard = self.wait_list.lock_irqsave();
        guard.retain(|(es, waker)| {
            if *es == events {
                if waker.wake() {
                    ret += 1;
                }
                false
            } else {
                true
            }
        });
        ret
    }

    pub fn wakeup_all(&self) {
        self.wakeup_any(u64::MAX);
    }
}

/// Absolute CLOCK_MONOTONIC time in nanoseconds, capped at KTIME_MAX.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) struct WaitDeadline(u64);

impl WaitDeadline {
    pub(crate) const POLL: Self = Self(0);

    pub(crate) fn from_absolute(time: PosixTimeSpec) -> Self {
        Self(time.to_ktime_ns())
    }

    pub(crate) fn after_ns(ns: u64) -> Self {
        Self(
            AbsoluteClock::Monotonic
                .now_ns()
                .saturating_add(ns)
                .min(i64::MAX as u64),
        )
    }

    pub(crate) fn reached(self) -> bool {
        AbsoluteClock::Monotonic.now_ns() >= self.0
    }
}

/// One monotonic timer owned by one logical wait operation. Dropping it
/// cancels queued work; an already-selected callback owns its Waker safely.
pub(crate) struct WaitTimeout(Arc<AbsoluteTimer>);

impl WaitTimeout {
    pub(crate) fn deadline_after(duration: Duration) -> WaitDeadline {
        WaitDeadline::after_ns(duration.total_micros().saturating_mul(1_000))
    }

    pub(crate) fn start(deadline: WaitDeadline, waker: &Arc<Waker>) -> Result<Self, SystemError> {
        let callback = Box::try_new(TimeoutWaker {
            waker: waker.clone(),
        })
        .map_err(|_| SystemError::ENOMEM)?;
        let prepared =
            AbsoluteTimer::try_prepare_ns(AbsoluteClock::Monotonic, deadline.0, callback)?;
        Ok(Self(prepared.activate()))
    }

    pub(crate) fn fired(&self) -> bool {
        self.0.fired()
    }
}

impl Drop for WaitTimeout {
    fn drop(&mut self) {
        self.0.cancel();
    }
}

/// 用于定时器超时时唤醒等待队列中的 Waiter。
/// 相比直接唤醒 PCB，通过 Waker 唤醒可以：
/// 1. 与 Waiter::wait() 正确配合，避免竞态条件
/// 2. 使用原子状态机标记唤醒/睡眠状态
/// 3. 保持与等待队列机制的一致性
#[derive(Debug)]
pub struct TimeoutWaker {
    waker: Arc<Waker>,
}

impl TimeoutWaker {
    pub fn new(waker: Arc<Waker>) -> Box<Self> {
        Box::new(Self { waker })
    }
}

impl crate::time::timer::TimerFunction for TimeoutWaker {
    fn run(&mut self) -> Result<(), SystemError> {
        // 通过 Waker::wake() 唤醒，这样 Waiter::wait() 可以观察到
        // 注意：定时器唤醒必须通过 Waker::wake()，仅唤醒 PCB 是不够的
        self.waker.wake();
        Ok(())
    }
}

#[cfg(feature = "mm_selftest")]
pub(crate) fn wait_queue_selftest() -> Result<bool, SystemError> {
    let queue = WaitQueue::default();
    if queue.wake_one() || queue.wake_all() != 0 || !queue.publish_if_unused() {
        return Ok(false);
    }

    // Removing all copies leaves storage that the next broadcast must retire.
    let (_waiter, waker) = Waiter::new_pair();
    queue.register_waker(waker.clone())?;
    queue.register_waker(waker.clone())?;
    if queue.len() != 2 || queue.is_empty() || queue.publish_if_unused() {
        return Ok(false);
    }
    queue.remove_waker(&waker);
    if (queue.is_empty(), queue.len()) != (true, 0) || queue.publish_if_unused() {
        return Ok(false);
    }

    for tag in 0..=EMPTY_TAG_CACHE_LIMIT {
        let (_waiter, tagged) = Waiter::new_pair_tagged(tag);
        queue.register_waker(tagged)?;
        if !queue.wake_one_tagged(tag) || !queue.is_empty() {
            return Ok(false);
        }
    }
    {
        let guard = queue.inner.lock_irqsave();
        if guard.empty_tag_count != EMPTY_TAG_CACHE_LIMIT
            || guard.waiters.contains_key(&EMPTY_TAG_CACHE_LIMIT)
        {
            return Ok(false);
        }
    }
    if queue.wake_all() != 0
        || !queue.publish_if_unused()
        || !queue.inner.lock_irqsave().waiters.is_empty()
    {
        return Ok(false);
    }

    queue.register_waker(waker.clone())?;
    if !queue.wake_one() || waker.wake() || queue.wake_all() != 0 {
        return Ok(false);
    }
    let (_next, next) = Waiter::new_pair();
    queue.register_waker(next.clone())?;
    if queue.wake_all() != 1 || next.wake() || !queue.publish_if_unused() {
        return Ok(false);
    }
    queue.mark_dead();
    Ok(queue.register_waker(next) == Err(SystemError::ECHILD) && queue.is_empty())
}
