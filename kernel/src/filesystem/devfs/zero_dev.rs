use crate::driver::base::device::device_number::{DeviceNumber, Major};
use crate::filesystem::devfs::LockedDevFSInode;
use crate::filesystem::vfs::file::{File, FileFlags};
use crate::filesystem::vfs::InodeMode;
use crate::filesystem::vfs::{
    utils::DName, vcore::generate_inode_id, FilePrivateData, FileSystem, FileType, IndexNode,
    InodeFlags, Metadata,
};
use crate::libs::mutex::MutexGuard;
use crate::mm::VmFlags;
use crate::{libs::mutex::Mutex, time::PosixTimeSpec};
use alloc::{
    string::String,
    sync::{Arc, Weak},
    vec::Vec,
};
use system_error::SystemError;
// use uuid::{uuid, Uuid};
use super::{DevFS, DeviceINode};

#[derive(Debug)]
pub struct ZeroInode {
    /// uuid 暂时不知道有什么用（x
    // uuid: Uuid,
    /// 指向自身的弱引用
    self_ref: Weak<LockedZeroInode>,
    /// 指向inode所在的文件系统对象的指针
    fs: Weak<DevFS>,
    parent: Weak<LockedDevFSInode>,
    /// INode 元数据
    metadata: Metadata,
}

#[derive(Debug)]
pub struct LockedZeroInode(Mutex<ZeroInode>);

impl LockedZeroInode {
    pub fn new() -> Arc<Self> {
        let inode = ZeroInode {
            // uuid: Uuid::new_v5(),
            self_ref: Weak::default(),
            parent: Weak::default(),
            fs: Weak::default(),
            metadata: Metadata {
                write_hint: Default::default(),
                dev_id: 1,
                inode_id: generate_inode_id(),
                size: 0,
                blk_size: 0,
                blocks: 0,
                atime: PosixTimeSpec::default(),
                mtime: PosixTimeSpec::default(),
                ctime: PosixTimeSpec::default(),
                btime: PosixTimeSpec::default(),
                file_type: FileType::CharDevice, // 文件夹，block设备，char设备
                mode: InodeMode::from_bits_truncate(0o666),
                flags: InodeFlags::empty(),
                nlinks: 1,
                uid: 0,
                gid: 0,
                raw_dev: DeviceNumber::new(Major::new(1), 5), // /dev/zero
            },
        };

        let result = Arc::new(LockedZeroInode(Mutex::new(inode)));
        result.0.lock().self_ref = Arc::downgrade(&result);

        return result;
    }
}

impl DeviceINode for LockedZeroInode {
    fn set_fs(&self, fs: Weak<DevFS>) {
        self.0.lock().fs = fs;
    }

    fn set_parent(&self, parent: Weak<LockedDevFSInode>) {
        self.0.lock().parent = parent;
    }
}

impl IndexNode for LockedZeroInode {
    fn as_any_ref(&self) -> &dyn core::any::Any {
        self
    }

    fn open(
        &self,
        _data: MutexGuard<FilePrivateData>,
        _flags: &FileFlags,
    ) -> Result<(), crate::mm::allocation::MemoryAllocationError> {
        let result: core::result::Result<_, system_error::SystemError> = (|| {
            return Ok(());
        })();
        result.map_err(Into::into)
    }

    fn close(&self, _data: MutexGuard<FilePrivateData>) -> Result<(), SystemError> {
        return Ok(());
    }

    fn rw_hint(&self, set: Option<u8>) -> Option<u8> {
        Some(self.0.lock().metadata.rw_hint(set))
    }

    fn metadata(&self) -> Result<Metadata, SystemError> {
        return Ok(self.0.lock().metadata.clone());
    }

    fn fs(&self) -> Arc<dyn FileSystem> {
        return self.0.lock().fs.upgrade().unwrap();
    }

    fn list(&self) -> Result<Vec<String>, SystemError> {
        Err(SystemError::ENOSYS)
    }

    fn set_metadata(
        &self,
        metadata: &Metadata,
    ) -> Result<(), crate::mm::allocation::MemoryAllocationError> {
        let result: core::result::Result<_, system_error::SystemError> = (|| {
            let mut inode = self.0.lock();
            inode.metadata.atime = metadata.atime;
            inode.metadata.mtime = metadata.mtime;
            inode.metadata.ctime = metadata.ctime;
            inode.metadata.btime = metadata.btime;
            inode.metadata.mode = metadata.mode;
            inode.metadata.uid = metadata.uid;
            inode.metadata.gid = metadata.gid;

            return Ok(());
        })();
        result.map_err(Into::into)
    }

    fn update_atime(&self, now: PosixTimeSpec, relatime: bool) -> Result<(), SystemError> {
        let mut inode = self.0.lock();
        crate::filesystem::vfs::update_atime_locked(&mut inode.metadata, now, relatime);
        Ok(())
    }

    /// 读设备 - 应该调用设备的函数读写，而不是通过文件系统读写
    fn read_at(
        &self,
        _offset: usize,
        len: usize,
        buf: &mut [u8],
        _data: MutexGuard<FilePrivateData>,
    ) -> Result<usize, crate::mm::allocation::MemoryAllocationError> {
        let result: core::result::Result<_, system_error::SystemError> = (|| {
            if buf.len() < len {
                return Err(SystemError::EINVAL);
            }

            for itr in buf.iter_mut().take(len) {
                *itr = 0;
            }

            return Ok(len);
        })();
        result.map_err(Into::into)
    }

    // Like Linux write_null() and write_iter_null(), consume the count without reading the payload.
    fn write_user_buffer_at(
        &self,
        _offset: usize,
        len: usize,
        _source: &crate::syscall::user_buffer::UserBuffer<'_>,
        _data: MutexGuard<FilePrivateData>,
    ) -> Result<Option<usize>, crate::mm::allocation::MemoryAllocationError> {
        Ok(Some(len))
    }

    /// 写设备 - 应该调用设备的函数读写，而不是通过文件系统读写
    fn write_at(
        &self,
        _offset: usize,
        len: usize,
        buf: &[u8],
        _data: MutexGuard<FilePrivateData>,
    ) -> Result<usize, crate::mm::allocation::MemoryAllocationError> {
        let result: core::result::Result<_, system_error::SystemError> = (|| {
            if buf.len() < len {
                return Err(SystemError::EINVAL);
            }

            Ok(len)
        })();
        result.map_err(Into::into)
    }

    fn mmap(&self, _start: usize, _len: usize, _offset: usize) -> Result<(), SystemError> {
        // /dev/zero 支持 mmap，语义等同匿名零页映射
        Ok(())
    }

    fn mmap_uses_anonymous_pages(&self) -> bool {
        true
    }

    fn mmap_file(
        &self,
        file: &Arc<File>,
        _start: usize,
        len: usize,
        _offset: usize,
        vm_flags: VmFlags,
    ) -> Result<Arc<File>, crate::mm::allocation::MemoryAllocationError> {
        if vm_flags.contains(VmFlags::VM_SHARED) {
            Ok(crate::filesystem::tmpfs::create_unlinked_shmem_file("dev/zero", len)?.file())
        } else {
            Ok(file.clone())
        }
    }

    fn parent(&self) -> Result<Arc<dyn IndexNode>, SystemError> {
        let parent = self.0.lock().parent.upgrade();
        if let Some(parent) = parent {
            return Ok(parent as Arc<dyn IndexNode>);
        }
        Err(SystemError::ENOENT)
    }

    fn dname(&self) -> Result<DName, SystemError> {
        Ok(DName::from("zero"))
    }
}
