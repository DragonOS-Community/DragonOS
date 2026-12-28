use alloc::{string::ToString, sync::Arc};
use log::warn;
use system_error::SystemError;
use unified_init::macros::unified_init;

use crate::{
    driver::base::kobject::{
        CommonKobj, DynamicKObjKType, KObjType, KObject, KObjectManager, KObjectSysFSOps,
    },
    filesystem::{
        sysfs::{
            file::sysfs_emit_str, Attribute, AttributeGroup, SysFS, SysFSOps, SysFSOpsSupport,
            SYSFS_ATTR_MODE_RO,
        },
        vfs::InodeMode,
    },
    init::initcall::INITCALL_POSTCORE,
    misc::ksysfs::sys_kernel_kobj,
};

use super::{
    irqdesc::{irq_desc_manager, IrqDesc},
    IrqNumber,
};

/// `/sys/kernel/irq`的kobject
static mut SYS_KERNEL_IRQ_KOBJECT_INSTANCE: Option<Arc<CommonKobj>> = None;

#[inline(always)]
#[allow(dead_code)]
pub fn sys_kernel_irq_kobj() -> Arc<CommonKobj> {
    unsafe { SYS_KERNEL_IRQ_KOBJECT_INSTANCE.clone().unwrap() }
}

/// 中断描述符的kobjtype
///
/// https://code.dragonos.org.cn/xref/linux-6.1.9/kernel/irq/irqdesc.c#280
#[derive(Debug)]
pub(super) struct IrqKObjType;

impl KObjType for IrqKObjType {
    fn sysfs_ops(&self) -> Option<&dyn SysFSOps> {
        Some(&KObjectSysFSOps)
    }

    fn attribute_groups(&self) -> Option<&'static [&'static dyn AttributeGroup]> {
        None
    }

    fn release(&self, _kobj: Arc<dyn KObject>) {

        // https://code.dragonos.org.cn/xref/linux-6.1.9/kernel/irq/irqdesc.c#428
    }
}

// IRQ descriptors live for the entire boot. Keep all names visible even
// before an action is registered, but allocate file inodes only on lookup.
static IRQ_ATTRS: &[&dyn Attribute] = &[
    &AttrChipName,
    &AttrHardwareIrq,
    &AttrType,
    &AttrWakeup,
    &AttrName,
    &AttrActions,
];

/// 初始化irq模块在sysfs中的目录
///
/// 参考 https://code.dragonos.org.cn/xref/linux-6.1.9/kernel/irq/irqdesc.c#313
#[unified_init(INITCALL_POSTCORE)]
fn irq_sysfs_init() -> Result<(), SystemError> {
    let irq_kobj = CommonKobj::new("irq".to_string());
    irq_kobj.set_parent(Some(Arc::downgrade(
        &(sys_kernel_kobj() as Arc<dyn KObject>),
    )));
    KObjectManager::init_and_add_kobj(irq_kobj.clone(), Some(&DynamicKObjKType))?;
    unsafe {
        SYS_KERNEL_IRQ_KOBJECT_INSTANCE = Some(irq_kobj);
    }

    // 把所有的irq都注册到/sys/kernel/irq下
    for (irq, desc) in irq_desc_manager().iter_descs() {
        irq_sysfs_add(irq, desc);
    }

    return Ok(());
}

/// 把irqdesc添加到sysfs
fn irq_sysfs_add(irq: IrqNumber, desc: &Arc<IrqDesc>) {
    if unsafe { SYS_KERNEL_IRQ_KOBJECT_INSTANCE.is_none() } {
        return;
    }

    let kobj = sys_kernel_irq_kobj();
    desc.set_parent(Some(Arc::downgrade(&(kobj as Arc<dyn KObject>))));
    if let Err(e) = register_irq_files(desc) {
        warn!("Failed to add irq({irq:?}) kobject to sysfs: {:?}", e);
    }
}

fn register_irq_files(desc: &Arc<IrqDesc>) -> Result<(), SystemError> {
    KObjectManager::add_kobj(desc.clone())?;
    let dir = desc.inode().ok_or(SystemError::ENOENT)?;
    for attr in IRQ_ATTRS {
        dir.add_file_lazy(attr.name().to_string(), |parent, name| {
            let attr = IRQ_ATTRS
                .iter()
                .copied()
                .find(|a| a.name() == name)
                .ok_or(SystemError::ENOENT)?;
            SysFS::attribute_args(parent, attr, attr.mode())
        })?;
    }
    Ok(())
}
#[derive(Debug)]
struct AttrChipName;

impl Attribute for AttrChipName {
    fn name(&self) -> &str {
        "chip_name"
    }

    fn mode(&self) -> InodeMode {
        SYSFS_ATTR_MODE_RO
    }

    fn support(&self) -> SysFSOpsSupport {
        SysFSOpsSupport::ATTR_SHOW
    }

    fn show(&self, kobj: Arc<dyn KObject>, buf: &mut [u8]) -> Result<usize, SystemError> {
        let irq_desc = kobj
            .arc_any()
            .downcast::<IrqDesc>()
            .map_err(|_| SystemError::EINVAL)?;

        let chip = irq_desc.irq_data().chip_info_read_irqsave().chip();
        let name = chip.name();
        let len = core::cmp::min(name.len() + 1, buf.len());
        let name = format!("{}\n", name);
        buf[..len].copy_from_slice(name.as_bytes());
        return Ok(len);
    }
}

#[derive(Debug)]
struct AttrHardwareIrq;

impl Attribute for AttrHardwareIrq {
    fn name(&self) -> &str {
        "hwirq"
    }

    fn mode(&self) -> InodeMode {
        SYSFS_ATTR_MODE_RO
    }

    fn support(&self) -> SysFSOpsSupport {
        SysFSOpsSupport::ATTR_SHOW
    }

    fn show(&self, kobj: Arc<dyn KObject>, buf: &mut [u8]) -> Result<usize, SystemError> {
        let irq_desc = kobj
            .arc_any()
            .downcast::<IrqDesc>()
            .map_err(|_| SystemError::EINVAL)?;
        let hwirq = irq_desc.hardware_irq();
        return sysfs_emit_str(buf, &format!("{}\n", hwirq.data()));
    }
}

#[derive(Debug)]
struct AttrType;

impl Attribute for AttrType {
    fn name(&self) -> &str {
        "type"
    }

    fn mode(&self) -> InodeMode {
        SYSFS_ATTR_MODE_RO
    }

    fn support(&self) -> SysFSOpsSupport {
        SysFSOpsSupport::ATTR_SHOW
    }

    fn show(&self, kobj: Arc<dyn KObject>, buf: &mut [u8]) -> Result<usize, SystemError> {
        let irq_desc = kobj
            .arc_any()
            .downcast::<IrqDesc>()
            .map_err(|_| SystemError::EINVAL)?;
        let irq_type = if irq_desc.irq_data().is_level_type() {
            "level"
        } else {
            "edge"
        };

        return sysfs_emit_str(buf, &format!("{}\n", irq_type));
    }
}

#[derive(Debug)]
struct AttrWakeup;

impl Attribute for AttrWakeup {
    fn name(&self) -> &str {
        "wakeup"
    }

    fn mode(&self) -> InodeMode {
        SYSFS_ATTR_MODE_RO
    }

    fn support(&self) -> SysFSOpsSupport {
        SysFSOpsSupport::ATTR_SHOW
    }

    fn show(&self, kobj: Arc<dyn KObject>, buf: &mut [u8]) -> Result<usize, SystemError> {
        let irq_desc = kobj
            .arc_any()
            .downcast::<IrqDesc>()
            .map_err(|_| SystemError::EINVAL)?;
        let wakeup = irq_desc.irq_data().is_wakeup_set();
        return sysfs_emit_str(buf, &format!("{}\n", wakeup));
    }
}

#[derive(Debug)]
struct AttrName;

impl Attribute for AttrName {
    fn name(&self) -> &str {
        "name"
    }

    fn mode(&self) -> InodeMode {
        SYSFS_ATTR_MODE_RO
    }

    fn support(&self) -> SysFSOpsSupport {
        SysFSOpsSupport::ATTR_SHOW
    }

    fn show(&self, kobj: Arc<dyn KObject>, buf: &mut [u8]) -> Result<usize, SystemError> {
        let irq_desc = kobj
            .arc_any()
            .downcast::<IrqDesc>()
            .map_err(|_| SystemError::EINVAL)?;

        if let Some(name) = irq_desc.name() {
            return sysfs_emit_str(buf, &format!("{}\n", name));
        }

        return Ok(0);
    }
}

#[derive(Debug)]
struct AttrActions;

impl Attribute for AttrActions {
    fn name(&self) -> &str {
        "actions"
    }

    fn mode(&self) -> InodeMode {
        SYSFS_ATTR_MODE_RO
    }

    fn support(&self) -> SysFSOpsSupport {
        SysFSOpsSupport::ATTR_SHOW
    }

    fn show(&self, kobj: Arc<dyn KObject>, buf: &mut [u8]) -> Result<usize, SystemError> {
        let irq_desc = kobj
            .arc_any()
            .downcast::<IrqDesc>()
            .map_err(|_| SystemError::EINVAL)?;

        let actions = irq_desc.actions();
        let mut len = 0;

        for action in actions.iter() {
            if len != 0 {
                len += sysfs_emit_str(&mut buf[len..], &format!(",{}", action.inner().name()))
                    .unwrap();
            } else {
                len += sysfs_emit_str(&mut buf[len..], &action.inner().name().to_string()).unwrap();
            }

            if len >= buf.len() {
                break;
            }
        }

        if len != 0 && len < buf.len() {
            len += sysfs_emit_str(&mut buf[len..], "\n").unwrap();
        }

        return Ok(len);
    }
}
