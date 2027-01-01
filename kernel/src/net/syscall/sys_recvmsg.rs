use system_error::SystemError;

use super::socket_fd::SocketFdRef;
use crate::arch::interrupt::TrapFrame;
use crate::arch::syscall::nr::SYS_RECVMSG;
use crate::filesystem::vfs::iov::IoVecs;
use crate::net::posix::MsgHdr;
use crate::net::socket::PMSG;
use crate::syscall::table::{FormattedSyscallParam, Syscall};
use crate::syscall::user_access::UserBufferWriter;
use alloc::string::ToString;
use alloc::vec::Vec;

/// System call handler for the `recvmsg` syscall
///
/// This handler implements the `Syscall` trait to provide functionality for receiving a message from a socket.
pub struct SysRecvmsgHandle;

impl Syscall for SysRecvmsgHandle {
    /// Returns the number of arguments expected by the `recvmsg` syscall
    fn num_args(&self) -> usize {
        3
    }

    /// Handles the `recvmsg` system call
    ///
    /// Receives a message from a socket.
    ///
    /// # Arguments
    /// * `args` - Array containing:
    ///   - args[0]: File descriptor (usize)
    ///   - args[1]: Message header pointer (*mut MsgHdr)
    ///   - args[2]: Flags (u32)
    /// * `frame` - Trap frame
    ///
    /// # Returns
    /// * `Ok(usize)` - Number of bytes received
    /// * `Err(SystemError)` - Error code if operation fails
    fn handle(&self, args: &[usize], frame: &mut TrapFrame) -> Result<usize, SystemError> {
        let fd = Self::fd(args);
        let msg = Self::msg(args);
        let flags = Self::flags(args);

        do_recvmsg(fd, msg, flags, frame.is_from_user())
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

impl SysRecvmsgHandle {
    /// Extracts the file descriptor from syscall arguments
    fn fd(args: &[usize]) -> usize {
        args[0]
    }

    /// Extracts the message header pointer from syscall arguments
    fn msg(args: &[usize]) -> *mut MsgHdr {
        args[1] as *mut MsgHdr
    }

    /// Extracts the flags from syscall arguments
    fn flags(args: &[usize]) -> u32 {
        args[2] as u32
    }
}

syscall_table_macros::declare_syscall!(SYS_RECVMSG, SysRecvmsgHandle);

/// Internal implementation of the recvmsg operation
///
/// # Arguments
/// * `fd` - File descriptor
/// * `msg` - Message header pointer (user space)
/// * `flags` - Flags
///
/// # Returns
/// * `Ok(usize)` - Number of bytes received
/// * `Err(SystemError)` - Error code if operation fails
pub(super) fn do_recvmsg(
    fd: usize,
    msg: *mut MsgHdr,
    flags: u32,
    from_user: bool,
) -> Result<usize, SystemError> {
    // Keep the open file description alive across the (possibly blocking) receive.
    let sock = SocketFdRef::from_fd(fd as i32)?;
    do_recvmsg_with_sock(&sock, msg, flags, from_user, None).map(|(n, _)| n)
}

/// Receive one message, with the caller owning the socket handle.
///
/// `recvmmsg` shares a single handle across its whole loop, so the descriptor is
/// resolved exactly once even though several messages are received.
pub(super) fn do_recvmsg_with_sock(
    sock: &SocketFdRef,
    msg: *mut MsgHdr,
    flags: u32,
    from_user: bool,
    deadline: Option<crate::time::Instant>,
) -> Result<(usize, i32), SystemError> {
    let mut kmsg = MsgHdr::read_user(msg, from_user)?;
    if kmsg.msg_iovlen > crate::syscall::iov::IOV_MAX {
        return Err(SystemError::EMSGSIZE);
    }
    let report_name = kmsg.msg_name != 0;

    // Import the destination once; protocol owners scatter the selected payload.
    let iovs = IoVecs::from_user(kmsg.msg_iov, kmsg.msg_iovlen)?;

    // Honor O_NONBLOCK set via fcntl(F_SETFL) by translating it to MSG_DONTWAIT.
    // `PMSG` is imported rather than spelled `socket::PMSG`, matching the other
    // recv/send syscalls and keeping the flag type distinguishable from the
    // local socket handle bound below.
    let socket = sock.socket()?;

    let mut pmsg_flags = PMSG::from_bits_retain(flags);
    if sock.is_nonblocking() {
        pmsg_flags.insert(PMSG::DONTWAIT);
    }
    // Validate the header and iovecs before any timeout wait. Special queues
    // and rejected flags must reach the protocol without waiting for data.
    if let Some(end) = deadline {
        if !pmsg_flags.contains(PMSG::DONTWAIT)
            && socket.recv_needs_pre_wait(pmsg_flags)
            && socket.check_recv_flags(pmsg_flags).is_ok()
        {
            super::sys_recvmmsg::wait_readable_with_timeout(socket, end)?;
        }
    }
    // Every socket implements recv_msg. Repeating a protocol ENOSYS through
    // recv would lose its message flags and could perform a second receive.
    let recv_size = socket.recv_msg(&mut kmsg, pmsg_flags, &iovs)?;

    // Copy out only the result fields that Linux updates.
    let mut writer =
        UserBufferWriter::new(msg as *mut u8, core::mem::size_of::<MsgHdr>(), from_user)?;
    let mut out = writer.buffer_protected(0)?;

    if report_name {
        out.write_one(
            core::mem::offset_of!(MsgHdr, msg_namelen),
            &kmsg.msg_namelen,
        )?;
    }
    out.write_one(core::mem::offset_of!(MsgHdr, msg_flags), &kmsg.msg_flags)?;
    out.write_one(
        core::mem::offset_of!(MsgHdr, msg_controllen),
        &kmsg.msg_controllen,
    )?;

    Ok((recv_size, kmsg.msg_flags))
}
