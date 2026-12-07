const SLOT_MASK: u64 = 0x1ff;
const EMPTY_SLOT: u16 = SLOT_MASK as u16;
const REQUIRED_BITS: u64 = 0xff00_ff00_ff00_ff00;
const L5_DISABLED: u64 = 0xffff_ffff_0000_0000;
const PML4_SLOT_SHIFT: u32 = 39;
pub(super) const IMAGE_WINDOW_SIZE: u64 = 2 << 30;

#[derive(Debug, Eq, PartialEq)]
pub(super) enum RangeError {
    InvalidEncoding,
    EmptyL4,
    InsufficientL4,
}

#[derive(Debug, Eq, PartialEq)]
pub(super) struct LinearRange {
    l4_start: u16,
    l4_end: u16,
    four_level_msr: u64,
}

impl LinearRange {
    pub(super) const fn for_four_levels(raw: u64, minimum_slots: u16) -> Result<Self, RangeError> {
        let l4_start = (raw & SLOT_MASK) as u16;
        let l4_end = ((raw >> 16) & SLOT_MASK) as u16;
        let l5_start = ((raw >> 32) & SLOT_MASK) as u16;
        let l5_end = ((raw >> 48) & SLOT_MASK) as u16;

        if raw & REQUIRED_BITS != REQUIRED_BITS
            || !Self::valid_pair(l4_start, l4_end)
            || !Self::valid_pair(l5_start, l5_end)
        {
            return Err(RangeError::InvalidEncoding);
        }
        if l4_start == EMPTY_SLOT {
            return Err(RangeError::EmptyL4);
        }
        if l4_end - l4_start < minimum_slots {
            return Err(RangeError::InsufficientL4);
        }
        Ok(Self {
            l4_start,
            l4_end,
            four_level_msr: raw | L5_DISABLED,
        })
    }

    pub(super) const fn start(&self) -> u64 {
        Self::slot_address(self.l4_start)
    }

    pub(super) const fn end(&self) -> u64 {
        Self::slot_address(self.l4_end)
    }

    pub(super) const fn four_level_msr(&self) -> u64 {
        self.four_level_msr
    }

    const fn valid_pair(start: u16, end: u16) -> bool {
        start < end || (start == EMPTY_SLOT && end == EMPTY_SLOT)
    }

    const fn slot_address(slot: u16) -> u64 {
        0xffff_0000_0000_0000 | ((slot as u64) << PML4_SLOT_SHIFT)
    }
}

#[cfg(test)]
mod tests {
    use super::{LinearRange, RangeError};

    #[test]
    fn observed_l4_window() {
        let raw = 0xffff_ffff_ffb3_ff93;
        let range = LinearRange::for_four_levels(raw, 32).unwrap();
        assert_eq!(range.start(), 0xffff_c980_0000_0000);
        assert_eq!(range.end(), 0xffff_d980_0000_0000);
        assert_eq!(range.four_level_msr(), raw);
        assert_eq!(
            LinearRange::for_four_levels(raw, 33),
            Err(RangeError::InsufficientL4)
        );
    }

    #[test]
    fn four_levels_disable_l5_without_changing_l4() {
        let range = LinearRange::for_four_levels(0xff6f_ff4f_ffff_fffe, 1).unwrap();
        assert_eq!(range.start(), 0xffff_ff00_0000_0000);
        assert_eq!(range.end(), 0xffff_ff80_0000_0000);
        assert_eq!(range.four_level_msr(), 0xffff_ffff_ffff_fffe);
    }

    #[test]
    fn reject_empty_l4_even_if_l5_exists() {
        for raw in [0xffff_ffff_ffff_ffff, 0xff6f_ff4f_ffff_ffff] {
            assert_eq!(
                LinearRange::for_four_levels(raw, 0),
                Err(RangeError::EmptyL4)
            );
        }
    }

    #[test]
    fn reject_unset_required_bits_and_bad_ordering() {
        for raw in [
            0,
            0xfeff_ffff_ffb3_ff93,
            0xffff_ffff_ff93_ffb3,
            0xffff_ffff_ff93_ff93,
            0xff4f_ff6f_ffb3_ff93,
            0xff6f_ff6f_ffb3_ff93,
        ] {
            assert_eq!(
                LinearRange::for_four_levels(raw, 1),
                Err(RangeError::InvalidEncoding)
            );
        }
    }
}
