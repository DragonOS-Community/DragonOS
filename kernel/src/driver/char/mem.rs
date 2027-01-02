//! `/sys/class/mem` virtual character devices matching Linux `drivers/char/mem.c`.
//!
//! Exposes the builtin Major 1 memory character devices (`null`, `zero`, `full`,
//! `random`, `urandom`) in sysfs with their `dev` and `uevent` attributes so
//! userspace coldplug tools (e.g. `udevtrigger`, `udevadm trigger`) can discover
//! them and recreate `/dev/*` nodes on a fresh tmpfs `/dev`.

use alloc::{
    string::{String, ToString},
    sync::{Arc, Weak},
    vec::Vec,
};
use system_error::SystemError;
use unified_init::macros::unified_init;

use crate::{
    driver::base::{
        class::{class_manager, Class},
        device::{
            bus::Bus,
            device_manager,
            device_number::{DeviceNumber, Major},
            driver::Driver,
            sys_dev_char_kobj, Device, DeviceCommonData, DeviceType, IdTable,
        },
        kobject::{KObjType, KObject, KObjectCommonData, KObjectState, LockedKObjectState},
        kset::KSet,
        subsys::SubSysPrivate,
    },
    filesystem::kernfs::KernFSInode,
    init::initcall::INITCALL_DEVICE,
    libs::{
        rwsem::{RwSemReadGuard, RwSemWriteGuard},
        spinlock::{SpinLock, SpinLockGuard},
    },
};

const MEM_DEVICES: &[(&str, u32)] = &[
    ("null", 3),
    ("zero", 5),
    ("full", 7),
    ("random", 8),
    ("urandom", 9),
];

static CLASS_MEM_INSTANCE: SpinLock<Option<Arc<MemClass>>> = SpinLock::new(None);
static MEM_DEVICE_INSTANCES: SpinLock<Vec<Arc<MemDevice>>> = SpinLock::new(Vec::new());

/// `/sys/class/mem` class
#[derive(Debug)]
struct MemClass {
    subsystem: SubSysPrivate,
}

impl MemClass {
    const NAME: &'static str = "mem";

    fn new() -> Arc<Self> {
        let r = Arc::new(Self {
            subsystem: SubSysPrivate::new(Self::NAME.to_string(), None, None, &[]),
        });
        r.subsystem()
            .set_class(Some(Arc::downgrade(&r) as Weak<dyn Class>));
        r
    }
}

impl Class for MemClass {
    fn name(&self) -> &'static str {
        Self::NAME
    }

    fn dev_kobj(&self) -> Option<Arc<dyn KObject>> {
        Some(sys_dev_char_kobj() as Arc<dyn KObject>)
    }

    fn set_dev_kobj(&self, _kobj: Arc<dyn KObject>) {
        unimplemented!("MemClass::set_dev_kobj");
    }

    fn subsystem(&self) -> &SubSysPrivate {
        &self.subsystem
    }
}

#[derive(Debug)]
struct InnerMemDevice {
    device_common: DeviceCommonData,
    kobject_common: KObjectCommonData,
}

#[derive(Debug)]
#[cast_to([sync] Device)]
struct MemDevice {
    name: &'static str,
    dev_num: DeviceNumber,
    inner: SpinLock<InnerMemDevice>,
    kobj_state: LockedKObjectState,
}

impl MemDevice {
    fn new(name: &'static str, minor: u32) -> Arc<Self> {
        Arc::new(Self {
            name,
            dev_num: DeviceNumber::new(Major::new(1), minor),
            inner: SpinLock::new(InnerMemDevice {
                device_common: DeviceCommonData::default(),
                kobject_common: KObjectCommonData::default(),
            }),
            kobj_state: LockedKObjectState::new(None),
        })
    }

    fn inner(&self) -> SpinLockGuard<'_, InnerMemDevice> {
        self.inner.lock()
    }
}

impl Device for MemDevice {
    fn dev_type(&self) -> DeviceType {
        DeviceType::Char
    }

    fn id_table(&self) -> IdTable {
        IdTable::new(self.name.to_string(), Some(self.dev_num))
    }

    fn set_bus(&self, bus: Option<Weak<dyn Bus>>) {
        self.inner().device_common.bus = bus;
    }

    fn bus(&self) -> Option<Weak<dyn Bus>> {
        self.inner().device_common.get_bus_weak_or_clear()
    }

    fn set_class(&self, class: Option<Weak<dyn Class>>) {
        self.inner().device_common.class = class;
    }

    fn class(&self) -> Option<Arc<dyn Class>> {
        self.inner()
            .device_common
            .get_class_weak_or_clear()
            .and_then(|x| x.upgrade())
    }

    fn driver(&self) -> Option<Arc<dyn Driver>> {
        self.inner()
            .device_common
            .get_driver_weak_or_clear()
            .and_then(|x| x.upgrade())
    }

    fn set_driver(&self, driver: Option<Weak<dyn Driver>>) {
        self.inner().device_common.driver = driver;
    }

    fn is_dead(&self) -> bool {
        false
    }

    fn can_match(&self) -> bool {
        false
    }

    fn set_can_match(&self, _can_match: bool) {}

    fn state_synced(&self) -> bool {
        true
    }

    fn dev_parent(&self) -> Option<Weak<dyn Device>> {
        self.inner().device_common.get_parent_weak_or_clear()
    }

    fn set_dev_parent(&self, dev_parent: Option<Weak<dyn Device>>) {
        self.inner().device_common.parent = dev_parent;
    }
}

impl KObject for MemDevice {
    fn as_any_ref(&self) -> &dyn core::any::Any {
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

    fn set_kobj_type(&self, ktype: Option<&'static dyn KObjType>) {
        self.inner().kobject_common.kobj_type = ktype;
    }

    fn name(&self) -> String {
        self.name.to_string()
    }

    fn set_name(&self, _name: String) {}

    fn kobj_state(&self) -> RwSemReadGuard<'_, KObjectState> {
        self.kobj_state.read()
    }

    fn kobj_state_mut(&self) -> RwSemWriteGuard<'_, KObjectState> {
        self.kobj_state.write()
    }

    fn set_kobj_state(&self, state: KObjectState) {
        *self.kobj_state_mut() = state;
    }
}

#[unified_init(INITCALL_DEVICE)]
pub fn mem_char_sysfs_init() -> Result<(), SystemError> {
    let mem_class = MemClass::new();
    class_manager().class_register(&(mem_class.clone() as Arc<dyn Class>))?;
    *CLASS_MEM_INSTANCE.lock() = Some(mem_class.clone());

    let mut registered = MEM_DEVICE_INSTANCES.lock();
    for &(name, minor) in MEM_DEVICES {
        let dev = MemDevice::new(name, minor);
        let dyn_dev = dev.clone() as Arc<dyn Device>;
        device_manager().device_default_initialize(&dyn_dev);
        dev.set_class(Some(Arc::downgrade(&(mem_class.clone() as Arc<dyn Class>))));
        device_manager().add_device(dyn_dev)?;
        registered.push(dev);
    }

    Ok(())
}
