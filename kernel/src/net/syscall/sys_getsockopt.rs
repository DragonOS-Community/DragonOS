use system_error::SystemError;

use super::socket_fd::SocketFdRef;
use crate::arch::interrupt::TrapFrame;
use crate::arch::syscall::nr::SYS_GETSOCKOPT;
use crate::arch::MMArch;
use crate::cbpf::{SockFilter, BPF_MAXINSNS};
use crate::mm::MemoryManagementArch;
use crate::net::socket::inet::stream::TcpOption;
use crate::net::socket::packet::packet_option;
use crate::net::socket::{IFNAMSIZ, PSO, PSOL};
use crate::syscall::table::{FormattedSyscallParam, Syscall};
use crate::syscall::user_buffer::UserBuffer;
use alloc::string::ToString;
use alloc::vec::Vec;

// Bound protocol scratch space independently of the advertised capacity.
const MAX_OPTVAL_LEN: usize = MMArch::PAGE_SIZE;
const NETLINK_LIST_MEMBERSHIPS: usize = 9;

/// System call handler for the `getsockopt` syscall
///
/// This handler implements the `Syscall` trait to provide functionality for getting socket options.
pub struct SysGetsockoptHandle;

impl Syscall for SysGetsockoptHandle {
    /// Returns the number of arguments expected by the `getsockopt` syscall
    fn num_args(&self) -> usize {
        5
    }

    /// Handles the `getsockopt` system call
    ///
    /// Gets a socket option.
    ///
    /// # Arguments
    /// * `args` - Array containing:
    ///   - args[0]: File descriptor (usize)
    ///   - args[1]: Level (usize)
    ///   - args[2]: Option name (usize)
    ///   - args[3]: Option value pointer (*mut u8) - may be null
    ///   - args[4]: Option length pointer (*mut u32)
    /// * `frame` - Trap frame
    ///
    /// # Returns
    /// * `Ok(usize)` - 0 on success
    /// * `Err(SystemError)` - Error code if operation fails
    fn handle(&self, args: &[usize], frame: &mut TrapFrame) -> Result<usize, SystemError> {
        let fd = Self::fd(args);
        let level = Self::level(args);
        let optname = Self::optname(args);
        let optval = Self::optval(args);
        let optlen = Self::optlen(args);

        do_getsockopt(fd, level, optname, optval, optlen, frame.is_from_user())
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
            FormattedSyscallParam::new("level", Self::level(args).to_string()),
            FormattedSyscallParam::new("optname", Self::optname(args).to_string()),
            FormattedSyscallParam::new("optval", format!("{:#x}", Self::optval(args) as usize)),
            FormattedSyscallParam::new("optlen", format!("{:#x}", Self::optlen(args) as usize)),
        ]
    }
}

impl SysGetsockoptHandle {
    /// Extracts the file descriptor from syscall arguments
    fn fd(args: &[usize]) -> usize {
        args[0]
    }

    /// Extracts the level from syscall arguments
    fn level(args: &[usize]) -> usize {
        args[1]
    }

    /// Extracts the option name from syscall arguments
    fn optname(args: &[usize]) -> usize {
        args[2] as u32 as usize
    }

    /// Extracts the option value pointer from syscall arguments
    fn optval(args: &[usize]) -> *mut u8 {
        args[3] as *mut u8
    }

    /// Extracts the option length pointer from syscall arguments
    fn optlen(args: &[usize]) -> *mut u32 {
        args[4] as *mut u32
    }
}

syscall_table_macros::declare_syscall!(SYS_GETSOCKOPT, SysGetsockoptHandle);

/// Internal implementation of the getsockopt operation
///
/// # Arguments
/// * `fd` - File descriptor
/// * `level` - Option level
/// * `optname` - Option name
/// * `optval` - Option value pointer (may be null)
/// * `optlen` - Option length pointer
///
/// # Returns
/// * `Ok(usize)` - 0 on success
/// * `Err(SystemError)` - Error code if operation fails
pub(super) fn do_getsockopt(
    fd: usize,
    level: usize,
    optname: usize,
    optval: *mut u8,
    optlen: *mut u32,
    from_user: bool,
) -> Result<usize, SystemError> {
    // Linux resolves the descriptor before reading optlen. This preserves
    // EBADF/ENOTSOCK precedence over length-pointer failures.
    let sock = SocketFdRef::lookup(fd as i32)?;
    let socket = sock.socket()?;

    // Use one protected view for the in/out length. The initial read does
    // not require write access and the final store can still fault.
    let mut length = UserBuffer::new_protected(optlen, size_of::<i32>(), from_user)?;
    let signed_len = length.read_one::<i32>(0)?;
    if signed_len < 0 {
        return Err(SystemError::EINVAL);
    }
    let user_len = signed_len as usize;
    let level = PSOL::try_from(level as u32)?;
    let mut write_length = |len: usize| length.write_one(0, &(len as u32));
    let copy_value = |bytes: &[u8]| -> Result<(), SystemError> {
        if !bytes.is_empty() {
            UserBuffer::new_protected(optval, bytes.len(), from_user)?.write_to_user(0, bytes)?;
        }
        Ok(())
    };

    // Fixed SOL_SOCKET results fit in an int, linger, ucred, timeval or
    // interface name. A large advertised capacity need not allocate a page.
    let mut inline = [0u8; IFNAMSIZ];
    if matches!(level, PSOL::SOCKET) {
        let opt = PSO::try_from(optname as u32).map_err(|_| SystemError::ENOPROTOOPT)?;
        let value = &mut inline[..user_len.min(IFNAMSIZ)];
        let scalar;
        let result = match opt {
            // SO_GET_FILTER reports instructions, not bytes. Zero queries
            // the instruction count without exporting the program.
            PSO::ATTACH_FILTER => {
                let size = size_of::<SockFilter>();
                let mut program = option_buffer(user_len.min(BPF_MAXINSNS) * size)?;
                let count = socket.option(level, optname, &mut program)?;
                if user_len != 0 {
                    copy_value(&program[..count * size])?;
                }
                write_length(count)?;
                return Ok(0);
            }
            PSO::SNDBUF | PSO::RCVBUF => {
                let size = if matches!(opt, PSO::SNDBUF) {
                    socket.send_buffer_size()
                } else {
                    socket.recv_buffer_size()
                };
                scalar = (size as u32).to_ne_bytes();
                &scalar[..user_len.min(scalar.len())]
            }
            _ => {
                let written = socket.option(level, optname, value)?;
                &value[..written.min(value.len())]
            }
        };
        copy_value(result)?;
        write_length(result.len())?;
        return Ok(0);
    }

    if matches!(level, PSOL::TCP) {
        TcpOption::try_from(optname as i32).map_err(|_| SystemError::ENOPROTOOPT)?;
    }

    if matches!(level, PSOL::NETLINK) && optname == NETLINK_LIST_MEMBERSHIPS {
        // The membership mask is a u64. Linux copies only complete words
        // and reports the required length even if the value copy fails.
        let needed = socket.option(level, optname, &mut inline)?;
        let word = size_of::<u32>();
        let len = user_len.min(needed) / word * word;
        let result = copy_value(&inline[..len]);
        write_length(needed)?;
        result?;
        return Ok(0);
    }

    // PACKET_HDRLEN takes the requested version in the first integer.
    let packet_hdrlen = matches!(level, PSOL::PACKET) && optname == packet_option::PACKET_HDRLEN;
    let capacity = if packet_hdrlen {
        if user_len < size_of::<i32>() {
            return Err(SystemError::EINVAL);
        }
        size_of::<i32>()
    } else {
        user_len.min(MAX_OPTVAL_LEN)
    };
    let mut storage;
    let value = if capacity <= inline.len() {
        &mut inline[..capacity]
    } else {
        storage = option_buffer(capacity)?;
        &mut storage[..]
    };
    if packet_hdrlen {
        UserBuffer::new_protected(optval, capacity, from_user)?.read_from_user(0, value)?;
    }
    let len = socket.option(level, optname, value)?.min(capacity);
    // Protocol options publish the length first, unlike SOL_SOCKET.
    write_length(len)?;
    copy_value(&value[..len])?;
    Ok(0)
}

fn option_buffer(len: usize) -> Result<Vec<u8>, SystemError> {
    let mut buf = Vec::new();
    buf.try_reserve_exact(len)
        .map_err(|_| SystemError::ENOMEM)?;
    buf.resize(len, 0);
    Ok(buf)
}
