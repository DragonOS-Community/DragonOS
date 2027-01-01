use system_error::SystemError;

use crate::arch::interrupt::TrapFrame;
use crate::arch::syscall::nr::SYS_SENDMMSG;
use crate::net::socket;
use crate::syscall::iov::IOV_MAX;
use crate::syscall::table::{FormattedSyscallParam, Syscall};
use alloc::string::ToString;
use alloc::vec::Vec;

use super::sys_recvmmsg::MMsgHdr;

/// System call handler for the `sendmmsg` syscall.
///
/// Sends multiple messages on a socket in a single system call,
/// reducing user/kernel context switch overhead.
pub struct SysSendmmsgHandle;

impl Syscall for SysSendmmsgHandle {
    fn num_args(&self) -> usize {
        4
    }

    fn handle(&self, args: &[usize], frame: &mut TrapFrame) -> Result<usize, SystemError> {
        let fd = args[0];
        let msgvec = args[1] as *mut MMsgHdr;
        let vlen = (args[2] as u32 as usize).min(IOV_MAX);
        let flags = args[3] as u32;

        let (sock, base_pmsg) = super::sys_sendto::prepare_send_socket(fd, flags)?;

        for i in 0..vlen {
            let entry = msgvec.wrapping_add(i);
            let mut pmsg = base_pmsg;
            if i + 1 < vlen {
                pmsg.insert(socket::PMSG::BATCH);
            }
            let result = super::sys_sendmsg::sendmsg_with_sock(
                &sock,
                pmsg,
                entry.cast(),
                frame.is_from_user(),
            )
            .and_then(|(sent, short)| {
                MMsgHdr::store_len(entry, sent)?;
                Ok(short)
            });
            match result {
                // A short stream write counts, but later entries must wait
                // until the caller has handled its unsent suffix.
                Ok(true) => return Ok(i + 1),
                Ok(false) => {}
                Err(error) if i == 0 => return Err(error),
                Err(_) => return Ok(i),
            }
        }
        Ok(vlen)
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
        ]
    }
}

syscall_table_macros::declare_syscall!(SYS_SENDMMSG, SysSendmmsgHandle);
