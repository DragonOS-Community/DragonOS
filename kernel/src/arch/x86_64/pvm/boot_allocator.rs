use core::ops::Range;

use super::direct_map::ArenaFrames;

#[cfg(not(test))]
use crate::mm::{
    allocator::{
        buddy::BuddyBootSource,
        page_frame::{PageFrameCount, PageFrameUsage},
    },
    memblock::{mem_block_manager, MemoryAreaAttr},
    PhysAddr, PhysMemoryArea,
};

pub(super) struct BootFrames(ArenaFrames);

impl BootFrames {
    pub(super) fn new(arena: Range<u64>) -> Option<Self> {
        Some(Self(ArenaFrames::new(arena)?))
    }

    fn allocate_pages(&mut self, pages: u64) -> Option<u64> {
        self.0.take_pages(pages)
    }

    pub(super) fn consumed(&self) -> Range<u64> {
        self.0.consumed()
    }

    fn unconsumed(&self, range: Range<u64>) -> impl Iterator<Item = Range<u64>> {
        let consumed = self.consumed();
        let low = range.start..range.end.min(consumed.start);
        let high = range.start.max(consumed.end)..range.end;
        [low, high].into_iter().filter(|area| !area.is_empty())
    }
}

#[cfg(not(test))]
impl BuddyBootSource for BootFrames {
    unsafe fn usage(&self) -> PageFrameUsage {
        let total = mem_block_manager()
            .to_iter_available()
            .map(|area| area.size / super::boot_reader::PAGE_SIZE)
            .sum();
        let consumed = self.consumed();
        let used = (consumed.end - consumed.start) as usize / super::boot_reader::PAGE_SIZE;
        PageFrameUsage::new(PageFrameCount::new(used), PageFrameCount::new(total))
    }

    unsafe fn allocate_exact(&mut self, count: PageFrameCount) -> Option<PhysAddr> {
        self.allocate_pages(count.data() as u64)
            .map(|physical| PhysAddr::new(physical as usize))
    }

    fn remaining(&self, areas: &mut [PhysMemoryArea]) -> Option<(usize, usize)> {
        let mut count = 0;
        for area in mem_block_manager().to_iter_available() {
            let start = area.base.data() as u64;
            for range in self.unconsumed(start..start.checked_add(area.size as u64)?) {
                *areas.get_mut(count)? = PhysMemoryArea::new(
                    PhysAddr::new(range.start as usize),
                    (range.end - range.start) as usize,
                    MemoryAreaAttr::empty(),
                );
                count += 1;
            }
        }
        (count != 0).then_some((count, 0))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn removes_only_consumed_frames_from_buddy_inventory() {
        let mut frames = BootFrames::new(0x8000..0xc000).unwrap();
        assert_eq!(frames.allocate_pages(2), Some(0x8000));
        let remain = |range| frames.unconsumed(range).collect::<Vec<_>>();
        assert_eq!(remain(0x1000..0x2000), [0x1000..0x2000]);
        assert_eq!(remain(0x7000..0xd000), [0x7000..0x8000, 0xa000..0xd000]);
        assert_eq!(remain(0x8000..0xa000), []);
        assert_eq!(remain(0xb000..0xf000), [0xb000..0xf000]);
    }

    #[test]
    fn exhaustion_and_overflow_preserve_the_cursor() {
        let mut frames = BootFrames::new(0x8000..0xb000).unwrap();
        assert_eq!(frames.allocate_pages(0), None);
        assert_eq!(frames.allocate_pages(u64::MAX), None);
        assert_eq!(frames.allocate_pages(4), None);
        assert_eq!(frames.consumed(), 0x8000..0x8000);
        assert_eq!(frames.allocate_pages(3), Some(0x8000));
        assert_eq!(frames.allocate_pages(1), None);
        assert_eq!(frames.consumed(), 0x8000..0xb000);
    }
}
