use crate::libs::mutex::MutexGuard;
use crate::{
    driver::base::device::device_number::DeviceNumber,
    filesystem::{
        procfs::template::Common,
        vfs::{
            file::FileFlags, utils::DName, vcore::generate_inode_id, FilePrivateData, FileSystem,
            FileType, IndexNode, InodeFlags, InodeId, InodeMode, Metadata,
        },
    },
    libs::rwsem::RwSem,
    time::PosixTimeSpec,
};
use alloc::collections::BTreeMap;
use alloc::fmt::Debug;
use alloc::string::String;
use alloc::string::ToString;
use alloc::sync::{Arc, Weak};
use alloc::vec::Vec;
use inherit_methods_macro::inherit_methods;
use system_error::SystemError;

#[derive(Debug)]
pub struct ProcDir<Ops: DirOps> {
    inner: Ops,
    self_ref: Weak<ProcDir<Ops>>,
    parent: Option<Weak<dyn IndexNode>>,
    cached_children: RwSem<BTreeMap<String, Arc<dyn IndexNode>>>,
    common: Common,
    // 没用到？
    // fdata: InodeInfo,
}

impl<Ops: DirOps> ProcDir<Ops> {
    pub(super) fn new_with_data(
        dir: Ops,
        fs: Weak<dyn FileSystem>,
        parent: Option<Weak<dyn IndexNode>>,
        is_volatile: bool,
        mode: InodeMode,
        data: usize,
    ) -> Arc<Self> {
        let common = {
            // let ino = generate_inode_id();
            // let metadata = Metadata::new_dir(ino, mode, super::BLOCK_SIZE);
            let metadata = Metadata {
                dev_id: 0,
                inode_id: generate_inode_id(),
                size: 0,
                blk_size: 0,
                blocks: 0,
                atime: PosixTimeSpec::default(),
                mtime: PosixTimeSpec::default(),
                ctime: PosixTimeSpec::default(),
                btime: PosixTimeSpec::default(),
                file_type: FileType::Dir,
                mode,
                flags: InodeFlags::empty(),
                nlinks: 1,
                uid: 0,
                gid: 0,
                raw_dev: DeviceNumber::from(data as u32),
            };
            Common::new(metadata, fs, is_volatile)
        };

        Arc::new_cyclic(|weak_self| Self {
            inner: dir,
            self_ref: weak_self.clone(),
            parent,
            cached_children: RwSem::new(BTreeMap::new()),
            common,
        })
    }

    pub fn self_ref(&self) -> Option<Arc<ProcDir<Ops>>> {
        self.self_ref.upgrade()
    }

    pub fn self_ref_weak(&self) -> &Weak<ProcDir<Ops>> {
        &self.self_ref
    }

    pub fn parent(&self) -> Option<Arc<dyn IndexNode>> {
        self.parent.as_ref().and_then(|p| p.upgrade())
    }

    pub fn cached_children(&self) -> &RwSem<BTreeMap<String, Arc<dyn IndexNode>>> {
        &self.cached_children
    }

    pub(crate) fn ops(&self) -> &Ops {
        &self.inner
    }
}

#[inherit_methods(from = "self.common")]
impl<Ops: DirOps + 'static> IndexNode for ProcDir<Ops> {
    fn before_read_dir(&self) -> Result<(), SystemError> {
        self.inner.before_read_dir()
    }
    fn fs(&self) -> Arc<dyn FileSystem>;
    fn set_metadata(
        &self,
        metadata: &Metadata,
    ) -> Result<(), crate::mm::allocation::MemoryAllocationError> {
        self.common.set_metadata(metadata).map_err(Into::into)
    }

    fn as_any_ref(&self) -> &dyn core::any::Any {
        self
    }

    fn metadata(&self) -> Result<Metadata, SystemError> {
        let mut metadata = self.common.metadata()?;
        let owner = self.inner.owner();
        self.inner.validate_inode()?;
        if let Some((uid, gid)) = owner {
            metadata.uid = uid;
            metadata.gid = gid;
        }
        Ok(metadata)
    }

    fn reported_ino(&self, metadata: &Metadata) -> InodeId {
        self.inner.reported_ino(metadata)
    }

    fn check_dac_permission(
        &self,
        metadata: &Metadata,
        mask: crate::filesystem::vfs::permission::PermissionMask,
        _context: Option<&crate::filesystem::vfs::permission::InodeOpContext>,
    ) -> Result<(), SystemError> {
        self.inner.validate_inode()?;
        self.inner.check_dac_permission(metadata, mask)
    }

    fn read_at(
        &self,
        _offset: usize,
        _len: usize,
        _buf: &mut [u8],
        _data: MutexGuard<FilePrivateData>,
    ) -> Result<usize, crate::mm::allocation::MemoryAllocationError> {
        Err(SystemError::EISDIR.into())
    }

    fn write_at(
        &self,
        _offset: usize,
        _len: usize,
        _buf: &[u8],
        _data: MutexGuard<FilePrivateData>,
    ) -> Result<usize, crate::mm::allocation::MemoryAllocationError> {
        Err(SystemError::EISDIR.into())
    }

    fn list(&self) -> Result<Vec<String>, SystemError> {
        self.inner.before_read_dir()?;
        let mut keys = Vec::new();
        keys.push(String::from("."));
        keys.push(String::from(".."));

        // 先填充子节点，然后获取读锁读取keys
        self.inner.populate_children(self);
        {
            let cached_children = self.cached_children.read();
            // 与 Linux proc_pid_readdir() 保持一致：
            // 非数字条目（静态条目）在前，数字条目（PID/fd 等）按数值升序排列。
            let mut static_names: Vec<String> = Vec::new();
            let mut numeric_names: Vec<(u32, String)> = Vec::new();
            for name in cached_children.keys() {
                if let Ok(pid) = name.parse::<u32>() {
                    numeric_names.push((pid, name.clone()));
                } else {
                    static_names.push(name.clone());
                }
            }
            numeric_names.sort_by_key(|(pid, _)| *pid);
            keys.extend(static_names);
            keys.extend(numeric_names.into_iter().map(|(_, name)| name));
        }

        return Ok(keys);
    }

    fn find(&self, name: &str) -> Result<Arc<dyn IndexNode>, SystemError> {
        match name {
            "" | "." => {
                return Ok(self.self_ref().ok_or(SystemError::ENOENT)?);
            }

            ".." => {
                // 如果有父节点，返回父节点；否则返回自身（根目录的 .. 指向自己）
                return Ok(self
                    .parent()
                    .unwrap_or_else(|| self.self_ref().expect("self_ref should be valid")));
            }

            name => {
                //todo 先忽略fd目录的处理
                // 先查缓存（使用作用域来确保锁及时释放）
                {
                    let cached_children = self.cached_children.read();
                    if let Some(inode) = cached_children.get(name) {
                        if self.inner.validate_child(inode.as_ref()) {
                            return Ok(inode.clone());
                        }
                    }
                } // 读锁在这里释放

                // 缓存未命中，调用 DirOps::lookup_child 创建
                self.inner.lookup_child(self, name)
            }
        }
    }

    fn get_entry_name(&self, ino: InodeId) -> Result<String, SystemError> {
        match ino.into() {
            0 => {
                return Ok(String::from("."));
            }
            1 => {
                return Ok(String::from(".."));
            }
            ino => {
                // 暴力遍历所有的children，判断inode id是否相同
                // TODO: 优化这里，这个地方性能很差！
                let mut key: Vec<String> = self
                    .cached_children
                    .read()
                    .iter()
                    .filter_map(|(k, v)| {
                        if v.metadata().ok()?.inode_id.into() == ino {
                            Some(k.to_string())
                        } else {
                            None
                        }
                    })
                    .collect();

                match key.len() {
                    0 => {
                        return Err(SystemError::ENOENT);
                    }
                    1 => {
                        return Ok(key.remove(0));
                    }
                    _ => panic!(
                        "Procfs get_entry_name: key.len()={key_len}>1, current inode_id={inode_id:?}, to find={to_find:?}",
                        key_len = key.len(),
                        inode_id = self.metadata().unwrap().inode_id,
                        to_find = ino
                    ),
                }
            }
        }
    }

    fn dname(&self) -> Result<DName, SystemError> {
        Ok(self.common.dname.clone())
    }

    fn open(
        &self,
        _data: MutexGuard<FilePrivateData>,
        _flags: &FileFlags,
    ) -> Result<(), crate::mm::allocation::MemoryAllocationError> {
        return Ok(());
    }

    fn close(&self, _data: MutexGuard<FilePrivateData>) -> Result<(), SystemError> {
        return Ok(());
    }

    fn link(
        &self,
        _name: &str,
        _other: &Arc<dyn IndexNode>,
    ) -> Result<(), crate::mm::allocation::MemoryAllocationError> {
        Err(SystemError::EPERM.into())
    }
}

pub trait DirOps: Sync + Send + Sized + Debug {
    /// Dynamic directories may outlive their backing table through retained
    /// paths. Attributes and permissions must reject a retired identity too.
    fn validate_inode(&self) -> Result<(), SystemError> {
        Ok(())
    }
    /// Reject enumeration of a directory whose dynamic backing table is gone.
    /// This also runs before emitting dot entries from the cached directory.
    fn before_read_dir(&self) -> Result<(), SystemError> {
        Ok(())
    }
    fn check_dac_permission(
        &self,
        metadata: &Metadata,
        mask: crate::filesystem::vfs::permission::PermissionMask,
    ) -> Result<(), SystemError> {
        crate::process::ProcessManager::current_cred().inode_permission(metadata, mask.bits())
    }

    fn reported_ino(&self, metadata: &Metadata) -> InodeId {
        metadata.inode_id
    }

    fn lookup_child(
        &self,
        dir: &ProcDir<Self>,
        name: &str,
    ) -> Result<Arc<dyn IndexNode>, SystemError>;

    /// 填充子节点到缓存中
    /// 该方法内部获取写锁进行填充，完成后释放写锁
    fn populate_children(&self, dir: &ProcDir<Self>);

    #[must_use]
    fn validate_child(&self, _child: &dyn IndexNode) -> bool {
        true
    }

    /// 返回动态 owner（用于 /proc/<pid> 等需要实时 UID/GID 的场景）
    fn owner(&self) -> Option<(usize, usize)> {
        None
    }
}

pub fn lookup_child_from_table<Fp, F>(
    name: &str,
    cached_children: &mut BTreeMap<String, Arc<dyn IndexNode>>,
    table: &[(&str, Fp)],
    constructor_adaptor: F,
) -> Option<Arc<dyn IndexNode>>
where
    Fp: Copy,
    F: FnOnce(Fp) -> Arc<dyn IndexNode>,
{
    for (child_name, child_constructor) in table.iter() {
        if *child_name == name {
            return Some(
                cached_children
                    .entry(String::from(name))
                    .or_insert_with(|| (constructor_adaptor)(*child_constructor))
                    .clone(),
            );
        }
    }

    None
}

pub fn populate_children_from_table<Fp, F>(
    cached_children: &mut BTreeMap<String, Arc<dyn IndexNode>>,
    table: &[(&str, Fp)],
    constructor_adaptor: F,
) where
    Fp: Copy,
    F: Fn(Fp) -> Arc<dyn IndexNode>,
{
    for (child_name, child_constructor) in table.iter() {
        cached_children
            .entry(String::from(*child_name))
            .or_insert_with(|| (constructor_adaptor)(*child_constructor));
    }
}
