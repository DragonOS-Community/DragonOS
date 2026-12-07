use alloc::vec::Vec;
use system_error::SystemError;

use crate::{
    arch::{mm::LockedFrameAllocator, MMArch},
    libs::mutex::Mutex,
    mm::{
        allocator::page_frame::FrameAllocator,
        kernel_mapper::KernelMapper,
        page::{CreatedPageTable, EntryFlags},
        tlb::flush_tlb_kernel_range,
        MemoryManagementArch, PhysAddr, VirtAddr,
    },
};

#[cfg(all(target_arch = "x86_64", feature = "pvm"))]
mod pvm;

lazy_static! {
    /// Transaction-owned page tables that could not be reclaimed because another device mapping
    /// still used them. Serializes installation with teardown until stale walks are invalidated.
    static ref DEVICE_MAPPING_TRANSACTION: Mutex<Vec<CreatedPageTable>> = Mutex::new(Vec::new());
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct MappingSegment {
    vaddr: VirtAddr,
    paddr: PhysAddr,
    level: usize,
    size: usize,
}

fn supported_levels() -> Vec<usize> {
    #[cfg(all(target_arch = "x86_64", feature = "pvm"))]
    {
        alloc::vec![1, 0]
    }

    #[cfg(all(target_arch = "x86_64", not(feature = "pvm")))]
    {
        use raw_cpuid::CpuId;

        let mut levels = Vec::with_capacity(3);
        let has_1g = CpuId::new()
            .get_extended_processor_and_feature_identifiers()
            .is_some_and(|features| features.has_1gib_pages());
        if has_1g && MMArch::PAGE_LEVELS > 2 {
            levels.push(2);
        }
        if MMArch::PAGE_LEVELS > 1 {
            levels.push(1);
        }
        levels.push(0);
        levels
    }

    #[cfg(not(target_arch = "x86_64"))]
    {
        alloc::vec![0]
    }
}

fn level_size(level: usize) -> Option<usize> {
    let shift = level
        .checked_mul(MMArch::PAGE_ENTRY_SHIFT)?
        .checked_add(MMArch::PAGE_SHIFT)?;
    1usize.checked_shl(shift as u32)
}

/// Validate the complete linear interval before editing any shared page tables.
/// An existing parent table is a sharing guarantee, not permission to consume
/// another kernel VA allocator's reserved window.
#[cfg(not(all(target_arch = "x86_64", feature = "pvm")))]
pub(super) fn validate_range(
    paddr: PhysAddr,
    length: usize,
) -> Result<(VirtAddr, VirtAddr), SystemError> {
    if length == 0
        || !paddr.check_aligned(MMArch::PAGE_SIZE)
        || !length.is_multiple_of(MMArch::PAGE_SIZE)
    {
        return Err(SystemError::EINVAL);
    }
    paddr
        .data()
        .checked_add(length)
        .ok_or(SystemError::EOVERFLOW)?;
    let start = paddr
        .data()
        .checked_add(MMArch::PHYS_OFFSET)
        .ok_or(SystemError::EOVERFLOW)?;
    let end = start.checked_add(length).ok_or(SystemError::EOVERFLOW)?;
    let start = VirtAddr::new(start);
    let end = VirtAddr::new(end);
    if !MMArch::virt_is_valid(start) || !MMArch::virt_is_valid(end - 1) {
        return Err(SystemError::ERANGE);
    }
    let intersects = |low: VirtAddr, high: VirtAddr| start < high && end > low;
    if intersects(MMArch::MMIO_BASE, MMArch::MMIO_TOP)
        || intersects(MMArch::FIXMAP_START_VADDR, MMArch::FIXMAP_END_VADDR)
    {
        return Err(SystemError::ERANGE);
    }
    #[cfg(any(target_arch = "x86_64", target_arch = "riscv64"))]
    if crate::mm::vmalloc::overlaps(start, end) {
        return Err(SystemError::ERANGE);
    }
    // Keep architecture-specific exclusions and relocation rules authoritative.
    // A device-linear mapping must agree with that translation at both ends.
    let last = paddr + (length - 1);
    if unsafe { MMArch::phys_2_virt(paddr) } != Some(start)
        || unsafe { MMArch::phys_2_virt(last) } != Some(end - 1)
    {
        return Err(SystemError::ERANGE);
    }
    Ok((start, end))
}

/// RAII owner for a write-back device-memory mapping in the kernel linear address space.
#[derive(Debug)]
pub struct DeviceLinearMapping {
    pstart: PhysAddr,
    start: VirtAddr,
    end: VirtAddr,
    segments: Vec<MappingSegment>,
    created_tables: Vec<CreatedPageTable>,
    #[cfg(all(target_arch = "x86_64", feature = "pvm"))]
    backing: Option<pvm::Backing>,
}

impl DeviceLinearMapping {
    pub fn new(
        paddr: PhysAddr,
        length: usize,
        flags: EntryFlags<MMArch>,
    ) -> Result<Self, SystemError> {
        Self::new_with_contention(
            paddr,
            length,
            flags,
            || {},
            #[cfg(all(target_arch = "x86_64", feature = "pvm", feature = "mm_selftest"))]
            None,
        )
    }

    fn new_with_contention(
        paddr: PhysAddr,
        length: usize,
        flags: EntryFlags<MMArch>,
        on_contended: impl FnOnce(),
        #[cfg(all(target_arch = "x86_64", feature = "pvm", feature = "mm_selftest"))]
        mut fail: Option<&mut dyn FnMut(usize, VirtAddr) -> bool>,
    ) -> Result<Self, SystemError> {
        #[cfg(not(all(target_arch = "x86_64", feature = "pvm")))]
        let (vaddr, end) = validate_range(paddr, length)?;
        #[cfg(all(target_arch = "x86_64", feature = "pvm"))]
        let (vaddr, end, backing) = pvm::Backing::reserve(
            paddr,
            length,
            flags,
            #[cfg(feature = "mm_selftest")]
            fail.is_some(),
        )?;
        let mut mapping = Self {
            pstart: paddr,
            start: vaddr,
            end,
            segments: Vec::new(),
            created_tables: Vec::new(),
            #[cfg(all(target_arch = "x86_64", feature = "pvm"))]
            backing: Some(backing),
        };

        #[cfg(all(target_arch = "x86_64", feature = "pvm"))]
        {
            mapping
                .segments
                .try_reserve_exact(pvm::segment_count(vaddr, length))
                .map_err(|_| SystemError::ENOMEM)?;
            mapping
                .created_tables
                .try_reserve_exact(2)
                .map_err(|_| SystemError::ENOMEM)?;
        }
        let levels = supported_levels();
        let mut offset = 0usize;
        let transaction = DEVICE_MAPPING_TRANSACTION.try_lock().unwrap_or_else(|_| {
            on_contended();
            DEVICE_MAPPING_TRANSACTION.lock()
        });
        let mut kernel_mapper = KernelMapper::lock();
        let mapper = kernel_mapper
            .as_mut()
            .ok_or(SystemError::EAGAIN_OR_EWOULDBLOCK)?;
        if !unsafe { mapper.has_existing_top_level_subtrees(vaddr, mapping.end) } {
            return Err(SystemError::ERANGE);
        }
        while offset < length {
            #[cfg(all(target_arch = "x86_64", feature = "pvm", feature = "mm_selftest"))]
            if fail
                .as_mut()
                .is_some_and(|fail| fail(mapping.segments.len(), vaddr))
            {
                return Err(SystemError::ENOMEM);
            }
            let current_vaddr = vaddr + offset;
            let current_paddr = paddr + offset;
            let remaining = length - offset;
            let mut installed = None;
            for level in levels.iter().copied() {
                let Some(size) = level_size(level) else {
                    continue;
                };
                if size > remaining
                    || !current_vaddr.check_aligned(size)
                    || !current_paddr.check_aligned(size)
                {
                    continue;
                }
                let result = unsafe {
                    mapper.map_phys_at_level(
                        current_vaddr,
                        current_paddr,
                        level,
                        flags.set_page_global(false),
                        &mut mapping.created_tables,
                    )
                };
                if let Some(flush) = result {
                    unsafe { flush.ignore() };
                    installed = Some(MappingSegment {
                        vaddr: current_vaddr,
                        paddr: current_paddr,
                        level,
                        size,
                    });
                    break;
                }
                if cfg!(all(target_arch = "x86_64", feature = "pvm")) {
                    break;
                }
            }
            let Some(segment) = installed else {
                drop(kernel_mapper);
                drop(transaction);
                return Err(SystemError::EBUSY);
            };
            offset += segment.size;
            mapping.segments.push(segment);
        }
        drop(kernel_mapper);
        drop(transaction);
        Ok(mapping)
    }

    pub fn len(&self) -> usize {
        self.end.data() - self.start.data()
    }

    pub fn checked_paddr(&self, offset: usize, len: usize) -> Result<PhysAddr, SystemError> {
        let end = offset.checked_add(len).ok_or(SystemError::EOVERFLOW)?;
        if end > self.len() {
            return Err(SystemError::ERANGE);
        }
        self.pstart
            .data()
            .checked_add(offset)
            .map(PhysAddr::new)
            .ok_or(SystemError::EOVERFLOW)
    }

    pub fn checked_vaddr(&self, offset: usize, len: usize) -> Result<VirtAddr, SystemError> {
        let end = offset.checked_add(len).ok_or(SystemError::EOVERFLOW)?;
        if end > self.len() {
            return Err(SystemError::ERANGE);
        }
        self.start
            .data()
            .checked_add(offset)
            .map(VirtAddr::new)
            .ok_or(SystemError::EOVERFLOW)
    }

    fn reset(&mut self) {
        self.reset_with_flush(flush_tlb_kernel_range);
    }

    fn reset_with_flush(&mut self, flush: impl FnOnce(VirtAddr, VirtAddr, bool)) {
        if self.segments.is_empty() && self.created_tables.is_empty() {
            #[cfg(all(target_arch = "x86_64", feature = "pvm"))]
            drop(self.backing.take());
            return;
        }
        // Serialize the complete clear/detach -> shootdown -> free transaction. Otherwise another
        // teardown could observe a deferred table as empty and free it before this mapping's
        // remote TLB entries have been invalidated.
        let transaction = DEVICE_MAPPING_TRANSACTION.lock();
        #[cfg(not(all(target_arch = "x86_64", feature = "pvm")))]
        let mut transaction = transaction;
        #[cfg(not(all(target_arch = "x86_64", feature = "pvm")))]
        let tables = {
            transaction.append(&mut self.created_tables);
            &mut *transaction
        };
        #[cfg(all(target_arch = "x86_64", feature = "pvm"))]
        let tables = &mut self.created_tables;
        let detached_start = {
            let mut kernel_mapper = KernelMapper::lock();
            let mapper = kernel_mapper
                .as_mut()
                .expect("device mapping reset while KernelMapper is recursively locked");
            for segment in self.segments.iter().rev() {
                let cleared =
                    unsafe { mapper.clear_mapping_at_level(segment.vaddr, segment.level) };
                assert_eq!(
                    cleared.map(|(paddr, _)| paddr),
                    Some(segment.paddr),
                    "device mapping ownership changed before reset"
                );
            }
            unsafe { mapper.detach_created_kernel_tables(tables) }
        };
        #[cfg(all(target_arch = "x86_64", feature = "pvm"))]
        assert_eq!(
            detached_start, 0,
            "exclusive device VA retained a leaf table"
        );
        flush(self.start, self.end, detached_start < tables.len());
        for owned in tables.drain(detached_start..) {
            unsafe { LockedFrameAllocator.free_one(owned.child_frame()) };
        }
        self.segments.clear();
        drop(transaction);
        #[cfg(all(target_arch = "x86_64", feature = "pvm"))]
        drop(self.backing.take());
    }
}

impl Drop for DeviceLinearMapping {
    fn drop(&mut self) {
        self.reset();
    }
}

#[cfg(test)]
mod tests {
    use super::level_size;

    #[test]
    fn x86_page_table_levels_have_expected_sizes() {
        assert_eq!(level_size(0), Some(4 * 1024));
        assert_eq!(level_size(1), Some(2 * 1024 * 1024));
        assert_eq!(level_size(2), Some(1024 * 1024 * 1024));
    }
}

#[cfg(all(feature = "mm_selftest", target_arch = "x86_64", not(feature = "pvm")))]
pub(super) mod selftest;

#[cfg(all(target_arch = "x86_64", feature = "pvm", feature = "mm_selftest"))]
pub(crate) use pvm::selftest_report;
