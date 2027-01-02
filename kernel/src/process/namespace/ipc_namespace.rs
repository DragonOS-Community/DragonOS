use alloc::sync::Arc;
use system_error::SystemError;

use crate::filesystem::mqueue::MqueueRootState;
use crate::ipc::sem::SemManager;
use crate::ipc::shm::ShmManager;
use crate::libs::{mutex::Mutex, spinlock::SpinLock};
use crate::process::namespace::{
    nsproxy::NsCommon, user_namespace::UserNamespace, NamespaceOps, NamespaceType,
};
use crate::process::ProcessManager;

// Root IPC namespace
lazy_static::lazy_static! {
    pub static ref INIT_IPC_NAMESPACE: Arc<IpcNamespace> = IpcNamespace::new_root();
}

/// DragonOS IPC namespace
pub struct IpcNamespace {
    ns_common: NsCommon,
    /// Associated user namespace (used for permission checks)
    pub user_ns: Arc<UserNamespace>,

    /// SysV SHM manager (phase one: per-namespace SHM only)
    pub shm: Mutex<ShmManager>,
    /// SysV semaphore manager
    pub sem: SpinLock<SemManager>,
    // The mqueue root survives unmounts, but an open directory should not
    // keep the namespace's shared memory and semaphore managers alive.
    pub(crate) mqueue_root: Arc<MqueueRootState>,
}

impl NamespaceOps for IpcNamespace {
    fn ns_common(&self) -> &NsCommon {
        &self.ns_common
    }
}

impl IpcNamespace {
    fn new_root() -> Arc<Self> {
        Self::try_new(
            0,
            crate::process::namespace::user_namespace::INIT_USER_NAMESPACE.clone(),
        )
        .expect("failed to initialize root IPC namespace")
    }

    fn try_new(level: u32, user_ns: Arc<UserNamespace>) -> Result<Arc<Self>, SystemError> {
        let shm = ShmManager::try_new()?;
        let sem = SemManager::try_new()?;
        Arc::try_new(Self {
            ns_common: NsCommon::new(level, NamespaceType::Ipc),
            user_ns: user_ns.clone(),
            shm: Mutex::new(shm),
            sem: SpinLock::new(sem),
            mqueue_root: Arc::try_new(MqueueRootState::new(user_ns))
                .map_err(|_| SystemError::ENOMEM)?,
        })
        .map_err(|_| SystemError::ENOMEM)
    }

    /// Copy or create an IPC namespace
    pub fn copy_ipc_ns(
        self: &Arc<Self>,
        clone_flags: &crate::process::fork::CloneFlags,
        user_ns: Arc<UserNamespace>,
    ) -> Result<Arc<Self>, SystemError> {
        use crate::process::fork::CloneFlags;
        if !clone_flags.contains(CloneFlags::CLONE_NEWIPC) {
            return Ok(self.clone());
        }
        Self::try_new(self.ns_common.level + 1, user_ns)
    }
}

impl ProcessManager {
    pub fn current_ipcns() -> Arc<IpcNamespace> {
        if Self::initialized() {
            ProcessManager::current_pcb().nsproxy().ipc_ns.clone()
        } else {
            INIT_IPC_NAMESPACE.clone()
        }
    }
}
