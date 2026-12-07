use core::{
    arch::asm,
    cell::UnsafeCell,
    mem::offset_of,
    ptr::addr_of_mut,
    sync::atomic::{AtomicPtr, AtomicU64, AtomicUsize, Ordering},
};

use x86::msr::{IA32_GS_BASE, IA32_KERNEL_GSBASE};

use super::{hypercall, pvcs::PvcsPage};

const ENTRY_STACK_SIZE: usize = 4096;

#[repr(C, align(4096))]
struct EntryStack(UnsafeCell<[u8; ENTRY_STACK_SIZE]>);

/// The host owns the ABI fields in the first page. The remaining pages are
/// guest-private and mapped in the supervisor root for this vCPU's lifetime.
#[repr(C)]
pub(super) struct VcpuLocal {
    pub(super) pvcs: PvcsPage,
    entry_stack: EntryStack,
    this: AtomicPtr<Self>,
    cpu_id: usize,
    task_stack: AtomicUsize,
    supervisor_root: AtomicU64,
    user_root: AtomicU64,
}

static mut BSP: VcpuLocal = VcpuLocal {
    pvcs: PvcsPage::zeroed(),
    entry_stack: EntryStack(UnsafeCell::new([0; ENTRY_STACK_SIZE])),
    this: AtomicPtr::new(core::ptr::null_mut()),
    cpu_id: 0,
    task_stack: AtomicUsize::new(0),
    supervisor_root: AtomicU64::new(0),
    user_root: AtomicU64::new(0),
};

pub(super) const TASK_STACK_OFFSET: usize = offset_of!(VcpuLocal, task_stack);
const _: () = assert!(offset_of!(VcpuLocal, pvcs) == 0);

pub(super) fn bsp() -> *mut VcpuLocal {
    addr_of_mut!(BSP)
}

/// The caller owns the unbound BSP context and has installed its early event
/// handler. It must keep virtual IRQs masked until initialization completes.
pub(super) unsafe fn bind_bsp() -> bool {
    bind(bsp())
}

/// The local context must stay mapped for the lifetime of the bound vCPU.
pub(super) unsafe fn bind(local: *mut VcpuLocal) -> bool {
    (*local).this.store(local, Ordering::Relaxed);
    let base = local as u64;
    // Active supervisor execution and entry from user mode use different MSRs.
    hypercall::write_msr(IA32_KERNEL_GSBASE, base)
        && hypercall::write_msr(IA32_GS_BASE, base)
        && hypercall::read_msr(IA32_KERNEL_GSBASE) == base
        && hypercall::read_msr(IA32_GS_BASE) == base
}

#[inline]
fn read_word<const OFFSET: usize>() -> usize {
    let value;
    unsafe {
        asm!(
            "mov {value}, gs:[{offset}]",
            value = out(reg) value,
            offset = const OFFSET,
            options(nostack, readonly, preserves_flags),
        );
    }
    value
}

#[inline]
pub(in crate::arch::x86_64) fn current_cpu_id() -> u32 {
    read_word::<{ offset_of!(VcpuLocal, cpu_id) }>() as u32
}

/// IRQ masking keeps the executing task on the CPU whose GS base we read.
#[inline]
pub(super) fn current_irq_masked() -> &'static VcpuLocal {
    debug_assert!(!super::pvcs::interrupts_enabled());
    let local = read_word::<{ offset_of!(VcpuLocal, this) }>() as *const VcpuLocal;
    unsafe { &*local }
}

#[inline]
pub(super) fn current_root(user: bool) -> u64 {
    if user {
        read_word::<{ offset_of!(VcpuLocal, user_root) }>() as u64
    } else {
        read_word::<{ offset_of!(VcpuLocal, supervisor_root) }>() as u64
    }
}

impl VcpuLocal {
    pub(super) fn allocate(
        cpu_id: u32,
    ) -> Result<crate::mm::allocator::physical::PhysicalBox<Self>, system_error::SystemError> {
        use crate::mm::allocator::physical::PhysicalBox;
        use system_error::SystemError;

        let mut storage = PhysicalBox::<Self>::try_new_zeroed().map_err(|_| SystemError::ENOMEM)?;
        // All members admit zero, including the host page and the atomic fields.
        unsafe {
            addr_of_mut!((*storage.as_mut_ptr()).cpu_id).write(cpu_id as usize);
            Ok(storage.assume_init())
        }
    }

    pub(super) fn record_roots(&self, supervisor: u64, user: u64) {
        self.user_root.store(user, Ordering::Release);
        self.supervisor_root.store(supervisor, Ordering::Release);
    }

    pub(super) fn publish_task_stack(&self, top: usize) {
        assert_eq!(self.task_stack.swap(top, Ordering::Release), 0);
    }

    pub(super) fn take_task_stack(&self) -> usize {
        self.task_stack.swap(0, Ordering::Relaxed)
    }

    pub(super) fn entry_stack_top(&self) -> usize {
        self.entry_stack.0.get() as usize + ENTRY_STACK_SIZE
    }
}
