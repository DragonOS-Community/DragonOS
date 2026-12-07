use system_error::SystemError;

use crate::mm::{
    device_phys::{self, Mapping, MappingKind},
    early_ioremap::EarlyIoRemap,
    memblock::mem_block_manager,
    page::EntryFlags,
    vmalloc::DeviceVaLease,
    MMArch, MemoryManagementArch, PhysAddr, VirtAddr,
};

#[derive(Debug)]
pub(super) struct Backing {
    lease: DeviceVaLease,
}

impl Backing {
    pub(super) fn reserve(
        paddr: PhysAddr,
        length: usize,
        flags: EntryFlags<MMArch>,
        #[cfg(feature = "mm_selftest")] isolated: bool,
    ) -> Result<(VirtAddr, VirtAddr, Self), SystemError> {
        if !EarlyIoRemap::sealed() {
            return Err(SystemError::EAGAIN_OR_EWOULDBLOCK);
        }
        if flags.has_user()
            || !flags.present()
            || MappingKind::mmio(flags) != (MappingKind::Mmio { pat_index: 0 })
        {
            return Err(SystemError::EINVAL);
        }
        let physical = Mapping::new(paddr, length, length, MappingKind::Linear)?;
        let extent = physical.extent();
        if !MMArch::pvm_device_extent_is_external(extent.clone())
            || mem_block_manager().to_iter().any(|region| {
                let base = region.base.data();
                base < extent.end && extent.start < base.saturating_add(region.size)
            })
        {
            return Err(SystemError::ERANGE);
        }
        let lease = DeviceVaLease::reserve(
            paddr,
            length,
            #[cfg(feature = "mm_selftest")]
            isolated,
        )?;
        let start = lease.mapping_start();
        let end = start + length;
        device_phys::reserve(start, physical)?;
        Ok((start, end, Self { lease }))
    }
}

impl Drop for Backing {
    fn drop(&mut self) {
        device_phys::release(self.lease.mapping_start());
    }
}

pub(super) fn segment_count(start: VirtAddr, length: usize) -> usize {
    let large = super::level_size(1).unwrap();
    let page = MMArch::PAGE_SIZE;
    let prefix = ((large - start.data() % large) % large).min(length);
    let remaining = length - prefix;
    prefix / page + remaining / large + remaining % large / page
}

#[cfg(feature = "mm_selftest")]
pub(crate) fn selftest_report() -> Result<alloc::string::String, SystemError> {
    use super::DeviceLinearMapping;
    use crate::{
        arch::{
            mm::{LockedFrameAllocator, PageMapper},
            CurrentIrqArch,
        },
        exception::InterruptArch,
        libs::mutex::Mutex,
        mm::{kernel_mapper::KernelMapper, ucontext::AddressSpace, PageTableKind},
    };

    static TEST_LOCK: Mutex<()> = Mutex::new(());
    let _serial = TEST_LOCK.lock();
    let large = super::level_size(1).unwrap();
    let page = MMArch::PAGE_SIZE;
    let physical = PhysAddr::new((1 << 40) + large - page);
    let length = large + 2 * page;
    let flags = EntryFlags::new().set_user(false);
    let reserved = mem_block_manager()
        .to_iter()
        .find(|region| {
            region
                .flags
                .contains(crate::mm::memblock::MemoryAreaAttr::RESERVED)
                && region.size >= page
        })
        .ok_or(SystemError::EIO)?;
    let reserved_denied = matches!(
        DeviceLinearMapping::new(reserved.base, page, flags),
        Err(SystemError::ERANGE)
    );
    let mut failed_start = None;
    let failed = DeviceLinearMapping::new_with_contention(
        physical,
        length,
        flags,
        || {},
        Some(&mut |installed, start| {
            failed_start = Some(start);
            installed == 2
        }),
    );
    let failed_start = failed_start.ok_or(SystemError::EIO)?;
    let rollback =
        matches!(failed, Err(SystemError::ENOMEM)) && device_phys::get(failed_start).is_none() && {
            let mapper = KernelMapper::lock();
            mapper.get_table(failed_start, 0).is_none()
                && mapper.get_entry(failed_start + page, 1).is_none()
        };
    if !rollback {
        return Ok(alloc::string::String::from("rollback=failed\n"));
    }

    let mapping = DeviceLinearMapping::new_with_contention(
        physical,
        length,
        flags,
        || {},
        Some(&mut |_, _| false),
    )?;
    let start = mapping.checked_vaddr(0, length)?;
    let layout = mapping
        .segments
        .iter()
        .map(|segment| (segment.vaddr, segment.paddr, segment.size))
        .eq([
            (start, physical, page),
            (start + page, physical + page, large),
            (start + page + large, physical + page + large, page),
        ]);
    let mm = AddressSpace::current()?;
    let user_paddr = mm.table_paddr();
    {
        let _irq = unsafe { CurrentIrqArch::save_and_disable_irq() };
        if !unsafe { crate::arch::x86_64::mm::pvm_user_root_matches(user_paddr) } {
            return Err(SystemError::EIO);
        }
    }
    let user_root =
        unsafe { PageMapper::new(PageTableKind::User, user_paddr, LockedFrameAllocator) };
    let roles = {
        let kernel = KernelMapper::lock();
        [(0, 0), (page, 1), (page + large, 0)]
            .into_iter()
            .all(|(offset, level)| {
                kernel
                    .get_entry(start + offset, level)
                    .is_some_and(|entry| {
                        let flags = entry.flags();
                        entry.present()
                            && !flags.has_user()
                            && (level == 0 || flags.has_flag(MMArch::ENTRY_FLAG_HUGE_PAGE))
                            && entry.address().ok() == Some(physical + offset)
                    })
                    && (0..MMArch::PAGE_LEVELS - 1).all(|level| {
                        user_root
                            .get_entry(start + offset, level)
                            .is_none_or(|entry| {
                                !entry.present()
                                    || (level != 0
                                        && !MMArch::entry_is_leaf(level, entry.flags().data()))
                            })
                    })
            })
    };
    drop(mapping);
    let released = device_phys::get(start).is_none() && {
        let kernel = KernelMapper::lock();
        kernel.get_table(start, 0).is_none()
            && kernel.get_entry(start + page, 1).is_none()
            && kernel.get_table(start + page + large, 0).is_none()
    };
    let status = |pass| if pass { "ok" } else { "failed" };
    Ok(alloc::format!(
        "rollback=ok\nlayout={}\nroot_isolation={}\nrelease={}\nva_reused={}\nreserved_ram={}\n",
        status(layout),
        status(roles),
        status(released),
        status(start == failed_start),
        status(reserved_denied)
    ))
}

#[cfg(test)]
#[test]
fn counts_only_prefix_large_leaves_and_suffix() {
    let large = super::level_size(1).unwrap();
    let page = MMArch::PAGE_SIZE;
    assert_eq!(
        segment_count(VirtAddr::new(large - page), large + 2 * page),
        3
    );
    assert_eq!(segment_count(VirtAddr::new(large), 2 * large), 2);
    assert_eq!(segment_count(VirtAddr::new(page), 2 * page), 2);
}
