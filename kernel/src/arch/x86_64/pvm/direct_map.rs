use core::ops::Range;

use super::boot_reader::PAGE_SIZE;
use crate::arch::x86_64::paging::{
    index, level_shift, table_address, walk_to_level, ACCESSED, ADDRESS_MASK, DIRTY, LARGE as HUGE,
    NX, PRESENT, TABLE_ENTRIES, USER, WRITABLE,
};

const PAGE: u64 = PAGE_SIZE as u64;
const LARGE: u64 = 1 << level_shift(1);
const TABLE: u64 = PRESENT | WRITABLE | ACCESSED;
pub(crate) const DIRECT_RAM_FLAGS: u64 = TABLE | DIRTY | NX;

pub(super) struct ArenaFrames {
    start: u64,
    next: u64,
    end: u64,
}

impl ArenaFrames {
    pub(super) fn new(arena: Range<u64>) -> Option<Self> {
        if arena.start >= arena.end || !(arena.start | arena.end).is_multiple_of(PAGE) {
            return None;
        }
        Some(Self {
            start: arena.start,
            next: arena.start,
            end: arena.end,
        })
    }

    fn take(&mut self) -> Option<u64> {
        self.take_pages(1)
    }

    pub(super) fn take_pages(&mut self, pages: u64) -> Option<u64> {
        if pages == 0 {
            return None;
        }
        let address = self.next;
        let end = address.checked_add(pages.checked_mul(PAGE)?)?;
        if end > self.end {
            return None;
        }
        self.next = end;
        Some(address)
    }

    pub(super) fn consumed(&self) -> Range<u64> {
        self.start..self.next
    }
}

pub(super) trait Tables {
    fn allocate(&mut self) -> Option<u64>;
    fn owns(&self, gpa: u64) -> bool;
    fn copy_boot_table(&mut self, source: u64, target: u64) -> Option<()>;
    fn entry(&self, table: u64, index: usize) -> u64;
    fn set(&mut self, table: u64, index: usize, entry: u64);
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct BootRoots {
    pub(super) supervisor: u64,
    pub(super) user: u64,
}

pub(super) fn build_roots(
    tables: &mut impl Tables,
    boot_root: u64,
    fixmap_leaf: u64,
    direct: &Range<u64>,
    available: impl Iterator<Item = Range<u64>>,
) -> Option<BootRoots> {
    let root = copy_supervisor(tables, boot_root, fixmap_leaf, 4)?;
    let user = tables.allocate()?;
    let mut previous_end = 0;
    for range in available {
        if range.start < previous_end
            || range.start >= range.end
            || !(range.start | range.end).is_multiple_of(PAGE)
            || direct.start.checked_add(range.end)? > direct.end
        {
            return None;
        }
        previous_end = range.end;
        let mut physical = range.start;
        while physical < range.end {
            let va = direct.start + physical;
            let large = (physical | va).is_multiple_of(LARGE) && range.end - physical >= LARGE;
            let level = usize::from(large);
            let table = walk_to_level(root, va, 3, level, |parent, slot, parent_level| {
                ensure_child(tables, parent, slot, parent_level)
            })?;
            let slot = index(va, level);
            if tables.entry(table, slot) != 0 {
                return None;
            }
            let flags = if large {
                DIRECT_RAM_FLAGS | HUGE
            } else {
                DIRECT_RAM_FLAGS
            };
            tables.set(table, slot, physical | flags);
            physical += 1 << level_shift(level);
        }
    }
    (previous_end != 0).then_some(BootRoots {
        supervisor: root,
        user,
    })
}

fn copy_supervisor(
    tables: &mut impl Tables,
    source: u64,
    fixmap_leaf: u64,
    level: usize,
) -> Option<u64> {
    let target = tables.allocate()?;
    tables.copy_boot_table(source, target)?;
    if level == 1 {
        return Some(target);
    }
    for slot in 0..TABLE_ENTRIES {
        let entry = tables.entry(target, slot);
        if entry == 0 {
            continue;
        }
        if (level == 4 && slot < 256) || entry & USER != 0 {
            return None;
        }
        if (level == 2 || level == 3) && entry & (PRESENT | HUGE) == PRESENT | HUGE {
            continue;
        }
        let old_child = writable_table_address(level - 1, entry)?;
        if level == 2 && old_child == fixmap_leaf {
            continue;
        }
        let child = copy_supervisor(tables, old_child, fixmap_leaf, level - 1)?;
        tables.set(target, slot, child | (entry & !ADDRESS_MASK));
    }
    Some(target)
}

fn writable_table_address(level: usize, entry: u64) -> Option<u64> {
    table_address(level, entry).filter(|&table| table != 0 && entry & WRITABLE != 0)
}

fn ensure_child(tables: &mut impl Tables, parent: u64, slot: usize, level: usize) -> Option<u64> {
    let entry = tables.entry(parent, slot);
    if entry != 0 {
        return writable_table_address(level, entry).filter(|&gpa| tables.owns(gpa));
    }
    let child = tables.allocate()?;
    tables.set(parent, slot, child | TABLE | NX);
    Some(child)
}

pub(super) fn pin_kernel_slots(
    tables: &mut impl Tables,
    root: u64,
    window: Range<u64>,
) -> Option<()> {
    const HIGH_CANONICAL_START: u64 = 0xffff_8000_0000_0000;
    if window.start >= window.end || window.start < HIGH_CANONICAL_START {
        return None;
    }
    for slot in index(window.start, 3)..=index(window.end - 1, 3) {
        ensure_child(tables, root, slot, 3)?;
    }
    Some(())
}

#[cfg(not(test))]
pub(super) struct DirectTables {
    frames: ArenaFrames,
    direct_base: u64,
    fixmap: u64,
}

#[cfg(not(test))]
impl DirectTables {
    pub(super) unsafe fn new(frames: ArenaFrames, direct_base: u64, fixmap: u64) -> Self {
        Self {
            frames,
            direct_base,
            fixmap,
        }
    }

    pub(super) fn consumed(&self) -> Range<u64> {
        self.frames.consumed()
    }

    fn pointer(&self, gpa: u64) -> *mut u64 {
        assert!(self.frames.consumed().contains(&gpa) && gpa.is_multiple_of(PAGE));
        (self.direct_base + gpa) as *mut u64
    }
}

#[cfg(not(test))]
impl Tables for DirectTables {
    fn allocate(&mut self) -> Option<u64> {
        let gpa = self.frames.take()?;
        unsafe { self.pointer(gpa).cast::<u8>().write_bytes(0, PAGE_SIZE) };
        Some(gpa)
    }

    fn owns(&self, gpa: u64) -> bool {
        gpa.is_multiple_of(PAGE) && self.frames.consumed().contains(&gpa)
    }

    fn copy_boot_table(&mut self, source: u64, target: u64) -> Option<()> {
        let page =
            unsafe { core::slice::from_raw_parts_mut(self.pointer(target).cast(), PAGE_SIZE) };
        unsafe { super::boot_reader::read_phys(self.fixmap, source, page) }
    }

    fn entry(&self, table: u64, index: usize) -> u64 {
        assert!(index < 512);
        unsafe { self.pointer(table).add(index).read() }
    }

    fn set(&mut self, table: u64, index: usize, entry: u64) {
        assert!(index < 512);
        unsafe { self.pointer(table).add(index).write(entry) }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;

    const DIRECT: u64 = 0xffff_ff00_0000_0000;
    const BOOT_ROOT: u64 = 0x1000;
    const BOOT_PDPT: u64 = 0x2000;
    const BOOT_PD: u64 = 0x3000;
    const BOOT_PT: u64 = 0x4000;
    const FIXMAP_PT: u64 = 0x5000;
    const IMAGE_PAGE: u64 = 0x9000;
    const POOL: u64 = 0x10000;

    struct Memory {
        pool: ArenaFrames,
        pages: BTreeMap<u64, [u64; 512]>,
    }

    impl Memory {
        fn new(count: u64) -> Self {
            let mut root = [0; 512];
            root[index(DIRECT, 3)] = BOOT_PDPT | TABLE;
            let mut pdpt = [0; 512];
            pdpt[510] = BOOT_PD | TABLE;
            let mut pd = [0; 512];
            pd[0] = BOOT_PT | TABLE;
            pd[1] = FIXMAP_PT | TABLE | NX;
            let mut pt = [0; 512];
            pt[0] = IMAGE_PAGE | PRESENT | ACCESSED;
            Self {
                pool: ArenaFrames::new(POOL..POOL + count * PAGE).unwrap(),
                pages: BTreeMap::from([
                    (BOOT_ROOT, root),
                    (BOOT_PDPT, pdpt),
                    (BOOT_PD, pd),
                    (BOOT_PT, pt),
                ]),
            }
        }
    }

    impl Tables for Memory {
        fn allocate(&mut self) -> Option<u64> {
            let gpa = self.pool.take()?;
            assert!(self.pages.insert(gpa, [0; 512]).is_none());
            Some(gpa)
        }

        fn owns(&self, gpa: u64) -> bool {
            self.pool.consumed().contains(&gpa)
        }

        fn copy_boot_table(&mut self, source: u64, target: u64) -> Option<()> {
            let inherited = *self.pages.get(&source)?;
            *self.pages.get_mut(&target)? = inherited;
            Some(())
        }

        fn entry(&self, table: u64, index: usize) -> u64 {
            self.pages[&table][index]
        }

        fn set(&mut self, table: u64, index: usize, entry: u64) {
            assert!(self.owns(table));
            self.pages.get_mut(&table).unwrap()[index] = entry;
        }
    }

    #[test]
    fn builds_direct_map_across_all_boot_module_holes() {
        use crate::mm::memblock::{PVM_MAX_BOOT_MODULES, PVM_MAX_BOOT_RESERVATIONS};

        use super::super::{
            boot_memory::{split_ram, BootReservations},
            boot_paging::DirectArena,
        };

        let mut exclusions = BootReservations::<PVM_MAX_BOOT_RESERVATIONS>::new();
        let first_module = 128 << 20;
        for module in 0..PVM_MAX_BOOT_MODULES {
            exclusions
                .push(first_module + module as u64 * LARGE + PAGE, PAGE)
                .unwrap();
        }
        let excluded = exclusions.finish();
        let available = || {
            split_ram(PAGE..(512 << 20), excluded)
                .filter(|region| !region.reserved)
                .map(|region| region.extent)
        };
        let window = DIRECT..DIRECT + (1 << 39);
        let arena = DirectArena::select(&window, available()).unwrap();
        let mut memory = Memory::new(1);
        memory.pool = ArenaFrames::new(arena.physical.clone()).unwrap();
        let roots = build_roots(&mut memory, BOOT_ROOT, FIXMAP_PT, &window, available()).unwrap();
        let next_slot = window.end..window.end + (1 << 30);
        pin_kernel_slots(&mut memory, roots.supervisor, next_slot).unwrap();
        let end = memory.pool.consumed().end;
        assert!(end < arena.physical.end);
        assert_eq!(memory.pages[&roots.user], [0; TABLE_ENTRIES]);
        for hole in excluded {
            let address = DIRECT + hole.start;
            let pt = walk_to_level(roots.supervisor, address, 3, 0, |parent, slot, level| {
                table_address(level, memory.entry(parent, slot))
            })
            .unwrap();
            assert_eq!(memory.entry(pt, index(address, 0)), 0);
            assert_eq!(
                memory.entry(pt, index(address + PAGE, 0)),
                hole.end | DIRECT_RAM_FLAGS
            );
        }
    }

    #[test]
    fn allocates_owned_tables_preserves_boot_branch_and_leaves_holes() {
        let mut memory = Memory::new(10);
        let roots = build_roots(
            &mut memory,
            BOOT_ROOT,
            FIXMAP_PT,
            &(DIRECT..DIRECT + (1 << 39)),
            [0x1000..0x3000, LARGE..2 * LARGE].into_iter(),
        )
        .unwrap();
        assert_eq!(memory.pages[&roots.user], [0; 512]);
        let pdpt = table_address(3, memory.entry(roots.supervisor, index(DIRECT, 3))).unwrap();
        assert!(memory.owns(pdpt));
        let pd = table_address(2, memory.entry(pdpt, 0)).unwrap();
        let pt = table_address(1, memory.entry(pd, 0)).unwrap();
        assert_eq!(memory.entry(pt, 0), 0);
        assert_eq!(memory.entry(pt, 1), 0x1000 | DIRECT_RAM_FLAGS);
        assert_eq!(memory.entry(pt, 2), 0x2000 | DIRECT_RAM_FLAGS);
        assert_eq!(memory.entry(pt, 3), 0);
        assert_eq!(memory.entry(pd, 1), LARGE | DIRECT_RAM_FLAGS | HUGE);
        let image_pd = table_address(2, memory.entry(pdpt, 510)).unwrap();
        let image_pt = table_address(1, memory.entry(image_pd, 0)).unwrap();
        assert!(memory.owns(image_pd));
        assert!(memory.owns(image_pt));
        assert_eq!(memory.entry(image_pt, 0), IMAGE_PAGE | PRESENT | ACCESSED);
        assert_eq!(memory.entry(image_pd, 1), FIXMAP_PT | TABLE | NX);
        assert_eq!(memory.entry(BOOT_PD, 0), BOOT_PT | TABLE);
        assert_eq!(memory.entry(BOOT_PDPT, 0), 0);
        assert_eq!(memory.pool.consumed(), POOL..POOL + 7 * PAGE);
    }

    #[test]
    fn exhaustion_or_conflict_does_not_alter_boot_tables() {
        let direct = DIRECT..DIRECT + (1 << 39);
        let mut memory = Memory::new(3);
        assert!(build_roots(
            &mut memory,
            BOOT_ROOT,
            FIXMAP_PT,
            &direct,
            core::iter::once(0x1000..0x3000)
        )
        .is_none());
        assert_eq!(memory.pool.consumed().end, POOL + 3 * PAGE);
        assert_eq!(memory.entry(BOOT_PDPT, 0), 0);

        let mut memory = Memory::new(10);
        let conflict = 510 << 30;
        assert!(build_roots(
            &mut memory,
            BOOT_ROOT,
            FIXMAP_PT,
            &direct,
            core::iter::once(conflict..conflict + PAGE)
        )
        .is_none());
        assert_eq!(memory.entry(BOOT_PDPT, 510), BOOT_PD | TABLE);
        assert_eq!(memory.entry(BOOT_PT, 0), IMAGE_PAGE | PRESENT | ACCESSED);
    }

    #[test]
    fn rejects_inherited_user_top_level_entries() {
        let mut memory = Memory::new(10);
        memory.pages.get_mut(&BOOT_ROOT).unwrap()[0] = BOOT_PDPT | TABLE;
        assert!(build_roots(
            &mut memory,
            BOOT_ROOT,
            FIXMAP_PT,
            &(DIRECT..DIRECT + (1 << 39)),
            core::iter::once(PAGE..2 * PAGE),
        )
        .is_none());
        assert_eq!(memory.entry(BOOT_ROOT, 0), BOOT_PDPT | TABLE);
    }

    #[test]
    fn pins_only_supervisor_slots_and_keeps_shared_pdpt_identity() {
        let mut memory = Memory::new(10);
        let next_slot = DIRECT + (1 << 39);
        let roots = build_roots(
            &mut memory,
            BOOT_ROOT,
            FIXMAP_PT,
            &(DIRECT..next_slot),
            core::iter::once(PAGE..2 * PAGE),
        )
        .unwrap();
        let existing_slot = index(DIRECT, 3);
        let existing = memory.entry(roots.supervisor, existing_slot);
        let window = (next_slot - PAGE)..(next_slot + PAGE);
        pin_kernel_slots(&mut memory, roots.supervisor, window.clone()).unwrap();
        assert_eq!(memory.entry(roots.supervisor, existing_slot), existing);
        assert_eq!(memory.pages[&roots.user], [0; 512]);
        let new = table_address(3, memory.entry(roots.supervisor, existing_slot + 1)).unwrap();
        assert_eq!(memory.pages[&new], [0; 512]);
        let consumed = memory.pool.consumed();
        pin_kernel_slots(&mut memory, roots.supervisor, window).unwrap();
        assert_eq!(memory.pool.consumed(), consumed);
        assert!(pin_kernel_slots(&mut memory, roots.supervisor, 0..PAGE).is_none());
        assert!(pin_kernel_slots(&mut memory, roots.supervisor, next_slot..next_slot).is_none());
    }
}
