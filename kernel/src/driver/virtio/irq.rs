use alloc::sync::Arc;
use hashbrown::{hash_map::Entry, HashMap};
use system_error::SystemError;
use unified_init::macros::unified_init;

use crate::{
    driver::base::device::DeviceId,
    exception::{
        irqdata::IrqHandlerData,
        irqdesc::{IrqHandler, IrqReturn},
        IrqNumber,
    },
    init::initcall::INITCALL_CORE,
    libs::rwlock::RwLock,
};

use super::VirtIODevice;

static mut VIRTIO_IRQ_MANAGER: Option<VirtIOIrqManager> = None;

#[inline(always)]
pub fn virtio_irq_manager() -> &'static VirtIOIrqManager {
    unsafe { VIRTIO_IRQ_MANAGER.as_ref().unwrap() }
}

pub struct VirtIOIrqManager {
    targets: RwLock<HashMap<Arc<DeviceId>, VirtioIrqTarget>>,
}

#[derive(Clone)]
enum VirtioIrqTarget {
    Device(Arc<dyn VirtIODevice>),
    Callback(Arc<dyn VirtioIrqCallback>),
}

pub trait VirtioIrqCallback: Send + Sync {
    fn handle_irq(&self, irq: IrqNumber) -> Result<IrqReturn, SystemError>;
}

impl VirtIOIrqManager {
    fn new() -> Self {
        Self {
            targets: RwLock::new(HashMap::new()),
        }
    }

    pub fn register_device(&self, device: Arc<dyn VirtIODevice>) -> Result<(), SystemError> {
        self.register(device.dev_id().clone(), VirtioIrqTarget::Device(device))
    }

    pub fn unregister_device(&self, dev_id: &Arc<DeviceId>) {
        self.unregister(dev_id, |target| {
            matches!(target, VirtioIrqTarget::Device(_))
        });
    }

    pub fn register_callback(
        &self,
        dev_id: Arc<DeviceId>,
        callback: Arc<dyn VirtioIrqCallback>,
    ) -> Result<(), SystemError> {
        self.register(dev_id, VirtioIrqTarget::Callback(callback))
    }

    pub fn unregister_callback(&self, dev_id: &Arc<DeviceId>) {
        self.unregister(dev_id, |target| {
            matches!(target, VirtioIrqTarget::Callback(_))
        });
    }

    fn register(&self, dev_id: Arc<DeviceId>, target: VirtioIrqTarget) -> Result<(), SystemError> {
        let mut targets = self.targets.write_irqsave();
        match targets.entry(dev_id) {
            Entry::Vacant(entry) => {
                entry.insert(target);
                Ok(())
            }
            Entry::Occupied(_) => Err(SystemError::EEXIST),
        }
    }

    fn unregister(&self, dev_id: &Arc<DeviceId>, matches: impl FnOnce(&VirtioIrqTarget) -> bool) {
        let removed = {
            let mut targets = self.targets.write_irqsave();
            if targets.get(dev_id).is_some_and(matches) {
                targets.remove_entry(dev_id)
            } else {
                None
            }
        };
        drop(removed);
    }

    fn lookup(&self, dev_id: &Arc<DeviceId>) -> Option<VirtioIrqTarget> {
        self.targets.read_irqsave().get(dev_id).cloned()
    }
}

#[unified_init(INITCALL_CORE)]
fn init_virtio_irq_manager() -> Result<(), SystemError> {
    let manager = VirtIOIrqManager::new();
    unsafe {
        VIRTIO_IRQ_MANAGER = Some(manager);
    }
    return Ok(());
}

/// Dispatches a Virtio IRQ to the registered device or callback.
#[derive(Debug)]
pub(super) struct DefaultVirtioIrqHandler;

impl IrqHandler for DefaultVirtioIrqHandler {
    fn handle(
        &self,
        irq: IrqNumber,
        _static_data: Option<&dyn IrqHandlerData>,
        dev_id: Option<Arc<dyn IrqHandlerData>>,
    ) -> Result<IrqReturn, SystemError> {
        let dev_id = dev_id.ok_or(SystemError::EINVAL)?;
        let dev_id = dev_id
            .arc_any()
            .downcast::<DeviceId>()
            .map_err(|_| SystemError::EINVAL)?;

        match virtio_irq_manager().lookup(&dev_id) {
            Some(VirtioIrqTarget::Device(device)) => device.handle_irq(irq),
            Some(VirtioIrqTarget::Callback(callback)) => callback.handle_irq(irq),
            None => Ok(IrqReturn::NotHandled),
        }
    }
}
