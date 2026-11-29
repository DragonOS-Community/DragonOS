//! Spin locks for bounded in-memory critical sections.
//!
//! Disk I/O and waits require a different synchronization contract.

#[cfg(not(all(target_os = "none", feature = "dragonos-kernel")))]
pub(super) use spin::Mutex as ShortSpinLock;

#[cfg(all(target_os = "none", feature = "dragonos-kernel"))]
pub(super) use dragonos::ShortSpinLock;

#[cfg(all(target_os = "none", feature = "dragonos-kernel"))]
mod dragonos {
    use core::{
        hint::spin_loop,
        marker::PhantomData,
        ops::{Deref, DerefMut},
    };

    extern "Rust" {
        fn __dragonos_ext4_preempt_disable();
        fn __dragonos_ext4_preempt_enable();
        fn __dragonos_ext4_spin_wait(lock_addr: usize);
    }

    struct PreemptPin(PhantomData<*mut ()>);

    impl PreemptPin {
        fn new() -> Self {
            // SAFETY: the DragonOS kernel supplies this current-task hook.
            unsafe { __dragonos_ext4_preempt_disable() };
            Self(PhantomData)
        }
    }

    impl Drop for PreemptPin {
        fn drop(&mut self) {
            // SAFETY: this !Send token balances the pin on the current task.
            unsafe { __dragonos_ext4_preempt_enable() };
        }
    }

    pub(crate) struct ShortSpinLock<T>(spin::Mutex<T>);

    pub(crate) struct ShortSpinGuard<'a, T> {
        // Fields drop in declaration order, so unlock before enabling preemption.
        guard: spin::MutexGuard<'a, T>,
        _pin: PreemptPin,
    }

    impl<T> ShortSpinLock<T> {
        pub(crate) const fn new(value: T) -> Self {
            Self(spin::Mutex::new(value))
        }

        #[inline]
        pub(crate) fn try_lock(&self) -> Option<ShortSpinGuard<'_, T>> {
            let pin = PreemptPin::new();
            let guard = self.0.try_lock()?;
            Some(ShortSpinGuard { guard, _pin: pin })
        }

        pub(crate) fn lock(&self) -> ShortSpinGuard<'_, T> {
            let mut spins = 0u32;
            loop {
                if let Some(guard) = self.try_lock() {
                    return guard;
                }
                while self.0.is_locked() {
                    spins = spins.wrapping_add(1);
                    if spins & 0x3ff == 0 {
                        // SAFETY: the hook accepts a lock identity on the wait path.
                        unsafe { __dragonos_ext4_spin_wait(self as *const Self as usize) };
                    }
                    spin_loop();
                }
            }
        }
    }

    impl<T> Deref for ShortSpinGuard<'_, T> {
        type Target = T;

        fn deref(&self) -> &T {
            &self.guard
        }
    }

    impl<T> DerefMut for ShortSpinGuard<'_, T> {
        fn deref_mut(&mut self) -> &mut T {
            &mut self.guard
        }
    }
}
