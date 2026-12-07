use core::ops::Range;

use super::range::{LinearRange, IMAGE_WINDOW_SIZE};

const GIB: u64 = 1 << 30;
const PAGE_SIZE: u64 = 1 << 12;
const FIXMAP_SIZE: u64 = 16 << 20;
const MMIO_SIZE: u64 = GIB;
const VMALLOC_SIZE: u64 = 128 * GIB;

#[derive(Clone, Debug, Eq, PartialEq)]
pub(super) struct RuntimeLayout {
    pub(super) direct: Range<u64>,
    pub(super) fixmap: Range<u64>,
    pub(super) vmalloc: Range<u64>,
    pub(super) mmio: Range<u64>,
    image: Range<u64>,
    image_gpa: u64,
}

impl RuntimeLayout {
    pub(super) fn new(window: &LinearRange, image: Range<u64>, image_gpa: u64) -> Option<Self> {
        let image_bias = window.end().checked_sub(IMAGE_WINDOW_SIZE)?;
        let mmio_base = image_bias.checked_sub(MMIO_SIZE)?;
        let vmalloc_base = mmio_base.checked_sub(VMALLOC_SIZE)?;
        let fixmap_base = vmalloc_base.checked_sub(FIXMAP_SIZE)?;
        if fixmap_base <= window.start()
            || image_gpa == 0
            || !(image_gpa | image.start | image.end).is_multiple_of(PAGE_SIZE)
            || image.start != image_bias.checked_add(image_gpa)?
            || image.end <= image.start
            || image.end >= window.end()
        {
            return None;
        }

        Some(Self {
            direct: window.start()..fixmap_base,
            fixmap: fixmap_base..vmalloc_base,
            vmalloc: vmalloc_base..mmio_base,
            mmio: mmio_base..image_bias,
            image,
            image_gpa,
        })
    }

    pub(super) fn image_gpa(&self, address: u64, bytes: u64) -> Option<u64> {
        if bytes == 0
            || !self.image.contains(&address)
            || address.checked_add(bytes)? > self.image.end
        {
            return None;
        }
        self.image_gpa.checked_add(address - self.image.start)
    }
}

pub(super) struct RuntimeMemory<const N: usize> {
    pub(super) layout: RuntimeLayout,
    ram: [Range<u64>; N],
    count: usize,
}

impl<const N: usize> RuntimeMemory<N> {
    #[cfg(test)]
    pub(super) fn new(
        layout: RuntimeLayout,
        ranges: impl Iterator<Item = Range<u64>>,
    ) -> Option<Self> {
        let mut memory = Self {
            layout,
            ram: [const { 0..0 }; N],
            count: 0,
        };
        memory.populate(ranges)?;
        Some(memory)
    }

    /// # Safety
    /// The caller supplies aligned, writable storage exclusively owned for initialization.
    pub(super) unsafe fn init_in_place(
        storage: *mut Self,
        layout: RuntimeLayout,
        ranges: impl Iterator<Item = Range<u64>>,
    ) -> Option<()> {
        core::ptr::addr_of_mut!((*storage).layout).write(layout);
        let ram = core::ptr::addr_of_mut!((*storage).ram).cast::<Range<u64>>();
        for index in 0..N {
            ram.add(index).write(0..0);
        }
        core::ptr::addr_of_mut!((*storage).count).write(0);
        (*storage).populate(ranges)
    }

    fn populate(&mut self, ranges: impl Iterator<Item = Range<u64>>) -> Option<()> {
        let mut last_end = 0;
        let image_end = self.layout.image_gpa + (self.layout.image.end - self.layout.image.start);
        for range in ranges {
            if range.start < last_end
                || range.is_empty()
                || range.end > self.layout.direct.end - self.layout.direct.start
                || !(range.start | range.end).is_multiple_of(PAGE_SIZE)
                || (range.start < image_end && self.layout.image_gpa < range.end)
            {
                return None;
            }
            last_end = range.end;
            *self.ram.get_mut(self.count)? = range;
            self.count += 1;
        }
        (self.count != 0).then_some(())
    }

    pub(super) fn ram(&self) -> &[Range<u64>] {
        &self.ram[..self.count]
    }

    fn mapped_ram(&self, gpa: u64) -> bool {
        let index = self.ram().partition_point(|range| range.end <= gpa);
        self.ram()
            .get(index)
            .is_some_and(|range| range.contains(&gpa))
    }

    pub(super) fn overlaps_ram_or_image(&self, extent: &Range<u64>) -> bool {
        if extent.is_empty() {
            return false;
        }
        let image_end = self.layout.image_gpa + (self.layout.image.end - self.layout.image.start);
        if extent.start < image_end && self.layout.image_gpa < extent.end {
            return true;
        }
        let index = self
            .ram()
            .partition_point(|range| range.end <= extent.start);
        self.ram()
            .get(index)
            .is_some_and(|range| range.start < extent.end)
    }

    pub(super) fn phys_to_virt(&self, gpa: u64) -> Option<u64> {
        let image_offset = gpa.checked_sub(self.layout.image_gpa);
        if let Some(offset) =
            image_offset.filter(|offset| *offset < self.layout.image.end - self.layout.image.start)
        {
            return Some(self.layout.image.start + offset);
        }
        self.mapped_ram(gpa).then(|| self.layout.direct.start + gpa)
    }

    pub(super) fn virt_to_phys(&self, address: u64) -> Option<u64> {
        if self.layout.direct.contains(&address) {
            let gpa = address - self.layout.direct.start;
            return self.mapped_ram(gpa).then_some(gpa);
        }
        self.layout.image_gpa(address, 1)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const IMAGE_GPA: u64 = 0x129_0000;
    const IMAGE_SIZE: u64 = 0x100_0000;

    fn image(window: &LinearRange) -> Range<u64> {
        let start = window.end() - IMAGE_WINDOW_SIZE + IMAGE_GPA;
        start..start + IMAGE_SIZE
    }

    #[test]
    fn runtime_windows_stay_disjoint_with_as_little_as_one_slot() {
        for msr in [0xffff_ffff_ffb3_ff93, 0xffff_ffff_ffff_fffe] {
            let window = LinearRange::for_four_levels(msr, 1).unwrap();
            let layout = RuntimeLayout::new(&window, image(&window), IMAGE_GPA).unwrap();
            assert_eq!(layout.direct.start, window.start());
            assert!(layout.direct.end > layout.direct.start);
            assert_eq!(layout.direct.end, layout.fixmap.start);
            assert_eq!(layout.fixmap.end, layout.vmalloc.start);
            assert_eq!(layout.vmalloc.end, layout.mmio.start);
            assert!(layout.mmio.end <= layout.image.start);
            assert_eq!(layout.fixmap.end - layout.fixmap.start, FIXMAP_SIZE);
            assert_eq!(layout.vmalloc.end - layout.vmalloc.start, VMALLOC_SIZE);
            assert_eq!(layout.mmio.end - layout.mmio.start, MMIO_SIZE);
            assert!(layout.vmalloc.start.is_multiple_of(GIB));
            assert!(layout.mmio.start.is_multiple_of(GIB));
        }
    }

    #[test]
    fn converts_only_a_complete_interval_in_the_image() {
        let window = LinearRange::for_four_levels(0xffff_ffff_ffb3_ff93, 1).unwrap();
        let image = image(&window);
        let layout = RuntimeLayout::new(&window, image.clone(), IMAGE_GPA).unwrap();
        assert_eq!(layout.image_gpa(image.start, PAGE_SIZE), Some(IMAGE_GPA));
        assert_eq!(
            layout.image_gpa(image.end - PAGE_SIZE, PAGE_SIZE),
            Some(IMAGE_GPA + IMAGE_SIZE - PAGE_SIZE)
        );
        assert_eq!(layout.image_gpa(image.end - PAGE_SIZE, PAGE_SIZE + 1), None);
        assert_eq!(layout.image_gpa(image.end, 1), None);
        assert_eq!(layout.image_gpa(image.start, 0), None);
        assert_eq!(layout.image_gpa(image.start, u64::MAX), None);
        assert_eq!(layout.image_gpa(layout.direct.start, PAGE_SIZE), None);
    }

    #[test]
    fn rejects_inconsistent_image_placement() {
        let window = LinearRange::for_four_levels(0xffff_ffff_ffb3_ff93, 1).unwrap();
        let image = image(&window);
        assert!(RuntimeLayout::new(&window, image.clone(), IMAGE_GPA + PAGE_SIZE).is_none());
        assert!(RuntimeLayout::new(&window, image.start..window.end(), IMAGE_GPA).is_none());
        assert!(RuntimeLayout::new(&window, image.start..image.end - 1, IMAGE_GPA).is_none());
    }

    #[test]
    fn translates_only_installed_ram_and_image_aliases() {
        let window = LinearRange::for_four_levels(0xffff_ffff_ffb3_ff93, 1).unwrap();
        let image = image(&window);
        let layout = RuntimeLayout::new(&window, image.clone(), IMAGE_GPA).unwrap();
        let memory =
            RuntimeMemory::<2>::new(layout, [0x1000..0x2000, 0x3000..0x5000].into_iter()).unwrap();
        let direct = memory.layout.direct.start;
        for gpa in [0x1000, 0x1fff, 0x3000, 0x4fff] {
            assert_eq!(memory.phys_to_virt(gpa), Some(direct + gpa));
            assert_eq!(memory.virt_to_phys(direct + gpa), Some(gpa));
        }
        for gpa in [0, 0x2000, 0x5000] {
            assert_eq!(memory.phys_to_virt(gpa), None);
            assert_eq!(memory.virt_to_phys(direct + gpa), None);
        }
        assert_eq!(memory.phys_to_virt(IMAGE_GPA), Some(image.start));
        assert_eq!(memory.virt_to_phys(image.start), Some(IMAGE_GPA));
        assert_eq!(memory.virt_to_phys(direct + IMAGE_GPA), None);
        assert_eq!(memory.virt_to_phys(image.end), None);
        for address in [
            memory.layout.fixmap.start,
            memory.layout.vmalloc.start,
            memory.layout.mmio.start,
        ] {
            assert_eq!(memory.virt_to_phys(address), None);
        }
    }

    #[test]
    fn checks_complete_external_device_extent() {
        let window = LinearRange::for_four_levels(0xffff_ffff_ffb3_ff93, 1).unwrap();
        let layout = RuntimeLayout::new(&window, image(&window), IMAGE_GPA).unwrap();
        let memory =
            RuntimeMemory::<2>::new(layout, [0x1000..0x2000, 0x3000..0x5000].into_iter()).unwrap();
        assert!(!memory.overlaps_ram_or_image(&(0x2000..0x3000)));
        assert!(memory.overlaps_ram_or_image(&(0..0x3000)));
        assert!(memory.overlaps_ram_or_image(&(0x2000..0x6000)));
        assert!(memory
            .overlaps_ram_or_image(&(IMAGE_GPA - PAGE_SIZE..IMAGE_GPA + IMAGE_SIZE + PAGE_SIZE)));
        assert!(!memory.overlaps_ram_or_image(&(IMAGE_GPA - PAGE_SIZE..IMAGE_GPA)));
    }
}
