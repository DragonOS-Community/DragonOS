//! TSS pages for the PVM host's implicit reads of the guest I/O bitmap.
use alloc::sync::Arc;
use core::{
    ptr::{addr_of, addr_of_mut},
    sync::atomic::{AtomicU64, Ordering},
};

use x86::{
    dtables::{lgdt, DescriptorTablePointer},
    segmentation::SegmentSelector,
    Ring,
};

use crate::{
    arch::{
        mm::{LockedFrameAllocator, PageMapper},
        process::{
            io_bitmap::TaskIoBitmap,
            table::{load_task_register, DragonOsTss},
        },
        MMArch,
    },
    libs::spinlock::SpinLock,
    mm::{
        page::{EntryFlags, PageEntry, PageTable},
        percpu::PerCpu,
        MemoryManagementArch, PageTableKind, PhysAddr, VirtAddr,
    },
};

const CPUS: usize = PerCpu::MAX_CPU_NUM as usize;
const TSS_SELECTOR_INDEX: usize = 7;
const _: () = {
    assert!(align_of::<DragonOsTss>() == MMArch::PAGE_SIZE);
    assert!(size_of::<DragonOsTss>().is_multiple_of(MMArch::PAGE_SIZE));
};

// These objects occupy whole pages. No kernel stack is installed in these
// virtual TSSs; only supervisor code updates their permission bitmaps.
static mut TSS: [DragonOsTss; CPUS] = [DragonOsTss::new(); CPUS];

const GDT: [u64; 9] = [
    0,
    0x00af_9b00_0000_ffff, // kernel 64-bit code
    0x00cf_9300_0000_ffff, // kernel data
    0,
    0,
    0x00cf_f300_0000_ffff, // user data
    0x00af_fb00_0000_ffff, // user 64-bit code
    0,
    0,
];
// The host sets the descriptor busy bit on LTR. Each vCPU owns its GDT;
// neither the table nor any unrelated image page is mapped in the user root.
static mut GDTS: [[u64; GDT.len()]; CPUS] = [GDT; CPUS];
static USER_ROOT_ENTRY: AtomicU64 = AtomicU64::new(0);

fn first_tss_address() -> usize {
    addr_of!(TSS) as usize
}

fn slot_for(va: usize) -> usize {
    let shift = MMArch::PAGE_SHIFT + (MMArch::PAGE_LEVELS - 1) * MMArch::PAGE_ENTRY_SHIFT;
    (va >> shift) & MMArch::PAGE_ENTRY_MASK
}

/// Install the only borrowed high subtree of PVM user roots. Its lifetime is
/// the boot lifetime, independent of process-owned page-table frames.
pub(super) unsafe fn publish_user_subtree(root: u64) -> Option<()> {
    let start = first_tss_address();
    let end = start.checked_add(size_of::<[DragonOsTss; CPUS]>())?;
    let slot = slot_for(start);
    if !start.is_multiple_of(MMArch::PAGE_SIZE)
        || !end.is_multiple_of(MMArch::PAGE_SIZE)
        || slot < MMArch::PAGE_KERNEL_INDEX
        || slot != slot_for(end - 1)
    {
        return None;
    }

    let mut mapper = PageMapper::new(
        PageTableKind::User,
        PhysAddr::new(root as usize),
        LockedFrameAllocator,
    );
    if !mapper.table().entry(slot)?.empty() {
        return None;
    }
    let flags = EntryFlags::new()
        .set_user(false)
        .set_write(false)
        .set_execute(false);
    for address in (start..end).step_by(MMArch::PAGE_SIZE) {
        let virtual_address = VirtAddr::new(address);
        let physical = MMArch::virt_2_phys(virtual_address)?;
        // The bootstrap user root has never been entered and the subtree is
        // still unpublished, so it cannot have cached these translations.
        mapper.map_phys(virtual_address, physical, flags)?.ignore();
    }
    let entry = mapper.table().entry(slot)?;
    USER_ROOT_ENTRY
        .compare_exchange(0, entry.data() as u64, Ordering::Release, Ordering::Relaxed)
        .ok()?;
    Some(())
}

pub(in crate::arch::x86_64) unsafe fn install_user_subtree(user: &PageTable<MMArch>) {
    let entry = USER_ROOT_ENTRY.load(Ordering::Acquire) as usize;
    assert_ne!(entry, 0, "PVM I/O-permission subtree not initialized");
    user.set_entry(slot_for(first_tss_address()), PageEntry::from_usize(entry))
        .expect("valid PVM I/O-permission slot");
}

#[cfg(feature = "mm_selftest")]
pub(crate) fn expected_user_high(slot: usize, entry: PageEntry<MMArch>) -> bool {
    if slot != slot_for(first_tss_address()) {
        return entry.empty();
    }
    let mask = !MMArch::ENTRY_FLAG_ACCESSED;
    let expected = USER_ROOT_ENTRY.load(Ordering::Acquire) as usize;
    expected != 0 && entry.data() & mask == expected & mask
}

#[cfg(feature = "mm_selftest")]
pub(crate) fn user_io_page_count(root: PhysAddr) -> Option<usize> {
    use core::ops::Range;

    unsafe fn count_leaves(
        table: PageTable<MMArch>,
        base: usize,
        extent: &Range<usize>,
    ) -> Option<usize> {
        let level = table.level();
        let span = MMArch::PAGE_SIZE << (level * MMArch::PAGE_ENTRY_SHIFT);
        let mut leaves = 0;
        for slot in 0..MMArch::PAGE_ENTRY_NUM {
            let entry = table.entry(slot)?;
            if entry.empty() {
                continue;
            }
            let address = base + slot * span;
            let flags = entry.flags();
            if !flags.present() || flags.has_user() {
                return None;
            }
            if MMArch::entry_is_leaf(level, flags.data()) {
                if level != 0
                    || flags.has_write()
                    || flags.has_execute()
                    || !extent.contains(&address)
                    || entry.address().ok() != MMArch::virt_2_phys(VirtAddr::new(address))
                {
                    return None;
                }
                leaves += 1;
            } else {
                leaves += count_leaves(table.next_level_table(slot)?, address, extent)?;
            }
        }
        Some(leaves)
    }

    let start = first_tss_address();
    let end = start + size_of::<[DragonOsTss; CPUS]>();
    let top = MMArch::PAGE_LEVELS - 1;
    let span = MMArch::PAGE_SIZE << (top * MMArch::PAGE_ENTRY_SHIFT);
    let root_table = unsafe { PageTable::<MMArch>::new(VirtAddr::new(0), root, top) };
    let subtree = unsafe { root_table.next_level_table(slot_for(start)) }?;
    let leaves = unsafe { count_leaves(subtree, start & !(span - 1), &(start..end)) }?;
    (leaves == (end - start) / MMArch::PAGE_SIZE).then_some(leaves)
}

unsafe fn tss(cpu: usize) -> *mut DragonOsTss {
    assert!(cpu < CPUS);
    addr_of_mut!(TSS).cast::<DragonOsTss>().add(cpu)
}

/// Called once on each vCPU in its supervisor root with virtual IRQs masked.
pub(super) unsafe fn bind_virtual_tr() {
    let cpu = super::vcpu::current_cpu_id() as usize;
    let tss = tss(cpu);
    let gdt = addr_of_mut!(GDTS).cast::<[u64; GDT.len()]>().add(cpu);
    let [low, high] = DragonOsTss::descriptor(tss as u64);
    (*gdt)[TSS_SELECTOR_INDEX] = low;
    (*gdt)[TSS_SELECTOR_INDEX + 1] = high;
    let pointer = DescriptorTablePointer::<u64> {
        base: gdt.cast::<u64>(),
        limit: (size_of::<[u64; GDT.len()]>() - 1) as u16,
    };
    lgdt(&pointer);
    load_task_register(SegmentSelector::new(TSS_SELECTOR_INDEX as u16, Ring::Ring0));
}

/// Caller keeps virtual IRQs masked through the return to user mode.
pub(super) unsafe fn refresh_bitmap(bitmap: Option<Arc<SpinLock<TaskIoBitmap>>>) {
    let tss = &mut *tss(super::vcpu::current_cpu_id() as usize);
    if let Some(bitmap) = bitmap {
        tss.load_io_bitmap(&bitmap.lock_irqsave());
    } else {
        tss.invalidate_io_bitmap();
    }
}
