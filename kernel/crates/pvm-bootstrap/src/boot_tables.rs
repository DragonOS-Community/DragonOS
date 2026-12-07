use core::ops::Range;

const PAGE_SIZE: u64 = 4096;
const OFFSET_MASK: u64 = PAGE_SIZE - 1;
const ADDRESS_MASK: u64 = 0x000f_ffff_ffff_f000;
const PRESENT: u64 = 1;
const WRITABLE: u64 = 1 << 1;
const ACCESSED: u64 = 1 << 5;
const DIRTY: u64 = 1 << 6;
const NO_EXECUTE: u64 = 1 << 63;

#[repr(C, align(4096))]
pub(super) struct PageTable(pub(super) [u64; 512]);

impl PageTable {
    pub(super) const fn empty() -> Self {
        Self([0; 512])
    }

    pub(super) fn copy_supervisor_half(&mut self, source: &Self) {
        for (index, entry) in self.0.iter_mut().enumerate() {
            *entry = if index < 256 { 0 } else { source.0[index] };
        }
    }
}

#[derive(Clone, Copy)]
pub(super) enum Permission {
    Code,
    ReadOnly,
    Data,
}

impl Permission {
    const fn flags(self) -> u64 {
        match self {
            Self::Code => PRESENT | ACCESSED,
            Self::ReadOnly => PRESENT | ACCESSED | NO_EXECUTE,
            Self::Data => PRESENT | WRITABLE | ACCESSED | DIRTY | NO_EXECUTE,
        }
    }
}

#[derive(Debug, Eq, PartialEq)]
pub(super) enum MapError {
    InvalidAddress,
    ExistingMapping,
    ForeignTable,
    PoolExhausted,
}

pub(super) struct BootPageTables<'boot> {
    root: &'boot mut PageTable,
    pool: &'boot mut [PageTable],
    pool_gpa: u64,
    allocated: usize,
    window: Range<u64>,
}

impl<'boot> BootPageTables<'boot> {
    pub(super) fn new(
        root: &'boot mut PageTable,
        pool: &'boot mut [PageTable],
        pool_gpa: u64,
        window: Range<u64>,
    ) -> Result<Self, MapError> {
        let pool_size = (pool.len() as u64).saturating_mul(PAGE_SIZE);
        if pool_gpa & OFFSET_MASK != 0
            || pool_gpa
                .checked_add(pool_size)
                .is_none_or(|end| end > 1 << 32)
            || window.start < 0xffff_8000_0000_0000
            || window.start >= window.end
            || (window.start | window.end) & OFFSET_MASK != 0
        {
            return Err(MapError::InvalidAddress);
        }
        Ok(Self {
            root,
            pool,
            pool_gpa,
            allocated: 0,
            window,
        })
    }

    pub(super) fn map_page(
        &mut self,
        va: u64,
        gpa: u64,
        permission: Permission,
    ) -> Result<(), MapError> {
        if !self.window.contains(&va) || va & OFFSET_MASK != 0 || gpa & !ADDRESS_MASK != 0 {
            return Err(MapError::InvalidAddress);
        }

        let directory = self.directory(va)?;
        let table = self.ensure_child(Some(directory), va, 21)?;
        let leaf = &mut self.pool[table].0[((va >> 12) & 0x1ff) as usize];
        if *leaf != 0 {
            return Err(MapError::ExistingMapping);
        }
        *leaf = gpa | permission.flags();
        Ok(())
    }

    pub(super) fn install_fixmap_table(&mut self, va: u64, gpa: u64) -> Result<(), MapError> {
        const TABLE_SPAN: u64 = 1 << 21;
        if !va.is_multiple_of(TABLE_SPAN)
            || !self.window.contains(&va)
            || va
                .checked_add(TABLE_SPAN)
                .is_none_or(|end| end > self.window.end)
            || gpa == 0
            || gpa & !ADDRESS_MASK != 0
        {
            return Err(MapError::InvalidAddress);
        }
        let directory = self.directory(va)?;
        let entry = &mut self.pool[directory].0[((va >> 21) & 0x1ff) as usize];
        if *entry != 0 {
            return Err(MapError::ExistingMapping);
        }
        *entry = gpa | PRESENT | WRITABLE | ACCESSED | NO_EXECUTE;
        Ok(())
    }

    fn directory(&mut self, va: u64) -> Result<usize, MapError> {
        let pdpt = self.ensure_child(None, va, 39)?;
        self.ensure_child(Some(pdpt), va, 30)
    }

    fn ensure_child(
        &mut self,
        parent: Option<usize>,
        va: u64,
        shift: u32,
    ) -> Result<usize, MapError> {
        let slot = ((va >> shift) & 0x1ff) as usize;
        let entry = match parent {
            None => self.root.0[slot],
            Some(index) => self.pool[index].0[slot],
        };
        Ok(if entry == 0 {
            let index = self.allocated;
            let table = self.pool.get_mut(index).ok_or(MapError::PoolExhausted)?;
            table.0.fill(0);
            self.allocated += 1;
            let new_entry =
                (self.pool_gpa + index as u64 * PAGE_SIZE) | PRESENT | WRITABLE | ACCESSED;
            match parent {
                None => self.root.0[slot] = new_entry,
                Some(index) => self.pool[index].0[slot] = new_entry,
            }
            index
        } else {
            let table = (entry & ADDRESS_MASK)
                .checked_sub(self.pool_gpa)
                .ok_or(MapError::ForeignTable)?;
            let index = (table / PAGE_SIZE) as usize;
            if index >= self.allocated
                || entry & PRESENT == 0
                || entry & !(ADDRESS_MASK | PRESENT | WRITABLE | ACCESSED) != 0
            {
                return Err(MapError::ForeignTable);
            }
            index
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const WINDOW_START: u64 = 0xffff_c980_0000_0000;
    const POOL: u64 = 0x0100_0000;

    #[test]
    fn fixmap_needs_only_one_pool_page_besides_the_image_tables() {
        let window = WINDOW_START..WINDOW_START + (1 << 39);
        let fixmap = window.start + (1 << 30);
        let fixmap_pt = POOL + (4 * PAGE_SIZE);
        let mut root = PageTable::empty();
        let mut pool = [const { PageTable::empty() }; 4];
        let mut tables = BootPageTables::new(&mut root, &mut pool, POOL, window).unwrap();
        tables
            .map_page(WINDOW_START, 0x2000, Permission::Code)
            .unwrap();
        assert_eq!(tables.allocated, 3);
        assert_eq!(
            tables.install_fixmap_table(fixmap + PAGE_SIZE, fixmap_pt),
            Err(MapError::InvalidAddress)
        );
        tables.install_fixmap_table(fixmap, fixmap_pt).unwrap();
        assert_eq!(tables.allocated, 4);
        assert_eq!(
            tables.pool[3].0[0],
            fixmap_pt | PRESENT | WRITABLE | ACCESSED | NO_EXECUTE
        );
        assert_eq!(
            tables.install_fixmap_table(fixmap, fixmap_pt),
            Err(MapError::ExistingMapping)
        );
        assert_eq!(
            tables.map_page(fixmap, 0x2000, Permission::Data),
            Err(MapError::ForeignTable)
        );
    }

    #[test]
    fn supervisor_root_does_not_inherit_identity_mappings() {
        let mut temporary = PageTable::empty();
        temporary.0[0] = 0x20_0063;
        temporary.0[255] = 0x21_0063;
        temporary.0[407] = 0x30_0063;
        let mut supervisor = PageTable([u64::MAX; 512]);
        supervisor.copy_supervisor_half(&temporary);
        assert!(supervisor.0[..256].iter().all(|&entry| entry == 0));
        assert_eq!(supervisor.0[256..], temporary.0[256..]);
        assert_eq!(temporary.0[0], 0x20_0063);
    }

    #[test]
    fn map_kernel_pages_without_touching_the_low_root() {
        let mut root = PageTable([0; 512]);
        root.0[0] = 0x100063;
        let mut pool = [const { PageTable([u64::MAX; 512]) }; 3];
        let mut tables = BootPageTables::new(
            &mut root,
            &mut pool,
            POOL,
            WINDOW_START..WINDOW_START + 0x4000,
        )
        .unwrap();
        tables
            .map_page(WINDOW_START, 0x2000, Permission::Code)
            .unwrap();
        tables
            .map_page(WINDOW_START + 0x1000, 0x3000, Permission::ReadOnly)
            .unwrap();
        tables
            .map_page(WINDOW_START + 0x2000, 0x4000, Permission::Data)
            .unwrap();
        assert_eq!(
            tables.map_page(WINDOW_START, 0x5000, Permission::Data),
            Err(MapError::ExistingMapping)
        );
        assert_eq!(root.0[0], 0x100063);
        assert_eq!(root.0[0x193] & ADDRESS_MASK, POOL);
        assert_eq!(pool[2].0[0], 0x2000 | PRESENT | ACCESSED);
        assert_eq!(pool[2].0[1], 0x3000 | PRESENT | ACCESSED | NO_EXECUTE);
        assert_eq!(
            pool[2].0[2],
            0x4000 | PRESENT | WRITABLE | ACCESSED | DIRTY | NO_EXECUTE
        );
        assert_eq!(pool[2].0[3], 0);
    }

    #[test]
    fn reject_the_exclusive_end_and_pool_exhaustion() {
        let mut root = PageTable([0; 512]);
        let mut pool = [PageTable([0; 512])];
        let end = WINDOW_START + PAGE_SIZE;
        let mut tables =
            BootPageTables::new(&mut root, &mut pool, POOL, WINDOW_START..end).unwrap();
        assert_eq!(
            tables.map_page(end, 0, Permission::ReadOnly),
            Err(MapError::InvalidAddress)
        );
        assert_eq!(
            tables.map_page(WINDOW_START, 1, Permission::ReadOnly),
            Err(MapError::InvalidAddress)
        );
        assert_eq!(
            tables.map_page(WINDOW_START, 0, Permission::Code),
            Err(MapError::PoolExhausted)
        );
    }
}
