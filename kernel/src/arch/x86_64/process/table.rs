use core::{cmp, ptr::addr_of};

use x86::{current::task::TaskStateSegment, segmentation::SegmentSelector, Ring};

use crate::{
    arch::process::io_bitmap::{TaskIoBitmap, IO_BITMAP_BYTES, IO_BITMAP_TERMINATOR_BYTES},
    mm::percpu::PerCpu,
    smp::core::smp_get_processor_id,
};

use super::super::init::native_bsp;
#[cfg(not(feature = "pvm"))]
use crate::{arch::CurrentIrqArch, exception::InterruptArch, process::ProcessManager};

// === 段选择子在GDT中的索引 ===
/// kernel code segment selector
pub const KERNEL_CS: SegmentSelector = SegmentSelector::new(1, Ring::Ring0);
/// kernel data segment selector
pub const KERNEL_DS: SegmentSelector = SegmentSelector::new(2, Ring::Ring0);
/// user data segment selector
pub const USER_DS: SegmentSelector = SegmentSelector::new(5, Ring::Ring3);
/// user code segment selector
/// 如果改这里，记得改syscall_64里面写死的常量
pub const USER_CS: SegmentSelector = SegmentSelector::new(6, Ring::Ring3);

const HARDWARE_TSS_SIZE: usize = core::mem::size_of::<TaskStateSegment>();
const IO_BITMAP_OFFSET_VALID: u16 = HARDWARE_TSS_SIZE as u16;
const IO_BITMAP_TOTAL_BYTES: usize = IO_BITMAP_BYTES + IO_BITMAP_TERMINATOR_BYTES;
const TSS_LIMIT: u16 = (HARDWARE_TSS_SIZE + IO_BITMAP_TOTAL_BYTES - 1) as u16;
const IO_BITMAP_OFFSET_INVALID: u16 = TSS_LIMIT + 1;
const TSS_GDT_BASE_INDEX: usize = 10;
const TSS_GDT_ENTRY_STRIDE: usize = 2;
pub(in crate::arch::x86_64) const GDT_ENTRY_COUNT: usize =
    TSS_GDT_BASE_INDEX + PerCpu::MAX_CPU_NUM as usize * TSS_GDT_ENTRY_STRIDE;

const _: () = assert!(HARDWARE_TSS_SIZE <= u16::MAX as usize);
const _: () = assert!(HARDWARE_TSS_SIZE + IO_BITMAP_TOTAL_BYTES <= u16::MAX as usize);
const _: () = assert!(TSS_LIMIT as usize <= 0x000f_ffff);
const _: () = assert!(GDT_ENTRY_COUNT <= u16::MAX as usize);

static mut TSS_MANAGER: TSSManager = TSSManager {
    tss: [DragonOsTss::new(); PerCpu::MAX_CPU_NUM as usize],
};

/// 切换fs和gs段寄存器
///
/// 由于需要return使得它生效，所以不能inline
#[inline(never)]
pub unsafe fn switch_fs_and_gs(fs: SegmentSelector, gs: SegmentSelector) {
    x86::segmentation::load_fs(fs);
    x86::segmentation::load_gs(gs);
}

#[derive(Clone, Copy, Debug)]
#[repr(C, align(4096))]
pub struct DragonOsTss {
    hw_tss: TaskStateSegment,
    io_bitmap: [u8; IO_BITMAP_TOTAL_BYTES],
    prev_sequence: u64,
    prev_max_bytes: usize,
    #[cfg(not(feature = "pvm"))]
    io_bitmap_pending: bool,
}

impl DragonOsTss {
    pub const fn new() -> Self {
        let mut hw_tss = TaskStateSegment::new();
        hw_tss.iomap_base = IO_BITMAP_OFFSET_INVALID;

        Self {
            hw_tss,
            io_bitmap: [0xff; IO_BITMAP_TOTAL_BYTES],
            prev_sequence: 0,
            prev_max_bytes: 0,
            #[cfg(not(feature = "pvm"))]
            io_bitmap_pending: false,
        }
    }

    pub(in crate::arch::x86_64) fn descriptor(base: u64) -> [u64; 2] {
        let limit = u64::from(TSS_LIMIT);
        [
            (limit & 0xffff)
                | ((base & 0xffff) << 16)
                | (((base >> 16) & 0xff) << 32)
                | (0x89 << 40)
                | (((limit >> 16) & 0xf) << 48)
                | (((base >> 24) & 0xff) << 56),
            (base >> 32) & 0xffff_ffff,
        ]
    }

    pub fn set_rsp(&mut self, pl: Ring, stack_ptr: u64) {
        self.hw_tss.set_rsp(pl, stack_ptr);
    }

    pub fn set_ist(&mut self, index: usize, stack_ptr: u64) {
        self.hw_tss.set_ist(index, stack_ptr);
    }

    // A switch or a local permission change invalidates the hardware view
    // immediately. A task without a bitmap needs no further return work.
    #[cfg(not(feature = "pvm"))]
    pub(super) fn prepare_io_bitmap(&mut self, pending: bool) {
        self.invalidate_io_bitmap();
        self.io_bitmap_pending = pending;
    }

    pub(in crate::arch::x86_64) fn invalidate_io_bitmap(&mut self) {
        self.hw_tss.iomap_base = IO_BITMAP_OFFSET_INVALID;
    }

    pub(in crate::arch::x86_64) fn load_io_bitmap(&mut self, bitmap: &TaskIoBitmap) {
        if self.prev_sequence != bitmap.sequence() {
            let copy_len = cmp::max(self.prev_max_bytes, bitmap.max_bytes()).min(IO_BITMAP_BYTES);
            if copy_len > 0 {
                self.io_bitmap[..copy_len].copy_from_slice(&bitmap.bitmap()[..copy_len]);
            }
            self.io_bitmap[IO_BITMAP_BYTES] = 0xff;
            self.prev_sequence = bitmap.sequence();
            self.prev_max_bytes = bitmap.max_bytes();
        }

        self.hw_tss.iomap_base = IO_BITMAP_OFFSET_VALID;
    }
}

#[derive(Debug)]
pub struct TSSManager {
    tss: [DragonOsTss; PerCpu::MAX_CPU_NUM as usize],
}

/// The active GDT must contain a writable, available TSS descriptor at
/// this selector. LTR reads the descriptor and sets its busy bit, so the
/// compiler must see a memory clobber even on a virtual CPU.
pub(in crate::arch::x86_64) unsafe fn load_task_register(selector: SegmentSelector) {
    core::arch::asm!("ltr {0:x}", in(reg) selector.bits(), options(nostack, preserves_flags));
}

/// One two-word entry in the native GDT per logical CPU.
struct TssSlot(usize);

impl TssSlot {
    #[cfg(any(test, not(feature = "pvm")))]
    fn from_selector(selector: u16) -> Option<Self> {
        const FIRST: usize = TSS_GDT_BASE_INDEX * size_of::<u64>();
        const STRIDE: usize = TSS_GDT_ENTRY_STRIDE * size_of::<u64>();
        let offset = usize::from(selector).wrapping_sub(FIRST);
        // This also rejects LDT selectors, nonzero RPL and the upper word.
        if offset >= PerCpu::MAX_CPU_NUM as usize * STRIDE || !offset.is_multiple_of(STRIDE) {
            return None;
        }
        Some(Self(offset / STRIDE))
    }

    fn index(&self) -> usize {
        TSS_GDT_BASE_INDEX + self.0 * TSS_GDT_ENTRY_STRIDE
    }

    fn base(&self) -> u64 {
        unsafe { addr_of!(TSS_MANAGER.tss) }
            .cast::<DragonOsTss>()
            .wrapping_add(self.0) as u64
    }
}

impl TSSManager {
    #[cfg(not(feature = "pvm"))]
    /// Returns the logical CPU encoded by a DragonOS-owned task register.
    ///
    /// The descriptor identity check rejects selectors left by firmware or a
    /// bootloader. Callers must retain their bootstrap fallback until SMP boot
    /// data is initialized and this CPU has loaded its DragonOS TSS.
    #[inline]
    pub fn current_cpu_from_tr() -> Option<crate::smp::cpu::ProcessorId> {
        let selector = unsafe { x86::task::tr() }.bits();
        let slot = TssSlot::from_selector(selector)?;
        let index = slot.index();
        let (low, high) = unsafe {
            let gdt = native_bsp::gdt_vaddr().data() as *const u64;
            (
                gdt.add(index).read_volatile(),
                gdt.add(index + 1).read_volatile(),
            )
        };
        // Check the base, type, system and present fields only. LTR has
        // changed the available TSS type to busy. DPL and limits are not IDs.
        const BUSY: u64 = 1 << 41;
        const IDENTITY: u64 = (0xff << 56) | (0x9f << 40) | (0xff_ffff << 16);
        let [expected, upper] = DragonOsTss::descriptor(slot.base());
        if (low ^ (expected | BUSY)) & IDENTITY != 0 || high as u32 != upper as u32 {
            return None;
        }
        Some(crate::smp::cpu::ProcessorId::new(slot.0 as u32))
    }

    #[inline]
    fn gdt_entry_count() -> usize {
        let entries = native_bsp::gdt_entries();
        assert_eq!(
            entries, GDT_ENTRY_COUNT,
            "assembly and Rust GDT sizes differ"
        );
        entries
    }

    /// 获取当前CPU的TSS
    pub unsafe fn current_tss() -> &'static mut DragonOsTss {
        &mut TSS_MANAGER.tss[smp_get_processor_id().data() as usize]
    }

    /// 加载当前CPU的TSS
    pub unsafe fn load_tr() {
        let cpu = smp_get_processor_id().data() as usize;
        assert!(cpu < PerCpu::MAX_CPU_NUM as usize);
        let slot = TssSlot(cpu);
        let index = slot.index();
        assert!(index + 1 < Self::gdt_entry_count());

        // Other CPUs can read their own entries during AP startup. Only
        // this CPU installs its pair, once, before loading the selector.
        let entry = (native_bsp::gdt_vaddr().data() as *mut u64).add(index);
        let [low, high] = DragonOsTss::descriptor(slot.base());
        entry.write(low);
        entry.add(1).write(high);
        load_task_register(SegmentSelector::new(index as u16, Ring::Ring0));
    }

    /// The caller keeps IRQs masked until the return to user mode. Only the
    /// running task can change its permissions. A migration always goes
    /// through switch_process and prepares the destination TSS afresh.
    #[cfg(not(feature = "pvm"))]
    pub(crate) unsafe fn update_io_bitmap_from_current() {
        debug_assert!(!CurrentIrqArch::is_irq_enabled());
        if !Self::current_tss().io_bitmap_pending {
            return;
        }

        let bitmap = ProcessManager::current_pcb()
            .arch_info_irqsave()
            .io_bitmap();
        if let Some(bitmap) = bitmap {
            let guard = bitmap.lock_irqsave();
            Self::current_tss().load_io_bitmap(&guard);
        }
        // Full revocation leaves the already invalidated TSS disabled.
        Self::current_tss().io_bitmap_pending = false;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_first_words_of_native_tss_pairs_are_selectors() {
        for bits in 0..=u16::MAX {
            let index = usize::from(bits >> 3);
            let slot = TssSlot::from_selector(bits);
            let valid = bits & 7 == 0
                && (TSS_GDT_BASE_INDEX..GDT_ENTRY_COUNT).contains(&index)
                && (index - TSS_GDT_BASE_INDEX).is_multiple_of(TSS_GDT_ENTRY_STRIDE);
            assert_eq!(slot.map(|s| s.index()), valid.then_some(index));
        }
    }
}
