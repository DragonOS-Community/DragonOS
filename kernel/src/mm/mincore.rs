use crate::{
    arch::{mm::PageMapper, MMArch},
    mm::{
        ucontext::{AddressSpace, LockedVMA},
        MemoryManagementArch, VirtAddr,
    },
};

// Internal only. Resolve all holes before copying the residency vector to userspace.
const CHECK_CACHE: u8 = 2;

impl LockedVMA {
    pub(super) fn do_mincore(
        &self,
        mm: &AddressSpace,
        mapper: &PageMapper,
        start: VirtAddr,
        result: &mut [u8],
    ) {
        if !self.can_do_mincore() {
            result.fill(0);
            return;
        }

        // The mm read guard stabilizes VMAs, but mapping invalidation can
        // still remove page tables. Serialize just the walk with those edits.
        if let Some(root) = MMArch::PAGE_LEVELS.checked_sub(1) {
            let _edit = mm.page_table_edit();
            Self::mincore_walk_page_range(mapper, start, root, result);
        } else {
            // Without a page-table hierarchy only the backing can report residency.
            result.fill(CHECK_CACHE);
        }

        if !result.contains(&CHECK_CACHE) {
            return;
        }
        let (file, offset) = {
            let vma = self.lock();
            let delta = (start - vma.region().start()) >> MMArch::PAGE_SHIFT;
            (
                vma.vm_file(),
                vma.backing_page_offset().map(|base| base + delta),
            )
        };
        let cache = file.and_then(|file| file.inode().page_cache()).zip(offset);
        for (i, value) in result.iter_mut().enumerate() {
            if *value == CHECK_CACHE {
                *value = u8::from(
                    cache
                        .as_ref()
                        .is_some_and(|(cache, base)| cache.is_page_ready(*base + i)),
                );
            }
        }
    }

    fn mincore_walk_page_range(
        mapper: &PageMapper,
        mut start: VirtAddr,
        level: usize,
        mut result: &mut [u8],
    ) {
        // The parent clips each recursive call to a single child table.
        // Resolve it once rather than walking from the root for every PTE.
        let Some(table) = mapper.get_table(start, level) else {
            result.fill(CHECK_CACHE);
            return;
        };
        let Some(mut index) = table.index_of(start) else {
            result.fill(CHECK_CACHE);
            return;
        };
        let entry_size = MMArch::PAGE_SIZE << (level * MMArch::PAGE_ENTRY_SHIFT);
        while !result.is_empty() {
            let remaining = entry_size - (start.data() & (entry_size - 1));
            let count = result.len().min(remaining >> MMArch::PAGE_SHIFT);
            let (current, rest) = result.split_at_mut(count);
            // SAFETY: page_table_edit keeps this table alive throughout the
            // walk. No table or entry escapes the protected section.
            let entry = unsafe { table.entry(index) }.filter(|entry| !entry.empty());
            match entry {
                None => current.fill(CHECK_CACHE),
                Some(entry) if level == 0 || MMArch::entry_is_leaf(level, entry.flags().data()) => {
                    current.fill(u8::from(entry.present()));
                }
                Some(_) => Self::mincore_walk_page_range(mapper, start, level - 1, current),
            }
            index += 1;
            start += count << MMArch::PAGE_SHIFT;
            result = rest;
        }
    }

    pub fn can_do_mincore(&self) -> bool {
        //todo: 没有实现vm_ops,这里只能找到匿名映射和文件映射。对于设备映射和其他特殊映射（对应linux中vm_ops有值，但不是文件映射的vma），返回false
        if self.is_accessible() {
            return true;
        } else {
            //todo: 若文件不是当前用户所有，需要当前用户对文件有写权限,否则返回false
            return true;
        }
    }
}
