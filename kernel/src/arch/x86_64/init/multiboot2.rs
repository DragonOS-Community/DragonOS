use core::hint::spin_loop;

use acpi::rsdp::Rsdp;
use alloc::string::{String, ToString};
use multiboot2::{BootInformation, BootInformationHeader, MemoryAreaType, RsdpV1Tag};
use system_error::SystemError;

use crate::{
    arch::mm::x86_64_set_kernel_load_base_paddr,
    driver::{
        serial::serial8250::send_to_default_serial8250_port,
        video::fbdev::{
            base::{BootTimeScreenInfo, BootTimeVideoType},
            vesafb::vesafb_early_map,
        },
    },
    init::{
        boot::{register_boot_callbacks, BootCallbacks, BootloaderAcpiArg},
        boot_params,
    },
    libs::lazy_init::Lazy,
    mm::{memblock::mem_block_manager, PhysAddr},
};

use super::rsdp::{cache_bios_rsdp_result, cached_bios_rsdp};

pub(super) const MULTIBOOT2_ENTRY_MAGIC: u32 = multiboot2::MAGIC;
static MB2_INFO: Lazy<BootInformation> = Lazy::new();
const MB2_RAW_INFO_MAX_SIZE: usize = 4096;

#[repr(C, align(8))]
struct AlignedBootInformation([u8; MB2_RAW_INFO_MAX_SIZE]);

static mut MB2_RAW_INFO: AlignedBootInformation =
    AlignedBootInformation([0; MB2_RAW_INFO_MAX_SIZE]);

fn has_efi_context(boot_info: &BootInformation) -> bool {
    boot_info.efi_sdt32_tag().is_some()
        || boot_info.efi_sdt64_tag().is_some()
        || boot_info.efi_memory_map_tag().is_some()
        || boot_info.efi_bs_not_exited_tag().is_some()
        || boot_info.efi_ih32_tag().is_some()
        || boot_info.efi_ih64_tag().is_some()
}

fn mb2_rsdp_v1_tag_to_rsdp_struct(tag: &RsdpV1Tag) -> Rsdp {
    Rsdp {
        signature: tag.signature,
        checksum: tag.checksum,
        oem_id: tag.oem_id,
        revision: tag.revision,
        rsdt_address: tag.rsdt_address,
        length: 0,
        xsdt_address: 0,
        ext_checksum: 0,
        reserved: [0u8; 3],
    }
}

fn mb2_rsdp_v2_tag_to_rsdp_struct(tag: &multiboot2::RsdpV2Tag) -> Rsdp {
    Rsdp {
        signature: tag.signature,
        checksum: tag.checksum,
        oem_id: tag.oem_id,
        revision: tag.revision,
        rsdt_address: tag.rsdt_address,
        length: tag.length,
        xsdt_address: tag.xsdt_address,
        ext_checksum: tag.ext_checksum,
        reserved: tag._reserved,
    }
}
struct Mb2Callback;

impl BootCallbacks for Mb2Callback {
    fn init_bootloader_name(&self) -> Result<Option<String>, SystemError> {
        let name = MB2_INFO
            .get()
            .boot_loader_name_tag()
            .expect("MB2: Bootloader name tag not found!")
            .name()
            .expect("Failed to parse bootloader name!")
            .to_string();
        Ok(Some(name))
    }

    fn init_acpi_args(&self) -> Result<BootloaderAcpiArg, SystemError> {
        let boot_info = MB2_INFO.get();
        if let Some(v2_tag) = boot_info.rsdp_v2_tag() {
            return Ok(BootloaderAcpiArg::Xsdt(mb2_rsdp_v2_tag_to_rsdp_struct(
                v2_tag,
            )));
        }
        if let Some(v1_tag) = boot_info.rsdp_v1_tag() {
            return Ok(BootloaderAcpiArg::Rsdt(mb2_rsdp_v1_tag_to_rsdp_struct(
                v1_tag,
            )));
        }
        if let Some(paddr) = cached_bios_rsdp()? {
            log::info!("multiboot2: found RSDP at {:#x}", paddr.data());
            return Ok(BootloaderAcpiArg::Rsdp(paddr));
        }

        Ok(BootloaderAcpiArg::NotProvided)
    }

    fn init_kernel_cmdline(&self) -> Result<(), SystemError> {
        let cmdline = MB2_INFO
            .get()
            .command_line_tag()
            .expect("Mb2: Command line tag not found!")
            .cmdline()
            .expect("Mb2: Failed to parse command line!");
        boot_params()
            .write_irqsave()
            .boot_cmdline_append(cmdline.as_bytes());
        Ok(())
    }

    fn early_init_framebuffer_info(
        &self,
        scinfo: &mut BootTimeScreenInfo,
    ) -> Result<(), SystemError> {
        let Some(Ok(fb_tag)) = MB2_INFO.get().framebuffer_tag() else {
            return Err(SystemError::ENODEV);
        };
        let width = fb_tag.width();
        let height = fb_tag.height();
        scinfo.is_vga = true;
        scinfo.lfb_base = PhysAddr::new(fb_tag.address() as usize);

        let fb_type = fb_tag.buffer_type().unwrap();
        match fb_type {
            multiboot2::FramebufferType::Indexed { palette: _ } => todo!(),
            multiboot2::FramebufferType::RGB { red, green, blue } => {
                scinfo.lfb_width = width;
                scinfo.lfb_height = height;
                scinfo.video_type = BootTimeVideoType::Vlfb;
                scinfo.lfb_depth = fb_tag.bpp();
                scinfo.red_pos = red.position;
                scinfo.red_size = red.size;
                scinfo.green_pos = green.position;
                scinfo.green_size = green.size;
                scinfo.blue_pos = blue.position;
                scinfo.blue_size = blue.size;
            }
            multiboot2::FramebufferType::Text => {
                scinfo.origin_video_cols = width as u8;
                scinfo.origin_video_lines = height as u8;
                scinfo.video_type = BootTimeVideoType::Mda;
                scinfo.lfb_depth = 8;
            }
        };

        scinfo.lfb_size = (width * height * (scinfo.lfb_depth as u32).div_ceil(8)) as usize;

        scinfo.lfb_virt_base = Some(vesafb_early_map(scinfo.lfb_base, scinfo.lfb_size)?);

        return Ok(());
    }

    fn early_init_memory_blocks(&self) -> Result<(), SystemError> {
        let mb2_info = MB2_INFO.get();
        send_to_default_serial8250_port("init_memory_area_from_multiboot2\n\0".as_bytes());

        let mem_regions_tag = mb2_info
            .memory_map_tag()
            .expect("MB2: Memory map tag not found!");
        let mut total_mem_size = 0usize;
        let mut usable_mem_size = 0usize;
        for region in mem_regions_tag.memory_areas() {
            let start = PhysAddr::new(region.start_address() as usize);
            let size = region.size() as usize;
            let area_typ = MemoryAreaType::from(region.typ());
            total_mem_size += size;

            match area_typ {
                MemoryAreaType::Available => {
                    usable_mem_size += size;
                    mem_block_manager()
                        .add_block(start, size)
                        .unwrap_or_else(|e| {
                            log::warn!(
                                "Failed to add memory block: base={:?}, size={:#x}, error={:?}",
                                start,
                                size,
                                e
                            );
                        });
                }

                _ => {
                    mem_block_manager()
                        .reserve_block(start, size)
                        .unwrap_or_else(|e| {
                            log::warn!(
                                "Failed to reserve memory block: base={:?}, size={:#x}, error={:?}",
                                start,
                                size,
                                e
                            );
                        });
                }
            }
        }
        send_to_default_serial8250_port("init_memory_area_from_multiboot2 end\n\0".as_bytes());
        log::info!(
            "Total memory size: {:#x}, Usable memory size: {:#x}",
            total_mem_size,
            usable_mem_size
        );

        // Add the boot module region since Grub does not specify it.
        let mb2_module_tag = mb2_info.module_tags();
        for module in mb2_module_tag {
            let start = PhysAddr::new(module.start_address() as usize);
            let size = module.module_size() as usize;
            mem_block_manager()
                .reserve_block(start, size)
                .unwrap_or_else(|e| {
                    log::warn!(
                        "Failed to reserve memory block for mb2 modules: base={:?}, size={:#x}, error={:?}",
                        start,
                        size,
                        e
                    );
                });
        }

        // setup kernel load base
        self.setup_kernel_load_base();

        // Legacy BIOS fallback is valid only when no ACPI tag and no EFI
        // context were supplied. UEFI systems must use their configuration
        // table and must not probe the fixed Legacy BIOS regions.
        if mb2_info.rsdp_v2_tag().is_none()
            && mb2_info.rsdp_v1_tag().is_none()
            && !has_efi_context(mb2_info)
        {
            cache_bios_rsdp_result();
        }

        Ok(())
    }

    fn init_initramfs(&self) -> Result<(), SystemError> {
        log::error!("x86 mb2, init_initramfs is not impled");
        Ok(())
    }

    fn init_memmap_sysfs(&self) -> Result<(), SystemError> {
        // 没测试过, 可能有问题
        crate::mm::sysfs::early_memmap_init();

        let mb2_info = MB2_INFO.get();
        let mem_regions_tag = mb2_info
            .memory_map_tag()
            .expect("MB2: Memory map tag not found!");

        for (i, region) in mem_regions_tag.memory_areas().iter().enumerate() {
            let t = match MemoryAreaType::from(region.typ()) {
                MemoryAreaType::Available => 1,
                MemoryAreaType::Reserved => 2,
                MemoryAreaType::AcpiAvailable => 3,
                _ => 4,
            };

            let memmapd = crate::mm::sysfs::MemmapDesc::new(
                i.to_string(),
                region.start_address() as usize,
                (region.start_address() + region.size()) as usize,
                t,
            );
            crate::mm::sysfs::memmap_desc_manager().insert(i, memmapd);
        }

        Ok(())
    }

    fn init_memmap_bp(&self) -> Result<(), SystemError> {
        let mb2_info = MB2_INFO.get();
        let mem_regions_tag = mb2_info
            .memory_map_tag()
            .expect("MB2: Memory map tag not found!");

        let mut bp = boot_params().write_irqsave();
        let total_regions = mem_regions_tag.memory_areas().len();
        for (imported, region) in mem_regions_tag.memory_areas().iter().enumerate() {
            // Multiboot2 memory map type 与 E820 常见值兼容（1/2/3/4/5），
            // 对于扩展类型（如 7/12）按原值透传，便于后续 PMEM 识别。
            if !bp
                .arch
                .add_e820_entry(region.start_address(), region.size(), region.typ().into())
            {
                log::warn!(
                    "MB2 E820 map truncated: imported {} of {} entries (capacity={})",
                    imported,
                    total_regions,
                    bp.arch.e820_table.len()
                );
                break;
            }
        }
        Ok(())
    }
}

impl Mb2Callback {
    fn setup_kernel_load_base(&self) {
        let mb2_info = MB2_INFO.get();
        let kernel_start = mb2_info
            .load_base_addr_tag()
            .expect("MB2: Load base address tag not found!")
            .load_base_addr();
        let loadbase = PhysAddr::new(kernel_start as usize);
        x86_64_set_kernel_load_base_paddr(loadbase);
    }
}
pub(super) fn early_multiboot2_init(boot_magic: u32, boot_info: u64) -> Result<(), SystemError> {
    assert_eq!(boot_magic, MULTIBOOT2_ENTRY_MAGIC);
    let bi_ptr = boot_info as usize as *const BootInformationHeader;
    let bi_size = unsafe { (*bi_ptr).total_size() as usize };
    assert!(bi_size <= MB2_RAW_INFO_MAX_SIZE);
    let raw_info = core::ptr::addr_of_mut!(MB2_RAW_INFO).cast::<u8>();
    unsafe {
        core::ptr::copy_nonoverlapping(bi_ptr.cast::<u8>(), raw_info, bi_size);
    }

    let boot_info = unsafe { BootInformation::load(raw_info.cast::<BootInformationHeader>()) }
        .inspect_err(|_| loop {
            spin_loop();
        })
        .unwrap();

    MB2_INFO.init(boot_info);

    register_boot_callbacks(&Mb2Callback);

    return Ok(());
}
