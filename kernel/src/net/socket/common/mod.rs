mod epoll_items;
mod getsockopt;
mod shutdown;
mod sockbuf;
mod timeval;

pub use epoll_items::EPollItems;
pub use getsockopt::{
    write_i32_getsockopt, write_i32_getsockopt_ipv4, write_linger_getsockopt, write_u32_getsockopt,
};
pub use shutdown::{ShutdownBit, ShutdownState};
pub use sockbuf::{
    parse_socket_buffer_size, parse_socket_buffer_size_force, SOCK_MIN_RCVBUF, SOCK_MIN_SNDBUF,
    SYSCTL_RMEM_MAX, SYSCTL_WMEM_MAX,
};
pub use timeval::{
    parse_timeval_opt, parse_timeval_ticks, write_timeval_opt, write_timeval_ticks,
    INFINITE_TIMEOUT_TICKS,
};

// /// @brief 在trait Socket的metadata函数中返回该结构体供外部使用
// #[derive(Debug, Clone)]
// pub struct Metadata {
//     /// 接收缓冲区的大小
//     pub rx_buf_size: usize,
//     /// 发送缓冲区的大小
//     pub tx_buf_size: usize,
//     /// 元数据的缓冲区的大小
//     pub metadata_buf_size: usize,
//     /// socket的选项
//     pub options: SocketOptions,
// }

/// One hard error per socket. A later error replaces an unconsumed one.
#[derive(Debug, Default)]
pub(crate) struct PendingError(core::sync::atomic::AtomicI32);

impl PendingError {
    pub fn set(&self, error: system_error::SystemError) {
        self.0.store(
            error.to_posix_errno(),
            core::sync::atomic::Ordering::Release,
        );
    }

    pub fn is_pending(&self) -> bool {
        self.0.load(core::sync::atomic::Ordering::Acquire) != 0
    }

    pub fn take(&self) -> Option<system_error::SystemError> {
        if !self.is_pending() {
            return None;
        }
        system_error::SystemError::from_posix_errno(
            self.0.swap(0, core::sync::atomic::Ordering::AcqRel),
        )
    }
}
