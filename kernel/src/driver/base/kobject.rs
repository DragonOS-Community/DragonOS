use core::{
    any::Any,
    fmt::Debug,
    hash::Hash,
    ops::Deref,
    sync::atomic::{AtomicU64, Ordering},
};

use alloc::{
    string::String,
    sync::{Arc, Weak},
    vec::Vec,
};
use driver_base_macros::get_weak_or_clear;
use intertrait::CastFromSync;
use log::{debug, error};

use crate::{
    filesystem::{
        kernfs::{KernFSInode, KernFSNamespaceTag},
        sysfs::{sysfs_instance, Attribute, AttributeGroup, SysFSOps, SysFSOpsSupport},
    },
    libs::{
        casting::DowncastArc,
        rwsem::{RwSem, RwSemReadGuard, RwSemWriteGuard},
        spinlock::SpinLock,
    },
    net::socket::netlink::{
        addr::multicast::GroupIdSet,
        kobject::message::KobjectUeventMessage,
        table::{NetlinkKobjectUeventProtocol, SupportedNetlinkProtocol},
    },
    process::namespace::net_namespace::NetNamespace,
};

use system_error::SystemError;

use super::kset::KSet;

static UEVENT_SEQNUM: AtomicU64 = AtomicU64::new(1);

// Linux includes the terminating NUL of each environment entry in this limit.
const UEVENT_BUFFER_SIZE: usize = 2048;
const UEVENT_NUM_ENVP: usize = 64;

/// Borrow the sysfs write buffer until the event is serialized. In particular,
/// a long list of synthetic arguments needs no per-key allocations.
pub(super) struct SyntheticUevent<'a> {
    action: &'a str,
    uuid: &'a str,
    args: Option<&'a str>,
}

impl<'a> SyntheticUevent<'a> {
    pub(super) fn parse(buf: &'a [u8]) -> Result<Self, SystemError> {
        let text = core::str::from_utf8(buf).map_err(|_| SystemError::EINVAL)?;
        let text = text.strip_suffix(['\n', '\0']).unwrap_or(text);
        let mut words = text.splitn(3, ' ');
        let action = match words.next() {
            Some(
                action @ ("add" | "remove" | "change" | "move" | "online" | "offline" | "bind"
                | "unbind"),
            ) => action,
            _ => return Err(SystemError::EINVAL),
        };
        let Some(uuid) = words.next() else {
            return Ok(Self {
                action,
                uuid: "0",
                args: None,
            });
        };
        if uuid.len() != 36
            || !uuid.bytes().enumerate().all(|(i, c)| match i {
                8 | 13 | 18 | 23 => c == b'-',
                _ => c.is_ascii_hexdigit(),
            })
        {
            return Err(SystemError::EINVAL);
        }
        let args = words.next();
        let mut count = 1;
        let mut size = "SYNTH_UUID=".len() + uuid.len() + 1;
        for arg in args.into_iter().flat_map(|s| s.split(' ')) {
            let (key, value) = arg.split_once('=').ok_or(SystemError::EINVAL)?;
            let valid =
                |word: &str| !word.is_empty() && word.bytes().all(|c| c.is_ascii_alphanumeric());
            count += 1;
            size += "SYNTH_ARG_".len() + arg.len() + 1;
            if !valid(key) || !valid(value) || count > UEVENT_NUM_ENVP || size > UEVENT_BUFFER_SIZE
            {
                return Err(SystemError::EINVAL);
            }
        }
        Ok(Self { action, uuid, args })
    }

    pub(super) fn emit(
        self,
        devpath: &str,
        env: &[(&str, String)],
        netns: Option<Arc<NetNamespace>>,
    ) -> Result<(), SystemError> {
        <dyn KObject>::send_uevent(self.action, devpath, env, netns, Some(self))
    }
}

pub trait KObject: Any + Send + Sync + Debug + CastFromSync {
    fn as_any_ref(&self) -> &dyn core::any::Any;

    /// 设置当前kobject对应的sysfs inode(类型为KernFSInode)
    fn set_inode(&self, inode: Option<Arc<KernFSInode>>);

    /// 获取当前kobject对应的sysfs inode(类型为KernFSInode)
    fn inode(&self) -> Option<Arc<KernFSInode>>;

    fn parent(&self) -> Option<Weak<dyn KObject>>;

    /// 设置当前kobject的parent kobject（不一定与kset相同）
    fn set_parent(&self, parent: Option<Weak<dyn KObject>>);

    /// 当前kobject属于哪个kset
    fn kset(&self) -> Option<Arc<KSet>>;

    /// 设置当前kobject所属的kset
    fn set_kset(&self, kset: Option<Arc<KSet>>);

    fn kobj_type(&self) -> Option<&'static dyn KObjType>;

    fn set_kobj_type(&self, ktype: Option<&'static dyn KObjType>);

    fn name(&self) -> String;

    fn set_name(&self, name: String);

    fn kobj_state(&self) -> RwSemReadGuard<'_, KObjectState>;

    fn kobj_state_mut(&self) -> RwSemWriteGuard<'_, KObjectState>;

    fn set_kobj_state(&self, state: KObjectState);
}

impl dyn KObject {
    /// 更新kobject的状态
    pub fn update_kobj_state(&self, insert: Option<KObjectState>, remove: Option<KObjectState>) {
        let insert = insert.unwrap_or(KObjectState::empty());
        let remove = remove.unwrap_or(KObjectState::empty());
        let mut state = self.kobj_state_mut();
        *state = (*state | insert) & !remove;
    }

    pub fn kobject_uevent(
        kobj: &Arc<dyn KObject>,
        action: &str,
        extra_env: &[(&str, String)],
    ) -> Result<(), SystemError> {
        let devpath = Self::devpath(kobj)?;
        Self::emit_uevent(action, &devpath, extra_env)
    }

    /// Emits a kobject event into an explicitly selected network namespace.
    ///
    /// Most kobjects are not namespace-aware and use [`Self::kobject_uevent`].
    /// Namespaced object classes, such as network devices, must select the
    /// namespace from the object rather than from the calling task.
    pub fn kobject_uevent_in_netns(
        kobj: &Arc<dyn KObject>,
        action: &str,
        extra_env: &[(&str, String)],
        netns: Arc<NetNamespace>,
    ) -> Result<(), SystemError> {
        let devpath = Self::devpath(kobj)?;
        Self::emit_uevent_in_netns(action, &devpath, extra_env, netns)
    }

    pub fn emit_uevent(
        action: &str,
        devpath: &str,
        extra_env: &[(&str, String)],
    ) -> Result<(), SystemError> {
        Self::send_uevent(action, devpath, extra_env, None, None)
    }

    pub fn emit_uevent_in_netns(
        action: &str,
        devpath: &str,
        extra_env: &[(&str, String)],
        netns: Arc<NetNamespace>,
    ) -> Result<(), SystemError> {
        Self::send_uevent(action, devpath, extra_env, Some(netns), None)
    }

    fn send_uevent(
        action: &str,
        devpath: &str,
        extra_env: &[(&str, String)],
        netns: Option<Arc<NetNamespace>>,
        synthetic: Option<SyntheticUevent<'_>>,
    ) -> Result<(), SystemError> {
        let mut payload = Vec::new();
        try_push_env_components(&mut payload, &[action.as_bytes(), b"@", devpath.as_bytes()])?;
        let env_start = payload.len();
        try_push_env_components(&mut payload, &[b"ACTION=", action.as_bytes()])?;
        try_push_env_components(&mut payload, &[b"DEVPATH=", devpath.as_bytes()])?;
        for (key, value) in extra_env {
            try_push_env_components(&mut payload, &[key.as_bytes(), b"=", value.as_bytes()])?;
        }
        // ACTION, DEVPATH and SEQNUM are added by the core.
        let mut fields = 3 + extra_env.len();
        if let Some(synth) = synthetic {
            try_push_env_components(&mut payload, &[b"SYNTH_UUID=", synth.uuid.as_bytes()])?;
            fields += 1;
            for arg in synth.args.into_iter().flat_map(|s| s.split(' ')) {
                try_push_env_components(&mut payload, &[b"SYNTH_ARG_", arg.as_bytes()])?;
                fields += 1;
            }
        }
        let seqnum = UEVENT_SEQNUM.fetch_add(1, Ordering::Relaxed);
        let mut digits = [0u8; 20];
        let seqnum = decimal_bytes(seqnum, &mut digits);
        try_push_env_components(&mut payload, &[b"SEQNUM=", seqnum])?;

        if fields > UEVENT_NUM_ENVP || payload.len() - env_start > UEVENT_BUFFER_SIZE {
            return Err(SystemError::ENOMEM);
        }

        let message = KobjectUeventMessage::try_from_vec(payload)?;
        let Some(netns) = netns else {
            return NetlinkKobjectUeventProtocol::broadcast_untagged(message);
        };
        match NetlinkKobjectUeventProtocol::multicast(GroupIdSet::new(1), message, netns) {
            // A listener can close after the multicast snapshot. Like an
            // overrun or an empty group, this does not fail the broadcast.
            Err(SystemError::ENOBUFS | SystemError::ESRCH | SystemError::ECONNREFUSED) => Ok(()),
            result => result,
        }
    }

    pub fn devpath(kobj: &Arc<dyn KObject>) -> Result<String, SystemError> {
        kobject_devpath(kobj)
    }
}

impl DowncastArc for dyn KObject {
    fn as_any_arc(self: Arc<Self>) -> Arc<dyn Any> {
        self
    }
}

fn try_push_env_components(payload: &mut Vec<u8>, components: &[&[u8]]) -> Result<(), SystemError> {
    let length = components.iter().try_fold(1usize, |length, component| {
        length.checked_add(component.len())
    });
    payload
        .try_reserve(length.ok_or(SystemError::ENOMEM)?)
        .map_err(|_| SystemError::ENOMEM)?;
    for component in components {
        payload.extend_from_slice(component);
    }
    payload.push(0);
    Ok(())
}

fn decimal_bytes(mut value: u64, storage: &mut [u8; 20]) -> &[u8] {
    let mut start = storage.len();
    loop {
        start -= 1;
        storage[start] = b'0' + (value % 10) as u8;
        value /= 10;
        if value == 0 {
            return &storage[start..];
        }
    }
}

fn kobject_devpath(kobj: &Arc<dyn KObject>) -> Result<String, SystemError> {
    let mut parts: Vec<String> = Vec::new();
    let mut current = Some(kobj.clone());

    while let Some(node) = current {
        let name = node.name();
        if !name.is_empty() {
            parts.push(name);
        }

        let Some(parent) = node.parent().and_then(|parent| parent.upgrade()) else {
            break;
        };

        if Arc::ptr_eq(&parent, &node) {
            break;
        }

        current = Some(parent);
    }

    parts.reverse();
    let mut path = String::new();
    for part in parts {
        path.push('/');
        path.push_str(&part);
    }

    if path.is_empty() {
        return Err(SystemError::ENOENT);
    }

    Ok(path)
}

/// kobject的公共数据
#[derive(Debug, Default)]
pub struct KObjectCommonData {
    pub kern_inode: Option<Arc<KernFSInode>>,
    pub parent: Option<Weak<dyn KObject>>,
    pub kset: Option<Arc<KSet>>,
    pub kobj_type: Option<&'static dyn KObjType>,
}

impl KObjectCommonData {
    pub fn get_parent_or_clear_weak(&mut self) -> Option<Weak<dyn KObject>> {
        get_weak_or_clear!(self.parent)
    }
}

pub trait KObjType: Debug + Send + Sync {
    /// 当指定的kobject被释放时，设备驱动模型会调用此方法
    fn release(&self, _kobj: Arc<dyn KObject>) {}
    fn sysfs_ops(&self) -> Option<&dyn SysFSOps>;

    fn attribute_groups(&self) -> Option<&'static [&'static dyn AttributeGroup]>;
}

bitflags! {
    pub struct KObjectState: u32 {
        const IN_SYSFS = 1 << 0;
        const ADD_UEVENT_SENT = 1 << 1;
        const REMOVE_UEVENT_SENT = 1 << 2;
        const INITIALIZED = 1 << 3;
        const UEVENT_SUPPRESS = 1 << 4;
    }
}
#[derive(Debug)]
pub struct LockedKObjectState(RwSem<KObjectState>);

impl LockedKObjectState {
    pub fn new(state: Option<KObjectState>) -> LockedKObjectState {
        let state = state.unwrap_or(KObjectState::empty());
        LockedKObjectState(RwSem::new(state))
    }
}

impl Deref for LockedKObjectState {
    type Target = RwSem<KObjectState>;

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl Default for LockedKObjectState {
    fn default() -> Self {
        LockedKObjectState::new(None)
    }
}

#[derive(Debug)]
pub struct KObjectSysFSOps;

impl SysFSOps for KObjectSysFSOps {
    fn support(&self, attr: &dyn Attribute) -> SysFSOpsSupport {
        return attr.support();
    }

    fn show(
        &self,
        kobj: Arc<dyn KObject>,
        attr: &dyn Attribute,
        buf: &mut [u8],
    ) -> Result<usize, SystemError> {
        let r = attr.show(kobj, buf).map_err(|e| {
            if e == SystemError::ENOSYS {
                SystemError::EIO
            } else {
                e
            }
        });

        return r;
    }

    fn store(
        &self,
        kobj: Arc<dyn KObject>,
        attr: &dyn Attribute,
        buf: &[u8],
    ) -> Result<usize, SystemError> {
        let r = attr.store(kobj, buf).map_err(|e| {
            if e == SystemError::ENOSYS {
                SystemError::EIO
            } else {
                e
            }
        });

        return r;
    }
}

#[derive(Debug)]
pub struct KObjectManager;

impl KObjectManager {
    pub fn init_and_add_kobj(
        kobj: Arc<dyn KObject>,
        kobj_type: Option<&'static dyn KObjType>,
    ) -> Result<(), SystemError> {
        Self::kobj_init(&kobj, kobj_type);
        Self::add_kobj(kobj)
    }

    pub fn kobj_init(kobj: &Arc<dyn KObject>, kobj_type: Option<&'static dyn KObjType>) {
        kobj.set_kobj_type(kobj_type);
    }

    pub fn add_kobj(kobj: Arc<dyn KObject>) -> Result<(), SystemError> {
        Self::add_kobj_with_namespace(kobj, None)
    }

    pub fn add_kobj_ns(
        kobj: Arc<dyn KObject>,
        namespace: KernFSNamespaceTag,
    ) -> Result<(), SystemError> {
        Self::add_kobj_with_namespace(kobj, Some(namespace))
    }

    fn add_kobj_with_namespace(
        kobj: Arc<dyn KObject>,
        namespace: Option<KernFSNamespaceTag>,
    ) -> Result<(), SystemError> {
        if let Some(kset) = kobj.kset() {
            kset.join(&kobj);
            // 如果kobject没有parent，那么就将这个kset作为parent
            if kobj.parent().is_none() {
                kobj.set_parent(Some(Arc::downgrade(&(kset as Arc<dyn KObject>))));
            }
        }

        let r = Self::create_dir(kobj.clone(), namespace);

        if let Err(e) = r {
            // https://code.dragonos.org.cn/xref/linux-6.1.9/lib/kobject.c?r=&mo=10426&fi=394#224
            if let Some(kset) = kobj.kset() {
                kset.leave(&kobj);
            }
            kobj.set_parent(None);
            if e == SystemError::EEXIST {
                error!("KObjectManager::add_kobj() failed with error: {e:?}, kobj:{kobj:?}");
            }

            return Err(e);
        }

        kobj.update_kobj_state(Some(KObjectState::IN_SYSFS), None);
        return Ok(());
    }

    fn create_dir(
        kobj: Arc<dyn KObject>,
        namespace: Option<KernFSNamespaceTag>,
    ) -> Result<(), SystemError> {
        // create dir in sysfs
        match namespace {
            Some(namespace) => sysfs_instance().create_dir_ns(kobj.clone(), namespace)?,
            None => sysfs_instance().create_dir(kobj.clone())?,
        };

        // create default attributes in sysfs
        if let Some(ktype) = kobj.kobj_type() {
            let groups = ktype.attribute_groups();
            if let Some(groups) = groups {
                let r = sysfs_instance().create_groups(&kobj, groups);
                if let Err(e) = r {
                    sysfs_instance().remove_dir(&kobj);
                    return Err(e);
                }
            }
        }

        return Ok(());
    }

    /// 从sysfs中移除kobject
    pub fn remove_kobj(kobj: Arc<dyn KObject>) {
        let ktype = kobj.kobj_type();
        if let Some(ktype) = ktype {
            if let Some(groups) = ktype.attribute_groups() {
                sysfs_instance().remove_groups(&kobj, groups);
            }
        }

        // todo: 发送uevent: KOBJ_REMOVE
        // kobject_uevent();
        sysfs_instance().remove_dir(&kobj);
        kobj.update_kobj_state(None, Some(KObjectState::IN_SYSFS));
        let kset = kobj.kset();
        if let Some(kset) = kset {
            kset.leave(&kobj);
        }
        kobj.set_parent(None);
    }
}

/// 动态创建的kobject对象的ktype
#[derive(Debug)]
pub struct DynamicKObjKType;

impl KObjType for DynamicKObjKType {
    fn release(&self, kobj: Arc<dyn KObject>) {
        debug!("DynamicKObjKType::release() kobj:{:?}", kobj.name());
    }

    fn sysfs_ops(&self) -> Option<&dyn SysFSOps> {
        Some(&KObjectSysFSOps)
    }

    fn attribute_groups(&self) -> Option<&'static [&'static dyn AttributeGroup]> {
        None
    }
}

/// 作为sysfs中kobject目录的实现
#[derive(Debug)]
pub struct CommonKobj {
    name: String,
    kobject_common: SpinLock<KObjectCommonData>,
    locked_kobjstate: LockedKObjectState,
}

impl CommonKobj {
    pub fn new(name: String) -> Arc<CommonKobj> {
        return Arc::new(CommonKobj {
            name,
            kobject_common: SpinLock::new(KObjectCommonData::default()),
            locked_kobjstate: LockedKObjectState::new(None),
        });
    }
}

impl KObject for CommonKobj {
    fn as_any_ref(&self) -> &dyn core::any::Any {
        self
    }

    fn set_inode(&self, inode: Option<Arc<KernFSInode>>) {
        self.kobject_common.lock().kern_inode = inode;
    }

    fn inode(&self) -> Option<Arc<KernFSInode>> {
        self.kobject_common.lock().kern_inode.clone()
    }

    fn parent(&self) -> Option<Weak<dyn KObject>> {
        self.kobject_common.lock().get_parent_or_clear_weak()
    }

    fn set_parent(&self, parent: Option<Weak<dyn KObject>>) {
        self.kobject_common.lock().parent = parent;
    }

    fn kset(&self) -> Option<Arc<KSet>> {
        self.kobject_common.lock().kset.clone()
    }

    fn set_kset(&self, kset: Option<Arc<KSet>>) {
        self.kobject_common.lock().kset = kset;
    }

    fn kobj_type(&self) -> Option<&'static dyn KObjType> {
        self.kobject_common.lock().kobj_type
    }

    fn set_kobj_type(&self, ktype: Option<&'static dyn KObjType>) {
        self.kobject_common.lock().kobj_type = ktype;
    }

    fn name(&self) -> String {
        self.name.clone()
    }

    fn set_name(&self, _name: String) {
        // Do nothing
    }

    fn kobj_state(&'_ self) -> RwSemReadGuard<'_, KObjectState> {
        self.locked_kobjstate.read()
    }

    fn kobj_state_mut(&'_ self) -> RwSemWriteGuard<'_, KObjectState> {
        self.locked_kobjstate.write()
    }

    fn set_kobj_state(&self, state: KObjectState) {
        *self.locked_kobjstate.write() = state;
    }
}
