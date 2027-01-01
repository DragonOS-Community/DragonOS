use crate::arch::interrupt::TrapFrame;
use crate::arch::ipc::signal::SigSet;
use crate::arch::syscall::nr::SYS_PPOLL;
use crate::filesystem::poll::{
    poll_select_deadline, poll_select_finish, poll_user_fds, PollTimeType,
};
use crate::ipc::signal::set_user_sigmask;
use crate::mm::VirtAddr;
use crate::syscall::table::FormattedSyscallParam;
use crate::syscall::table::Syscall;
use crate::syscall::user_access::UserBufferReader;
use crate::time::PosixTimeSpec;
use alloc::string::ToString;
use alloc::vec::Vec;
use core::mem::size_of;
use system_error::SystemError;

/// System call handler for the `ppoll` syscall
///
/// This handler implements the `Syscall` trait to provide functionality for
/// polling file descriptors for events with a timespec timeout and signal mask.
pub struct SysPpollHandle;

impl SysPpollHandle {
    /// Extracts the pollfd pointer from syscall arguments
    fn pollfd_ptr(args: &[usize]) -> usize {
        args[0]
    }

    /// Extracts the number of file descriptors from syscall arguments
    fn nfds(args: &[usize]) -> u32 {
        args[1] as u32
    }

    /// Extracts the timespec pointer from syscall arguments
    fn timespec_ptr(args: &[usize]) -> usize {
        args[2]
    }

    /// Extracts the sigmask pointer from syscall arguments
    fn sigmask_ptr(args: &[usize]) -> usize {
        args[3]
    }

    /// Extracts the sigsetsize from syscall arguments
    fn sigsetsize(args: &[usize]) -> usize {
        args[4]
    }
}

impl Syscall for SysPpollHandle {
    /// Returns the number of arguments expected by the `ppoll` syscall
    fn num_args(&self) -> usize {
        5
    }

    /// Handles the `ppoll` system call
    ///
    /// Polls file descriptors for events with a timespec timeout and signal mask.
    ///
    /// # Arguments
    /// * `args` - Array containing:
    ///   - args[0]: Pointer to pollfd array (usize)
    ///   - args[1]: Number of file descriptors (u32)
    ///   - args[2]: Pointer to timespec structure (usize)
    ///   - args[3]: Pointer to sigset_t structure (usize)
    ///   - args[4]: Size of sigset_t (usize)
    /// * `_frame` - Trap frame (unused)
    ///
    /// # Returns
    /// * `Ok(usize)` - Number of file descriptors with events
    /// * `Err(SystemError)` - Error code if operation fails
    ///
    /// Reference: https://code.dragonos.org.cn/xref/linux-6.1.9/fs/select.c#1101
    fn handle(&self, args: &[usize], _frame: &mut TrapFrame) -> Result<usize, SystemError> {
        let pollfd_ptr = Self::pollfd_ptr(args);
        let nfds = Self::nfds(args);
        let timespec_ptr = Self::timespec_ptr(args);
        let sigmask_ptr = Self::sigmask_ptr(args);
        let sigsetsize = Self::sigsetsize(args);

        do_ppoll(pollfd_ptr, nfds, timespec_ptr, sigmask_ptr, sigsetsize)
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
            FormattedSyscallParam::new("pollfd_ptr", format!("{:#x}", Self::pollfd_ptr(args))),
            FormattedSyscallParam::new("nfds", Self::nfds(args).to_string()),
            FormattedSyscallParam::new("timespec_ptr", format!("{:#x}", Self::timespec_ptr(args))),
            FormattedSyscallParam::new("sigmask_ptr", format!("{:#x}", Self::sigmask_ptr(args))),
            FormattedSyscallParam::new("sigsetsize", Self::sigsetsize(args).to_string()),
        ]
    }
}

syscall_table_macros::declare_syscall!(SYS_PPOLL, SysPpollHandle);

/// Internal implementation of the ppoll operation
///
/// # Arguments
/// * `pollfd_ptr` - Pointer to pollfd array
/// * `nfds` - Number of file descriptors
/// * `timespec_ptr` - Pointer to timespec structure
/// * `sigmask_ptr` - Pointer to sigset_t structure
/// * `sigsetsize` - Size of sigset_t
///
/// # Returns
/// * `Ok(usize)` - Number of file descriptors with events
/// * `Err(SystemError)` - Error code if operation fails
#[inline(never)]
pub fn do_ppoll(
    pollfd_ptr: usize,
    nfds: u32,
    timespec_ptr: usize,
    sigmask_ptr: usize,
    sigsetsize: usize,
) -> Result<usize, SystemError> {
    let mut deadline = None;
    if timespec_ptr != 0 {
        let tsreader = UserBufferReader::new(
            timespec_ptr as *const PosixTimeSpec,
            size_of::<PosixTimeSpec>(),
            true,
        )?;
        let ts: PosixTimeSpec = tsreader.buffer_protected(0)?.read_one::<PosixTimeSpec>(0)?;

        if !ts.is_valid_timeout() {
            return Err(SystemError::EINVAL);
        }
        deadline = Some(poll_select_deadline(ts));
    }

    if sigmask_ptr != 0 {
        if sigsetsize != size_of::<SigSet>() {
            return Err(SystemError::EINVAL);
        }
        let mut mask =
            UserBufferReader::new(sigmask_ptr as *const SigSet, size_of::<SigSet>(), true)?
                .read_one_from_user::<SigSet>(0)?;
        set_user_sigmask(&mut mask);
    }

    // After installing a temporary mask every result must pass through finish.
    let result = poll_user_fds(VirtAddr::new(pollfd_ptr), nfds, deadline);
    poll_select_finish(deadline, timespec_ptr, PollTimeType::TimeSpec, result)
}
