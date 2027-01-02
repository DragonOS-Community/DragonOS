use core::{any::Any, fmt::Debug};

use self::{dir::SysKernDirPriv, file::SysKernFilePriv};
use super::{
    kernfs::{KernFS, KernFSInode, KernFSNamespaceTag},
    vfs::{
        DirectoryEntry, FileSystem, FileSystemMakerData, FsCreationContext, IndexNode, InodeMode,
        Magic, MountableFileSystem, SuperBlock,
    },
};
use crate::libs::mutex::Mutex;
use crate::{
    driver::base::kobject::KObject,
    filesystem::vfs::{
        mount::{MountFlags, SuperBlockState},
        FSMAKER,
    },
    libs::{casting::DowncastArc, once::Once},
    process::{
        cred::{cap_capable, CAPFlags},
        namespace::{
            net_namespace::{NetNamespace, INIT_NET_NAMESPACE},
            user_namespace::UserNamespace,
            NamespaceOps,
        },
        ProcessManager,
    },
    register_mountable_fs,
};
use alloc::{
    string::String,
    sync::{Arc, Weak},
    vec::Vec,
};
use hashbrown::HashMap;
use log::{info, warn};
use system_error::SystemError;

pub mod dir;
pub mod file;
pub mod group;
pub mod symlink;

/// 全局的sysfs实例
static mut SYSFS_INSTANCE: Option<Arc<SysFS>> = None;

#[inline(always)]
pub fn sysfs_instance() -> &'static SysFS {
    unsafe {
        return SYSFS_INSTANCE.as_deref().unwrap();
    }
}

pub fn sysfs_init() -> Result<(), SystemError> {
    static INIT: Once = Once::new();
    let mut result = None;
    INIT.call_once(|| {
        info!("Initializing SysFS...");

        // Only the kernfs tree is permanent. The boot mount has the same
        // lifetime rules as subsequent mounts in the initial net namespace.
        unsafe { SYSFS_INSTANCE = Some(Arc::new(SysFS::new())) };
        let root_inode = ProcessManager::current_mntns().root_inode();
        let fs =
            SysfsView::for_net(&INIT_NET_NAMESPACE, MountFlags::empty()).expect("boot sysfs view");
        // sysfs 挂载
        root_inode
            .mkdir("sys", InodeMode::from_bits_truncate(0o755))
            .expect("Unabled to find /sys")
            .mount(fs, MountFlags::empty())
            .expect("Failed to mount at /sys");
        info!("SysFS mounted.");

        // debug!("sys_bus_init result: {:?}", SYS_BUS_INODE().list());
        result = Some(Ok(()));
    });

    return result.unwrap();
}

/// SysFS在KernFS的inode中的私有信息
#[allow(dead_code)]
#[derive(Debug)]
pub enum SysFSKernPrivateData {
    Dir(SysKernDirPriv),
    File(SysKernFilePriv),
}

impl SysFSKernPrivateData {
    #[inline(always)]
    pub fn callback_read(&self, buf: &mut [u8], offset: usize) -> Result<usize, SystemError> {
        match self {
            SysFSKernPrivateData::File(file) => {
                let len = file.callback_read(buf, offset)?;

                return Ok(len);
            }
            _ => {
                return Err(SystemError::ENOSYS);
            }
        }
    }

    #[inline(always)]
    pub fn callback_write(&self, buf: &[u8], offset: usize) -> Result<usize, SystemError> {
        match self {
            SysFSKernPrivateData::File(file) => {
                return file.callback_write(buf, offset);
            }
            _ => {
                return Err(SystemError::ENOSYS);
            }
        }
    }
}

/// sysfs文件目录的属性组
pub trait AttributeGroup: Debug + Send + Sync {
    /// 属性组的名称
    ///
    /// 如果属性组的名称为None，则所有的属性都会被添加到父目录下，而不是创建一个新的目录
    fn name(&self) -> Option<&str>;
    /// 属性组的属性列表
    fn attrs(&self) -> &[&'static dyn Attribute];

    /// 属性在当前属性组内的权限（该方法可选）
    ///
    /// 如果返回None，则使用Attribute的mode()方法返回的权限
    ///
    /// 如果返回Some，则使用返回的权限。
    /// 如果要标识属性不可见，则返回Some(InodeMode::empty())
    fn is_visible(
        &self,
        _kobj: Arc<dyn KObject>,
        attr: &'static dyn Attribute,
    ) -> Option<InodeMode> {
        return Some(attr.mode());
    }
}

/// sysfs只读属性文件的权限
pub const SYSFS_ATTR_MODE_RO: InodeMode = InodeMode::S_IRUGO;
/// sysfs只写属性文件的权限
pub const SYSFS_ATTR_MODE_WO: InodeMode = InodeMode::from_bits_truncate(0o200);
/// sysfs读写属性文件的权限
pub const SYSFS_ATTR_MODE_RW: InodeMode = InodeMode::from_bits_truncate(0o644);

/// sysfs文件的属性
pub trait Attribute: Debug + Send + Sync {
    fn name(&self) -> &str;
    fn mode(&self) -> InodeMode;

    fn support(&self) -> SysFSOpsSupport;

    fn show(&self, _kobj: Arc<dyn KObject>, _buf: &mut [u8]) -> Result<usize, SystemError> {
        return Err(SystemError::ENOSYS);
    }

    fn store(&self, _kobj: Arc<dyn KObject>, _buf: &[u8]) -> Result<usize, SystemError> {
        return Err(SystemError::ENOSYS);
    }
}

pub trait BinAttribute: Attribute {
    fn support_battr(&self) -> SysFSOpsSupport;

    fn write(
        &self,
        _kobj: Arc<dyn KObject>,
        _buf: &[u8],
        _offset: usize,
    ) -> Result<usize, SystemError> {
        return Err(SystemError::ENOSYS);
    }

    fn read(
        &self,
        _kobj: Arc<dyn KObject>,
        _buf: &mut [u8],
        _offset: usize,
    ) -> Result<usize, SystemError> {
        return Err(SystemError::ENOSYS);
    }

    fn size(&self) -> usize;
}

pub trait SysFSOps: Debug {
    /// 获取当前文件的支持的操作
    fn support(&self, attr: &dyn Attribute) -> SysFSOpsSupport {
        return attr.support();
    }

    fn support_battr(&self, attr: &Arc<dyn BinAttribute>) -> SysFSOpsSupport {
        return attr.support();
    }

    fn show(
        &self,
        kobj: Arc<dyn KObject>,
        attr: &dyn Attribute,
        buf: &mut [u8],
    ) -> Result<usize, SystemError>;

    fn store(
        &self,
        kobj: Arc<dyn KObject>,
        attr: &dyn Attribute,
        buf: &[u8],
    ) -> Result<usize, SystemError>;
}

bitflags! {
    pub struct SysFSOpsSupport: u8{
        // === for attribute ===
        const ATTR_SHOW = 1 << 0;
        const ATTR_STORE = 1 << 1;
        // === for bin attribute ===
        const BATTR_READ = 1 << 2;
        const BATTR_WRITE = 1 << 3;
    }
}

#[derive(Debug)]
pub struct SysFS {
    root_inode: Arc<KernFSInode>,
    kernfs: Arc<KernFS>,
}

impl SysFS {
    pub fn new() -> Self {
        let kernfs = KernFS::new("sysfs");
        let root_inode = kernfs.root_inode().downcast_arc().unwrap();
        Self { root_inode, kernfs }
    }

    pub fn root_inode(&self) -> &Arc<KernFSInode> {
        return &self.root_inode;
    }

    /// 警告：重复的sysfs entry
    pub(self) fn warn_duplicate(&self, parent: &Arc<KernFSInode>, name: &str) {
        let path = self.kernfs_path(parent);
        warn!("duplicate sysfs entry: {path}/{name}");
    }
}

use linkme::distributed_slice;

#[derive(Debug)]
struct SysfsWriteHint {
    // Keep the address unique until the stale entry is discarded.
    node: Weak<dyn IndexNode>,
    value: u8,
}

// One live superblock per network namespace, as in kernfs_get_tree.
// The permanent kernfs nodes carry no mount-specific state.
#[derive(Debug)]
pub(crate) struct SysfsView {
    netns_tag: KernFSNamespaceTag,
    superblock: Arc<SuperBlockState>,
    hints: Mutex<HashMap<usize, SysfsWriteHint>>,
}

impl SysfsView {
    fn for_net(net: &NetNamespace, flags: MountFlags) -> Result<Arc<Self>, SystemError> {
        let mut slot = net.sysfs_view.lock();
        if let Some(view) = slot.upgrade() {
            // A lazy unmount can retain the old Arc for deferred cleanup.
            // VFS active references decide whether a view can be reused.
            if !view.superblock.shutdown_started() {
                return Ok(view);
            }
        }
        let superblock = Arc::try_new(SuperBlockState::new_with_owner(
            flags,
            net.user_ns().clone(),
        ))
        .map_err(|_| SystemError::ENOMEM)?;
        let view = Arc::try_new(Self {
            netns_tag: KernFSNamespaceTag::new(net.ns_common().nsid.data()),
            superblock,
            hints: Mutex::new(HashMap::new()),
        })
        .map_err(|_| SystemError::ENOMEM)?;
        *slot = Arc::downgrade(&view);
        Ok(view)
    }
}

impl FileSystem for SysfsView {
    fn page_cache_writeback_domain(
        &self,
    ) -> Option<&Arc<crate::filesystem::page_cache::PageCacheWritebackDomain>> {
        None
    }

    fn root_inode(&self) -> Arc<dyn super::vfs::IndexNode> {
        return sysfs_instance().root_inode.clone();
    }

    // Like sysfs_init_fs_context(), use the captured network namespace's
    // owner even when the mounting task lives in an ancestor user namespace.
    fn mount_context_user_ns<'a>(
        &'a self,
        _caller: &'a Arc<UserNamespace>,
    ) -> &'a Arc<UserNamespace> {
        self.superblock.owner_user_ns()
    }

    fn mount_owner_user_ns(&self) -> Option<Arc<UserNamespace>> {
        Some(self.superblock.owner_user_ns().clone())
    }

    fn shared_mount_superblock_state(&self, _flags: MountFlags) -> Option<Arc<SuperBlockState>> {
        Some(self.superblock.clone())
    }

    fn rw_hint_in_view(
        &self,
        inode: &Arc<dyn IndexNode>,
        set: Option<u8>,
    ) -> Result<Option<u8>, SystemError> {
        let key = Arc::as_ptr(inode) as *const () as usize;
        let mut hints = self.hints.lock();
        match set {
            None => return Ok(Some(hints.get(&key).map_or(0, |entry| entry.value))),
            Some(0) => {
                hints.remove(&key);
            }
            Some(value) => {
                if let Some(entry) = hints.get_mut(&key) {
                    entry.value = value;
                } else {
                    if hints.len() == hints.capacity() {
                        hints.retain(|_, entry| entry.node.strong_count() != 0);
                    }
                    hints.try_reserve(1).map_err(|_| SystemError::ENOMEM)?;
                    hints.insert(
                        key,
                        SysfsWriteHint {
                            node: Arc::downgrade(inode),
                            value,
                        },
                    );
                }
            }
        }
        Ok(set)
    }

    fn find_in_view(
        &self,
        inode: &Arc<dyn IndexNode>,
        name: &str,
    ) -> Result<Arc<dyn IndexNode>, SystemError> {
        let inode = inode
            .clone()
            .downcast_arc::<KernFSInode>()
            .ok_or(SystemError::EINVAL)?;
        inode.find_ns(name, self.netns_tag)
    }

    fn find_bytes_in_view(
        &self,
        inode: &Arc<dyn IndexNode>,
        name: &[u8],
    ) -> Result<Arc<dyn IndexNode>, SystemError> {
        let name = core::str::from_utf8(name).map_err(|_| SystemError::EIO)?;
        self.find_in_view(inode, name)
    }

    fn list_in_view(&self, inode: &Arc<dyn IndexNode>) -> Result<Vec<String>, SystemError> {
        let inode = inode
            .clone()
            .downcast_arc::<KernFSInode>()
            .ok_or(SystemError::EINVAL)?;
        inode.list_ns(self.netns_tag)
    }

    fn list_entries_in_view(
        &self,
        _inode: &Arc<dyn IndexNode>,
        _file: Option<&super::vfs::file::File>,
    ) -> Result<Option<Vec<DirectoryEntry>>, SystemError> {
        // Kernfs supplies names lazily; MountFS resolves their metadata through
        // this same view, so no raw list_entries path can bypass filtering.
        Ok(None)
    }

    fn info(&self) -> super::vfs::FsInfo {
        return sysfs_instance().kernfs.info();
    }

    fn as_any_ref(&self) -> &dyn core::any::Any {
        self
    }

    fn name(&self) -> &str {
        "sysfs"
    }

    fn super_block(&self) -> SuperBlock {
        let mut sb = sysfs_instance().kernfs.super_block();
        sb.magic = Magic::SYSFS_MAGIC;
        sb
    }
}

impl MountableFileSystem for SysfsView {
    // Linux sysfs advertises FS_USERNS_MOUNT. The maker below still requires
    // CAP_SYS_ADMIN in the captured network namespace's owning user namespace.
    const SUPPORTS_USERNS_MOUNT: bool = true;

    /// 创建 sysfs 挂载数据
    ///
    /// sysfs 是一个虚拟文件系统，不需要任何挂载数据。
    fn make_mount_data(
        raw_data: Option<&str>,
        source: &str,
    ) -> Result<
        Option<Arc<dyn FileSystemMakerData + 'static>>,
        crate::mm::allocation::MemoryAllocationError,
    > {
        Self::make_mount_data_in_context(raw_data, source, &FsCreationContext::current())
    }

    fn make_mount_data_in_context(
        _raw_data: Option<&str>,
        _source: &str,
        context: &FsCreationContext,
    ) -> Result<
        Option<Arc<dyn FileSystemMakerData + 'static>>,
        crate::mm::allocation::MemoryAllocationError,
    > {
        let netns = &context.net_ns;
        if !cap_capable(&context.cred, netns.user_ns(), CAPFlags::CAP_SYS_ADMIN) {
            return Err(SystemError::EPERM.into());
        }
        Ok(Some(Arc::new(SysfsMountData(netns.clone()))))
    }

    fn make_fs(
        data: Option<&dyn FileSystemMakerData>,
    ) -> Result<Arc<dyn FileSystem + 'static>, SystemError> {
        Self::make_fs_with_flags(data, MountFlags::empty())
    }

    fn make_fs_with_flags(
        data: Option<&dyn FileSystemMakerData>,
        flags: MountFlags,
    ) -> Result<Arc<dyn FileSystem>, SystemError> {
        let data = data
            .and_then(|data| data.as_any().downcast_ref::<SysfsMountData>())
            .ok_or(SystemError::EINVAL)?;
        Ok(Self::for_net(&data.0, flags)?)
    }
}

struct SysfsMountData(Arc<NetNamespace>);

impl FileSystemMakerData for SysfsMountData {
    fn as_any(&self) -> &dyn Any {
        self
    }
}

// 注册 sysfs 为可挂载文件系统
register_mountable_fs!(SysfsView, SYSFSMAKER, "sysfs");
