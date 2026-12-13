//! A task may keep its preemption count in a slot identified by its most
//! frequently used stack. No eviction or migration of a live count is allowed.
use core::sync::atomic::{AtomicUsize, Ordering};

use crate::process::KernelStack;

#[repr(align(16))]
struct Slot {
    base: AtomicUsize,
    count: AtomicUsize,
}

impl Slot {
    const fn empty() -> Self {
        Self {
            base: AtomicUsize::new(0),
            count: AtomicUsize::new(0),
        }
    }

    fn lookup(&self, base: usize) -> Option<&AtomicUsize> {
        (base != 0 && self.base.load(Ordering::Acquire) == base).then_some(&self.count)
    }
}

// One page of storage. Collisions leave the count in the task itself.
const BITS: u32 = 8;
static SLOTS: [Slot; 1 << BITS] = [const { Slot::empty() }; 1 << BITS];

fn slot(base: usize) -> &'static Slot {
    let page = base / KernelStack::ALIGN;
    let index = page.wrapping_mul(0x9e37_79b9_7f4a_7c15) >> (usize::BITS - BITS);
    &SLOTS[index]
}

/// Only for an immediate operation on the running task. Its aligned stack
/// is exclusively owned until the switch tail on the next stack releases
/// the previous task. An interrupt or migration resumes on the same stack.
/// Never dereference a stack address or use the run queue to infer identity.
#[inline(always)]
pub(super) fn try_with_current(update: impl FnOnce(&AtomicUsize)) -> bool {
    let base = x86::current::registers::rsp() as usize & !(KernelStack::ALIGN - 1);
    let Some(count) = slot(base).lookup(base) else {
        return false;
    };
    update(count);
    true
}

pub(in crate::process) struct Count {
    owned: Option<&'static Slot>,
    local: AtomicUsize,
}

impl Count {
    pub(in crate::process) fn for_stack(stack: &KernelStack) -> Self {
        let base = stack.start_address().data();
        Self::claim(slot(base), base)
    }

    fn claim(slot: &'static Slot, base: usize) -> Self {
        let claimed = base != 0
            && slot
                .base
                .compare_exchange(0, base, Ordering::AcqRel, Ordering::Relaxed)
                .is_ok();
        Self {
            owned: claimed.then_some(slot),
            local: AtomicUsize::new(0),
        }
    }
}

// Explicit task access, including from another CPU or the task's other
// stack, always targets the same atomic as a successful lookup.
impl core::ops::Deref for Count {
    type Target = AtomicUsize;

    fn deref(&self) -> &Self::Target {
        self.owned.map_or(&self.local, |slot| &slot.count)
    }
}

impl core::fmt::Debug for Count {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        self.load(Ordering::SeqCst).fmt(f)
    }
}

impl Drop for Count {
    fn drop(&mut self) {
        if let Some(slot) = self.owned {
            slot.count.store(0, Ordering::Relaxed);
            slot.base.store(0, Ordering::Release);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn collisions_and_stack_reuse() {
        static ENTRY: Slot = Slot::empty();
        let first = KernelStack::ALIGN;
        let second = first * 2;
        assert!(ENTRY.lookup(0).is_none());
        let owner = Count::claim(&ENTRY, first);
        let other = Count::claim(&ENTRY, second);
        assert!(ENTRY.lookup(second).is_none());
        ENTRY.lookup(first).unwrap().fetch_add(1, Ordering::SeqCst);
        assert_eq!(owner.load(Ordering::SeqCst), 1);
        other.store(3, Ordering::SeqCst);
        drop(owner);
        assert!(ENTRY.lookup(first).is_none());
        let next = Count::claim(&ENTRY, first);
        assert_eq!(next.load(Ordering::SeqCst), 0);
        assert_eq!(other.load(Ordering::SeqCst), 3);
        drop(other);
        assert!(core::ptr::eq(&*next, ENTRY.lookup(first).unwrap()));
    }
}
