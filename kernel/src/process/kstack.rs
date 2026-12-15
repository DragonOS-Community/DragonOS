use core::{
    cell::UnsafeCell,
    intrinsics::unlikely,
    mem::{ManuallyDrop, MaybeUninit},
};

use alloc::sync::{Arc, Weak};
use log::error;
use system_error::SystemError;

use crate::{
    cgroup::memory::{
        accounting::KernelByteKind,
        object::{ObjectAccount, ObjectCharge},
    },
    libs::spinlock::SpinLock,
    mm::{
        allocator::{kernel_allocator::PhysicalPurpose, physical::PhysicalBox},
        PhysAddr, VirtAddr,
    },
    process::ProcessControlBlock,
};

#[repr(C, align(32768))]
#[derive(Debug)]
pub(crate) struct StackBytes(UnsafeCell<MaybeUninit<[u8; KernelStack::SIZE]>>);

// SAFETY: Only the executing CPU uses the stack frames. The bottom slot is
// written before publication and cleared only with exclusive ownership.
// No safe interface exposes a reference to the contents of a live stack.
unsafe impl Sync for StackBytes {}

const _: () = {
    assert!(size_of::<StackBytes>() == KernelStack::SIZE);
    assert!(align_of::<StackBytes>() == KernelStack::ALIGN);
};

#[link_section = ".data.init_proc_union"]
#[no_mangle]
pub(crate) static BSP_IDLE_STACK_SPACE: StackBytes =
    StackBytes(UnsafeCell::new(MaybeUninit::zeroed()));

#[derive(Debug)]
pub struct KernelStack {
    // Release the storage before returning the stack charge.
    storage: StackStorage,
    _charge: Option<ObjectCharge>,
}

#[derive(Debug)]
enum StackStorage {
    Guarded {
        guard: VirtAddr,
        frames: PhysAddr,
        count: usize,
    },
    Static(VirtAddr),
    Dynamic(PhysicalBox<StackBytes>),
}

// Why is this lock needed?
// When alloc_from_kernel_space allocates a kernel stack, if the function is
// interrupted and the switched task calls dealloc_from_kernel_space to free a
// kernel stack, acquiring a mutable reference to KernelMapper would fail,
// causing an error.
static KSTACK_LOCK: SpinLock<()> = SpinLock::new(());

#[cfg(all(target_arch = "x86_64", feature = "pvm"))]
unsafe fn stack_ram_flags(_address: VirtAddr) -> crate::mm::page::EntryFlags<crate::arch::MMArch> {
    crate::mm::page::EntryFlags::from_data(crate::arch::x86_64::pvm::DIRECT_RAM_FLAGS as usize)
}

#[cfg(not(all(target_arch = "x86_64", feature = "pvm")))]
use crate::arch::mm::kernel_page_flags as stack_ram_flags;

fn flush_guard_translation(start: VirtAddr) {
    use crate::{arch::MMArch, mm::MemoryManagementArch};
    if crate::smp::cpu::smp_cpu_manager_initialized() {
        crate::mm::tlb::flush_tlb_kernel_range(start, start + KernelStack::SIZE, false);
    } else {
        // init_idle precedes early_smp_init; no AP can hold these mappings.
        // Preserve the boot IRQ state and do not access an uninitialized SMP
        // registry or enable interrupts before process initialization.
        for offset in (0..KernelStack::SIZE).step_by(MMArch::PAGE_SIZE) {
            unsafe { MMArch::invalidate_page(start + offset) };
        }
    }
}

unsafe fn alloc_from_kernel_space() -> Result<(VirtAddr, PhysAddr, usize), SystemError> {
    use crate::arch::MMArch;
    use crate::mm::allocator::page_frame::{deallocate_page_frames, PageFrameCount, PhysPageFrame};
    use crate::mm::kernel_mapper::KernelMapper;
    use crate::mm::MemoryManagementArch;

    // Layout
    // ---------------
    // | KernelStack |
    // | guard page  | size == KernelStack::SIZE
    // | KernelStack |
    // | guard page  |
    // | ..........  |
    // ---------------

    let need_size = KernelStack::SIZE * 2;
    let page_num = PageFrameCount::new(need_size.div_ceil(MMArch::PAGE_SIZE).next_power_of_two());

    let (paddr, count) = PhysicalPurpose::Stack
        .allocate_frames(page_num, false)
        .ok_or(SystemError::ENOMEM)?;
    // The requested run is already power-of-two; all current architecture
    // allocators return that exact order. Keep the returned count for release.
    debug_assert_eq!(count, page_num);

    let Some(guard_vaddr) = MMArch::phys_2_virt(paddr) else {
        deallocate_page_frames(PhysPageFrame::new(paddr), count);
        return Err(SystemError::EFAULT);
    };
    let _kstack_paddr = paddr + KernelStack::SIZE;
    let kstack_vaddr = guard_vaddr + KernelStack::SIZE;

    core::ptr::write_bytes(kstack_vaddr.data() as *mut u8, 0, KernelStack::SIZE);

    #[cfg(not(all(target_arch = "x86_64", feature = "pvm")))]
    let guard_flags = crate::mm::page::EntryFlags::new();
    #[cfg(all(target_arch = "x86_64", feature = "pvm"))]
    let guard_flags = stack_ram_flags(guard_vaddr).set_write(false);

    let result = (|| {
        let _guard = KSTACK_LOCK.lock_irqsave();
        let mut mapper_guard = KernelMapper::lock();
        let Some(kernel_mapper) = mapper_guard.as_mut() else {
            return Err(SystemError::EFAULT);
        };
        #[cfg(all(target_arch = "x86_64", feature = "pvm"))]
        kernel_mapper.prepare_pvm_direct_map_leaf(guard_vaddr)?;
        for (mapped, i) in (0..KernelStack::SIZE / MMArch::PAGE_SIZE).enumerate() {
            let guard_page_vaddr = guard_vaddr + i * MMArch::PAGE_SIZE;
            let Some(flusher) = kernel_mapper.remap(guard_page_vaddr, guard_flags) else {
                for j in 0..mapped {
                    let addr = guard_vaddr + j * MMArch::PAGE_SIZE;
                    kernel_mapper
                        .remap(addr, stack_ram_flags(addr))
                        .expect("kernel stack guard rollback failed")
                        .ignore();
                }
                return Err(SystemError::EFAULT);
            };
            flusher.ignore();
        }
        Ok(())
    })();
    if let Err(error) = result {
        // Finish the rollback before returning the run to the allocator.
        flush_guard_translation(guard_vaddr);
        deallocate_page_frames(PhysPageFrame::new(paddr), count);
        return Err(error);
    }

    // unsafe {
    //     log::debug!(
    //         "trigger kernel stack guard page :{:#x}",
    //         (kstack_vaddr.data() - 8)
    //     );
    //     let guard_ptr = (kstack_vaddr.data() - 8) as *mut usize;
    //     guard_ptr.write(0xfff); // Invalid
    // }

    // log::info!(
    //     "[kernel stack alloc]: virt: {:#x}, phy: {:#x}",
    //     kstack_vaddr.data(),
    //     _kstack_paddr.data()
    // );
    Ok((guard_vaddr, paddr, count.data()))
}

unsafe fn dealloc_from_kernel_space(vaddr: VirtAddr, paddr: PhysAddr, count: usize) {
    use crate::arch::MMArch;
    use crate::mm::allocator::page_frame::{deallocate_page_frames, PageFrameCount, PhysPageFrame};
    use crate::mm::kernel_mapper::KernelMapper;
    use crate::mm::MemoryManagementArch;

    let page_num = PageFrameCount::new(count);

    // log::info!(
    //     "[kernel stack dealloc]: virt: {:#x}, phy: {:#x}",
    //     vaddr.data(),
    //     paddr.data()
    // );

    {
        let _guard = KSTACK_LOCK.lock_irqsave();
        let mut mapper_guard = KernelMapper::lock();
        let kernel_mapper = mapper_guard.as_mut().unwrap();

        // restore the guard page flags
        for i in 0..KernelStack::SIZE / MMArch::PAGE_SIZE {
            let guard_page_vaddr = vaddr + i * MMArch::PAGE_SIZE;
            let flusher = kernel_mapper
                .remap(guard_page_vaddr, stack_ram_flags(vaddr))
                .unwrap();
            flusher.ignore();
        }
    }
    flush_guard_translation(vaddr);

    // release the physical page
    unsafe { deallocate_page_frames(PhysPageFrame::new(paddr), page_num) };
}

impl KernelStack {
    fn storage_ptr(&self) -> *mut u8 {
        match &self.storage {
            StackStorage::Guarded { guard, .. } => (*guard + Self::SIZE).data() as *mut u8,
            StackStorage::Static(base) => base.data() as *mut u8,
            StackStorage::Dynamic(stack) => stack.0.get().cast(),
        }
    }

    pub const SIZE: usize = 0x8000;
    pub const ALIGN: usize = 0x8000;

    pub fn new() -> Result<Self, SystemError> {
        let stack = Self::allocate(None).map_err(|error| match error {
            crate::mm::allocation::MemoryAllocationError::System(error) => error,
            crate::mm::allocation::MemoryAllocationError::Physical => SystemError::ENOMEM,
            crate::mm::allocation::MemoryAllocationError::Charge(_) => {
                unreachable!("unaccounted stack cannot fail admission")
            }
        })?;
        if let Some(guard) = stack.guard_page_address() {
            flush_guard_translation(guard);
        }
        Ok(stack)
    }

    pub(super) fn new_task_pair(
        first_account: Option<&Arc<ObjectAccount>>,
        task: &ProcessControlBlock,
    ) -> Result<(Self, Self), crate::mm::allocation::MemoryAllocationError> {
        let kernel = Self::allocate(first_account)?;
        let syscall_account = crate::cgroup::memory::object_for_task(task);
        let syscall = Self::allocate(Some(&syscall_account))?;

        // Both stacks are still private and the mapper locks are released.
        // A failed second allocation drops the first stack and its protection.
        if let (Some(first), Some(second)) =
            (kernel.guard_page_address(), syscall.guard_page_address())
        {
            if crate::smp::cpu::smp_cpu_manager_initialized() {
                crate::mm::tlb::flush_tlb_kernel_range_pair(
                    (first, first + Self::SIZE),
                    (second, second + Self::SIZE),
                );
            } else {
                flush_guard_translation(first);
                flush_guard_translation(second);
            }
        }

        Ok((kernel, syscall))
    }

    // The caller must finish invalidating the guard before exposing the stack.
    fn allocate(
        account: Option<&Arc<ObjectAccount>>,
    ) -> Result<Self, crate::mm::allocation::MemoryAllocationError> {
        let actual_size = if cfg!(feature = "kstack_protect") {
            Self::SIZE * 2
        } else {
            Self::SIZE
        };
        // Fast admission precedes all allocator / mapper / task locks.
        let charge = account
            .map(|account| account.try_charge(KernelByteKind::Stack, actual_size as u64))
            .transpose()?;
        if cfg!(feature = "kstack_protect") {
            unsafe {
                let (kstack_vaddr, kstack_paddr, count) =
                    alloc_from_kernel_space().map_err(|error| {
                        if error == SystemError::ENOMEM {
                            crate::mm::allocation::MemoryAllocationError::Physical
                        } else {
                            error.into()
                        }
                    })?;
                Ok(Self {
                    storage: StackStorage::Guarded {
                        guard: kstack_vaddr,
                        frames: kstack_paddr,
                        count,
                    },
                    _charge: charge,
                })
            }
        } else {
            Ok(Self {
                storage: StackStorage::Dynamic(unsafe {
                    PhysicalBox::<StackBytes>::try_new_zeroed_for(PhysicalPurpose::Stack)
                        .map_err(|_| crate::mm::allocation::MemoryAllocationError::Physical)?
                        .assume_init()
                }),
                _charge: charge,
            })
        }
    }

    /// Construct a kernel stack struct from an existing memory region.
    ///
    /// Only used during BSP startup to construct the kernel stack for the idle
    /// process. Using this function at any other time is very likely to cause
    /// errors!
    pub unsafe fn from_existed(base: VirtAddr) -> Result<Self, SystemError> {
        if base.is_null() || !base.check_aligned(Self::ALIGN) {
            return Err(SystemError::EFAULT);
        }

        Ok(Self {
            storage: StackStorage::Static(base),
            _charge: None,
        })
    }

    pub fn guard_page_address(&self) -> Option<VirtAddr> {
        match self.storage {
            StackStorage::Guarded { guard, .. } => Some(guard),
            _ => None,
        }
    }

    pub fn guard_page_size(&self) -> Option<usize> {
        self.guard_page_address().map(|_| Self::SIZE)
    }

    /// Returns the start virtual address (low address) of the kernel stack.
    pub fn start_address(&self) -> VirtAddr {
        return VirtAddr::new(self.storage_ptr() as usize);
    }

    /// Returns the end virtual address (high address, exclusive) of the kernel stack.
    pub fn stack_max_address(&self) -> VirtAddr {
        return VirtAddr::new(self.storage_ptr() as usize + Self::SIZE);
    }

    /// Bind the task without changing the stack mapping.
    ///
    /// # Safety
    /// The caller must have exclusive access to the reserved bottom slot
    /// which must be zeroed before the first binding attempt. No concurrent
    /// reader may observe the slot until initialization is complete.
    pub(super) unsafe fn set_pcb(&self, pcb: Weak<ProcessControlBlock>) -> Result<(), SystemError> {
        // Place a Weak<ProcessControlBlock> pointer at the lowest address of the
        // kernel stack.
        let stack_bottom_ptr = self.storage_ptr().cast::<*const ProcessControlBlock>();

        // If the lowest address of the kernel stack already has a PCB pointer,
        // do not overwrite it and return an error.
        if unlikely(unsafe { !(*stack_bottom_ptr).is_null() }) {
            error!("kernel stack bottom is not null: {:p}", *stack_bottom_ptr);
            return Err(SystemError::EPERM);
        }
        // Store the PCB pointer at the lowest address of the kernel stack.
        unsafe {
            *stack_bottom_ptr = Weak::into_raw(pcb);
        }

        return Ok(());
    }

    /// Clear the PCB pointer on the kernel stack.
    ///
    /// ## Parameters
    ///
    /// - `force`: If true, the PCB pointer will be forcibly cleared even if it
    ///   is not null, without properly handling the Weak pointer.
    pub unsafe fn clear_pcb(&mut self, force: bool) {
        let stack_bottom_ptr = self.storage_ptr().cast::<*const ProcessControlBlock>();
        if unlikely(unsafe { (*stack_bottom_ptr).is_null() }) {
            return;
        }

        if !force {
            let pcb_ptr: Weak<ProcessControlBlock> = Weak::from_raw(*stack_bottom_ptr);
            drop(pcb_ptr);
        }

        *stack_bottom_ptr = core::ptr::null();
    }

    /// Returns an `Arc` pointer to the PCB stored on the current kernel stack.
    #[allow(dead_code)]
    pub unsafe fn pcb(&self) -> Option<Arc<ProcessControlBlock>> {
        // Retrieve the PCB pointer from the lowest address of the kernel stack.
        let p = self.storage_ptr() as *const *const ProcessControlBlock;
        if unlikely(unsafe { (*p).is_null() }) {
            return None;
        }

        // Wrap the pointer in ManuallyDrop to prevent Arc::drop from being called,
        // protecting the kernel stack PCB pointer from premature release.
        let weak_wrapper: ManuallyDrop<Weak<ProcessControlBlock>> =
            ManuallyDrop::new(Weak::from_raw(*p));

        let new_arc: Arc<ProcessControlBlock> = weak_wrapper.upgrade()?;
        return Some(new_arc);
    }
}

impl Drop for KernelStack {
    fn drop(&mut self) {
        // SAFETY: The stack is no longer executing. Consume its weak
        // reference while the backing memory is still accessible.
        unsafe { self.clear_pcb(false) };
        if let StackStorage::Guarded {
            guard,
            frames,
            count,
        } = self.storage
        {
            unsafe { dealloc_from_kernel_space(guard, frames, count) };
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stack_slot_consumes_only_one_weak_reference() {
        let pcb = ProcessControlBlock::new_idle(0, KernelStack::new().unwrap());
        let before = Arc::weak_count(&pcb);
        let mut stack = KernelStack::new().unwrap();
        assert!(stack.start_address().check_aligned(KernelStack::ALIGN));
        // SAFETY: This stack is private to the test and never executes.
        unsafe {
            stack.set_pcb(Arc::downgrade(&pcb)).unwrap();
            assert_eq!(stack.set_pcb(Arc::downgrade(&pcb)), Err(SystemError::EPERM));
            assert_eq!(Arc::weak_count(&pcb), before + 1);
            assert!(Arc::ptr_eq(&stack.pcb().unwrap(), &pcb));
            stack.clear_pcb(false);
            assert!(stack.pcb().is_none());
            assert_eq!(Arc::weak_count(&pcb), before);
            stack.set_pcb(Arc::downgrade(&pcb)).unwrap();
        }
        drop(stack);
        assert_eq!(Arc::weak_count(&pcb), before);
    }
}
