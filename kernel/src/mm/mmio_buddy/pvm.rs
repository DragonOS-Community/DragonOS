use system_error::SystemError;

use crate::arch::mm::PageMapper;
use crate::mm::{
    device_phys::{self, Mapping, MappingKind},
    kernel_mapper::KernelMapper,
    page::EntryFlags,
    tlb::flush_tlb_kernel_range,
    MMArch, MemoryManagementArch, PhysAddr, VirtAddr,
};

pub(super) enum PhysicalSource {
    Device,
    Firmware,
}

pub(super) fn assert_registered(vaddr: VirtAddr, size: usize) {
    assert_eq!(
        device_phys::get(vaddr).map(|mapping| mapping.va_length),
        Some(size)
    );
}

pub(super) unsafe fn map(
    vaddr: VirtAddr,
    size: usize,
    paddr: PhysAddr,
    length: usize,
    flags: EntryFlags<MMArch>,
    source: PhysicalSource,
) -> Result<(), SystemError> {
    let length = length
        .checked_next_multiple_of(MMArch::PAGE_SIZE)
        .ok_or(SystemError::EOVERFLOW)?;
    let flags = flags.set_page_global(false);
    if !flags.present() {
        return Err(SystemError::EINVAL);
    }
    let mapping = Mapping::new(paddr, length, size, MappingKind::mmio(flags))?;
    if matches!(source, PhysicalSource::Device)
        && !MMArch::pvm_device_extent_is_external(mapping.extent())
    {
        return Err(SystemError::ERANGE);
    }
    device_phys::reserve(vaddr, mapping)?;

    let (result, installed) = {
        let mut guard = KernelMapper::lock();
        match guard.as_mut() {
            Some(mapper) => {
                let mut installed = 0;
                while installed < length {
                    let address = vaddr + installed;
                    if mapper.translate(address).is_some() {
                        break;
                    }
                    let Some(flush) = mapper.map_phys(address, paddr + installed, flags) else {
                        break;
                    };
                    flush.ignore();
                    installed += MMArch::PAGE_SIZE;
                }
                if installed == length {
                    (Ok(()), installed)
                } else {
                    clear_pages(mapper, vaddr, installed);
                    (Err(SystemError::EBUSY), installed)
                }
            }
            None => (Err(SystemError::EAGAIN_OR_EWOULDBLOCK), 0),
        }
    };
    if installed != 0 {
        flush_tlb_kernel_range(vaddr, vaddr + installed, false);
    }
    if result.is_err() {
        device_phys::release(vaddr);
    }
    result
}

pub(super) fn unmap(vaddr: VirtAddr, size: usize, mapped: bool) -> Result<(), SystemError> {
    let mapping = match (mapped, device_phys::get(vaddr)) {
        (false, None) => return Ok(()),
        (true, Some(mapping)) if mapping.va_length == size => mapping,
        _ => return Err(SystemError::EINVAL),
    };
    {
        let mut guard = KernelMapper::lock();
        let mapper = guard.as_mut().ok_or(SystemError::EAGAIN_OR_EWOULDBLOCK)?;
        unsafe { clear_pages(mapper, vaddr, mapping.length) };
    }
    flush_tlb_kernel_range(vaddr, vaddr + mapping.length, false);
    device_phys::release(vaddr);
    Ok(())
}

unsafe fn clear_pages(mapper: &mut PageMapper, vaddr: VirtAddr, length: usize) {
    for offset in (0..length).step_by(MMArch::PAGE_SIZE) {
        let (_, _, flush) = mapper
            .unmap_phys(vaddr + offset, false)
            .expect("registered MMIO leaf disappeared");
        flush.ignore();
    }
}
