use system_error::SystemError;

use super::socket_fd::SocketFdRef;
use crate::arch::interrupt::TrapFrame;
use crate::arch::syscall::nr::SYS_RECVMMSG;
use crate::net::posix::MsgHdr;
use crate::net::socket::PMSG;
use crate::syscall::table::{FormattedSyscallParam, Syscall};
use crate::syscall::user_access::{UserBufferReader, UserBufferWriter};
use crate::time::{Duration, Instant, PosixTimeSpec};
use alloc::string::ToString;
use alloc::vec::Vec;

/// Linux `struct mmsghdr`.
///
/// ```c
/// struct mmsghdr {
///   struct msghdr msg_hdr;
///   unsigned int  msg_len;
/// };
/// ```
#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct MMsgHdr {
    pub msg_hdr: MsgHdr,
    pub msg_len: u32,
    /// Padding to keep the same layout as Linux `struct mmsghdr` on 64-bit.
    #[cfg(target_pointer_width = "64")]
    pub _pad0: u32,
}

impl MMsgHdr {
    /// A record counts only after its length reaches the caller.
    pub(super) fn store_len(entry: *mut Self, n: usize) -> Result<(), SystemError> {
        let dest = entry.wrapping_byte_add(core::mem::offset_of!(Self, msg_len));
        // SAFETY: the source is a kernel u32. The protected store checks the
        // numeric address without borrowing any part of the user's array.
        unsafe {
            crate::syscall::user_access::write_one_to_user_protected(
                crate::mm::VirtAddr::new(dest as usize),
                &(n as u32),
            )
        }
    }
}

/// System call handler for the `recvmmsg` syscall
pub struct SysRecvmmsgHandle;

impl Syscall for SysRecvmmsgHandle {
    fn num_args(&self) -> usize {
        5
    }

    fn handle(&self, args: &[usize], frame: &mut TrapFrame) -> Result<usize, SystemError> {
        let fd = args[0];
        let msgvec = args[1] as *mut MMsgHdr;
        let vlen = args[2] as u32 as usize;
        let flags = args[3] as u32;
        let timeout = args[4] as *mut PosixTimeSpec;

        let deadline = if timeout.is_null() {
            None
        } else {
            let reader = UserBufferReader::new(
                timeout,
                core::mem::size_of::<PosixTimeSpec>(),
                frame.is_from_user(),
            )?;
            let ts = reader.buffer_protected(0)?.read_one::<PosixTimeSpec>(0)?;
            if ts.tv_sec < 0 || ts.tv_nsec < 0 || ts.tv_nsec >= crate::time::NSEC_PER_SEC as i64 {
                return Err(SystemError::EINVAL);
            }
            let us = (ts.tv_sec as u64)
                .saturating_mul(1_000_000)
                .saturating_add((ts.tv_nsec as u64).div_ceil(1000));
            let end = Instant::now().total_micros().saturating_add_unsigned(us);
            Some(Instant::from_micros(end))
        };

        // One handle for the whole batch: the descriptor is resolved once and
        // the socket stays alive across every (possibly blocking) receive.
        let sock = SocketFdRef::lookup(fd as i32)?;
        let socket = sock.socket()?;
        // Linux checks sk_err before even a zero-length batch.
        if flags & PMSG::ERRQUEUE.bits() == 0 {
            if let Some(error) = socket.take_hard_error() {
                return Err(error);
            }
        } else if vlen == 0 {
            // Linux 6.6 do_recvmmsg retains sockfd_lookup_light's EBADF
            // when neither sock_error nor a receive replaces the result.
            return Err(SystemError::EBADF);
        }

        let wait_for_one = flags & PMSG::WAITFORONE.bits() != 0;
        let mut received = 0;
        let mut this_flags = flags & !PMSG::WAITFORONE.bits();
        let mut remaining = None;

        for i in 0..vlen {
            let entry = msgvec.wrapping_add(i);
            let result = super::sys_recvmsg::do_recvmsg_with_sock(
                &sock,
                socket,
                entry.cast(),
                this_flags,
                frame.is_from_user(),
                deadline,
            )
            .and_then(|(n, output_flags)| {
                MMsgHdr::store_len(entry, n)?;
                Ok(output_flags)
            });
            match result {
                Ok(output_flags) => {
                    received += 1;
                    if let Some(end) = deadline {
                        let left = end.saturating_sub(Instant::now());
                        remaining = Some(left);
                        if left == Duration::ZERO {
                            break;
                        }
                    }
                    if output_flags as u32 & PMSG::OOB.bits() != 0 {
                        break;
                    }
                    if wait_for_one {
                        this_flags |= PMSG::DONTWAIT.bits();
                    }
                }
                Err(error) if received == 0 => return Err(error),
                Err(SystemError::EAGAIN_OR_EWOULDBLOCK) => break,
                Err(error) => {
                    socket.set_hard_error(error);
                    break;
                }
            }
        }

        // Report the time left after the last completed record.
        if let Some(left) = remaining {
            let remain_us = left.total_micros();
            let sec = (remain_us / 1_000_000) as i64;
            let nsec = ((remain_us % 1_000_000) * 1000) as i64;
            let new_ts = PosixTimeSpec {
                tv_sec: sec,
                tv_nsec: nsec,
            };

            let mut writer = UserBufferWriter::new(
                timeout,
                core::mem::size_of::<PosixTimeSpec>(),
                frame.is_from_user(),
            )?;
            writer
                .buffer_protected(0)?
                .write_one::<PosixTimeSpec>(0, &new_ts)?;
        }

        Ok(received)
    }

    fn entry_format(&self, args: &[usize]) -> Vec<FormattedSyscallParam> {
        vec![
            FormattedSyscallParam::new("fd", (args.first().copied().unwrap_or(0)).to_string()),
            FormattedSyscallParam::new(
                "msgvec",
                format!("{:#x}", args.get(1).copied().unwrap_or(0)),
            ),
            FormattedSyscallParam::new("vlen", (args.get(2).copied().unwrap_or(0)).to_string()),
            FormattedSyscallParam::new(
                "flags",
                format!("{:#x}", args.get(3).copied().unwrap_or(0) as u32),
            ),
            FormattedSyscallParam::new(
                "timeout",
                format!("{:#x}", args.get(4).copied().unwrap_or(0)),
            ),
        ]
    }
}

syscall_table_macros::declare_syscall!(SYS_RECVMMSG, SysRecvmmsgHandle);
