pub(crate) const PAGE_SHIFT: usize = 12;
pub(crate) const INDEX_BITS: usize = 9;
pub(crate) const TABLE_ENTRIES: usize = 1 << INDEX_BITS;
pub(crate) const PHYSICAL_BITS: usize = 52;
pub(crate) const ADDRESS_MASK: u64 = (1 << PHYSICAL_BITS) - (1 << PAGE_SHIFT);

pub(crate) const PRESENT: u64 = 1;
pub(crate) const WRITABLE: u64 = 1 << 1;
pub(crate) const USER: u64 = 1 << 2;
pub(crate) const ACCESSED: u64 = 1 << 5;
pub(crate) const DIRTY: u64 = 1 << 6;
pub(crate) const LARGE: u64 = 1 << 7;
pub(crate) const NX: u64 = 1 << 63;

#[inline(always)]
pub(crate) const fn level_shift(level: usize) -> usize {
    PAGE_SHIFT + INDEX_BITS * level
}

#[inline(always)]
pub(crate) const fn index(address: u64, level: usize) -> usize {
    ((address >> level_shift(level)) as usize) & (TABLE_ENTRIES - 1)
}

#[inline(always)]
pub(crate) const fn is_leaf(level: usize, entry: u64) -> bool {
    level == 0 || entry & LARGE != 0
}

#[inline(always)]
pub(crate) const fn table_address(level: usize, entry: u64) -> Option<u64> {
    if entry & PRESENT == 0 || is_leaf(level, entry) {
        None
    } else {
        Some(entry & ADDRESS_MASK)
    }
}

pub(crate) fn walk_to_level<Table>(
    mut table: Table,
    address: u64,
    start: usize,
    target: usize,
    mut descend: impl FnMut(Table, usize, usize) -> Option<Table>,
) -> Option<Table> {
    if target > start {
        return None;
    }
    for child_level in (target..start).rev() {
        let parent_level = child_level + 1;
        table = descend(table, index(address, parent_level), parent_level)?;
    }
    Some(table)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::vec::Vec;

    #[test]
    fn follows_high_half_slots_and_stops_at_requested_level() {
        let address = 0xffff_ff02_c060_4000;
        let mut visited = Vec::new();
        let result = walk_to_level(0, address, 3, 1, |table, slot, level| {
            visited.push((slot, level));
            Some(table + 1)
        });
        assert_eq!(result, Some(2));
        assert_eq!(visited, [(510, 3), (11, 2)]);
        assert_eq!(index(address, 1), 3);
    }

    #[test]
    fn rejects_descent_through_missing_entries_and_large_leaves() {
        assert_eq!(table_address(1, 0x200000 | NX), None);
        assert_eq!(table_address(1, 0x200000 | PRESENT | LARGE | NX), None);
        assert_eq!(table_address(0, 0x200000 | PRESENT), None);
        assert_eq!(table_address(1, 0x200000 | PRESENT | NX), Some(0x200000));
        let mut steps = 0;
        let result = walk_to_level(0, 0, 3, 0, |table, _, level| {
            steps += 1;
            (level != 2).then_some(table + 1)
        });
        assert_eq!(result, None);
        assert_eq!(steps, 2);
    }
}
