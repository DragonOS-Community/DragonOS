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

    sendmsg_with_sock(&sock, pmsg, msg, from_user).map(|(sent, _)| sent)
}

/// Return both the completed byte count and whether this record was short.
pub(super) fn sendmsg_with_sock(
    sock: &SocketFdRef,
    pmsg: socket::PMSG,
    msg: *const MsgHdr,
    from_user: bool,
) -> Result<(usize, bool), SystemError> {
    let msg = MsgHdr::read_user(msg, from_user)?;
    let socket = sock.socket()?;
    let destination = if msg.msg_namelen == 0 {
        None
    } else {
        Some(socket.send_endpoint_from_user(msg.msg_name as *const SockAddr, msg.msg_namelen)?)
    };

    // Linux imports the destination before checking the vector count.
    if msg.msg_iovlen > crate::syscall::iov::IOV_MAX {
        return Err(SystemError::EMSGSIZE);
    }

    let iovs = IoVecs::from_user(msg.msg_iov, msg.msg_iovlen)?;
    let send = |control| {
        socket.send_msg(
            socket::SendMessage {
                iovs: &iovs,
                destination,
                control,
            },
            pmsg,
        )
    };
    let sent = if msg.msg_controllen == 0 {
        send(&[])?
    } else {
        // Linux ____sys_sendmsg imports ancillary data before calling the
        // protocol. Keep common controls inline and cap larger allocations
        // at the Linux 6.6 default optmem_max for a single message.
        const INLINE: usize = size_of::<socket::unix::utils::Cmsghdr>() + 20;
        const OPTMEM_MAX: usize = size_of::<usize>() * (2 * crate::syscall::iov::IOV_MAX + 512);
        let len = msg.msg_controllen;
        if len >= OPTMEM_MAX {
            return Err(SystemError::ENOBUFS);
        }
        let mut inline = [0u8; INLINE];
        let mut heap = Vec::new();
        let control = if len <= INLINE {
            &mut inline[..len]
        } else {
            heap.try_reserve_exact(len)
                .map_err(|_| SystemError::ENOBUFS)?;
            heap.resize(len, 0u8);
            heap.as_mut_slice()
        };
        let reader = UserBufferReader::new(msg.msg_control as *const u8, len, from_user)?;
        reader.copy_from_user(control, 0)?;
        send(control)?
    };
    Ok((sent, sent < iovs.total_len()))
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
