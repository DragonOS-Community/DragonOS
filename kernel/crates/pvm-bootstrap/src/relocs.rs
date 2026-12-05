use core::ops::Range;

const R_X86_64_RELATIVE: u64 = 8;
const POINTER_BYTES: usize = size_of::<u64>();

#[repr(C)]
pub(super) struct Rela {
    offset: u64,
    info: u64,
    addend: i64,
}

pub(super) struct ImageSegment {
    pub(super) offset: Range<usize>,
    pub(super) allows_fixups: bool,
}

#[derive(Debug, Eq, PartialEq)]
pub(super) enum RelocationError {
    InvalidSegments,
    UnsupportedRecord,
    TargetOutOfImage,
    AddendOutOfImage,
    VirtualAddressOverflow,
}

pub(super) fn relocate(
    image: &mut [u8],
    linked_base: u64,
    runtime_base: u64,
    segments: &[ImageSegment],
    records: &[Rela],
) -> Result<(), RelocationError> {
    let image_size = image.len() as u64;
    runtime_base
        .checked_add(image_size)
        .ok_or(RelocationError::VirtualAddressOverflow)?;

    let mut previous_end = 0;
    for segment in segments {
        if segment.offset.start < previous_end
            || segment.offset.is_empty()
            || segment.offset.end > image.len()
        {
            return Err(RelocationError::InvalidSegments);
        }
        previous_end = segment.offset.end;
    }

    for record in records {
        if record.info != R_X86_64_RELATIVE {
            return Err(RelocationError::UnsupportedRecord);
        }
        let target = record
            .offset
            .checked_sub(linked_base)
            .and_then(|offset| usize::try_from(offset).ok())
            .ok_or(RelocationError::TargetOutOfImage)?;
        let target_end = target
            .checked_add(POINTER_BYTES)
            .ok_or(RelocationError::TargetOutOfImage)?;
        if !segments.iter().any(|segment| {
            segment.allows_fixups
                && segment.offset.contains(&target)
                && target_end <= segment.offset.end
        }) {
            return Err(RelocationError::TargetOutOfImage);
        }
        let addend = (record.addend as u64)
            .checked_sub(linked_base)
            .and_then(|offset| usize::try_from(offset).ok())
            .ok_or(RelocationError::AddendOutOfImage)?;
        if !segments
            .iter()
            .any(|segment| segment.offset.contains(&addend) || addend == segment.offset.end)
        {
            return Err(RelocationError::AddendOutOfImage);
        }
    }

    for record in records {
        let target = (record.offset - linked_base) as usize;
        let runtime_value = runtime_base + ((record.addend as u64) - linked_base);
        image[target..target + POINTER_BYTES].copy_from_slice(&runtime_value.to_le_bytes());
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{relocate, ImageSegment, Range, Rela, RelocationError, R_X86_64_RELATIVE};

    const FLAT_IMAGE: [ImageSegment; 1] = [ImageSegment {
        offset: 0..32,
        allows_fixups: true,
    }];

    fn relative(offset: u64, addend: u64) -> Rela {
        Rela {
            offset,
            info: R_X86_64_RELATIVE,
            addend: addend as i64,
        }
    }

    #[test]
    fn handles_unaligned_targets_and_end_symbol_at_two_slides() {
        let linked = 0x0020_0000;
        let mut image = [0xaa; 32];
        let records = [
            relative(linked + 3, linked + 1),
            relative(linked + 24, linked + 32),
        ];
        for runtime in [0xffff_c980_0000_0000, 0xffff_d97f_8100_0000u64] {
            relocate(&mut image, linked, runtime, &FLAT_IMAGE, &records).unwrap();
            assert_eq!(&image[3..11], &(runtime + 1).to_le_bytes());
            assert_eq!(&image[24..], &(runtime + 32).to_le_bytes());
            assert_eq!(image[11], 0xaa);
        }
    }

    #[test]
    fn rejects_unsupported_type_and_symbol_without_writing() {
        for info in [1, (1 << 32) | R_X86_64_RELATIVE] {
            let mut image = [0xaa; 32];
            let unsupported = Rela {
                info,
                ..relative(8, 3)
            };
            assert_eq!(
                relocate(
                    &mut image,
                    0,
                    0x2000,
                    &FLAT_IMAGE,
                    &[relative(0, 1), unsupported],
                ),
                Err(RelocationError::UnsupportedRecord)
            );
            assert_eq!(image, [0xaa; 32]);
        }
    }

    #[test]
    fn rejects_wrapping_and_out_of_image_addresses() {
        let mut image = [0xaa; 32];
        for record in [relative(0xfff, 0x1000), relative(0x1019, 0x1000)] {
            assert_eq!(
                relocate(&mut image, 0x1000, 0x2000, &FLAT_IMAGE, &[record]),
                Err(RelocationError::TargetOutOfImage)
            );
        }
        for addend in [0xfff, 0x1021] {
            assert_eq!(
                relocate(
                    &mut image,
                    0x1000,
                    0x2000,
                    &FLAT_IMAGE,
                    &[relative(0x1000, addend)],
                ),
                Err(RelocationError::AddendOutOfImage)
            );
        }
        assert_eq!(
            relocate(&mut image, 0x1000, u64::MAX, &FLAT_IMAGE, &[]),
            Err(RelocationError::VirtualAddressOverflow)
        );
        assert_eq!(image, [0xaa; 32]);
    }

    #[test]
    fn stays_inside_mapped_segments_without_rewriting_code() {
        let mut image = [0xaa; 64];
        let segments = [
            ImageSegment {
                offset: 0..16,
                allows_fixups: false,
            },
            ImageSegment {
                offset: 32..48,
                allows_fixups: true,
            },
            ImageSegment {
                offset: 48..64,
                allows_fixups: true,
            },
        ];
        for record in [relative(0, 32), relative(16, 32), relative(44, 1)] {
            assert_eq!(
                relocate(&mut image, 0, 0x2000, &segments, &[relative(32, 1), record]),
                Err(RelocationError::TargetOutOfImage)
            );
        }
        assert_eq!(
            relocate(&mut image, 0, 0x2000, &segments, &[relative(32, 24)]),
            Err(RelocationError::AddendOutOfImage)
        );
        assert_eq!(image, [0xaa; 64]);
        relocate(&mut image, 0, 0x2000, &segments, &[relative(32, 3)]).unwrap();
        assert_eq!(&image[32..40], &0x2003u64.to_le_bytes());
    }

    #[test]
    fn rejects_unsorted_overlapping_empty_and_truncated_segments() {
        let mut image = [0xaa; 32];
        for second in [8..24, 24..24, 24..33, 0..8, Range { start: 25, end: 20 }] {
            let segments = [
                ImageSegment {
                    offset: 16..24,
                    allows_fixups: true,
                },
                ImageSegment {
                    offset: second,
                    allows_fixups: true,
                },
            ];
            assert_eq!(
                relocate(&mut image, 0, 0x2000, &segments, &[relative(16, 16)]),
                Err(RelocationError::InvalidSegments)
            );
            assert_eq!(image, [0xaa; 32]);
        }
    }
}
