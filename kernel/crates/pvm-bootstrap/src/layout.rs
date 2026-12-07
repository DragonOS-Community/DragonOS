use core::ops::Range;

use super::{
    range::{LinearRange, IMAGE_WINDOW_SIZE},
    relocs::ImageSegment,
};

const PAGE_SIZE: u64 = 4096;

#[repr(C)]
pub(super) struct BootImageLayout {
    pub(super) image_gpa: u64,
    pub(super) ro_gpa: u64,
    pub(super) rw_gpa: u64,
    pub(super) bss_gpa: u64,
    pub(super) end_gpa: u64,
    pub(super) link_bias: u64,
    pub(super) rela_start: u64,
    pub(super) rela_end: u64,
    pub(super) linked_entry: u64,
    pub(super) fixmap_pt_gpa: u64,
}

const _: () = assert!(size_of::<BootImageLayout>() == 10 * size_of::<u64>());

pub(super) struct ImagePlacement {
    pub(super) linked_base: u64,
    pub(super) runtime_base: u64,
    pub(super) runtime_entry: u64,
    pub(super) image: Range<u64>,
    pub(super) bss: Range<u64>,
    pub(super) segments: [ImageSegment; 3],
}

impl BootImageLayout {
    pub(super) fn place(&self, window: &LinearRange) -> Option<ImagePlacement> {
        if self.image_gpa == 0
            || self.image_gpa >= self.ro_gpa
            || self.ro_gpa >= self.rw_gpa
            || self.rw_gpa > self.bss_gpa
            || self.bss_gpa > self.end_gpa
            || self.rw_gpa == self.end_gpa
            || self.end_gpa >= IMAGE_WINDOW_SIZE
            || self.fixmap_pt_gpa < self.bss_gpa
            || !self.fixmap_pt_gpa.is_multiple_of(PAGE_SIZE)
            || self.fixmap_pt_gpa.checked_add(PAGE_SIZE)? > self.end_gpa
            || !(self.image_gpa | self.ro_gpa | self.rw_gpa | self.bss_gpa | self.end_gpa)
                .is_multiple_of(PAGE_SIZE)
        {
            return None;
        }

        let linked_base = self.link_bias.checked_add(self.image_gpa)?;
        self.link_bias.checked_add(self.end_gpa)?;
        let runtime_bias = window.end().checked_sub(IMAGE_WINDOW_SIZE)?;
        let runtime_base = runtime_bias.checked_add(self.image_gpa)?;
        if runtime_base < window.start() || runtime_bias.checked_add(self.end_gpa)? > window.end() {
            return None;
        }

        let ro_offset = (self.ro_gpa - self.image_gpa) as usize;
        let rw_offset = (self.rw_gpa - self.image_gpa) as usize;
        let end_offset = (self.end_gpa - self.image_gpa) as usize;
        let entry_offset = self.linked_entry.checked_sub(linked_base)?;
        if entry_offset >= ro_offset as u64 {
            return None;
        }
        Some(ImagePlacement {
            linked_base,
            runtime_base,
            runtime_entry: runtime_base + entry_offset,
            image: self.image_gpa..self.end_gpa,
            bss: self.bss_gpa..self.end_gpa,
            segments: [
                ImageSegment {
                    offset: 0..ro_offset,
                    allows_fixups: false,
                },
                ImageSegment {
                    offset: ro_offset..rw_offset,
                    allows_fixups: false,
                },
                ImageSegment {
                    offset: rw_offset..end_offset,
                    allows_fixups: true,
                },
            ],
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const LAYOUT: BootImageLayout = BootImageLayout {
        image_gpa: 0x1010000,
        ro_gpa: 0x1012000,
        rw_gpa: 0x1013000,
        bss_gpa: 0x1014000,
        end_gpa: 0x1015000,
        link_bias: 0xffff_ffff_8000_0000,
        rela_start: 0x1001100,
        rela_end: 0x1001118,
        linked_entry: 0xffff_ffff_8101_1234,
        fixmap_pt_gpa: 0x1014000,
    };

    #[test]
    fn selects_runtime_base_from_the_actual_window() {
        for (raw, expected) in [
            (0xffff_ffff_ffb3_ff93, 0xffff_d97f_8101_0000),
            (0xffff_ffff_ffa3_ff83, 0xffff_d17f_8101_0000),
        ] {
            let window = LinearRange::for_four_levels(raw, 1).unwrap();
            let placement = LAYOUT.place(&window).unwrap();
            assert_eq!(placement.linked_base, 0xffff_ffff_8101_0000);
            assert_eq!(placement.runtime_base, expected);
            assert_eq!(placement.runtime_entry, expected + 0x1234);
            assert_eq!(placement.image, 0x1010000..0x1015000);
            assert_eq!(placement.bss, 0x1014000..0x1015000);
            assert_eq!(placement.segments[0].offset, 0..0x2000);
            assert_eq!(placement.segments[1].offset, 0x2000..0x3000);
            assert_eq!(placement.segments[2].offset, 0x3000..0x5000);
            assert!(!placement.segments[0].allows_fixups);
            assert!(!placement.segments[1].allows_fixups);
            assert!(placement.segments[2].allows_fixups);
        }
    }

    #[test]
    fn rejects_invalid_segment_boundaries() {
        let window = LinearRange::for_four_levels(0xffff_ffff_ffb3_ff93, 1).unwrap();
        for invalid in [
            BootImageLayout {
                ro_gpa: LAYOUT.image_gpa,
                ..LAYOUT
            },
            BootImageLayout {
                rw_gpa: LAYOUT.rw_gpa + 1,
                ..LAYOUT
            },
            BootImageLayout {
                end_gpa: IMAGE_WINDOW_SIZE,
                ..LAYOUT
            },
            BootImageLayout {
                bss_gpa: LAYOUT.end_gpa + PAGE_SIZE,
                ..LAYOUT
            },
            BootImageLayout {
                linked_entry: LAYOUT.link_bias + LAYOUT.ro_gpa,
                ..LAYOUT
            },
            BootImageLayout {
                fixmap_pt_gpa: LAYOUT.end_gpa,
                ..LAYOUT
            },
        ] {
            assert!(invalid.place(&window).is_none());
        }
    }
}
