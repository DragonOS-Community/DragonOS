use alloc::{
    collections::BTreeMap,
    sync::{Arc, Weak},
    vec::Vec,
};
use core::sync::atomic::{AtomicU8, Ordering};
use system_error::SystemError;

use crate::{
    cgroup::memory::{object::ObjectAccount, MemoryAccount},
    filesystem::page_cache::PageCacheWritebackDomain,
    filesystem::vfs::{
        file::File, FilePrivateData, FileSystem, FileSystemMakerData, FileType, FsInfo, IndexNode,
        InodeFlags, InodeId, InodeMode, Magic, Metadata, MountableFileSystem, SuperBlock,
        WritebackError, FSMAKER,
    },
    libs::{mutex::Mutex, rwsem::RwSem},
    mm::{
        fault::{FaultFlags, FaultRetryWait, PageFaultHandler, PageFaultMessage},
        VirtRegion, VmFaultReason, VmFlags,
    },
    process::ProcessManager,
    register_mountable_fs,
    time::PosixTimeSpec,
};

use linkme::distributed_slice;

use super::{
    conn::FuseConn,
    inode::{FuseNode, LookupRef},
    private_data::{FuseFilePrivateData, FuseOpenLifetime},
    protocol::{fuse_read_struct, FuseStatfsOut, FUSE_ATTR_SUBMOUNT, FUSE_ROOT_ID, FUSE_STATFS},
    stats,
};

#[derive(Debug)]
struct FuseMmapRetryWait {
    file: Arc<File>,
    node: Arc<FuseNode>,
    page_index: usize,
    fh: u64,
    file_flags: u32,
    lifetime: Arc<FuseOpenLifetime>,
    first_attempt: bool,
    random_read: bool,
    data_account: Arc<MemoryAccount>,
    creator_object: Arc<ObjectAccount>,
}

impl FaultRetryWait for FuseMmapRetryWait {
    fn wait(&self) -> Result<(), crate::mm::allocation::MemoryAllocationError> {
        // One attempt with this fault's captured target. Quota/offline returns
        // to the resource-lock-free outer, which recaptures the MM owner and
        // revalidates its VMA. Never retry forever against a retired CSS here.
        if self.first_attempt {
            self.node.try_fill_mmap_fault_with_open(
                self.page_index,
                (!self.random_read).then_some(self.file.as_ref()),
                self.fh,
                self.file_flags,
                self.lifetime.clone(),
                &self.data_account,
                &self.creator_object,
            )?;
            Ok(())
        } else {
            self.node
                .try_fault_page_with_open(
                    self.page_index,
                    self.fh,
                    self.file_flags,
                    &self.data_account,
                    &self.creator_object,
                )
                .map(|_| ())
        }
    }
}

#[derive(Debug)]
pub struct FuseMountData {
    pub rootmode: u32,
    pub user_id: u32,
    pub group_id: u32,
    pub max_read: u32,
    pub allow_other: bool,
    pub default_permissions: bool,
    pub conn: Arc<FuseConn>,
}

struct FuseParsedMountOptions {
    fd: i32,
    rootmode: u32,
    user_id: u32,
    group_id: u32,
    max_read: u32,
    default_permissions: bool,
    allow_other: bool,
}

impl FileSystemMakerData for FuseMountData {
    fn as_any(&self) -> &dyn core::any::Any {
        self
    }
}

#[derive(Debug, Default)]
struct NodeRegistry {
    active: BTreeMap<u64, Weak<FuseNode>>,
    retired: Vec<Weak<FuseNode>>,
}

impl NodeRegistry {
    fn retire(&mut self, node: &Arc<FuseNode>) {
        node.mark_stale();
        self.retired.push(Arc::downgrade(node));
        self.active.remove(&node.nodeid());
    }
}

#[derive(Debug)]
pub struct FuseFS {
    writeback_domain: Arc<PageCacheWritebackDomain>,
    root: Arc<FuseNode>,
    super_block: SuperBlock,
    conn: Arc<FuseConn>,
    nodes: Mutex<NodeRegistry>,
    state: AtomicU8,
    notify_barrier: RwSem<()>,
    default_permissions: bool,
    is_submount: bool,
}

impl FuseFS {
    const STATE_ACTIVE: u8 = 0;
    const STATE_TEARING_DOWN: u8 = 1;
    const STATE_DEAD: u8 = 2;

    fn live_node(&self, nodeid: u64) -> Option<Arc<FuseNode>> {
        if self.state.load(Ordering::Acquire) != Self::STATE_ACTIVE {
            return None;
        }
        if self.root.nodeid() == nodeid {
            return Some(self.root.clone());
        }
        self.nodes
            .lock()
            .active
            .get(&nodeid)
            .and_then(Weak::upgrade)
    }

    pub(crate) fn notify_node<F>(&self, nodeid: u64, notify: F) -> Option<Result<(), SystemError>>
    where
        F: FnOnce(&Arc<FuseNode>) -> Result<(), SystemError>,
    {
        let _lifetime = self.notify_barrier.read();
        self.live_node(nodeid).map(|node| notify(&node))
    }

    pub(crate) fn purge_lookup_aliases(&self, child: &Arc<FuseNode>) {
        let mut parents = vec![self.root.clone()];
        {
            let nodes = self.nodes.lock();
            parents.extend(
                nodes
                    .active
                    .values()
                    .chain(nodes.retired.iter())
                    .filter_map(Weak::upgrade),
            );
        }
        for parent in parents {
            parent.purge_lookup_alias(child);
        }
    }

    fn should_retire_node(
        node: &Arc<FuseNode>,
        generation: Option<u64>,
        cached: Option<&Metadata>,
    ) -> bool {
        if let Some(gen) = generation {
            let old_gen = node.generation();
            if old_gen != 0 && old_gen != gen {
                return true;
            }
        }
        if let (Some(old_type), Some(md)) = (node.cached_file_type(), cached) {
            if old_type != md.file_type {
                return true;
            }
        }
        false
    }

    fn retire_stale_node(node: Arc<FuseNode>) {
        node.clear_lookup_cache_tree();
        node.clear_parent();
    }

    fn parse_opt_u32_decimal(v: &str) -> Result<u32, SystemError> {
        v.parse::<u32>().map_err(|_| SystemError::EINVAL)
    }

    fn parse_opt_i32_decimal(v: &str) -> Result<i32, SystemError> {
        v.parse::<i32>().map_err(|_| SystemError::EINVAL)
    }

    fn parse_opt_u32_octal(v: &str) -> Result<u32, SystemError> {
        u32::from_str_radix(v, 8).map_err(|_| SystemError::EINVAL)
    }

    fn parse_opt_bool_switch(v: &str) -> bool {
        v.is_empty() || v != "0"
    }

    fn parse_mount_options(raw: Option<&str>) -> Result<FuseParsedMountOptions, SystemError> {
        let mut fd: Option<i32> = None;
        let mut rootmode: Option<u32> = None;
        let mut user_id: Option<u32> = None;
        let mut group_id: Option<u32> = None;
        let mut max_read = u32::MAX;
        let mut default_permissions = false;
        let mut allow_other = false;

        let s = raw.unwrap_or("");
        for part in s.split(',') {
            let part = part.trim();
            if part.is_empty() {
                continue;
            }
            let (k, v) = match part.split_once('=') {
                Some((k, v)) => (k.trim(), v.trim()),
                None => (part, ""),
            };
            match k {
                "fd" => {
                    fd = Some(Self::parse_opt_i32_decimal(v)?);
                }
                "rootmode" => {
                    // Linux expects octal representation.
                    rootmode = Some(Self::parse_opt_u32_octal(v)?);
                }
                "user_id" => {
                    user_id = Some(Self::parse_opt_u32_decimal(v)?);
                }
                "group_id" => {
                    group_id = Some(Self::parse_opt_u32_decimal(v)?);
                }
                "max_read" => {
                    max_read = Self::parse_opt_u32_decimal(v)?;
                }
                "default_permissions" => {
                    default_permissions = Self::parse_opt_bool_switch(v);
                }
                "allow_other" => {
                    allow_other = Self::parse_opt_bool_switch(v);
                }
                _ => {}
            }
        }

        let fd = fd.ok_or(SystemError::EINVAL)?;
        let cred = ProcessManager::current_cred();
        let user_id = user_id.unwrap_or(cred.fsuid.data() as u32);
        let group_id = group_id.unwrap_or(cred.fsgid.data() as u32);
        // Default root mode: directory 0755 (with type bit).
        let rootmode = rootmode.unwrap_or(0o040755);

        Ok(FuseParsedMountOptions {
            fd,
            rootmode,
            user_id,
            group_id,
            max_read,
            default_permissions,
            allow_other,
        })
    }

    pub fn root_node(&self) -> Arc<FuseNode> {
        self.root.clone()
    }

    pub fn get_or_create_node(
        self: &Arc<Self>,
        nodeid: u64,
        parent: Option<Arc<FuseNode>>,
        cached: Option<Metadata>,
    ) -> Result<Arc<FuseNode>, SystemError> {
        self.get_or_create_node_with_generation(nodeid, parent, cached, None, LookupRef::None, 0)
    }

    pub(super) fn get_or_create_node_with_generation(
        self: &Arc<Self>,
        nodeid: u64,
        parent: Option<Arc<FuseNode>>,
        cached: Option<Metadata>,
        generation: Option<u64>,
        lookup: LookupRef<'_>,
        attr_flags: u32,
    ) -> Result<Arc<FuseNode>, SystemError> {
        if nodeid == self.root.nodeid() {
            if parent.is_some() || !matches!(lookup, LookupRef::None) {
                return Err(SystemError::EIO);
            }
            return Ok(self.root.clone());
        }
        let parent_nodeid = parent
            .as_ref()
            .map(|node| node.nodeid())
            .unwrap_or(FUSE_ROOT_ID);

        let mut stale_node = None;
        let node = {
            let mut nodes = self.nodes.lock();
            if self.state.load(Ordering::Acquire) != Self::STATE_ACTIVE {
                return Err(SystemError::ESHUTDOWN);
            }
            if let Some(n) = nodes.active.get(&nodeid).and_then(Weak::upgrade) {
                if let Some(gen) = generation {
                    if Self::should_retire_node(&n, Some(gen), cached.as_ref()) {
                        nodes.retire(&n);
                        stale_node = Some(n);
                    } else {
                        n.set_generation(gen);
                        n.set_parent_nodeid(parent_nodeid);
                        n.set_parent_if_absent(parent);
                        // Attribute replies for an existing inode must be
                        // installed by the caller through its daemon-attribute
                        // merge path.  Installing `cached` here would roll
                        // back locally authoritative writeback-cache fields
                        // before the caller gets a chance to preserve them.
                        n.record_lookup(lookup);
                        return Ok(n);
                    }
                } else {
                    n.set_parent_nodeid(parent_nodeid);
                    n.set_parent_if_absent(parent);
                    n.record_lookup(lookup);
                    return Ok(n);
                }
            } else {
                nodes.active.remove(&nodeid);
            }

            let n = FuseNode::new(
                Arc::downgrade(self),
                self.conn.clone(),
                nodeid,
                parent_nodeid,
                parent,
                cached,
                attr_flags,
            );
            if let Some(gen) = generation {
                n.set_generation(gen);
            }
            n.record_lookup(lookup);
            nodes.active.insert(nodeid, Arc::downgrade(&n));
            n
        };
        if let Some(stale_node) = stale_node {
            Self::retire_stale_node(stale_node);
        }
        Ok(node)
    }

    pub(crate) fn get_or_create_node_for_link(
        self: &Arc<Self>,
        nodeid: u64,
        parent: Option<Arc<FuseNode>>,
        cached: Option<Metadata>,
        generation: Option<u64>,
        lookup_refs: u64,
        attr_flags: u32,
    ) -> Result<Arc<FuseNode>, SystemError> {
        if nodeid == self.root.nodeid() {
            if parent.is_some() || lookup_refs != 0 {
                return Err(SystemError::EIO);
            }
            return Ok(self.root.clone());
        }
        let parent_nodeid = parent
            .as_ref()
            .map(|node| node.nodeid())
            .unwrap_or(FUSE_ROOT_ID);

        let mut stale_node = None;
        let node = {
            let mut nodes = self.nodes.lock();
            if self.state.load(Ordering::Acquire) != Self::STATE_ACTIVE {
                return Err(SystemError::ESHUTDOWN);
            }
            if let Some(n) = nodes.active.get(&nodeid).and_then(Weak::upgrade) {
                if let Some(gen) = generation {
                    if Self::should_retire_node(&n, Some(gen), cached.as_ref()) {
                        nodes.retire(&n);
                        stale_node = Some(n);
                    } else {
                        n.set_generation(gen);
                        n.set_parent_if_absent(parent);
                        // See get_or_create_node_with_generation(): callers own
                        // daemon-attribute merging for reused inode identities.
                        n.inc_lookup(lookup_refs);
                        return Ok(n);
                    }
                } else {
                    n.set_parent_if_absent(parent);
                    n.inc_lookup(lookup_refs);
                    return Ok(n);
                }
            } else {
                nodes.active.remove(&nodeid);
            }

            let n = FuseNode::new(
                Arc::downgrade(self),
                self.conn.clone(),
                nodeid,
                parent_nodeid,
                parent,
                cached,
                attr_flags,
            );
            if let Some(gen) = generation {
                n.set_generation(gen);
            }
            n.inc_lookup(lookup_refs);
            nodes.active.insert(nodeid, Arc::downgrade(&n));
            n
        };
        if let Some(stale_node) = stale_node {
            Self::retire_stale_node(stale_node);
        }
        Ok(node)
    }

    /// 为 virtiofs announce-submounts 创建子挂载树（共享同一 FuseConn）。
    pub fn new_submount(
        parent: &Arc<Self>,
        root_parent: Arc<FuseNode>,
        root_nodeid: u64,
        root_md: Metadata,
        attr_flags: u32,
    ) -> Arc<Self> {
        let conn = parent.conn.clone();
        let parent_nodeid = root_parent.nodeid();
        let fs = Arc::new_cyclic(|weak| FuseFS {
            writeback_domain: PageCacheWritebackDomain::new(),
            root: FuseNode::new(
                weak.clone(),
                conn.clone(),
                root_nodeid,
                parent_nodeid,
                Some(root_parent),
                Some(root_md),
                attr_flags,
            ),
            super_block: parent.super_block.clone(),
            conn,
            nodes: Mutex::new(NodeRegistry::default()),
            state: AtomicU8::new(Self::STATE_ACTIVE),
            notify_barrier: RwSem::new(()),
            default_permissions: parent.default_permissions,
            is_submount: true,
        });
        fs.nodes
            .lock()
            .active
            .insert(root_nodeid, Arc::downgrade(&fs.root));
        fs.conn.register_filesystem(Arc::downgrade(&fs));
        fs
    }

    fn teardown_nodes(&self) {
        let _lifetime = self.notify_barrier.write();
        if self
            .state
            .compare_exchange(
                Self::STATE_ACTIVE,
                Self::STATE_TEARING_DOWN,
                Ordering::AcqRel,
                Ordering::Acquire,
            )
            .is_err()
        {
            return;
        }

        // Each incarnation belongs to exactly one registry. Pin every live
        // inode before breaking parent/cache cycles, without allocating a
        // snapshot or invoking callbacks under the registry lock.
        let NodeRegistry { active, retired } = core::mem::take(&mut *self.nodes.lock());
        let mut pinned = super::conn::retirement::Retired::new();
        for weak in active.into_values().chain(retired) {
            if let Some(node) = weak.upgrade() {
                node.mark_stale();
                pinned.push(node);
            }
        }
        for node in pinned.iter() {
            if let Err(error) = node.dax_teardown() {
                log::warn!(
                    "fuse: failed to tear down DAX mappings for node {}: {:?}",
                    node.nodeid(),
                    error
                );
            }
        }
        for node in pinned.iter() {
            node.drain_lookup_cache();
        }
        for node in pinned.iter() {
            node.flush_forget();
        }
        for node in pinned.iter() {
            node.clear_parent();
        }

        self.state.store(Self::STATE_DEAD, Ordering::Release);
    }
}

#[cfg(feature = "mm_selftest")]
pub(super) fn check_node_teardown() -> Result<bool, SystemError> {
    use crate::mm::oom::denial;

    // The retired inode has a prepared FORGET. The nested cache needs no RPCs.
    let mount = FuseFS::make_fs(Some(&FuseMountData {
        conn: FuseConn::new(),
        rootmode: 0o40755,
        user_id: 0,
        group_id: 0,
        max_read: 8192,
        allow_other: false,
        default_permissions: false,
    }))?;
    let fs = mount
        .as_any_ref()
        .downcast_ref::<FuseFS>()
        .ok_or(SystemError::EINVAL)?;
    let root = fs.root_node();
    let owner = root.fuse_fs().ok_or(SystemError::EINVAL)?;
    if !super::conn::selftest_retirement::unopened_lookup(&root)? {
        return Ok(false);
    }
    let old = owner.get_or_create_node_with_generation(
        2,
        Some(root.clone()),
        None,
        Some(1),
        LookupRef::Unprepared,
        0,
    )?;
    let ticket = Arc::downgrade(&old.prepare_open_forget()?.ok_or(SystemError::EINVAL)?);
    let current = owner.get_or_create_node_with_generation(
        2,
        Some(root.clone()),
        None,
        Some(2),
        LookupRef::None,
        0,
    )?;
    if !root.check_lookup_limit(&current) {
        return Ok(false);
    }
    let mut parent = current.clone();
    for id in 3..35 {
        let child = owner.get_or_create_node(id, Some(parent.clone()), None)?;
        parent.cache_lookup_child("nested", &child, 0, 60, 0);
        parent = child;
    }
    let leaf = Arc::downgrade(&parent);
    drop(parent);
    if leaf.upgrade().is_none() || old.check_not_stale().is_ok() || ticket.upgrade().is_none() {
        return Ok(false);
    }
    let passed = {
        let _deny = denial::Scope::enter(true);
        let denied = denial::probe_denied();
        fs.teardown_nodes();
        fs.teardown_nodes();
        denied
            && denial::probe_denied()
            && leaf.upgrade().is_none()
            && ticket.upgrade().is_none()
            && root.check_not_stale().is_err()
            && current.check_not_stale().is_err()
    };
    fs.conn.abort();
    Ok(passed)
}

/// DragonOS currently mounts announced FUSE submounts eagerly at lookup time.
/// Linux uses dentry automount and only overlays the mountpoint; parent-tree
/// nodes outside that mountpoint remain valid.
///
/// ## Arguments
///
/// - `fuse_node`: FUSE node whose lookup attributes may contain
///   `FUSE_ATTR_SUBMOUNT`.
/// - `mountpoint`: VFS mount inode corresponding to the looked-up node.
///
/// ## Returns
///
/// - `Ok(())`: no submount was needed, the connection does not support
///   submounts, the submount already exists, or a new submount was attached.
/// - `Err(SystemError)`: metadata lookup, path resolution, or mount attachment
///   failed.
pub fn fuse_try_automount_submount(
    fuse_node: &Arc<FuseNode>,
    mountpoint: &Arc<crate::filesystem::vfs::mount::MountFSInode>,
) -> Result<(), SystemError> {
    use crate::filesystem::vfs::mount::MountFlags;

    if !fuse_submount_enabled(fuse_node) {
        return Ok(());
    }
    let attr_flags = fuse_node.lookup_attr_flags();

    mountpoint.serialize_automount(|| {
        if mountpoint.mount_fs().lookup_top(mountpoint).is_some() {
            return Ok(());
        }

        let md = mountpoint.metadata()?;
        let parent_fs = fuse_node.fuse_fs().ok_or(SystemError::ENOENT)?;
        let sub_fs = FuseFS::new_submount(
            &parent_fs,
            fuse_node.clone(),
            fuse_node.nodeid(),
            md,
            attr_flags,
        );
        let submount_flags = mountpoint.mount_fs().mount_flags() | MountFlags::SUBMOUNT;
        match mountpoint.mount_automount_if_vacant(
            sub_fs.clone(),
            sub_fs.root_node(),
            submount_flags,
        ) {
            Ok(_) | Err(SystemError::EEXIST) => Ok(()),
            Err(error) => Err(error),
        }
    })
}

/// Whether looking up this node may trigger a mount. Kept separate so a
/// NO_XDEV walk can reject the crossing before the automount side effect.
pub(crate) fn fuse_submount_enabled(fuse_node: &FuseNode) -> bool {
    (fuse_node.lookup_attr_flags() & FUSE_ATTR_SUBMOUNT) != 0
        && fuse_node.conn().supports_submounts()
}

impl MountableFileSystem for FuseFS {
    fn make_mount_data(
        raw_data: Option<&str>,
        _source: &str,
    ) -> Result<
        Option<Arc<dyn FileSystemMakerData + 'static>>,
        crate::mm::allocation::MemoryAllocationError,
    > {
        let opts = Self::parse_mount_options(raw_data)?;

        let file = ProcessManager::current_pcb()
            .fd_table()
            .read()
            .get_file_by_fd(opts.fd)
            .ok_or(SystemError::EBADF)?;

        let conn = {
            let pdata = file.private_data.lock();
            match &*pdata {
                crate::filesystem::vfs::FilePrivateData::Fuse(FuseFilePrivateData::Dev(p)) => {
                    p.conn_ref()?
                }
                _ => return Err(SystemError::EINVAL.into()),
            }
        };

        Ok(Some(Arc::new(FuseMountData {
            rootmode: opts.rootmode,
            user_id: opts.user_id,
            group_id: opts.group_id,
            max_read: opts.max_read,
            allow_other: opts.allow_other,
            default_permissions: opts.default_permissions,
            conn,
        })))
    }

    fn make_fs(
        data: Option<&dyn FileSystemMakerData>,
    ) -> Result<Arc<dyn FileSystem + 'static>, SystemError> {
        let mount_data = data
            .and_then(|d| d.as_any().downcast_ref::<FuseMountData>())
            .ok_or(SystemError::EINVAL)?;

        let super_block = SuperBlock::new(Magic::FUSE_MAGIC, 4096, 255);

        let root_md = Metadata {
            dev_id: 0,
            inode_id: InodeId::new(FUSE_ROOT_ID as usize),
            size: 0,
            blk_size: 0,
            blocks: 0,
            atime: PosixTimeSpec::default(),
            mtime: PosixTimeSpec::default(),
            ctime: PosixTimeSpec::default(),
            btime: PosixTimeSpec::default(),
            file_type: FileType::Dir,
            mode: InodeMode::from_bits_truncate(mount_data.rootmode),
            flags: InodeFlags::empty(),
            nlinks: 2,
            uid: mount_data.user_id as usize,
            gid: mount_data.group_id as usize,
            raw_dev: crate::driver::base::device::device_number::DeviceNumber::default(),
        };

        let conn = mount_data.conn.clone();
        conn.mark_mounted()?;
        conn.configure_mount(
            mount_data.user_id,
            mount_data.group_id,
            mount_data.allow_other,
            mount_data.max_read,
        );

        let fs = Arc::new_cyclic(|weak_fs| FuseFS {
            writeback_domain: PageCacheWritebackDomain::new(),
            root: FuseNode::new(
                weak_fs.clone(),
                conn.clone(),
                FUSE_ROOT_ID,
                FUSE_ROOT_ID,
                None,
                Some(root_md),
                0,
            ),
            super_block,
            conn: conn.clone(),
            nodes: Mutex::new(NodeRegistry::default()),
            state: AtomicU8::new(Self::STATE_ACTIVE),
            notify_barrier: RwSem::new(()),
            default_permissions: mount_data.default_permissions,
            is_submount: false,
        });
        fs.nodes
            .lock()
            .active
            .insert(FUSE_ROOT_ID, Arc::downgrade(&fs.root));
        conn.register_filesystem(Arc::downgrade(&fs));

        if let Err(e) = conn.enqueue_init() {
            conn.rollback_mount_setup();
            return Err(e);
        }
        Ok(fs)
    }
}

register_mountable_fs!(FuseFS, FUSEFSMAKER, "fuse");

impl FileSystem for FuseFS {
    fn lookup_backing_name(
        &self,
        inode: &Arc<dyn IndexNode>,
        name: &str,
    ) -> Result<Option<Arc<dyn IndexNode>>, SystemError> {
        let Some(node) = inode.as_any_ref().downcast_ref::<FuseNode>() else {
            return self.find_in_view(inode, name).map(Some);
        };
        node.lookup_name(name.as_bytes())
    }

    fn page_cache_writeback_domain(&self) -> Option<&Arc<PageCacheWritebackDomain>> {
        Some(&self.writeback_domain)
    }

    fn quiesce_page_cache_producers(&self) -> Result<(), WritebackError> {
        self.writeback_domain.close_background_admission();
        self.conn.cancel_page_cache_reads(&self.writeback_domain);
        if !self.is_submount {
            self.conn.begin_dax_quiesce();
            self.conn.wait_dax_drained();
        }
        Ok(())
    }
    fn root_inode(&self) -> Arc<dyn IndexNode> {
        self.root.clone()
    }

    fn info(&self) -> FsInfo {
        FsInfo {
            blk_dev_id: 0,
            max_name_len: 255,
        }
    }

    fn as_any_ref(&self) -> &dyn core::any::Any {
        self
    }

    fn name(&self) -> &str {
        "fuse"
    }

    fn super_block(&self) -> SuperBlock {
        self.super_block.clone()
    }

    fn statfs(&self, inode: &Arc<dyn IndexNode>) -> Result<SuperBlock, SystemError> {
        match self.conn.check_allow_current_process() {
            Ok(()) => {}
            Err(SystemError::EACCES) => {
                let mut sb = self.super_block.clone();
                sb.magic = Magic::FUSE_MAGIC;
                return Ok(sb);
            }
            Err(e) => return Err(e),
        }

        let nodeid = inode
            .as_any_ref()
            .downcast_ref::<FuseNode>()
            .map(|n| n.nodeid())
            .unwrap_or(FUSE_ROOT_ID);

        let payload = self.conn.request(FUSE_STATFS, nodeid, &[])?;
        let out: FuseStatfsOut = fuse_read_struct(&payload)?;

        let mut sb = self.super_block.clone();
        sb.magic = Magic::FUSE_MAGIC;
        sb.blocks = out.st.blocks;
        sb.bfree = out.st.bfree;
        sb.bavail = out.st.bavail;
        sb.files = out.st.files;
        sb.ffree = out.st.ffree;
        sb.bsize = out.st.bsize as u64;
        sb.namelen = out.st.namelen as u64;
        sb.frsize = out.st.frsize as u64;
        Ok(sb)
    }

    fn permission_policy(&self) -> crate::filesystem::vfs::FsPermissionPolicy {
        if self.default_permissions {
            crate::filesystem::vfs::FsPermissionPolicy::Dac
        } else {
            crate::filesystem::vfs::FsPermissionPolicy::Remote
        }
    }

    fn support_readahead(&self) -> bool {
        false
    }

    fn fault_before_map_pages(&self) -> bool {
        true
    }

    unsafe fn fault(&self, pfm: &mut PageFaultMessage) -> VmFaultReason {
        let vm_flags = pfm.vm_flags();
        let Some(file) = pfm.vm_file() else {
            return VmFaultReason::VM_FAULT_SIGBUS;
        };

        let (node, fh, file_flags, lifetime) = {
            let data = file.private_data.lock();
            let FilePrivateData::Fuse(FuseFilePrivateData::File(p)) = &*data else {
                return VmFaultReason::VM_FAULT_SIGBUS;
            };
            if !p.allows_cached_mmap(vm_flags) {
                return VmFaultReason::VM_FAULT_SIGBUS;
            }
            (p.node.clone(), p.fh, p.open_flags, p.lifetime.clone())
        };

        let Some(page_index) = pfm.backing_pgoff() else {
            return VmFaultReason::VM_FAULT_SIGBUS;
        };
        let (major, needs_io) = node
            .page_cache()
            .map(|cache| {
                let state = cache.fault_page_state(page_index);
                (!state.cached, !state.ready)
            })
            .unwrap_or((true, true));
        let major_reason = if major {
            VmFaultReason::VM_FAULT_MAJOR
        } else {
            VmFaultReason::empty()
        };

        if major {
            crate::mm::fault::account_major_fault_event(pfm.data_account());
        }
        // An existing Loading/Error entry is not a cache miss, but its wait
        // must still run after the MM guard is dropped. Do not use `major` as
        // the I/O/retry predicate.
        if needs_io {
            let can_retry = pfm.flags().contains(FaultFlags::FAULT_FLAG_ALLOW_RETRY)
                && !pfm.flags().contains(FaultFlags::FAULT_FLAG_RETRY_NOWAIT);
            if can_retry {
                pfm.set_retry_wait(Arc::new(FuseMmapRetryWait {
                    file: file.clone(),
                    node,
                    page_index,
                    fh,
                    file_flags,
                    lifetime,
                    first_attempt: !pfm.flags().contains(FaultFlags::FAULT_FLAG_TRIED),
                    random_read: vm_flags.contains(VmFlags::VM_RAND_READ),
                    data_account: pfm.data_account().clone(),
                    creator_object: pfm.creator_object().clone(),
                }));
                return major_reason | VmFaultReason::VM_FAULT_RETRY;
            }
            if let Err(error) = node.try_fill_mmap_fault_with_open(
                page_index,
                (!vm_flags.contains(VmFlags::VM_RAND_READ)).then_some(file.as_ref()),
                fh,
                file_flags,
                lifetime,
                pfm.data_account(),
                pfm.creator_object(),
            ) {
                return major_reason | pfm.allocation_failure(error);
            }
        }

        match node.try_fault_page_with_open(
            page_index,
            fh,
            file_flags,
            pfm.data_account(),
            pfm.creator_object(),
        ) {
            Ok(pin) => {
                pfm.set_page_pinned(pin);
                major_reason
            }
            Err(error) => major_reason | pfm.allocation_failure(error),
        }
    }

    unsafe fn page_mkwrite(&self, pfm: &mut PageFaultMessage) -> VmFaultReason {
        let vma = pfm.vma();
        let vma_guard = vma.lock();
        let vm_flags = *vma_guard.vm_flags();
        let Some(file) = vma_guard.vm_file() else {
            return VmFaultReason::VM_FAULT_SIGBUS;
        };
        drop(vma_guard);

        let node = {
            let data = file.private_data.lock();
            let FilePrivateData::Fuse(FuseFilePrivateData::File(p)) = &*data else {
                return VmFaultReason::VM_FAULT_SIGBUS;
            };
            if !p.allows_cached_mmap(vm_flags) {
                return VmFaultReason::VM_FAULT_SIGBUS;
            }
            p.node.clone()
        };

        let mut result = VmFaultReason::VM_FAULT_SIGBUS;
        let admitted = node.try_with_writeback_admission(&mut || {
            let Ok(_pin) = node.pin_writeback_handle() else {
                return Ok(());
            };
            let Some(metadata) = node.cached_metadata_snapshot() else {
                return Ok(());
            };
            result = PageFaultHandler::filemap_page_mkwrite_with_stable_size(
                pfm,
                metadata.size.max(0) as usize,
            );
            if !result.intersects(
                VmFaultReason::VM_FAULT_SIGBUS
                    | VmFaultReason::VM_FAULT_OOM
                    | VmFaultReason::VM_FAULT_RETRY,
            ) {
                node.note_mmap_write();
            }
            Ok(())
        });
        match admitted {
            Ok(true) => result,
            Ok(false) => {
                // Never block on a writer-preferred admission semaphore while
                // the architecture fault path owns AddressSpace::write(). The
                // retry waiter acquires/releases it only after the MM guard is
                // dropped, closing the barrier<->mkclean cycle.
                stats::on_mmap_writeback_admission_retry();
                pfm.set_retry_wait(node.writeback_admission_retry_wait());
                VmFaultReason::VM_FAULT_RETRY
            }
            Err(_) => VmFaultReason::VM_FAULT_SIGBUS,
        }
    }

    fn mprotect(&self, _old_vm_flags: VmFlags, new_vm_flags: VmFlags) -> Result<(), SystemError> {
        let _ = new_vm_flags;
        Ok(())
    }

    fn vma_close(
        &self,
        file: &Arc<crate::filesystem::vfs::file::File>,
        _region: VirtRegion,
        vm_flags: VmFlags,
    ) {
        if !vm_flags.contains(VmFlags::VM_SHARED | VmFlags::VM_WRITE) {
            return;
        }

        let node = {
            let data = file.private_data.lock();
            let FilePrivateData::Fuse(FuseFilePrivateData::File(p)) = &*data else {
                return;
            };
            p.node.clone()
        };

        if let Err(e) = node.sync_cached_pages() {
            log::warn!("fuse: vma_close writeback failed: {:?}", e);
        }
    }

    unsafe fn map_pages(
        &self,
        pfm: &mut PageFaultMessage,
        start_pgoff: usize,
        end_pgoff: usize,
    ) -> VmFaultReason {
        PageFaultHandler::filemap_map_pages(pfm, start_pgoff, end_pgoff)
    }

    fn on_umount(&self) {
        self.teardown_nodes();
        if !self.is_submount {
            self.conn.on_umount();
        }
    }
}
