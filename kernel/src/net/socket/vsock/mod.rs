//! AF_VSOCK 的流式套接字入口。
//!
//! 本模块负责组合以下组件：
//! - 地址定义（`addr`）
//! - 全局空间注册表（`global` + `space`）
//! - 流式语义实现（`stream`）
//! - 远端传输后端抽象（`transport`）

pub mod addr;
mod global;
pub mod space;
pub mod stream;
pub mod transport;

use alloc::boxed::Box;
use alloc::string::ToString;
use alloc::sync::Arc;
use core::sync::atomic::{AtomicBool, Ordering};
use system_error::SystemError;

use crate::arch::CurrentIrqArch;
use crate::exception::InterruptArch;
use crate::libs::spinlock::SpinLock;
use crate::libs::wait_queue::WaitQueue;
use crate::net::socket::{Socket, PSOCK};
use crate::process::kthread::{KernelThreadClosure, KernelThreadMechanism};
use crate::process::namespace::net_namespace::INIT_NET_NAMESPACE;
use crate::process::{ProcessControlBlock, ProcessManager, ProcessState};
use crate::sched::PreparedSleep;
use crate::time::Duration;

pub use stream::VsockStreamSocket;

#[allow(unused_imports)]
pub use addr::{ConnectionId, VsockEndpoint, VMADDR_CID_ANY, VMADDR_CID_HOST, VMADDR_CID_LOCAL};
#[allow(unused_imports)]
pub use global::global_vsock_space;
#[allow(unused_imports)]
pub use space::VsockSpace;
#[allow(unused_imports)]
pub use transport::{
    mark_transport_failed, register_transport, transport_local_cid, transport_ready,
    VsockTransport, VsockTransportEvent,
};

const VSOCK_EVENT_WORKER_POLL: Duration = Duration::from_millis(10);

static VSOCK_EVENT_WORKER_STARTED: AtomicBool = AtomicBool::new(false);
static POLL_WAIT: WaitQueue = WaitQueue::default();
static PENDING: AtomicBool = AtomicBool::new(false);
static IRQ_SLEEPER: SpinLock<Option<Arc<ProcessControlBlock>>> = SpinLock::new(None);

fn wait_for_event(irq_ready: bool) {
    if !irq_ready {
        let _ = POLL_WAIT.wait_event_uninterruptible_timeout(
            || PENDING.swap(false, Ordering::AcqRel),
            Some(VSOCK_EVENT_WORKER_POLL),
        );
        return;
    }

    // Publish sleep before testing both stop and device notifications.
    // A direct kthread stop can wake the task without a queue notification.
    let irq = unsafe { CurrentIrqArch::save_and_disable_irq() };
    let Ok(sleep) = PreparedSleep::new(irq, ProcessState::Blocked(false)) else {
        return;
    };
    if KernelThreadMechanism::should_stop(sleep.current()) {
        sleep.cancel();
        return;
    }
    {
        let mut slot = IRQ_SLEEPER.lock();
        if PENDING.swap(false, Ordering::AcqRel) {
            drop(slot);
            sleep.cancel();
            return;
        }
        *slot = Some(sleep.current().clone());
    }
    sleep.schedule(false);
    let mut slot = IRQ_SLEEPER.lock_irqsave();
    *slot = None;
    // The next operation is a full drain, covering all arrivals so far.
    PENDING.swap(false, Ordering::Acquire);
}

pub(crate) fn wake_vsock_event_worker() {
    PENDING.store(true, Ordering::Release);
    let slot = IRQ_SLEEPER.lock_irqsave();
    if let Some(task) = slot.as_ref() {
        let _ = ProcessManager::wakeup(task);
    } else {
        drop(slot);
        POLL_WAIT.wakeup(None);
    }
}

fn vsock_event_worker() -> i32 {
    let mut stopped = false;
    loop {
        if KernelThreadMechanism::should_stop(&ProcessManager::current_pcb()) {
            stopped = true;
            break;
        }

        match transport::poll_and_dispatch() {
            Ok(Some(irq_ready)) => wait_for_event(irq_ready),
            Ok(None) => continue,
            Err(error) => {
                log::warn!("vsock event worker exiting: {:?}", error);
                break;
            }
        }
    }

    VSOCK_EVENT_WORKER_STARTED.store(false, Ordering::Release);
    // A replacement may have raced with our last poll and seen STARTED.
    if !stopped && transport_ready() {
        ensure_transport_event_worker_started();
    }
    0
}

/// 确保 vsock transport 事件线程仅启动一次。
///
/// # 行为
/// - 通过原子标志保证幂等
/// - 线程创建失败会回滚启动标志
pub fn ensure_transport_event_worker_started() {
    if VSOCK_EVENT_WORKER_STARTED
        .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
        .is_err()
    {
        return;
    }

    let closure = Box::new(vsock_event_worker);
    if KernelThreadMechanism::create_and_run(
        KernelThreadClosure::EmptyClosure((closure, ())),
        "vsock-event".to_string(),
    )
    .is_none()
    {
        VSOCK_EVENT_WORKER_STARTED.store(false, Ordering::Release);
        log::error!("failed to start vsock event worker");
        return;
    }
}

/// 创建 AF_VSOCK 套接字对象。
///
/// # 参数
/// - `socket_type`: 套接字类型，当前仅支持 `SOCK_STREAM`
/// - `protocol`: 协议号，当前仅支持 0（默认 vsock 协议）
/// - `is_nonblock`: 初始是否为非阻塞模式
///
/// # 行为
/// - 非 `SOCK_STREAM` 返回 `ESOCKTNOSUPPORT`
/// - `protocol != 0` 返回 `EPROTONOSUPPORT`
/// - 非 init netns 返回 `EAFNOSUPPORT`
/// - 成功时返回 `VsockStreamSocket`
pub fn create_vsock_socket(
    socket_type: PSOCK,
    protocol: u32,
    is_nonblock: bool,
) -> Result<Arc<dyn Socket>, SystemError> {
    // 当前只支持流式语义PSOCK::Stream。
    if socket_type != PSOCK::Stream {
        return Err(SystemError::ESOCKTNOSUPPORT);
    }

    // Linux 下 protocol=0 表示默认 vsock 传输。
    if protocol != 0 {
        return Err(SystemError::EPROTONOSUPPORT);
    }

    // 当前仅在 init netns 启用 AF_VSOCK，避免 netns 路由歧义。
    let current_netns = ProcessManager::current_netns();
    if !Arc::ptr_eq(&current_netns, &INIT_NET_NAMESPACE) {
        return Err(SystemError::EAFNOSUPPORT);
    }

    Ok(VsockStreamSocket::new(is_nonblock)? as Arc<dyn Socket>)
}
