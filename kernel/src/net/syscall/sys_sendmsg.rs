use system_error::SystemError;

use super::socket_fd::SocketFdRef;
use crate::arch::interrupt::TrapFrame;
use crate::arch::syscall::nr::SYS_SENDMSG;
use crate::filesystem::vfs::iov::IoVecs;
use crate::net::posix::{MsgHdr, SockAddr};
use crate::net::socket;
use crate::syscall::table::{FormattedSyscallParam, Syscall};
use crate::syscall::user_access::UserBufferReader;
use alloc::string::ToString;
use alloc::vec::Vec;

/// System call handler for the `sendmsg` syscall
///
/// This handler implements the `Syscall` trait to provide functionality for sending a message on a socket.
pub struct SysSendmsgHandle;

impl Syscall for SysSendmsgHandle {
    /// Returns the number of arguments expected by the `sendmsg` syscall
    fn num_args(&self) -> usize {
        3
    }

    /// Handles the `sendmsg` system call
    ///
    /// Sends a message on a socket.
    ///
    /// # Arguments
    /// * `args` - Array containing:
    ///   - args[0]: File descriptor (usize)
    ///   - args[1]: Message header pointer (*const MsgHdr)
    ///   - args[2]: Flags (u32)
    /// * `frame` - Trap frame
    ///
    /// # Returns
    /// * `Ok(usize)` - Number of bytes sent
    /// * `Err(SystemError)` - Error code if operation fails
    fn handle(&self, args: &[usize], frame: &mut TrapFrame) -> Result<usize, SystemError> {
        let fd = Self::fd(args);
        let msg = Self::msg(args);
        let flags = Self::flags(args);

        do_sendmsg_user(fd, msg, flags, frame.is_from_user())
    }

    /// Formats the syscall parameters for display/debug purposes
    ///
    /// # Arguments
    /// * `args` - The raw syscall arguments
    ///
    /// # Returns
    /// Vector of formatted parameters with descriptive names
    fn entry_format(&self, args: &[usize]) -> Vec<FormattedSyscallParam> {
        vec![
            FormattedSyscallParam::new("fd", Self::fd(args).to_string()),
            FormattedSyscallParam::new("msg", format!("{:#x}", Self::msg(args) as usize)),
            FormattedSyscallParam::new("flags", format!("{:#x}", Self::flags(args))),
        ]
    }
}

impl SysSendmsgHandle {
    /// Extracts the file descriptor from syscall arguments
    fn fd(args: &[usize]) -> usize {
        args[0]
    }

    /// Extracts the message header pointer from syscall arguments
    fn msg(args: &[usize]) -> *const MsgHdr {
        args[1] as *const MsgHdr
    }

    /// Extracts the flags from syscall arguments
    fn flags(args: &[usize]) -> u32 {
        args[2] as u32
    }
}

syscall_table_macros::declare_syscall!(SYS_SENDMSG, SysSendmsgHandle);

pub(super) fn do_sendmsg_user(
    fd: usize,
    msg: *const MsgHdr,
    flags: u32,
    from_user: bool,
) -> Result<usize, SystemError> {
    let (sock, pmsg) = super::sys_sendto::prepare_send_socket(fd, flags)?;

    sendmsg_with_sock(&sock, pmsg, msg, from_user)
}

pub(super) fn sendmsg_with_sock(
    sock: &SocketFdRef,
    pmsg: socket::PMSG,
    msg: *const MsgHdr,
    from_user: bool,
) -> Result<usize, SystemError> {
    let mut header = MsgHdr::read_user(msg, from_user)?;
    if header.msg_namelen == 0 {
        header.msg_name = 0;
    }
    let msg = &header;
    let socket = sock.socket()?;

    let endpoint = if msg.msg_name == 0 {
        None
    } else {
        socket.validate_sendto_addr(msg.msg_name as *const SockAddr, msg.msg_namelen)?;
        Some(SockAddr::to_endpoint(
            msg.msg_name as *const SockAddr,
            msg.msg_namelen,
        )?)
    };

    // Linux imports the destination before checking the vector count.
    if msg.msg_iovlen > crate::syscall::iov::IOV_MAX {
        return Err(SystemError::EMSGSIZE);
    }

    // Prefer socket-level send_msg if implemented.
    match socket.send_msg(msg, pmsg) {
        Ok(n) => return Ok(n),
        Err(SystemError::ENOSYS) => {}
        Err(e) => return Err(e),
    }

    // Validate and parse iovecs, then gather user data.
    let iovs = IoVecs::from_user(msg.msg_iov, msg.msg_iovlen)?;
    let buf = iovs.gather()?;
    if let Some(endpoint) = endpoint {
        socket.send_to(&buf, pmsg, endpoint)
    } else {
        socket.send(&buf, pmsg)
    }
}

impl MsgHdr {
    /// Import a native header once. Linux ignores the length of a null name.
    pub(super) fn read_user(ptr: *const Self, from_user: bool) -> Result<Self, SystemError> {
        let reader = UserBufferReader::new(ptr, size_of::<Self>(), from_user)?;
        let mut msg = reader.read_one_from_user::<Self>(0)?;
        if msg.msg_name == 0 {
            msg.msg_namelen = 0;
        } else if (msg.msg_namelen as i32) < 0 {
            return Err(SystemError::EINVAL);
        } else {
            msg.msg_namelen = msg.msg_namelen.min(crate::net::posix::MAX_SOCKADDR_LEN);
        }
        Ok(msg)
    }
}
