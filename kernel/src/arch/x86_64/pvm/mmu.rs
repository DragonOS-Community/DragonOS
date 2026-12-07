use core::sync::atomic::{AtomicU64, Ordering};

use super::{hypercall, pvcs};

const LOAD_PGTBL: u32 = hypercall::SPECIAL_BASE;
const TLB_FLUSH: u32 = LOAD_PGTBL + 3;
const TLB_FLUSH_CURRENT: u32 = LOAD_PGTBL + 4;
const TLB_INVLPG: u32 = LOAD_PGTBL + 5;
const FLUSH_TARGET_ROOTS: u64 = 1;
const SWITCH_CR3_MSR: u32 = 0x4b56_4df7;

static KERNEL_TEMPLATE: AtomicU64 = AtomicU64::new(0);
static CURRENT_USER: AtomicU64 = AtomicU64::new(0);
static CURRENT_SUPERVISOR: AtomicU64 = AtomicU64::new(0);

pub(super) fn publish_boot_roots(supervisor: u64, user: u64) -> bool {
    if KERNEL_TEMPLATE
        .compare_exchange(0, supervisor, Ordering::Release, Ordering::Relaxed)
        .is_err()
    {
        return false;
    }
    record_installed_roots(supervisor, user);
    true
}

pub(in crate::arch::x86_64) fn kernel_template() -> Option<u64> {
    let supervisor = KERNEL_TEMPLATE.load(Ordering::Acquire);
    (supervisor != 0).then_some(supervisor)
}

fn record_installed_roots(supervisor: u64, user: u64) {
    CURRENT_USER.store(user, Ordering::Release);
    CURRENT_SUPERVISOR.store(supervisor, Ordering::Release);
}

pub(in crate::arch::x86_64) fn current_root(user: bool) -> u64 {
    let root = if user {
        &CURRENT_USER
    } else {
        &CURRENT_SUPERVISOR
    }
    .load(Ordering::Acquire);
    assert_ne!(
        root, 0,
        "PVM root requested before BSP published the root pair"
    );
    root
}

/// Installs a four-level root pair and invalidates any cached translations for it.
/// Both roots must already be valid, and the caller must prevent local reentry.
pub(super) unsafe fn load_roots(supervisor: u64, user: u64) -> bool {
    hypercall::call(LOAD_PGTBL, FLUSH_TARGET_ROOTS, supervisor, user);
    user_root_matches(user)
}

pub(in crate::arch::x86_64) unsafe fn user_root_matches(user: u64) -> bool {
    pvcs::read_pvm_msr(SWITCH_CR3_MSR) == user
}

/// The caller owns the roots and keeps virtual interrupts disabled until TLB bookkeeping is done.
pub(in crate::arch::x86_64) unsafe fn switch_roots(supervisor: u64, user: u64) {
    assert!(
        !pvcs::interrupts_enabled(),
        "PVM root switch with IRQs enabled"
    );
    hypercall::call(LOAD_PGTBL, FLUSH_TARGET_ROOTS, supervisor, user);
    record_installed_roots(supervisor, user);
}

/// Invalidates one virtual address on the calling vCPU.
pub(in crate::arch::x86_64) unsafe fn invalidate_page(address: u64) {
    hypercall::call(TLB_INVLPG, address, 0, 0);
}

/// Invalidates translations for the current root pair on the calling vCPU.
pub(in crate::arch::x86_64) unsafe fn invalidate_current() {
    hypercall::call(TLB_FLUSH_CURRENT, 0, 0, 0);
}

/// Invalidates all guest translations on the calling vCPU, not on other vCPUs.
pub(in crate::arch::x86_64) unsafe fn invalidate_local_all() {
    hypercall::call(TLB_FLUSH, 0, 0, 0);
}
