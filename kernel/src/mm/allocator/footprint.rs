//! Allocation slots used by the kernel's size-class and buddy allocators.

use core::alloc::Layout;

use slabmalloc::ZoneAllocator;

use crate::{arch::MMArch, mm::MemoryManagementArch};

#[inline]
pub(crate) fn uses_buddy(layout: Layout) -> bool {
    // A slab slot cannot satisfy alignments beyond its largest size class.
    layout.size() > 2048 || layout.align() > 2048
}

/// A valid Layout cannot exceed isize::MAX, so rounding its size to a page
/// power of two still fits usize. Keep allocation and admission on this rule.
pub(super) fn buddy_frame_count(layout: Layout) -> usize {
    layout
        .size()
        .max(layout.align())
        .div_ceil(MMArch::PAGE_SIZE)
        .next_power_of_two()
}

/// Bytes reserved by the explicit physical/local allocator for this layout.
/// Default heap owners must use heap's fixed plan or actual footprint: their
/// large allocation may instead have virtually mapped backing.
///
/// Zero-sized owned values have no allocation. This is not the contract of
/// calling the global allocator directly with a zero-sized layout. It reports
/// slot size only, including required alignment but not shared slab-page overhead.
pub(crate) fn allocation_footprint(layout: Layout) -> u64 {
    if layout.size() == 0 {
        return 0;
    }
    if uses_buddy(layout) {
        (buddy_frame_count(layout) * MMArch::PAGE_SIZE) as u64
    } else {
        ZoneAllocator::allocation_size(layout).expect("small allocator layout has a size class")
            as u64
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn footprint_matches_size_classes_and_buddy_runs() {
        for (size, expected) in [
            (0, 0),
            (1, 8),
            (8, 8),
            (9, 16),
            (16, 16),
            (17, 32),
            (33, 64),
            (65, 128),
            (128, 128),
            (129, 176),
            (176, 176),
            (177, 208),
            (208, 208),
            (209, 256),
            (257, 320),
            (320, 320),
            (321, 512),
            (513, 1024),
            (1024, 1024),
            (1025, 1280),
            (1280, 1280),
            (1281, 2048),
            (2048, 2048),
            (2049, 4096),
            (4096, 4096),
            (4097, 8192),
            (8193, 16384),
        ] {
            let layout = Layout::from_size_align(size, 1).unwrap();
            assert_eq!(allocation_footprint(layout), expected);
            assert_eq!(uses_buddy(layout), size > 2048);
            if uses_buddy(layout) {
                assert_eq!(
                    allocation_footprint(layout),
                    (buddy_frame_count(layout) * MMArch::PAGE_SIZE) as u64
                );
            }
        }
    }

    #[test]
    fn alignment_selects_and_sizes_physical_storage() {
        for (align, bytes) in [(8, 176), (16, 176), (32, 256), (512, 256)] {
            let layout = Layout::from_size_align(176, align).unwrap();
            assert_eq!(allocation_footprint(layout), bytes);
        }
        for (align, bytes) in [(16, 208), (32, 256), (256, 256), (512, 256)] {
            let layout = Layout::from_size_align(208, align).unwrap();
            assert_eq!(allocation_footprint(layout), bytes);
        }
        for (align, bytes) in [(8, 320), (64, 320), (128, 512), (512, 512)] {
            let layout = Layout::from_size_align(304, align).unwrap();
            assert_eq!(allocation_footprint(layout), bytes);
        }
        for (align, bytes) in [
            (8, 1280),
            (256, 1280),
            (512, 2048),
            (1024, 2048),
            (2048, 2048),
            (4096, 4096),
        ] {
            let layout = Layout::from_size_align(1112, align).unwrap();
            assert_eq!(allocation_footprint(layout), bytes);
        }
        for (size, align, bytes) in [(1, 4096, 4096), (1, 16384, 16384), (4097, 32768, 32768)] {
            let layout = Layout::from_size_align(size, align).unwrap();
            assert!(uses_buddy(layout));
            assert_eq!(allocation_footprint(layout), bytes);
        }
        assert_eq!(
            allocation_footprint(Layout::from_size_align(0, 8192).unwrap()),
            0
        );
    }

    #[test]
    fn largest_valid_layout_remains_representable() {
        let layout = Layout::from_size_align(isize::MAX as usize, 1).unwrap();
        assert_eq!(allocation_footprint(layout), 1_u64 << (usize::BITS - 1));
    }
}
