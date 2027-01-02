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
    filesystem::vfs::{mount::MountFlags, FSMAKER},
    libs::{casting::DowncastArc, once::Once},
    process::{
        cred::{cap_capable, CAPFlags},
        namespace::{
            net_namespace::INIT_NET_NAMESPACE, user_namespace::UserNamespace, NamespaceOps,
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

        // 创建 sysfs 实例
        // let sysfs: Arc<OldSysFS> = OldSysFS::new();
        let sysfs = Arc::new(SysFS::new());
        unsafe { SYSFS_INSTANCE = Some(sysfs.clone()) };
        let root_inode = ProcessManager::current_mntns().root_inode();
        let fs: Arc<dyn FileSystem> = sysfs;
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

// A kernfs node can be visible on several sysfs superblocks. Store only
// nonzero hints, scoped to the lifetime of a network namespace's mounts.
#[derive(Debug)]
pub(crate) struct SysfsHints(Mutex<HashMap<usize, (Weak<dyn IndexNode>, u8)>>);

impl SysfsHints {
    fn for_net(
        net: &crate::process::namespace::net_namespace::NetNamespace,
    ) -> Result<Arc<Self>, SystemError> {
        let mut slot = net.sysfs_hints.lock();
        if let Some(view) = slot.upgrade() {
            return Ok(view);
        }
        let view =
            Arc::try_new(Self(Mutex::new(HashMap::new()))).map_err(|_| SystemError::ENOMEM)?;
        *slot = Arc::downgrade(&view);
        Ok(view)
    }
}

#[derive(Debug)]
pub struct SysFS {
    root_inode: Arc<KernFSInode>,
    kernfs: Arc<KernFS>,
    netns_tag: KernFSNamespaceTag,
    hints: Arc<SysfsHints>,
    owner_user_ns: Arc<UserNamespace>,
}

impl SysFS {
    pub fn new() -> Self {
        let kernfs: Arc<KernFS> = KernFS::new("sysfs");

        let root_inode: Arc<KernFSInode> = kernfs.root_inode().downcast_arc().unwrap();

        // Sysfs is initialized before process management, so the boot mount
        // binds explicitly to the initial network namespace.
        let netns = INIT_NET_NAMESPACE.clone();
        let sysfs = SysFS {
            root_inode,
            kernfs,
            netns_tag: KernFSNamespaceTag::new(netns.ns_common().nsid.data()),
            hints: SysfsHints::for_net(&netns).expect("boot sysfs view"),
            owner_user_ns: netns.user_ns().clone(),
        };

        return sysfs;
    }

    pub fn root_inode(&self) -> &Arc<KernFSInode> {
        return &self.root_inode;
    }

    fn view_for(&self, data: &SysFSMountData) -> Self {
        Self {
            root_inode: self.root_inode.clone(),
            kernfs: self.kernfs.clone(),
            netns_tag: data.netns_tag,
            hints: data.hints.clone(),
            owner_user_ns: data.owner_user_ns.clone(),
        }
    }

    /// 警告：重复的sysfs entry
    pub(self) fn warn_duplicate(&self, parent: &Arc<KernFSInode>, name: &str) {
        let path = self.kernfs_path(parent);
        warn!("duplicate sysfs entry: {path}/{name}");
    }
}

use linkme::distributed_slice;

impl FileSystem for SysFS {
    fn page_cache_writeback_domain(
        &self,
    ) -> Option<&Arc<crate::filesystem::page_cache::PageCacheWritebackDomain>> {
        None
    }

    fn root_inode(&self) -> Arc<dyn super::vfs::IndexNode> {
        return self.root_inode.clone();
    }

    fn mount_owner_user_ns(&self) -> Option<Arc<UserNamespace>> {
        Some(self.owner_user_ns.clone())
    }

    fn rw_hint_in_view(
        &self,
        inode: &Arc<dyn IndexNode>,
        set: Option<u8>,
    ) -> Result<Option<u8>, SystemError> {
        // A weak reference prevents address reuse without pinning the node.
        let key = Arc::as_ptr(inode) as *const () as usize;
        let mut hints = self.hints.0.lock();
        match set {
            None => return Ok(Some(hints.get(&key).map_or(0, |entry| entry.1))),
            Some(0) => {
                hints.remove(&key);
            }
            Some(value) => {
                if let Some(entry) = hints.get_mut(&key) {
                    entry.1 = value;
                } else {
                    if hints.len() == hints.capacity() {
                        hints.retain(|_, (node, _)| node.strong_count() != 0);
                    }
                    hints.try_reserve(1).map_err(|_| SystemError::ENOMEM)?;
                    hints.insert(key, (Arc::downgrade(inode), value));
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
        return self.kernfs.info();
    }

    fn as_any_ref(&self) -> &dyn core::any::Any {
        self
    }

    fn name(&self) -> &str {
        "sysfs"
    }

    fn super_block(&self) -> SuperBlock {
        let mut sb = self.kernfs.super_block();
        sb.magic = Magic::SYSFS_MAGIC;
        sb
    }
}

impl MountableFileSystem for SysFS {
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
        Ok(Some(Arc::new(SysFSMountData {
            netns_tag: KernFSNamespaceTag::new(netns.ns_common().nsid.data()),
            hints: SysfsHints::for_net(netns)?,
            owner_user_ns: netns.user_ns().clone(),
        })))
    }

    fn make_fs(
        data: Option<&dyn FileSystemMakerData>,
    ) -> Result<Arc<dyn FileSystem + 'static>, SystemError> {
        let data = data
            .and_then(|data| data.as_any().downcast_ref::<SysFSMountData>())
            .ok_or(SystemError::EINVAL)?;
        Ok(Arc::new(sysfs_instance().view_for(data)))
    }
}

struct SysFSMountData {
    netns_tag: KernFSNamespaceTag,
    hints: Arc<SysfsHints>,
    owner_user_ns: Arc<UserNamespace>,
}

impl FileSystemMakerData for SysFSMountData {
    fn as_any(&self) -> &dyn Any {
        self
    }
}

// 注册 sysfs 为可挂载文件系统
register_mountable_fs!(SysFS, SYSFSMAKER, "sysfs");
