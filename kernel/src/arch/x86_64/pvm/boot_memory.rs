use core::ops::Range;

use super::boot_reader::{GPA_LIMIT, PAGE_SIZE};

pub(super) struct BootReservations<const CAPACITY: usize> {
    ranges: [Range<u64>; CAPACITY],
    len: usize,
}

impl<const CAPACITY: usize> BootReservations<CAPACITY> {
    pub(super) fn new() -> Self {
        Self {
            ranges: [const { 0..0 }; CAPACITY],
            len: 0,
        }
    }

    pub(super) fn push(&mut self, start: u64, bytes: u64) -> Option<()> {
        if bytes == 0 {
            return Some(());
        }
        let end = start.checked_add(bytes)?;
        if end > GPA_LIMIT {
            return None;
        }
        let page = PAGE_SIZE as u64;
        *self.ranges.get_mut(self.len)? = (start & !(page - 1))..end.next_multiple_of(page);
        self.len += 1;
        Some(())
    }

    pub(super) fn finish(&mut self) -> &[Range<u64>] {
        self.ranges[..self.len].sort_unstable_by_key(|range| range.start);
        let mut used = 0;
        for index in 0..self.len {
            let range = self.ranges[index].clone();
            if used != 0 && range.start <= self.ranges[used - 1].end {
                let previous = &mut self.ranges[used - 1];
                previous.end = previous.end.max(range.end);
            } else {
                self.ranges[used] = range;
                used += 1;
            }
        }
        self.len = used;
        &self.ranges[..self.len]
    }
}

#[derive(Debug, PartialEq, Eq)]
pub(super) struct RamRegion {
    pub(super) extent: Range<u64>,
    pub(super) reserved: bool,
}

pub(super) fn split_ram(
    mut ram: Range<u64>,
    reservations: &[Range<u64>],
) -> impl Iterator<Item = RamRegion> + '_ {
    let mut remaining = reservations;
    core::iter::from_fn(move || {
        if ram.is_empty() {
            return None;
        }
        while remaining
            .first()
            .is_some_and(|range| range.end <= ram.start)
        {
            remaining = &remaining[1..];
        }
        let start = ram.start;
        let (end, reserved) = match remaining.first() {
            Some(range) if range.start <= start => (ram.end.min(range.end), true),
            Some(range) => (ram.end.min(range.start), false),
            None => (ram.end, false),
        };
        ram.start = end;
        Some(RamRegion {
            extent: start..end,
            reserved,
        })
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rounds_outward_merges_and_only_marks_existing_ram() {
        let mut exclusions = BootReservations::<4>::new();
        exclusions.push(0x6010, 0x2000).unwrap();
        exclusions.push(0x3001, 0x1000).unwrap();
        exclusions.push(0x5000, 1).unwrap();
        exclusions.push(0x1000, 0).unwrap();
        let reserved = exclusions.finish();
        assert_eq!(reserved, &[0x3000..0x9000]);

        let plan: Vec<_> = [0x1000..0x5000, 0x8000..0xa000]
            .into_iter()
            .flat_map(|ram| split_ram(ram, reserved))
            .map(|region| (region.extent, region.reserved))
            .collect();
        assert_eq!(
            plan,
            [
                (0x1000..0x3000, false),
                (0x3000..0x5000, true),
                (0x8000..0x9000, true),
                (0x9000..0xa000, false),
            ]
        );
    }

    #[test]
    fn rejects_capacity_and_address_wraparound() {
        let mut exclusions = BootReservations::<1>::new();
        assert!(exclusions.push(u64::MAX, 2).is_none());
        assert!(exclusions.push(GPA_LIMIT - 1, 2).is_none());
        exclusions.push(GPA_LIMIT - 1, 1).unwrap();
        assert!(exclusions.push(0x1000, 1).is_none());
        assert_eq!(exclusions.finish(), &[GPA_LIMIT - 0x1000..GPA_LIMIT]);
    }
}
