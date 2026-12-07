use core::ops::Range;

use super::boot_reader::{GPA_LIMIT, PAGE_SIZE};
use crate::arch::x86_64::paging::{
    index, level_shift, ACCESSED, ADDRESS_MASK, DIRTY, LARGE as HUGE, NX, PRESENT, TABLE_ENTRIES,
    USER, WRITABLE,
};

const LARGE_PAGE: u64 = 1 << level_shift(1);
const DIRECTORY_SPAN: u64 = 1 << level_shift(2);
const TABLE_FLAGS: u64 = PRESENT | WRITABLE | ACCESSED;
const ARENA_FLAGS: u64 = TABLE_FLAGS | DIRTY | HUGE | NX;

#[derive(Debug, PartialEq, Eq)]
pub(super) struct DirectArena {
    pub(super) physical: Range<u64>,
    pub(super) virtual_base: u64,
}

impl DirectArena {
    pub(super) fn select(
        direct: &Range<u64>,
        available: impl Iterator<Item = Range<u64>>,
    ) -> Option<Self> {
        if direct.start < 0xffff_8000_0000_0000 || !direct.start.is_multiple_of(DIRECTORY_SPAN) {
            return None;
        }
        let limit = direct.end.checked_sub(direct.start)?.min(GPA_LIMIT);
        let mut largest: Range<u64> = 0..0;
        for range in available {
            let end = range.end.min(limit) & !(LARGE_PAGE - 1);
            if range.start >= end {
                continue;
            }
            let start = range.start.next_multiple_of(LARGE_PAGE);
            let boundary = (start | (DIRECTORY_SPAN - 1)) + 1;
            let first = start..end.min(boundary);
            if first.end - first.start >= DIRECTORY_SPAN {
                largest = first;
                break;
            }
            if end.saturating_sub(boundary) >= DIRECTORY_SPAN {
                largest = boundary..boundary + DIRECTORY_SPAN;
                break;
            }
            for candidate in [first, boundary..end] {
                if candidate.end.saturating_sub(candidate.start) > largest.end - largest.start {
                    largest = candidate;
                }
            }
        }
        if largest.is_empty() {
            return None;
        }
        Some(Self {
            virtual_base: direct.start.checked_add(largest.start)?,
            physical: largest,
        })
    }
}

#[repr(C, align(4096))]
pub(super) struct ArenaTables {
    root: [u64; TABLE_ENTRIES],
    pdpt: [u64; TABLE_ENTRIES],
    directory: [u64; TABLE_ENTRIES],
}

const _: () = assert!(size_of::<ArenaTables>() == 3 * PAGE_SIZE);

impl ArenaTables {
    pub(super) const fn zeroed() -> Self {
        Self {
            root: [0; TABLE_ENTRIES],
            pdpt: [0; TABLE_ENTRIES],
            directory: [0; TABLE_ENTRIES],
        }
    }

    pub(super) fn prepare(
        &mut self,
        arena: &DirectArena,
        old_root: u64,
        new_root: u64,
        mut read_table: impl FnMut(u64, &mut [u64; TABLE_ENTRIES]) -> Option<()>,
    ) -> Option<()> {
        let length = arena.physical.end.checked_sub(arena.physical.start)?;
        let last = arena.virtual_base.checked_add(length.checked_sub(1)?)?;
        if arena.virtual_base < 0xffff_8000_0000_0000
            || !(arena.physical.start | length | arena.virtual_base).is_multiple_of(LARGE_PAGE)
            || arena.physical.end > GPA_LIMIT
            || last >> level_shift(2) != arena.virtual_base >> level_shift(2)
            || !valid_table(old_root)
            || !valid_table(new_root)
            || new_root.checked_add(size_of::<Self>() as u64)? > GPA_LIMIT
        {
            return None;
        }
        let l4_slot = index(arena.virtual_base, 3);
        let l3_slot = index(arena.virtual_base, 2);
        read_table(old_root, &mut self.root)?;
        if self.root[..256].iter().any(|&entry| entry != 0) {
            return None;
        }
        let old_branch = self.root[l4_slot];
        let pdpt_flags = if old_branch == 0 {
            self.pdpt.fill(0);
            TABLE_FLAGS
        } else {
            let address = old_branch & ADDRESS_MASK;
            if !valid_table(address)
                || old_branch & (PRESENT | WRITABLE | USER | HUGE) != PRESENT | WRITABLE
            {
                return None;
            }
            read_table(address, &mut self.pdpt)?;
            old_branch & !ADDRESS_MASK
        };
        if self.pdpt[l3_slot] != 0 {
            return None;
        }
        self.directory.fill(0);
        let first_pde = index(arena.virtual_base, 1);
        for (index, gpa) in arena
            .physical
            .clone()
            .step_by(LARGE_PAGE as usize)
            .enumerate()
        {
            self.directory[first_pde + index] = gpa | ARENA_FLAGS;
        }
        self.pdpt[l3_slot] = (new_root + 2 * PAGE_SIZE as u64) | TABLE_FLAGS | NX;
        self.root[l4_slot] = (new_root + PAGE_SIZE as u64) | pdpt_flags;
        Some(())
    }
}

fn valid_table(gpa: u64) -> bool {
    gpa != 0 && gpa & !ADDRESS_MASK == 0
}

#[cfg(test)]
mod tests {
    use super::*;

    const WINDOW: u64 = 0xffff_ff00_0000_0000;
    const OLD_ROOT: u64 = 0x180_0000;
    const OLD_PDPT: u64 = 0x180_1000;
    const NEW_ROOT: u64 = 0x181_0000;

    #[test]
    fn chooses_the_largest_aligned_extent_without_bridging_holes() {
        let direct = WINDOW..WINDOW + (4 << 30);
        let arena = DirectArena::select(
            &direct,
            [
                0x1000..0x30_0000,
                0x500_0000..0x2020_0000,
                0x3f00_0000..0x4300_0000,
            ]
            .into_iter(),
        )
        .unwrap();
        assert_eq!(arena.physical, 0x500_0000..0x2020_0000);
        assert_eq!(arena.virtual_base, WINDOW + arena.physical.start);
        let crossing =
            DirectArena::select(&direct, core::iter::once(0x3f00_0000..0xc010_0000)).unwrap();
        assert_eq!(crossing.physical, 0x4000_0000..0x8000_0000);
        assert!(DirectArena::select(&direct, core::iter::once(0x1000..0x20_0000)).is_none());
    }

    #[test]
    fn preserves_existing_tables_in_a_shared_slot_and_maps_only_the_arena() {
        let arena = DirectArena {
            physical: 0x40_0000..0xa0_0000,
            virtual_base: WINDOW + 0x40_0000,
        };
        let mut tables = ArenaTables::zeroed();
        let l4 = ((WINDOW >> 39) & 511) as usize;
        tables
            .prepare(&arena, OLD_ROOT, NEW_ROOT, |gpa, page| {
                page.fill(0);
                match gpa {
                    OLD_ROOT => {
                        page[l4] = OLD_PDPT | TABLE_FLAGS;
                        page[l4 + 1] = 0x180_2000 | TABLE_FLAGS;
                    }
                    OLD_PDPT => page[500] = 0x180_3000 | TABLE_FLAGS,
                    _ => return None,
                }
                Some(())
            })
            .unwrap();
        assert_eq!(tables.root[l4], (NEW_ROOT + 4096) | TABLE_FLAGS);
        assert_eq!(tables.root[l4 + 1], 0x180_2000 | TABLE_FLAGS);
        assert_eq!(tables.pdpt[500], 0x180_3000 | TABLE_FLAGS);
        assert_eq!(tables.pdpt[0], (NEW_ROOT + 8192) | TABLE_FLAGS | NX);
        assert_eq!(
            &tables.directory[1..6],
            &[
                0,
                0x40_0000 | ARENA_FLAGS,
                0x60_0000 | ARENA_FLAGS,
                0x80_0000 | ARENA_FLAGS,
                0
            ]
        );
    }

    #[test]
    fn refuses_to_overwrite_an_existing_branch() {
        let arena = DirectArena {
            physical: 0x20_0000..0x40_0000,
            virtual_base: WINDOW + 0x20_0000,
        };
        let mut tables = ArenaTables::zeroed();
        assert!(tables
            .prepare(&arena, OLD_ROOT, NEW_ROOT, |gpa, page| {
                match gpa {
                    OLD_ROOT => page[((WINDOW >> 39) & 511) as usize] = OLD_PDPT | TABLE_FLAGS,
                    OLD_PDPT => page[0] = 0x180_3000 | TABLE_FLAGS,
                    _ => return None,
                }
                Some(())
            })
            .is_none());
        assert!(tables.directory.iter().all(|&entry| entry == 0));
    }
}
