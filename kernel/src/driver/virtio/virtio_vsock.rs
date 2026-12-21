use alloc::sync::Arc;
use alloc::vec::Vec;
use core::{
    convert::TryFrom,
    sync::atomic::{AtomicBool, Ordering},
};

use system_error::SystemError;
use virtio_drivers::device::socket::{
    ConnectionToken, DisconnectReason, ShutdownFlags, SocketError, VirtIOSocket, VsockAddr,
    VsockConnectionManager, VsockEventType,
};
use virtio_drivers::Error as VirtioError;

use crate::driver::base::device::{Device, DeviceId};
use crate::driver::virtio::transport::VirtIOTransport;
use crate::driver::virtio::virtio_drivers_error_to_system_error;
use crate::driver::virtio::virtio_impl::HalImpl;
use crate::exception::irqdesc::IrqReturn;
use crate::exception::IrqNumber;
use crate::libs::mutex::Mutex;
use crate::net::socket::vsock::addr::VsockEndpoint;
use crate::net::socket::vsock::transport::{
    VsockTransport, VsockTransportEvent, VsockTransportEventKind,
};
use crate::net::socket::vsock::wake_vsock_event_worker;
use crate::net::socket::vsock::{ensure_transport_event_worker_started, register_transport};

struct UnsafeVsockManager(VsockConnectionManager<HalImpl, VirtIOTransport>);

// SAFETY: `VsockConnectionManager` 在 `virtio_drivers` 中没有实现 `Send`，
// 但本驱动保证它只会在 `VirtioVsockTransport::manager` 这把互斥锁保护下访问，
// 不会发生并发可变访问。且 `Mutex<T>: Sync where T: Send`，因此
// `Mutex<UnsafeVsockManager>` 可在线程间共享。
unsafe impl Send for UnsafeVsockManager {}

struct VirtioVsockTransport {
    manager: Mutex<UnsafeVsockManager>,
    guest_cid: u32,
    irq_ready: AtomicBool,
}

impl VirtioVsockTransport {
    /// 构造 virtio-vsock 传输后端实例。
    ///
    /// # 参数
    /// - `manager`: 对底层 `VirtIOSocket` 的连接管理器
    /// - `guest_cid`: 当前虚机的本地 CID
    ///
    /// # 返回
    /// - 初始化完成的 `VirtioVsockTransport`
    fn new(manager: VsockConnectionManager<HalImpl, VirtIOTransport>, guest_cid: u32) -> Self {
        Self {
            manager: Mutex::new(UnsafeVsockManager(manager)),
            guest_cid,
            irq_ready: AtomicBool::new(false),
        }
    }

    /// 将 DragonOS 的 vsock 端点转换为 `virtio_drivers` 地址格式。
    ///
    /// # 参数
    /// - `endpoint`: DragonOS 端点 `(cid, port)`
    ///
    /// # 返回
    /// - `virtio_drivers::VsockAddr`
    fn endpoint_to_vsock_addr(endpoint: VsockEndpoint) -> VsockAddr {
        VsockAddr {
            cid: endpoint.cid as u64,
            port: endpoint.port,
        }
    }

    /// 将 `virtio_drivers` 上报地址转换为 DragonOS 端点。
    ///
    /// # 参数
    /// - `addr`: `virtio_drivers` 的地址结构
    ///
    /// # 返回
    /// - `Some(VsockEndpoint)`: 转换成功
    /// - `None`: `cid` 超出 `u32` 范围
    fn event_addr_to_endpoint(addr: VsockAddr) -> Option<VsockEndpoint> {
        let cid = u32::try_from(addr.cid).ok()?;
        Some(VsockEndpoint {
            cid,
            port: addr.port,
        })
    }
}

impl VsockTransport for VirtioVsockTransport {
    fn event_interrupts_ready(&self) -> bool {
        self.irq_ready.load(Ordering::Acquire)
    }

    fn local_cid(&self) -> u32 {
        self.guest_cid
    }

    fn is_ready(&self) -> bool {
        true
    }

    fn connect(
        &self,
        token: ConnectionToken,
        local: VsockEndpoint,
        peer: VsockEndpoint,
    ) -> Result<(), SystemError> {
        let mut manager = self.manager.lock();
        manager
            .0
            .connect_with_token(Self::endpoint_to_vsock_addr(peer), local.port, token)
            .map_err(map_vsock_error)
    }

    fn listen(&self, local: VsockEndpoint) -> Result<(), SystemError> {
        self.manager.lock().0.listen(local.port);
        Ok(())
    }

    fn unlisten(&self, local: VsockEndpoint) -> Result<(), SystemError> {
        self.manager.lock().0.unlisten(local.port);
        Ok(())
    }

    fn send(&self, token: ConnectionToken, buffer: &[u8]) -> Result<usize, SystemError> {
        // virtio-drivers send() 是原子的：要么所有字节都进入队列，要么返回错误。
        let mut manager = self.manager.lock();
        manager
            .0
            .send_owned(token, buffer)
            .map_err(map_vsock_error)?;
        Ok(buffer.len())
    }

    fn shutdown(
        &self,
        token: ConnectionToken,
        send_shutdown: bool,
        recv_shutdown: bool,
    ) -> Result<(), SystemError> {
        let mut directions = ShutdownFlags::empty();
        directions.set(ShutdownFlags::SEND, send_shutdown);
        directions.set(ShutdownFlags::RECEIVE, recv_shutdown);
        if directions.is_empty() {
            return Ok(());
        }
        let mut manager = self.manager.lock();
        manager
            .0
            .shutdown_owned(token, directions)
            .map_err(map_vsock_error)
    }

    fn reset(&self, token: ConnectionToken) -> Result<(), SystemError> {
        let mut manager = self.manager.lock();
        manager.0.force_close_owned(token).map_err(map_vsock_error)
    }

    fn poll_events(&self) -> Result<Vec<VsockTransportEvent>, SystemError> {
        let mut manager = self.manager.lock();
        let mut events = Vec::new();
        // One cumulative update covers consecutive fragments from the same
        // connection. Never carry a pending update across a poll boundary.
        let mut pending_credit = None;
        loop {
            let next = manager.0.poll_with_token();
            if let Some(owner) = pending_credit {
                let continues = matches!(&next, Ok(Some((token, event)))
                    if *token == owner && matches!(event.event_type, VsockEventType::Received { length } if length != 0));
                if !continues {
                    if let Err(error) = manager.0.flush_credit(owner) {
                        log::warn!("vsock: credit update failed: {:?}", map_vsock_error(error));
                    }
                    pending_credit = None;
                }
            }
            let Some((token, event)) = next.map_err(map_vsock_error)? else {
                break;
            };
            let Some(local) = Self::event_addr_to_endpoint(event.destination) else {
                log::warn!(
                    "drop vsock event with invalid destination cid={}",
                    event.destination.cid
                );
                continue;
            };
            let Some(peer) = Self::event_addr_to_endpoint(event.source) else {
                log::warn!(
                    "drop vsock event with invalid source cid={}",
                    event.source.cid
                );
                continue;
            };

            match event.event_type {
                VsockEventType::ConnectionRequest => {
                    events.push(VsockTransportEvent {
                        token,
                        local,
                        peer,
                        kind: VsockTransportEventKind::Request,
                    });
                }
                VsockEventType::Connected => {
                    events.push(VsockTransportEvent {
                        token,
                        local,
                        peer,
                        kind: VsockTransportEventKind::Response,
                    });
                }
                VsockEventType::Shutdown(directions) => {
                    events.push(VsockTransportEvent {
                        token,
                        local,
                        peer,
                        kind: VsockTransportEventKind::Shutdown {
                            send_shutdown: directions.contains(ShutdownFlags::SEND),
                            recv_shutdown: directions.contains(ShutdownFlags::RECEIVE),
                        },
                    });
                }
                VsockEventType::Disconnected { reason } => match reason {
                    DisconnectReason::Reset => {
                        events.push(VsockTransportEvent {
                            token,
                            local,
                            peer,
                            kind: VsockTransportEventKind::Rst,
                        });
                    }
                    DisconnectReason::ShutdownComplete => {
                        events.push(VsockTransportEvent {
                            token,
                            local,
                            peer,
                            kind: VsockTransportEventKind::Shutdown {
                                send_shutdown: true,
                                recv_shutdown: true,
                            },
                        });
                    }
                },
                VsockEventType::Received { length } => {
                    let mut data = vec![0u8; length];
                    match manager
                        .0
                        .recv(Self::endpoint_to_vsock_addr(peer), local.port, &mut data)
                    {
                        Ok(read_len) => {
                            data.truncate(read_len);
                            if read_len > 0 {
                                pending_credit = Some(token);
                            }
                            events.push(VsockTransportEvent {
                                token,
                                local,
                                peer,
                                kind: VsockTransportEventKind::Rw { data },
                            });
                        }
                        Err(error) => {
                            log::warn!(
                                "vsock: recv failed for {:?}->{:?}: {:?}, skipping event",
                                peer,
                                local,
                                map_vsock_error(error)
                            );
                        }
                    }
                }
                VsockEventType::CreditRequest => {
                    events.push(VsockTransportEvent {
                        token,
                        local,
                        peer,
                        kind: VsockTransportEventKind::CreditRequest,
                    });
                }
                VsockEventType::CreditUpdate => {
                    events.push(VsockTransportEvent {
                        token,
                        local,
                        peer,
                        kind: VsockTransportEventKind::CreditUpdate,
                    });
                }
            }
        }
        Ok(events)
    }
}

/// 将 `virtio_drivers::SocketError` 映射为 DragonOS 的 `SystemError`。
///
/// # 参数
/// - `error`: vsock 协议层错误
///
/// # 返回
/// - 对应的 DragonOS 错误码
fn map_vsock_socket_error(error: SocketError) -> SystemError {
    match error {
        SocketError::ConnectionExists => SystemError::EALREADY,
        SocketError::ConnectionFailed => SystemError::ECONNREFUSED,
        SocketError::NotConnected => SystemError::ENOTCONN,
        SocketError::PeerSocketShutdown => SystemError::EPIPE,
        SocketError::NoResponseReceived => SystemError::ETIMEDOUT,
        SocketError::BufferTooShort => SystemError::EINVAL,
        SocketError::OutputBufferTooShort(_) => SystemError::EMSGSIZE,
        SocketError::BufferTooLong(_, _) => SystemError::EMSGSIZE,
        SocketError::UnknownOperation(_) => SystemError::EPROTO,
        SocketError::InvalidOperation => SystemError::EPROTO,
        SocketError::InvalidNumber => SystemError::EINVAL,
        SocketError::UnexpectedDataInPacket => SystemError::EPROTO,
        SocketError::InsufficientBufferSpaceInPeer => SystemError::EAGAIN_OR_EWOULDBLOCK,
        SocketError::RecycledWrongBuffer => SystemError::EIO,
    }
}

/// 将 `virtio_drivers::Error` 映射为 DragonOS 的 `SystemError`。
///
/// # 参数
/// - `error`: virtio 驱动返回错误
///
/// # 返回
/// - 对应的 DragonOS 错误码
fn map_vsock_error(error: VirtioError) -> SystemError {
    match error {
        VirtioError::SocketDeviceError(err) => map_vsock_socket_error(err),
        other => virtio_drivers_error_to_system_error(other),
    }
}

/// virtqueue 中断回调：事件到达时立即唤醒事件轮询线程。
///
/// MSI-X 回调安装成功后，空闲线程只等待通知。其他路径保留短周期轮询。
///
/// MSI-X 为边沿消息中断，无需读写 ISR 状态寄存器（与 virtio-blk 的
/// msix 分支一致，不在此 ack）。
struct VsockIrqCallback;

impl super::irq::VirtioIrqCallback for VsockIrqCallback {
    fn handle_irq(&self, _irq: IrqNumber) -> Result<IrqReturn, SystemError> {
        wake_vsock_event_worker();
        Ok(IrqReturn::Handled)
    }
}

/// 初始化并注册 virtio-vsock 设备。
///
/// # 参数
/// - `transport`: virtio 传输层对象
/// - `dev_id`: 设备标识
/// - `_dev_parent`: 父设备（当前未使用）
///
/// # 行为
/// - 创建 `VirtIOSocket` 并读取 `guest_cid`
/// - 注册全局 `VsockTransport` 后端
/// - 启动 vsock 事件轮询线程（若未启动）
pub fn virtio_vsock(
    transport: VirtIOTransport,
    dev_id: Arc<DeviceId>,
    _dev_parent: Option<Arc<dyn Device>>,
) {
    // 在传输层被 VirtIOSocket 持有之前完成中断注册（与 virtio-blk 相同的
    // 模式）：PCI 路径安装 MSI-X 向量并启用中断，MMIO 路径返回待延迟安装
    // 的 irq。中断回调只负责唤醒事件线程，事件处理仍在 worker 上下文进行。
    let irq_setup = match transport.setup_irq(dev_id.clone()) {
        Ok(setup) => Some(setup),
        Err(err) => {
            log::warn!(
                "virtio-vsock setup_irq failed for {:?}: {:?} (fallback to polling)",
                dev_id.id(),
                err
            );
            None
        }
    };
    let msix = irq_setup.is_some() && transport.irq_is_msix();
    let socket = match VirtIOSocket::<HalImpl, VirtIOTransport>::new(transport) {
        Ok(socket) => socket,
        Err(err) => {
            log::error!(
                "virtio-vsock init failed for device {:?}: {:?}",
                dev_id.id(),
                err
            );
            return;
        }
    };

    let guest_cid = match u32::try_from(socket.guest_cid()) {
        Ok(cid) => cid,
        Err(_) => {
            log::error!(
                "virtio-vsock device {:?} reports guest cid={} out of u32 range",
                dev_id.id(),
                socket.guest_cid()
            );
            return;
        }
    };

    let manager = VsockConnectionManager::new(socket);
    let transport = Arc::new(VirtioVsockTransport::new(manager, guest_cid));
    if let Err(err) = register_transport(transport.clone() as Arc<dyn VsockTransport>) {
        log::warn!(
            "virtio-vsock transport registration rejected for device {:?}, guest_cid={}: {:?}",
            dev_id.id(),
            guest_cid,
            err
        );
        return;
    }
    if let Some(setup) = irq_setup {
        let deferred = setup.into_deferred();
        let installed = match deferred {
            Some(deferred) => match deferred.install(dev_id.clone()) {
                Ok(_) => true,
                Err(err) => {
                    log::warn!(
                        "virtio-vsock deferred irq install failed for {:?}: {:?}",
                        dev_id.id(),
                        err
                    );
                    false
                }
            },
            None => true,
        };
        if installed {
            match super::irq::virtio_irq_manager()
                .register_callback(dev_id.clone(), Arc::new(VsockIrqCallback))
            {
                // Only MSI-X has verified per-queue routing and needs no
                // device ISR acknowledgement. Keep polling on other paths.
                Ok(_) => transport.irq_ready.store(msix, Ordering::Release),
                Err(err) => log::warn!(
                    "virtio-vsock irq callback registration failed for {:?}: {:?}",
                    dev_id.id(),
                    err
                ),
            }
        }
    }
    ensure_transport_event_worker_started();
}
