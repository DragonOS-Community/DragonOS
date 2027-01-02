use core::any::Any;

use alloc::string::String;
use alloc::sync::{Arc, Weak};
use alloc::vec;
use alloc::vec::Vec;
use system_error::SystemError;

use crate::driver::base::device::device_number::DeviceNumber;
use crate::filesystem::vfs::mount::{MountFlags, SuperBlockActiveGuard, SuperBlockState};
use crate::filesystem::vfs::utils::DName;
use crate::filesystem::vfs::{
    file::FilePrivateData, vcore::generate_inode_id, FileSystem, FileSystemMakerData, FileType,
    FsInfo, IndexNode, InodeFlags, InodeId, InodeMode, Magic, Metadata, MountableFileSystem,
    SuperBlock, FSMAKER,
};
use crate::libs::mutex::MutexGuard;
use crate::libs::resource_wait::ResourceMutex;
use crate::process::namespace::user_namespace::UserNamespace;
use crate::register_mountable_fs;
use crate::time::PosixTimeSpec;

use linkme::distributed_slice;

const MQUEUE_MAX_NAMELEN: u64 = 255;
const MQUEUE_BLOCK_SIZE: u64 = 4096;

/// Linux keeps an internal mqueue mount in each IPC namespace. Materialize
/// its active root only on first use, independently of the SysV managers.
#[derive(Debug)]
pub(crate) struct MqueueRootState {
    owner: Arc<UserNamespace>,
    root: ResourceMutex<Option<SuperBlockActiveGuard>>,
}

impl MqueueRootState {
    pub(crate) fn new(owner: Arc<UserNamespace>) -> Self {
        Self {
            owner,
            root: ResourceMutex::new(None),
        }
    }

    fn filesystem(&self) -> Result<Arc<dyn FileSystem>, SystemError> {
        let mut root = self.root.lock();
        if let Some(active) = root.as_ref() {
            return Ok(active.filesystem());
        }

        let state = Arc::try_new(SuperBlockState::new_with_owner(
            MountFlags::empty(),
            self.owner.clone(),
        ))
        .map_err(|_| SystemError::ENOMEM)?;
        let fs: Arc<dyn FileSystem> = MqueueFs::new(state);
        let active = SuperBlockActiveGuard::acquire_shared(&fs, MountFlags::empty(), &self.owner)?
            .ok_or(SystemError::EIO)?;
        *root = Some(active);
        Ok(fs)
    }
}

#[derive(Debug)]
pub struct MqueueFs {
    root: Arc<MqueueRootInode>,
    state: Arc<SuperBlockState>,
    super_block: SuperBlock,
}

#[derive(Debug)]
pub struct MqueueRootInode {
    self_ref: Weak<MqueueRootInode>,
    fs: Weak<MqueueFs>,
    hint: core::sync::atomic::AtomicU8,
    metadata: Metadata,
}

impl MqueueFs {
    fn new(state: Arc<SuperBlockState>) -> Arc<Self> {
        let super_block =
            SuperBlock::new(Magic::MQUEUE_MAGIC, MQUEUE_BLOCK_SIZE, MQUEUE_MAX_NAMELEN);

        Arc::new_cyclic(|weak_fs| {
            let root = Arc::new_cyclic(|weak_root| MqueueRootInode {
                self_ref: weak_root.clone(),
                fs: weak_fs.clone(),
                hint: core::sync::atomic::AtomicU8::new(0),
                metadata: Metadata {
                    write_hint: 0,
                    dev_id: 0,
                    inode_id: generate_inode_id(),
                    size: 0,
                    blk_size: MQUEUE_BLOCK_SIZE as usize,
                    blocks: 0,
                    atime: PosixTimeSpec::default(),
                    mtime: PosixTimeSpec::default(),
                    ctime: PosixTimeSpec::default(),
                    btime: PosixTimeSpec::default(),
                    file_type: FileType::Dir,
                    mode: InodeMode::S_IFDIR | InodeMode::S_ISVTX | InodeMode::S_IRWXUGO,
                    nlinks: 2,
                    uid: 0,
                    gid: 0,
                    raw_dev: DeviceNumber::default(),
                    flags: InodeFlags::empty(),
                },
            });

            Self {
                root,
                state,
                super_block,
            }
        })
    }
}

impl FileSystem for MqueueFs {
    fn mount_context_user_ns<'a>(
        &'a self,
        _caller: &'a Arc<UserNamespace>,
    ) -> &'a Arc<UserNamespace> {
        self.state.owner_user_ns()
    }

    fn mount_owner_user_ns(&self) -> Option<Arc<UserNamespace>> {
        Some(self.state.owner_user_ns().clone())
    }

    fn shared_mount_superblock_state(&self, _flags: MountFlags) -> Option<Arc<SuperBlockState>> {
        Some(self.state.clone())
    }

    fn page_cache_writeback_domain(
        &self,
    ) -> Option<&Arc<crate::filesystem::page_cache::PageCacheWritebackDomain>> {
        None
    }

    fn root_inode(&self) -> Arc<dyn IndexNode> {
        self.root.clone()
    }

    fn info(&self) -> FsInfo {
        FsInfo {
            blk_dev_id: 0,
            max_name_len: MQUEUE_MAX_NAMELEN as usize,
        }
    }

    fn as_any_ref(&self) -> &dyn Any {
        self
    }

    fn name(&self) -> &str {
        "mqueue"
    }

    fn super_block(&self) -> SuperBlock {
        self.super_block.clone()
    }
}

impl MountableFileSystem for MqueueFs {
    const CAPTURE_MQUEUE_ROOT: bool = true;

    fn make_mount_data(
        _raw_data: Option<&str>,
        _source: &str,
    ) -> Result<
        Option<Arc<dyn FileSystemMakerData + 'static>>,
        crate::mm::allocation::MemoryAllocationError,
    > {
        Ok(None)
    }

    fn make_fs(
        _data: Option<&dyn FileSystemMakerData>,
    ) -> Result<Arc<dyn FileSystem + 'static>, SystemError> {
        crate::process::ProcessManager::current_ipcns()
            .mqueue_root
            .filesystem()
    }

    fn make_fs_in_context(
        _data: Option<&dyn FileSystemMakerData>,
        _flags: crate::filesystem::vfs::mount::MountFlags,
        context: &crate::filesystem::vfs::FsCreationContext,
    ) -> Result<Arc<dyn FileSystem>, SystemError> {
        context
            .mqueue_root
            .as_ref()
            .ok_or(SystemError::EINVAL)?
            .filesystem()
    }
}

register_mountable_fs!(MqueueFs, MQUEUEFSMAKER, "mqueue");

impl IndexNode for MqueueRootInode {
    fn rw_hint(&self, set: Option<u8>) -> Option<u8> {
        Some(crate::filesystem::vfs::atomic_rw_hint(&self.hint, set))
    }

    fn read_at(
        &self,
        _offset: usize,
        _len: usize,
        _buf: &mut [u8],
        _data: MutexGuard<FilePrivateData>,
    ) -> Result<usize, crate::mm::allocation::MemoryAllocationError> {
        let result: core::result::Result<_, system_error::SystemError> = Err(SystemError::EISDIR);
        result.map_err(Into::into)
    }

    fn write_at(
        &self,
        _offset: usize,
        _len: usize,
        _buf: &[u8],
        _data: MutexGuard<FilePrivateData>,
    ) -> Result<usize, crate::mm::allocation::MemoryAllocationError> {
        let result: core::result::Result<_, system_error::SystemError> = Err(SystemError::EISDIR);
        result.map_err(Into::into)
    }

    fn find(&self, name: &str) -> Result<Arc<dyn IndexNode>, SystemError> {
        match name {
            "" | "." | ".." => Ok(self.self_ref.upgrade().ok_or(SystemError::ENOENT)?),
            _ => Err(SystemError::ENOENT),
        }
    }

    fn get_entry_name(&self, ino: InodeId) -> Result<String, SystemError> {
        if ino == self.metadata.inode_id {
            return Ok(String::from("."));
        }
        Err(SystemError::ENOENT)
    }

    fn list(&self) -> Result<Vec<String>, SystemError> {
        Ok(vec![String::from("."), String::from("..")])
    }

    fn fs(&self) -> Arc<dyn FileSystem> {
        self.fs.upgrade().unwrap()
    }

    fn metadata(&self) -> Result<Metadata, SystemError> {
        Ok(self.metadata.clone())
    }

    fn as_any_ref(&self) -> &dyn Any {
        self
    }

    fn dname(&self) -> Result<DName, SystemError> {
        Ok(DName::from("mqueue"))
    }

    fn create(
        &self,
        _name: &str,
        _file_type: FileType,
        _mode: InodeMode,
    ) -> Result<Arc<dyn IndexNode>, crate::mm::allocation::MemoryAllocationError> {
        let result: core::result::Result<_, system_error::SystemError> = Err(SystemError::ENOSYS);
        result.map_err(Into::into)
    }
}
