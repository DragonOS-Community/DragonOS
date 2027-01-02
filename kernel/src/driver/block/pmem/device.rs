use alloc::{
    string::{String, ToString},
    sync::{Arc, Weak},
    vec::Vec,
};
use core::{
    any::Any,
    fmt::Debug,
    sync::atomic::{compiler_fence, Ordering},
};
use system_error::SystemError;

use crate::{
    driver::base::{
        block::{
            block_device::{BlockDevice, BlockId, GeneralBlockRange, LBA_SIZE},
            disk_info::Partition,
            manager::BlockDevMeta,
        },
        class::Class,
        device::{
            bus::Bus,
            device_number::{DeviceNumber, Major},
            driver::Driver,
            DevName, Device, DeviceCommonData, DeviceType, IdTable,
        },
        kobject::{KObjType, KObject, KObjectCommonData, KObjectState, LockedKObjectState},
        kset::KSet,
    },
    filesystem::{
        devfs::{DevFS, DeviceINode, LockedDevFSInode},
        kernfs::KernFSInode,
        vfs::{utils::DName, FilePrivateData, IndexNode, InodeFlags, InodeId, InodeMode, Metadata},
    },
    libs::{
        align::{page_align_down, page_align_up},
        mutex::MutexGuard,
        rwlock::RwLock,
        rwsem::{RwSemReadGuard, RwSemWriteGuard},
        spinlock::{SpinLock, SpinLockGuard},
    },
    mm::{
        device_linear::DeviceLinearMapping, mmio_buddy::mmio_pool, page::EntryFlags,
        MemoryManagementArch, PhysAddr,
    },
};

use super::{PmemAccessMode, PmemProvider, PmemRegion, PmemRegionSource, PmemReservation};

const PMEM_BASENAME: &str = "pmem";
const PMEM_WINDOW_CHUNK_SIZE: usize = 1024 * 1024;

#[derive(Debug)]
struct InnerPmemBlockDevice {
    device_common: DeviceCommonData,
    kobject_common: KObjectCommonData,
}

#[cast_to([sync] Device, DeviceINode)]
pub struct PmemBlockDevice {
    blkdev_meta: BlockDevMeta,
    inner: SpinLock<InnerPmemBlockDevice>,
    locked_kobj_state: LockedKObjectState,
    self_ref: Weak<Self>,
    parent: RwLock<Weak<LockedDevFSInode>>,
    fs: RwLock<Weak<DevFS>>,
    hint: core::sync::atomic::AtomicU8,
    metadata: Metadata,
    region_start: PhysAddr,
    usable_size: usize,
    access: PmemAccessMode,
    provider: Option<Arc<dyn PmemProvider>>,
    mapping: Option<DeviceLinearMapping>,
    #[cfg(target_arch = "x86_64")]
    writeback: Option<crate::arch::x86_64::mm::cache::CacheWriteback>,
    // Field order matters: the mapping is torn down before its physical reservation.
    _reservation: PmemReservation,
}

impl Debug for PmemBlockDevice {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("PmemBlockDevice")
            .field("devname", &self.blkdev_meta.devname)
            .field("region_start", &self.region_start)
            .field("usable_size", &self.usable_size)
            .field("access", &self.access)
            .finish()
    }
}

impl PmemBlockDevice {
    pub(super) fn new(
        region: PmemRegion,
        id: usize,
        reservation: PmemReservation,
    ) -> Result<Arc<Self>, SystemError> {
        let usable_size = region.size / LBA_SIZE * LBA_SIZE;
        let devname = DevName::new(format!("{PMEM_BASENAME}{id}"), id);

        #[cfg(target_arch = "x86_64")]
        let writeback = if region.source == PmemRegionSource::Virtio
            && region.start.check_aligned(crate::arch::MMArch::PAGE_SIZE)
            && region.size.is_multiple_of(crate::arch::MMArch::PAGE_SIZE)
        {
            crate::arch::x86_64::mm::cache::CacheWriteback::detect()
        } else {
            None
        };
        #[cfg(target_arch = "x86_64")]
        let mapping = if writeback.is_some() {
            let flags = EntryFlags::new()
                .set_user(false)
                .set_write(true)
                .set_execute(false)
                .set_page_cache_disable(false)
                .set_page_write_through(false)
                .set_page_global(false);
            Some(DeviceLinearMapping::new(region.start, region.size, flags)?)
        } else {
            None
        };
        #[cfg(not(target_arch = "x86_64"))]
        let mapping = None;

        Ok(Arc::new_cyclic(|self_ref| {
            let blkdev_meta = BlockDevMeta::new(devname, Major::PMEM_BLK_MAJOR);
            let raw_dev = DeviceNumber::new(blkdev_meta.major, blkdev_meta.base_minor);

            Self {
                blkdev_meta,
                inner: SpinLock::new(InnerPmemBlockDevice {
                    device_common: DeviceCommonData::default(),
                    kobject_common: KObjectCommonData::default(),
                }),
                locked_kobj_state: LockedKObjectState::default(),
                self_ref: self_ref.clone(),
                parent: RwLock::new(Weak::default()),
                fs: RwLock::new(Weak::default()),
                hint: core::sync::atomic::AtomicU8::new(0),
                metadata: Metadata {
                    write_hint: 0,
                    dev_id: 0,
                    inode_id: InodeId::new(0),
                    size: (usable_size.min(i64::MAX as usize)) as i64,
                    blk_size: LBA_SIZE,
                    blocks: usable_size / LBA_SIZE,
                    atime: Default::default(),
                    mtime: Default::default(),
                    ctime: Default::default(),
                    btime: Default::default(),
                    file_type: crate::filesystem::vfs::FileType::BlockDevice,
                    mode: InodeMode::from_bits_truncate(0o644),
                    flags: InodeFlags::empty(),
                    nlinks: 1,
                    uid: 0,
                    gid: 0,
                    raw_dev,
                },
                region_start: region.start,
                usable_size,
                access: region.access,
                provider: region.provider,
                mapping,
                #[cfg(target_arch = "x86_64")]
                writeback,
                _reservation: reservation,
            }
        }))
    }

    pub fn region_start(&self) -> PhysAddr {
        self.region_start
    }

    pub fn usable_size(&self) -> usize {
        self.usable_size
    }

    fn inner(&self) -> SpinLockGuard<'_, InnerPmemBlockDevice> {
        self.inner.lock_irqsave()
    }

    fn checked_io_range(&self, offset: usize, len: usize) -> Result<(), SystemError> {
        let end = offset.checked_add(len).ok_or(SystemError::EOVERFLOW)?;
        if end > self.usable_size {
            return Err(SystemError::ENOSPC);
        }
        Ok(())
    }

    pub(crate) fn has_direct_mapping(&self) -> bool {
        self.mapping.is_some()
    }

    pub(crate) fn direct_paddr(&self, offset: usize, len: usize) -> Result<PhysAddr, SystemError> {
        self.checked_io_range(offset, len)?;
        self.mapping
            .as_ref()
            .ok_or(SystemError::EOPNOTSUPP_OR_ENOTSUP)?
            .checked_paddr(offset, len)
    }

    pub(crate) fn copy_from_pmem(&self, offset: usize, buf: &mut [u8]) -> Result<(), SystemError> {
        self.checked_io_range(offset, buf.len())?;
        if let Some(mapping) = &self.mapping {
            let src = mapping.checked_vaddr(offset, buf.len())?;
            unsafe {
                core::ptr::copy_nonoverlapping(
                    src.data() as *const u8,
                    buf.as_mut_ptr(),
                    buf.len(),
                );
            }
            return Ok(());
        }
        self.copy_pmem_window(offset, buf)
    }

    fn copy_to_pmem(&self, offset: usize, buf: &[u8]) -> Result<(), SystemError> {
        self.checked_io_range(offset, buf.len())?;
        if let Some(mapping) = &self.mapping {
            let dst = mapping.checked_vaddr(offset, buf.len())?;
            unsafe {
                core::ptr::copy_nonoverlapping(buf.as_ptr(), dst.data() as *mut u8, buf.len());
                #[cfg(target_arch = "x86_64")]
                self.writeback
                    .as_ref()
                    .expect("WB mapping without cache writeback")
                    .flush(dst.data(), buf.len())?;
            }
            return Ok(());
        }
        let mut owned = buf;
        let mut copied = 0;
        while !owned.is_empty() {
            let phys = self.region_start.add(offset + copied);
            let page_base = page_align_down(phys.data());
            let page_offset = phys.data() - page_base;
            let chunk_len = owned.len().min(PMEM_WINDOW_CHUNK_SIZE - page_offset);
            let map_size = page_align_up(page_offset + chunk_len);
            let guard = mmio_pool().create_mmio(map_size)?;
            let mapped = unsafe { guard.map_any_phys(PhysAddr::new(page_base), map_size)? };
            unsafe {
                core::ptr::copy_nonoverlapping(
                    owned.as_ptr(),
                    (mapped.data() + page_offset) as *mut u8,
                    chunk_len,
                );
            }
            compiler_fence(Ordering::SeqCst);
            owned = &owned[chunk_len..];
            copied += chunk_len;
        }
        Ok(())
    }

    fn copy_pmem_window(&self, offset: usize, buf: &mut [u8]) -> Result<(), SystemError> {
        let mut copied = 0;
        while copied < buf.len() {
            let phys = self.region_start.add(offset + copied);
            let page_base = page_align_down(phys.data());
            let page_offset = phys.data() - page_base;
            let chunk_len = (buf.len() - copied).min(PMEM_WINDOW_CHUNK_SIZE - page_offset);
            let map_size = page_align_up(page_offset + chunk_len);
            let guard = mmio_pool().create_mmio(map_size)?;
            let mapped = unsafe { guard.map_any_phys(PhysAddr::new(page_base), map_size)? };
            unsafe {
                core::ptr::copy_nonoverlapping(
                    (mapped.data() + page_offset) as *const u8,
                    buf[copied..].as_mut_ptr(),
                    chunk_len,
                );
            }
            copied += chunk_len;
        }
        Ok(())
    }
}

impl IndexNode for PmemBlockDevice {
    fn rw_hint(&self, set: Option<u8>) -> Option<u8> {
        Some(crate::filesystem::vfs::atomic_rw_hint(&self.hint, set))
    }

    fn fs(&self) -> Arc<dyn crate::filesystem::vfs::FileSystem> {
        self.fs
            .read()
            .upgrade()
            .expect("PmemBlockDevice fs is not set")
    }

    fn as_any_ref(&self) -> &dyn Any {
        self
    }

    fn sync_file(
        &self,
        _datasync: bool,
        _data: MutexGuard<FilePrivateData>,
    ) -> Result<(), crate::mm::allocation::MemoryAllocationError> {
        let result: core::result::Result<_, system_error::SystemError> =
            <Self as BlockDevice>::sync(self);
        result.map_err(Into::into)
    }

    fn read_at(
        &self,
        _offset: usize,
        _len: usize,
        _buf: &mut [u8],
        _data: MutexGuard<FilePrivateData>,
    ) -> Result<usize, crate::mm::allocation::MemoryAllocationError> {
        let result: core::result::Result<_, system_error::SystemError> = Err(SystemError::ENOSYS);
        result.map_err(Into::into)
    }

    fn write_at(
        &self,
        _offset: usize,
        _len: usize,
        _buf: &[u8],
        _data: MutexGuard<FilePrivateData>,
    ) -> Result<usize, crate::mm::allocation::MemoryAllocationError> {
        let result: core::result::Result<_, system_error::SystemError> = Err(SystemError::EROFS);
        result.map_err(Into::into)
    }

    fn list(&self) -> Result<Vec<String>, SystemError> {
        Err(SystemError::ENOSYS)
    }

    fn metadata(&self) -> Result<Metadata, SystemError> {
        Ok(self.metadata.clone())
    }

    fn parent(&self) -> Result<Arc<dyn IndexNode>, SystemError> {
        let parent = self.parent.read();
        if let Some(parent) = parent.upgrade() {
            return Ok(parent as Arc<dyn IndexNode>);
        }
        Err(SystemError::ENOENT)
    }

    fn close(&self, _data: MutexGuard<FilePrivateData>) -> Result<(), SystemError> {
        Ok(())
    }

    fn dname(&self) -> Result<DName, SystemError> {
        Ok(DName::from(self.blkdev_meta.devname.clone().as_ref()))
    }

    fn open(
        &self,
        _data: MutexGuard<FilePrivateData>,
        _mode: &crate::filesystem::vfs::file::FileFlags,
    ) -> Result<(), crate::mm::allocation::MemoryAllocationError> {
        let result: core::result::Result<_, system_error::SystemError> = Ok(());
        result.map_err(Into::into)
    }
}

impl DeviceINode for PmemBlockDevice {
    fn set_fs(&self, fs: Weak<DevFS>) {
        *self.fs.write() = fs;
    }

    fn set_parent(&self, parent: Weak<LockedDevFSInode>) {
        *self.parent.write() = parent;
    }
}

impl BlockDevice for PmemBlockDevice {
    fn direct_access(
        &self,
    ) -> Result<Option<crate::driver::base::block::direct_access::DirectAccessRange>, SystemError>
    {
        let Some(provider) = &self.provider else {
            return Ok(None);
        };
        let block = self.self_ref.upgrade().ok_or(SystemError::ENODEV)?;
        Ok(provider
            .direct_access(block)?
            .map(crate::driver::base::block::direct_access::DirectAccessRange::new))
    }

    fn dev_name(&self) -> &DevName {
        &self.blkdev_meta.devname
    }

    fn blkdev_meta(&self) -> &BlockDevMeta {
        &self.blkdev_meta
    }

    fn disk_range(&self) -> GeneralBlockRange {
        let blocks = self.usable_size / LBA_SIZE;
        GeneralBlockRange::new(0, blocks).unwrap_or(GeneralBlockRange {
            lba_start: 0,
            lba_end: 0,
        })
    }

    fn read_at_sync(
        &self,
        lba_id_start: BlockId,
        count: usize,
        buf: &mut [u8],
    ) -> Result<usize, SystemError> {
        if count == 0 {
            return Ok(0);
        }

        let offset = lba_id_start
            .checked_mul(LBA_SIZE)
            .ok_or(SystemError::EOVERFLOW)?;
        let len = count.checked_mul(LBA_SIZE).ok_or(SystemError::EOVERFLOW)?;

        if len > buf.len() {
            return Err(SystemError::EINVAL);
        }

        let end = offset.checked_add(len).ok_or(SystemError::EOVERFLOW)?;
        if end > self.usable_size {
            return Err(SystemError::ENOSPC);
        }

        self.copy_from_pmem(offset, &mut buf[..len])?;

        Ok(len)
    }

    fn write_at_sync(
        &self,
        lba_id_start: BlockId,
        count: usize,
        buf: &[u8],
    ) -> Result<usize, SystemError> {
        if count == 0 {
            return Ok(0);
        }
        if self.access == PmemAccessMode::ReadOnly {
            return Err(SystemError::EROFS);
        }

        let offset = lba_id_start
            .checked_mul(LBA_SIZE)
            .ok_or(SystemError::EOVERFLOW)?;
        let len = count.checked_mul(LBA_SIZE).ok_or(SystemError::EOVERFLOW)?;

        if len > buf.len() {
            return Err(SystemError::EINVAL);
        }
        self.checked_io_range(offset, len)?;
        self.copy_to_pmem(offset, &buf[..len])?;
        Ok(len)
    }

    fn sync(&self) -> Result<(), SystemError> {
        if let Some(provider) = &self.provider {
            provider.flush()?;
        }
        Ok(())
    }

    fn supports_reliable_flush(&self) -> bool {
        self.provider.is_some()
    }

    fn blk_size_log2(&self) -> u8 {
        9
    }

    fn as_any_ref(&self) -> &dyn Any {
        self
    }

    fn device(&self) -> Arc<dyn Device> {
        self.self_ref.upgrade().unwrap()
    }

    fn block_size(&self) -> usize {
        LBA_SIZE
    }

    fn partitions(&self) -> Vec<Arc<Partition>> {
        Vec::new()
    }
}

impl Device for PmemBlockDevice {
    fn dev_type(&self) -> DeviceType {
        DeviceType::Block
    }

    fn id_table(&self) -> IdTable {
        IdTable::new(PMEM_BASENAME.to_string(), None)
    }

    fn bus(&self) -> Option<Weak<dyn Bus>> {
        self.inner().device_common.bus.clone()
    }

    fn set_bus(&self, bus: Option<Weak<dyn Bus>>) {
        self.inner().device_common.bus = bus;
    }

    fn class(&self) -> Option<Arc<dyn Class>> {
        let mut guard = self.inner();
        let class = guard.device_common.class.clone()?.upgrade();
        if class.is_none() {
            guard.device_common.class = None;
        }
        class
    }

    fn set_class(&self, class: Option<Weak<dyn Class>>) {
        self.inner().device_common.class = class;
    }

    fn driver(&self) -> Option<Arc<dyn Driver>> {
        let mut guard = self.inner();
        let driver = guard.device_common.driver.clone()?.upgrade();
        if driver.is_none() {
            guard.device_common.driver = None;
        }
        driver
    }

    fn set_driver(&self, driver: Option<Weak<dyn Driver>>) {
        self.inner().device_common.driver = driver;
    }

    fn is_dead(&self) -> bool {
        false
    }

    fn can_match(&self) -> bool {
        self.inner().device_common.can_match
    }

    fn set_can_match(&self, can_match: bool) {
        self.inner().device_common.can_match = can_match;
    }

    fn state_synced(&self) -> bool {
        true
    }

    fn dev_parent(&self) -> Option<Weak<dyn Device>> {
        self.inner().device_common.get_parent_weak_or_clear()
    }

    fn set_dev_parent(&self, parent: Option<Weak<dyn Device>>) {
        self.inner().device_common.parent = parent;
    }
}

impl KObject for PmemBlockDevice {
    fn as_any_ref(&self) -> &dyn Any {
        self
    }

    fn set_inode(&self, inode: Option<Arc<KernFSInode>>) {
        self.inner().kobject_common.kern_inode = inode;
    }

    fn inode(&self) -> Option<Arc<KernFSInode>> {
        self.inner().kobject_common.kern_inode.clone()
    }

    fn parent(&self) -> Option<Weak<dyn KObject>> {
        self.inner().kobject_common.parent.clone()
    }

    fn set_parent(&self, parent: Option<Weak<dyn KObject>>) {
        self.inner().kobject_common.parent = parent;
    }

    fn kset(&self) -> Option<Arc<KSet>> {
        self.inner().kobject_common.kset.clone()
    }

    fn set_kset(&self, kset: Option<Arc<KSet>>) {
        self.inner().kobject_common.kset = kset;
    }

    fn kobj_type(&self) -> Option<&'static dyn KObjType> {
        self.inner().kobject_common.kobj_type
    }

    fn name(&self) -> String {
        self.dev_name().to_string()
    }

    fn set_name(&self, _name: String) {}

    fn kobj_state(&self) -> RwSemReadGuard<'_, KObjectState> {
        self.locked_kobj_state.read()
    }

    fn kobj_state_mut(&self) -> RwSemWriteGuard<'_, KObjectState> {
        self.locked_kobj_state.write()
    }

    fn set_kobj_state(&self, state: KObjectState) {
        *self.locked_kobj_state.write() = state;
    }

    fn set_kobj_type(&self, ktype: Option<&'static dyn KObjType>) {
        self.inner().kobject_common.kobj_type = ktype;
    }
}
