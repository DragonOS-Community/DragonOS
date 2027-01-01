use system_error::SystemError;

use crate::arch::interrupt::TrapFrame;
use crate::arch::syscall::nr::SYS_SOCKETPAIR;
use crate::filesystem::vfs::file::FileFlags;
use crate::net::posix::PosixArgsSocketType;
use crate::net::socket;
use crate::net::socket::{unix::datagram::UnixDatagramSocket, unix::stream::UnixStreamSocket};
use crate::net::socket::{AddressFamily, PSOCK};
use crate::process::ProcessManager;
use crate::syscall::table::{FormattedSyscallParam, Syscall};
use crate::syscall::user_access::write_one_to_user_protected;
use alloc::string::ToString;
use alloc::vec::Vec;
use core::ffi::c_int;

/// System call handler for the `socketpair` syscall
///
/// This handler implements the `Syscall` trait to provide functionality for creating a pair of connected sockets.
pub struct SysSocketpairHandle;

impl Syscall for SysSocketpairHandle {
    /// Returns the number of arguments expected by the `socketpair` syscall
    fn num_args(&self) -> usize {
        4
    }

    /// Handles the `socketpair` system call
    ///
    /// Creates a pair of connected sockets.
    ///
    /// # Arguments
    /// * `args` - Array containing:
    ///   - args[0]: Domain (usize)
    ///   - args[1]: Type (usize)
    ///   - args[2]: Protocol (usize)
    ///   - args[3]: File descriptors array pointer (*mut c_int)
    /// * `frame` - Trap frame
    ///
    /// # Returns
    /// * `Ok(usize)` - 0 on success
    /// * `Err(SystemError)` - Error code if operation fails
    fn handle(&self, args: &[usize], _frame: &mut TrapFrame) -> Result<usize, SystemError> {
        let domain = Self::domain(args);
        let socket_type = Self::socket_type(args);
        let protocol = Self::protocol(args);
        let fds = Self::fds(args);

        do_socketpair(domain, socket_type, protocol, fds)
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
            FormattedSyscallParam::new("domain", Self::domain(args).to_string()),
            FormattedSyscallParam::new("type", Self::socket_type(args).to_string()),
            FormattedSyscallParam::new("protocol", Self::protocol(args).to_string()),
            FormattedSyscallParam::new("fds", format!("{:#x}", Self::fds(args) as usize)),
        ]
    }
}

impl SysSocketpairHandle {
    /// Extracts the domain from syscall arguments
    fn domain(args: &[usize]) -> usize {
        args[0]
    }

    /// Extracts the socket type from syscall arguments
    fn socket_type(args: &[usize]) -> usize {
        args[1]
    }

    /// Extracts the protocol from syscall arguments
    fn protocol(args: &[usize]) -> usize {
        args[2]
    }

    /// Extracts the file descriptors array pointer from syscall arguments
    fn fds(args: &[usize]) -> *mut c_int {
        args[3] as *mut c_int
    }
}

syscall_table_macros::declare_syscall!(SYS_SOCKETPAIR, SysSocketpairHandle);

/// Internal implementation of the socketpair operation
///
/// # Arguments
/// * `address_family` - Address family
/// * `socket_type` - Socket type
/// * `protocol` - Protocol
/// * `fds` - File descriptors array (output)
///
/// # Returns
/// * `Ok(usize)` - 0 on success
/// * `Err(SystemError)` - Error code if operation fails
pub(super) fn do_socketpair(
    address_family: usize,
    socket_type: usize,
    protocol: usize,
    fds: *mut c_int,
) -> Result<usize, SystemError> {
    let socket_type =
        PosixArgsSocketType::from_bits(socket_type as u32).ok_or(SystemError::EINVAL)?;
    let current = ProcessManager::current_pcb();
    let cloexec = socket_type.contains(PosixArgsSocketType::CLOEXEC);
    let reservation = super::reserve_socket_descriptors::<2>(&current, cloexec)?;

    // Linux writes both reserved numbers before creating either socket.
    // A failed store or protocol check releases both slots without publishing them.
    for i in 0..2 {
        let dest = crate::mm::VirtAddr::new(fds.wrapping_add(i) as usize);
        // SAFETY: the source is a kernel i32 and the protected store checks
        // the numeric user address without borrowing the output array.
        unsafe { write_one_to_user_protected(dest, &reservation.fd(i))? };
    }

    let address_family = AddressFamily::try_from(address_family as u16)?;
    let stype = match socket::PSOCK::try_from(socket_type) {
        Ok(stype) => stype,
        Err(SystemError::EINVAL) => return Err(SystemError::ESOCKTNOSUPPORT),
        Err(err) => return Err(err),
    };

    // Linux socketpair(2) semantics:
    // - known non-UNIX families with a valid type return EOPNOTSUPP
    // - invalid/unsupported type returns ESOCKTNOSUPPORT before family-specific pairing logic
    if address_family != AddressFamily::Unix {
        log::warn!(
            "socketpair is not supported for {:?} with protocol {:?}",
            address_family,
            protocol
        );
        return Err(SystemError::EOPNOTSUPP_OR_ENOTSUP);
    }

    // Linux: if protocol is non-zero and not PF_UNIX/AF_UNIX, return EPROTONOSUPPORT.
    if protocol != 0 && protocol != AddressFamily::Unix as usize {
        return Err(SystemError::EPROTONOSUPPORT);
    }

    let nonblocking = socket_type.contains(PosixArgsSocketType::NONBLOCK);

    if !matches!(
        stype,
        PSOCK::Stream | PSOCK::SeqPacket | PSOCK::Datagram | PSOCK::Raw
    ) {
        return Err(SystemError::ESOCKTNOSUPPORT);
    }
    let mut recovery = crate::mm::allocation::AllocationRecoveryState::new();
    let (prepared_a, prepared_b) = loop {
        let a = match crate::filesystem::vfs::file::PreparedFile::try_new() {
            Ok(storage) => storage,
            Err(error) => {
                error.recover(&mut recovery)?;
                continue;
            }
        };
        match crate::filesystem::vfs::file::PreparedFile::try_new() {
            Ok(b) => break (a, b),
            Err(error) => {
                drop(a);
                error.recover(&mut recovery)?;
            }
        }
    };

    let (socket_a, socket_b): (
        alloc::sync::Arc<dyn socket::Socket>,
        alloc::sync::Arc<dyn socket::Socket>,
    ) = match (address_family, stype) {
        (AddressFamily::Unix, PSOCK::Stream) => {
            let (a, b) = UnixStreamSocket::new_pair(nonblocking, false);
            (a, b)
        }
        (AddressFamily::Unix, PSOCK::SeqPacket) => {
            let (a, b) = UnixStreamSocket::new_pair(nonblocking, true);
            (a, b)
        }
        (AddressFamily::Unix, PSOCK::Datagram) => {
            let (a, b) = UnixDatagramSocket::new_pair(nonblocking)?;
            (a, b)
        }
        // Linux supports AF_UNIX + SOCK_RAW and maps it to SOCK_DGRAM.
        (AddressFamily::Unix, PSOCK::Raw) => {
            let (a, b) = UnixDatagramSocket::new_pair(nonblocking)?;
            (a, b)
        }
        _ => {
            return Err(SystemError::ESOCKTNOSUPPORT);
        }
    };

    let mut file_flags = FileFlags::O_RDWR;
    if nonblocking {
        file_flags.insert(FileFlags::O_NONBLOCK);
    }
    let file_a = match super::finish_socket_file(socket_a, file_flags, prepared_a) {
        Ok(file) => file,
        Err(error) => {
            let _ = socket_b.do_close();
            return Err(error);
        }
    };
    let file_b = super::finish_socket_file(socket_b, file_flags, prepared_b)?;
    let file_a = alloc::sync::Arc::try_new(file_a).map_err(|_| SystemError::ENOMEM)?;
    let file_b = alloc::sync::Arc::try_new(file_b).map_err(|_| SystemError::ENOMEM)?;
    reservation.install_arc_pair(file_a, file_b)?;
    Ok(0)
}
