use core::intrinsics::unlikely;

use log::error;
use system_error::SystemError;

use crate::libs::{
    align::page_align_down,
    spinlock::{SpinLock, SpinLockGuard},
};

use super::{MemoryManagementArch, PhysAddr, PhysMemoryArea};

pub const INITIAL_MEMORY_REGIONS_NUM: usize = 128;
#[cfg(all(target_arch = "x86_64", feature = "pvm"))]
pub(crate) const PVM_MAX_BOOT_MODULES: usize = INITIAL_MEMORY_REGIONS_NUM;
#[cfg(all(target_arch = "x86_64", feature = "pvm"))]
pub(crate) const PVM_MAX_BOOT_RESERVATIONS: usize = PVM_MAX_BOOT_MODULES + 8;
#[cfg(all(target_arch = "x86_64", feature = "pvm"))]
pub(crate) const MEMBLOCK_REGION_CAPACITY: usize =
    INITIAL_MEMORY_REGIONS_NUM + 2 * (PVM_MAX_BOOT_RESERVATIONS + 2);
#[cfg(not(all(target_arch = "x86_64", feature = "pvm")))]
const MEMBLOCK_REGION_CAPACITY: usize = INITIAL_MEMORY_REGIONS_NUM;

/// 初始内存区域
static MEM_BLOCK_MANAGER: MemBlockManager = MemBlockManager::new();

#[inline(always)]
pub fn mem_block_manager() -> &'static MemBlockManager {
    &MEM_BLOCK_MANAGER
}

/// 内存区域管理器
#[derive(Debug)]
pub struct MemBlockManager {
    inner: SpinLock<InnerMemBlockManager>,
}

#[derive(Debug)]
pub struct InnerMemBlockManager {
    /// 初始内存区域
    ///
    /// 用于记录内核启动时的内存布局, 这些区域保持升序、不重叠
    initial_memory_regions: [PhysMemoryArea; MEMBLOCK_REGION_CAPACITY],
    initial_memory_regions_num: usize,
}

impl MemBlockManager {
    #[cfg(all(target_arch = "x86_64", feature = "pvm"))]
    #[inline(never)]
    pub(crate) fn publish_boot_regions(
        &self,
        regions: impl Iterator<Item = PhysMemoryArea>,
    ) -> Result<usize, SystemError> {
        let mut inner = self.inner.lock();
        if inner.initial_memory_regions_num != 0 {
            return Err(SystemError::EBUSY);
        }
        let mut end = 0usize;
        let mut count = 0;
        let mut available = false;
        for region in regions {
            if region.base.data() < end || region.size == 0 {
                return Err(SystemError::EINVAL);
            }
            end = region
                .base
                .data()
                .checked_add(region.size)
                .ok_or(SystemError::EINVAL)?;
            available |= region.flags.is_empty();
            *inner
                .initial_memory_regions
                .get_mut(count)
                .ok_or(SystemError::ENOMEM)? = region;
            count += 1;
        }
        if !available {
            return Err(SystemError::ENOMEM);
        }

        inner.initial_memory_regions_num = count;
        Ok(count)
    }

    #[allow(dead_code)]
    pub const MIN_MEMBLOCK_ADDR: PhysAddr = PhysAddr::new(0);
    #[allow(dead_code)]
    pub const MAX_MEMBLOCK_ADDR: PhysAddr = PhysAddr::new(usize::MAX);

    /// 由于这个函数只在全局调用，因此不需要担心栈上溢出问题
    #[allow(clippy::large_stack_frames)]
    const fn new() -> Self {
        Self {
            inner: SpinLock::new(InnerMemBlockManager {
                initial_memory_regions: [PhysMemoryArea::DEFAULT; MEMBLOCK_REGION_CAPACITY],
                initial_memory_regions_num: 0,
            }),
        }
    }

    /// 添加内存区域
    ///
    /// 如果添加的区域与已有区域有重叠，会将重叠的区域合并
    #[allow(dead_code)]
    pub fn add_block(&self, base: PhysAddr, size: usize) -> Result<(), SystemError> {
        let r = self.add_range(base, size, MemoryAreaAttr::empty());
        return r;
    }

    /// 添加内存区域
    ///
    /// 如果添加的区域与已有区域有重叠，会将重叠的区域合并
    fn add_range(
        &self,
        base: PhysAddr,
        size: usize,
        flags: MemoryAreaAttr,
    ) -> Result<(), SystemError> {
        if size == 0 {
            return Ok(());
        }
        let mut inner = self.inner.lock();
        if inner.initial_memory_regions_num >= MEMBLOCK_REGION_CAPACITY {
            panic!("Too many memory regions!");
        }

        let block = PhysMemoryArea::new(base, size, MemoryAreaAttr::empty());
        // 特判第一个区域
        if inner.initial_memory_regions_num == 0 {
            inner.initial_memory_regions[0] = block;
            inner.initial_memory_regions_num += 1;
            return Ok(());
        }

        // 先计算需要添加的区域数量
        let blocks_to_add = self
            .do_add_block(&mut inner, block, false, flags)
            .expect("Failed to count blocks to add!");

        if inner.initial_memory_regions_num + blocks_to_add > MEMBLOCK_REGION_CAPACITY {
            error!("Too many memory regions!");
            return Err(SystemError::ENOMEM);
        }

        // 然后添加区域
        self.do_add_block(&mut inner, block, true, flags)
            .expect("Failed to add block!");

        return Ok(());
    }

    fn do_add_block(
        &self,
        inner: &mut SpinLockGuard<'_, InnerMemBlockManager>,
        block: PhysMemoryArea,
        insert: bool,
        flags: MemoryAreaAttr,
    ) -> Result<usize, SystemError> {
        let mut base = block.base;
        let end = block.base + block.size;
        let mut i = 0;
        let mut start_index = -1;
        let mut end_index = -1;

        let mut num_to_add = 0;

        while i < inner.initial_memory_regions_num {
            let range_base = inner.initial_memory_regions[i].base;
            let range_end =
                inner.initial_memory_regions[i].base + inner.initial_memory_regions[i].size;

            if range_base >= end {
                break;
            }
            if range_end <= base {
                i += 1;
                continue;
            }

            // 有重叠

            if range_base > base {
                num_to_add += 1;
                if insert {
                    if start_index == -1 {
                        start_index = i as isize;
                    }
                    end_index = (i + 1) as isize;
                    self.do_insert_area(inner, i, base, range_base - base, flags);
                    i += 1;
                }
            }

            i += 1;
            base = core::cmp::min(range_end, end);
        }

        if base < end {
            num_to_add += 1;
            if insert {
                if start_index == -1 {
                    start_index = i as isize;
                }
                end_index = (i + 1) as isize;
                self.do_insert_area(inner, i, base, end - base, flags);
            }
        }

        if num_to_add == 0 {
            return Ok(0);
        }

        if insert {
            self.do_merge_blocks(inner, start_index, end_index);
        }
        return Ok(num_to_add);
    }

    fn do_insert_area(
        &self,
        inner: &mut SpinLockGuard<'_, InnerMemBlockManager>,
        index: usize,
        base: PhysAddr,
        size: usize,
        flags: MemoryAreaAttr,
    ) {
        let copy_elements = inner.initial_memory_regions_num - index;
        inner
            .initial_memory_regions
            .copy_within(index..index + copy_elements, index + 1);
        inner.initial_memory_regions[index] = PhysMemoryArea::new(base, size, flags);
        inner.initial_memory_regions_num += 1;
    }

    fn do_merge_blocks(
        &self,
        inner: &mut SpinLockGuard<'_, InnerMemBlockManager>,
        start_index: isize,
        mut end_index: isize,
    ) {
        let mut i = 0;
        if start_index > 0 {
            i = start_index - 1;
        }
        end_index = core::cmp::min(end_index, inner.initial_memory_regions_num as isize - 1);

        while i < end_index {
            {
                let next_base = inner.initial_memory_regions[(i + 1) as usize].base;
                let next_size = inner.initial_memory_regions[(i + 1) as usize].size;
                let next_flags = inner.initial_memory_regions[(i + 1) as usize].flags;
                let this = &mut inner.initial_memory_regions[i as usize];

                if this.base + this.size != next_base || this.flags != next_flags {
                    if unlikely(this.base + this.size > next_base) {
                        panic!("this->base + this->size > next->base");
                    }
                    i += 1;
                    continue;
                }
                this.size += next_size;
            }
            // 移动后面的区域
            let copy_elements = inner.initial_memory_regions_num - (i + 2) as usize;
            inner.initial_memory_regions.copy_within(
                (i + 2) as usize..(i as usize + 2 + copy_elements),
                (i + 1) as usize,
            );

            inner.initial_memory_regions_num -= 1;
            end_index -= 1;
        }
    }

    /// 移除内存区域
    ///
    /// 如果移除的区域与已有区域有重叠，会将重叠的区域分割
    #[allow(dead_code)]
    pub fn remove_block(&self, base: PhysAddr, size: usize) -> Result<(), SystemError> {
        if size == 0 {
            return Ok(());
        }
        let mut inner = self.inner.lock();
        if inner.initial_memory_regions_num == 0 {
            return Ok(());
        }

        let (start_index, end_index) = self
            .isolate_range(&mut inner, base, size)
            .expect("Failed to isolate range!");

        for i in (start_index..end_index).rev() {
            self.do_remove_region(&mut inner, i);
        }
        return Ok(());
    }

    fn do_remove_region(&self, inner: &mut SpinLockGuard<'_, InnerMemBlockManager>, index: usize) {
        let copy_elements = inner.initial_memory_regions_num - index - 1;
        inner
            .initial_memory_regions
            .copy_within(index + 1..index + 1 + copy_elements, index);

        inner.initial_memory_regions_num -= 1;

        if inner.initial_memory_regions_num == 0 {
            inner.initial_memory_regions[0].base = PhysAddr::new(0);
            inner.initial_memory_regions[0].size = 0;
        }
    }

    /// 在一个内存块管理器中找到一个物理地址范围内的
    /// 空闲块，并隔离出所需的内存大小
    ///
    /// ## 返回值
    ///
    /// - Ok((start_index, end_index)) 表示成功找到了一个连续的内存区域来满足所需的 size。这里：
    ///     - start_index 是指定的起始内存区域的索引。
    ///     - end_index 是指定的结束内存区域的索引，它实际上不包含在返回的连续区域中，但它标志着下一个可能的不连续区域的开始。
    /// - Err(SystemError) 则表示没有找到足够的空间来满足请求的 size，可能是因为内存区域不足或存在其他系统错误
    fn isolate_range(
        &self,
        inner: &mut SpinLockGuard<'_, InnerMemBlockManager>,
        base: PhysAddr,
        size: usize,
    ) -> Result<(usize, usize), SystemError> {
        let end = base.data().checked_add(size).ok_or(SystemError::EINVAL)?;
        if size == 0 {
            return Ok((0, 0));
        }
        // A boundary strictly inside an existing region needs one new slot.
        // Prepay both splits under the same lock, before changing any region;
        // otherwise the fixed array could overflow after a partial mutation.
        let mut splits = 0usize;
        for area in &inner.initial_memory_regions[..inner.initial_memory_regions_num] {
            let region_start = area.base.data();
            let region_end = region_start
                .checked_add(area.size)
                .ok_or(SystemError::EINVAL)?;
            splits += usize::from(region_start < base.data() && base.data() < region_end);
            splits += usize::from(region_start < end && end < region_end);
        }
        if inner
            .initial_memory_regions_num
            .checked_add(splits)
            .is_none_or(|count| count > MEMBLOCK_REGION_CAPACITY)
        {
            return Err(SystemError::ENOMEM);
        }
        let end = PhysAddr::new(end);
        let mut idx = 0;
        let mut start_index = 0;
        let mut end_index = 0;

        while idx < inner.initial_memory_regions_num {
            let range_base = inner.initial_memory_regions[idx].base;
            let range_end = range_base + inner.initial_memory_regions[idx].size;

            if range_base >= end {
                break;
            }
            if range_end <= base {
                idx = idx.checked_add(1).unwrap_or(0);
                continue;
            }

            if range_base < base {
                // regions[idx] intersects from below
                inner.initial_memory_regions[idx].base = base;
                inner.initial_memory_regions[idx].size -= base - range_base;
                self.do_insert_area(
                    inner,
                    idx,
                    range_base,
                    base - range_base,
                    inner.initial_memory_regions[idx].flags,
                );
            } else if range_end > end {
                // regions[idx] intersects from above
                inner.initial_memory_regions[idx].base = end;
                inner.initial_memory_regions[idx].size -= end - range_base;

                self.do_insert_area(
                    inner,
                    idx,
                    range_base,
                    end - range_base,
                    inner.initial_memory_regions[idx].flags,
                );
                if idx == 0 {
                    idx = usize::MAX;
                } else {
                    idx -= 1;
                }
            } else {
                // regions[idx] is inside the range, record it
                if end_index == 0 {
                    start_index = idx;
                }
                end_index = idx + 1;
            }

            idx = idx.checked_add(1).unwrap_or(0);
        }

        return Ok((start_index, end_index));
    }

    /// mark_nomap - 用`MemoryAreaAttr::NOMAP`标志标记内存区域
    ///
    /// ## 参数
    ///
    /// - base: 区域的物理基地址
    /// - size: 区域的大小
    ///
    /// 使用`MemoryAreaAttr::NOMAP`标志标记的内存区域将不会被添加到物理内存的直接映射中。这些区域仍然会被内存映射所覆盖。内存映射中代表NOMAP内存帧的struct page将被PageReserved()。
    /// 注意：如果被标记为`MemoryAreaAttr::NOMAP`的内存是从memblock分配的，调用者必须忽略该内存
    pub fn mark_nomap(&self, base: PhysAddr, size: usize) -> Result<(), SystemError> {
        return self.set_or_clear_flags(base, size, true, MemoryAreaAttr::NOMAP);
    }

    /// 参考 https://code.dragonos.org.cn/xref/linux-6.1.9/mm/memblock.c?fi=memblock_mark_mirror#940
    pub fn mark_mirror(&self, base: PhysAddr, size: usize) -> Result<(), SystemError> {
        return self.set_or_clear_flags(base, size, true, MemoryAreaAttr::MIRROR);
    }

    fn set_or_clear_flags(
        &self,
        mut base: PhysAddr,
        mut size: usize,
        set: bool,
        flags: MemoryAreaAttr,
    ) -> Result<(), SystemError> {
        base.data().checked_add(size).ok_or(SystemError::EINVAL)?;
        if size == 0 {
            return Ok(());
        }
        let rsvd_base = PhysAddr::new(page_align_down(base.data()));
        size = size
            .checked_add(base.data() - rsvd_base.data())
            .and_then(|bytes| bytes.checked_add(crate::arch::MMArch::PAGE_SIZE - 1))
            .ok_or(SystemError::EINVAL)?
            & !(crate::arch::MMArch::PAGE_SIZE - 1);
        base = rsvd_base;

        let end = base.data().checked_add(size).ok_or(SystemError::EINVAL)?;
        let mut inner = self.inner.lock();
        let mut changed_range: Option<(usize, usize)> = None;
        for area in &inner.initial_memory_regions[..inner.initial_memory_regions_num] {
            let area_end = area
                .base
                .data()
                .checked_add(area.size)
                .ok_or(SystemError::EINVAL)?;
            if area.base.data() < end && base.data() < area_end {
                let needs_change = if set {
                    !area.flags.contains(flags)
                } else {
                    area.flags.intersects(flags)
                };
                if needs_change {
                    let first = base.data().max(area.base.data());
                    let last = end.min(area_end);
                    match &mut changed_range {
                        Some((_, previous_end)) => *previous_end = last,
                        None => changed_range = Some((first, last)),
                    }
                }
            }
        }
        // Only split the envelope that needs changed flags. An already
        // satisfied prefix/suffix requires no new boundary, even when the
        // fixed region table is full. Existing flags within the envelope are
        // changed idempotently and physical holes are never added as RAM.
        let Some((first, last)) = changed_range else {
            return Ok(());
        };
        base = PhysAddr::new(first);
        size = last - first;
        let (start_index, end_index) = self.isolate_range(&mut inner, base, size)?;
        for i in start_index..end_index {
            if set {
                inner.initial_memory_regions[i].flags |= flags;
            } else {
                inner.initial_memory_regions[i].flags &= !flags;
            }
        }

        let num = inner.initial_memory_regions_num as isize;
        self.do_merge_blocks(&mut inner, 0, num);
        return Ok(());
    }

    /// 标记内存区域为保留区域
    pub fn reserve_block(&self, base: PhysAddr, size: usize) -> Result<(), SystemError> {
        return self.set_or_clear_flags(base, size, true, MemoryAreaAttr::RESERVED);
    }

    /// 判断[base, base+size)与已有区域是否有重叠
    pub fn is_overlapped(&self, base: PhysAddr, size: usize) -> bool {
        let inner = self.inner.lock();
        return self.do_is_overlapped(base, size, false, &inner);
    }

    /// 判断[base, base+size)与已有Reserved区域是否有重叠
    pub fn is_overlapped_with_reserved(&self, base: PhysAddr, size: usize) -> bool {
        let inner = self.inner.lock();
        return self.do_is_overlapped(base, size, true, &inner);
    }

    fn do_is_overlapped(
        &self,
        base: PhysAddr,
        size: usize,
        require_reserved: bool,
        inner: &SpinLockGuard<'_, InnerMemBlockManager>,
    ) -> bool {
        let mut res = false;
        for i in 0..inner.initial_memory_regions_num {
            if require_reserved
                && !inner.initial_memory_regions[i]
                    .flags
                    .contains(MemoryAreaAttr::RESERVED)
            {
                // 忽略非保留区域
                continue;
            }

            let range_base = inner.initial_memory_regions[i].base;
            let range_end = range_base + inner.initial_memory_regions[i].size;
            if (base >= range_base && base < range_end)
                || (base + size > range_base && base + size <= range_end)
                || (base <= range_base && base + size >= range_end)
            {
                res = true;
                break;
            }
        }

        return res;
    }

    /// 生成迭代器
    pub fn to_iter(&self) -> MemBlockIter<'_> {
        let inner = self.inner.lock();
        return MemBlockIter {
            inner,
            index: 0,
            usable_only: false,
        };
    }

    /// 生成迭代器，迭代所有可用的物理内存区域
    pub fn to_iter_available(&self) -> MemBlockIter<'_> {
        let inner = self.inner.lock();
        return MemBlockIter {
            inner,
            index: 0,
            usable_only: true,
        };
    }

    /// 获取初始内存区域数量
    pub fn total_initial_memory_regions(&self) -> usize {
        let inner = self.inner.lock();
        return inner.initial_memory_regions_num;
    }

    /// 根据索引获取初始内存区域
    pub fn get_initial_memory_region(&self, index: usize) -> Option<PhysMemoryArea> {
        let inner = self.inner.lock();
        return inner.initial_memory_regions[..inner.initial_memory_regions_num]
            .get(index)
            .copied();
    }
}

pub struct MemBlockIter<'a> {
    inner: SpinLockGuard<'a, InnerMemBlockManager>,
    index: usize,
    usable_only: bool,
}

#[allow(dead_code)]
impl MemBlockIter<'_> {
    /// 获取内存区域数量
    pub fn total_num(&self) -> usize {
        self.inner.initial_memory_regions_num
    }

    /// 获取指定索引的内存区域
    pub fn get_area(&self, index: usize) -> &PhysMemoryArea {
        &self.inner.initial_memory_regions[..self.inner.initial_memory_regions_num][index]
    }

    /// 获取当前索引
    pub fn current_index(&self) -> usize {
        self.index
    }
}

impl Iterator for MemBlockIter<'_> {
    type Item = PhysMemoryArea;

    fn next(&mut self) -> Option<Self::Item> {
        while self.index < self.inner.initial_memory_regions_num {
            if self.usable_only
                && !self.inner.initial_memory_regions[self.index]
                    .flags
                    .is_empty()
            {
                self.index += 1;
                if self.index >= self.inner.initial_memory_regions_num {
                    return None;
                }
                continue;
            }
            break;
        }
        if self.index >= self.inner.initial_memory_regions_num {
            return None;
        }
        let ret = self.inner.initial_memory_regions[self.index];
        self.index += 1;
        return Some(ret);
    }
}

bitflags! {
    /// 内存区域属性
    #[allow(clippy::bad_bit_mask)]
    pub struct MemoryAreaAttr: u32 {
        /// No special request
        const NONE = 0x0;
        /// Hotpluggable region
        const HOTPLUG = (1 << 0);
        /// Mirrored region
        const MIRROR = (1 << 1);
        /// do not add to kenrel direct mapping
        const NOMAP = (1 << 2);
        /// Always detected via a driver
        const DRIVER_MANAGED = (1 << 3);
        /// Memory is reserved
        const RESERVED = (1 << 4);
    }
}

/// Real fixed-region reservation boundaries; this private manager never changes
/// the live boot map. Static storage also avoids a large kernel-stack array.
#[cfg(feature = "mm_selftest")]
pub(crate) fn reservation_selftest() -> bool {
    static MANAGER: MemBlockManager = MemBlockManager::new();
    static SERIAL: SpinLock<()> = SpinLock::new(());
    let _serial = SERIAL.lock();
    let page = crate::arch::MMArch::PAGE_SIZE;
    #[cfg(all(target_arch = "x86_64", feature = "pvm"))]
    if !boot_publication_selftest(page) {
        return false;
    }
    let reset = |count: usize| {
        let mut inner = MANAGER.inner.lock();
        inner.initial_memory_regions_num = count;
        for (index, area) in inner.initial_memory_regions[..count].iter_mut().enumerate() {
            *area = PhysMemoryArea::new(
                PhysAddr::new(index * 8 * page),
                4 * page,
                MemoryAreaAttr::empty(),
            );
        }
    };
    let unchanged = |first_flags: MemoryAreaAttr, second_flags: MemoryAreaAttr| {
        let inner = MANAGER.inner.lock();
        inner.initial_memory_regions_num == MEMBLOCK_REGION_CAPACITY
            && inner
                .initial_memory_regions
                .iter()
                .enumerate()
                .all(|(index, area)| {
                    area.base.data() == index * 8 * page
                        && area.size == 4 * page
                        && area.flags
                            == match index {
                                0 => first_flags,
                                1 => second_flags,
                                _ => MemoryAreaAttr::empty(),
                            }
                })
    };
    reset(MEMBLOCK_REGION_CAPACITY);
    // One or two new boundary slots must be refused before the first split.
    for (start, size) in [(0, page), (page, 3 * page), (page, page)] {
        if MANAGER.reserve_block(PhysAddr::new(start), size) != Err(SystemError::ENOMEM)
            || !unchanged(MemoryAreaAttr::empty(), MemoryAreaAttr::empty())
        {
            return false;
        }
    }
    for (start, size) in [(usize::MAX - page + 1, page), (0, usize::MAX)] {
        if MANAGER.reserve_block(PhysAddr::new(start), size) != Err(SystemError::EINVAL)
            || !unchanged(MemoryAreaAttr::empty(), MemoryAreaAttr::empty())
        {
            return false;
        }
    }
    if MANAGER.reserve_block(PhysAddr::new(1), 0).is_err()
        || !unchanged(MemoryAreaAttr::empty(), MemoryAreaAttr::empty())
    {
        return false;
    }
    MANAGER.inner.lock().initial_memory_regions[0].flags = MemoryAreaAttr::RESERVED;
    if MANAGER.reserve_block(PhysAddr::new(page), page).is_err()
        || MANAGER.reserve_block(PhysAddr::new(1), 0).is_err()
        || !unchanged(MemoryAreaAttr::RESERVED, MemoryAreaAttr::empty())
        || MANAGER.mark_nomap(PhysAddr::new(page), page) != Err(SystemError::ENOMEM)
        || !unchanged(MemoryAreaAttr::RESERVED, MemoryAreaAttr::empty())
    {
        return false;
    }
    // Already satisfied first/last regions must not consume boundary slots.
    // Preserve NOMAP while setting and clearing RESERVED through the real
    // common flag operation, including gaps between the affected regions.
    reset(MEMBLOCK_REGION_CAPACITY);
    MANAGER.inner.lock().initial_memory_regions[0].flags =
        MemoryAreaAttr::RESERVED | MemoryAreaAttr::NOMAP;
    if MANAGER
        .reserve_block(PhysAddr::new(page), 11 * page)
        .is_err()
        || !unchanged(
            MemoryAreaAttr::RESERVED | MemoryAreaAttr::NOMAP,
            MemoryAreaAttr::RESERVED,
        )
    {
        return false;
    }
    reset(MEMBLOCK_REGION_CAPACITY);
    MANAGER.inner.lock().initial_memory_regions[1].flags =
        MemoryAreaAttr::RESERVED | MemoryAreaAttr::NOMAP;
    if MANAGER.reserve_block(PhysAddr::new(0), 9 * page).is_err()
        || !unchanged(
            MemoryAreaAttr::RESERVED,
            MemoryAreaAttr::RESERVED | MemoryAreaAttr::NOMAP,
        )
    {
        return false;
    }
    for trailing_satisfied in [false, true] {
        reset(MEMBLOCK_REGION_CAPACITY);
        {
            let mut inner = MANAGER.inner.lock();
            inner.initial_memory_regions[0].flags = MemoryAreaAttr::NOMAP;
            inner.initial_memory_regions[1].flags = MemoryAreaAttr::NOMAP;
            inner.initial_memory_regions[usize::from(!trailing_satisfied)].flags |=
                MemoryAreaAttr::RESERVED;
        }
        let (base, size) = if trailing_satisfied {
            (0, 9 * page)
        } else {
            (page, 11 * page)
        };
        if MANAGER
            .set_or_clear_flags(PhysAddr::new(base), size, false, MemoryAreaAttr::RESERVED)
            .is_err()
            || !unchanged(MemoryAreaAttr::NOMAP, MemoryAreaAttr::NOMAP)
        {
            return false;
        }
    }
    // Exactly two spare slots permit both splits. A later overlapping reserve
    // is idempotent and must preserve a pre-existing non-RAM-eligibility flag.
    reset(MEMBLOCK_REGION_CAPACITY - 2);
    if MANAGER.mark_nomap(PhysAddr::new(page), page).is_err()
        || MANAGER.reserve_block(PhysAddr::new(page), page).is_err()
        || MANAGER.reserve_block(PhysAddr::new(page), page).is_err()
        || MANAGER
            .reserve_block(PhysAddr::new(4 * page), 4 * page)
            .is_err()
    {
        return false;
    }
    let inner = MANAGER.inner.lock();
    inner.initial_memory_regions_num == MEMBLOCK_REGION_CAPACITY
        && inner.initial_memory_regions[0].base.data() == 0
        && inner.initial_memory_regions[0].size == page
        && inner.initial_memory_regions[0].flags.is_empty()
        && inner.initial_memory_regions[1].base.data() == page
        && inner.initial_memory_regions[1].size == page
        && inner.initial_memory_regions[1].flags
            == (MemoryAreaAttr::NOMAP | MemoryAreaAttr::RESERVED)
        && inner.initial_memory_regions[2].base.data() == 2 * page
        && inner.initial_memory_regions[2].size == 2 * page
        && inner.initial_memory_regions[2].flags.is_empty()
}

#[cfg(all(target_arch = "x86_64", feature = "pvm", feature = "mm_selftest"))]
fn boot_publication_selftest(page: usize) -> bool {
    static MANAGER: MemBlockManager = MemBlockManager::new();
    MANAGER.inner.lock().initial_memory_regions_num = 0;
    let regions = |count| {
        (0..count).map(|index| {
            let flags = if index % 2 == 0 {
                MemoryAreaAttr::empty()
            } else {
                MemoryAreaAttr::RESERVED
            };
            PhysMemoryArea::new(PhysAddr::new(index * page), page, flags)
        })
    };
    let boot_count = MEMBLOCK_REGION_CAPACITY - 4;
    if MANAGER.publish_boot_regions(regions(MEMBLOCK_REGION_CAPACITY + 1))
        != Err(SystemError::ENOMEM)
        || MANAGER.to_iter().count() != 0
        || MANAGER.get_initial_memory_region(0).is_some()
        || MANAGER.publish_boot_regions(regions(boot_count)) != Ok(boot_count)
        || MANAGER.publish_boot_regions(regions(1)) != Err(SystemError::EBUSY)
    {
        return false;
    }
    MANAGER.to_iter().count() == boot_count
        && MANAGER.to_iter_available().count() == boot_count.div_ceil(2)
        && MANAGER.get_initial_memory_region(boot_count).is_none()
}
