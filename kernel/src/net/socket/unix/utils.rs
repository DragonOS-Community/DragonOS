use crate::process::ProcessManager;
use alloc::sync::Arc;
use core::mem::size_of;
use system_error::SystemError;

use crate::filesystem::vfs::file::File;
use crate::syscall::user_buffer::UserBuffer;

// ===== Ancillary message (cmsg) support =====

/// Ancillary message header, matches Linux `struct cmsghdr`.
#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct Cmsghdr {
    pub cmsg_len: usize,
    pub cmsg_level: i32,
    pub cmsg_type: i32,
}

/// Socket options level for `SOL_SOCKET`.
pub const SOL_SOCKET: i32 = 1;

/// SCM_RIGHTS - passes file descriptors.
pub const SCM_RIGHTS: i32 = 1;

/// SCM_CREDENTIALS - passes sender credentials.
pub const SCM_CREDENTIALS: i32 = 2;

/// MSG_CTRUNC - control data truncated.
pub const MSG_CTRUNC: i32 = 0x8;

/// Resolve UNIX ancillary data from the immutable sendmsg snapshot.
/// Never allocate temporary descriptor arrays or read user pages under the
/// descriptor table lock.
pub(super) fn parse_send_control(
    mut bytes: &[u8],
) -> Result<(alloc::vec::Vec<Arc<File>>, bool), SystemError> {
    const HEADER: usize = size_of::<Cmsghdr>();
    const SCM_MAX_FD: usize = 253;
    let mut files = alloc::vec::Vec::new();
    let mut credentials = false;
    while bytes.len() >= HEADER {
        // SAFETY: the snapshot contains a full header of integer fields.
        let hdr = unsafe { bytes.as_ptr().cast::<Cmsghdr>().read_unaligned() };
        if !(HEADER..=bytes.len()).contains(&hdr.cmsg_len) {
            return Err(SystemError::EINVAL);
        }
        if hdr.cmsg_level == SOL_SOCKET {
            let data = &bytes[HEADER..hdr.cmsg_len];
            match hdr.cmsg_type {
                SCM_RIGHTS => {
                    let (fds, _) = data.as_chunks::<4>();
                    if files.len() + fds.len() > SCM_MAX_FD {
                        return Err(SystemError::EINVAL);
                    }
                    files
                        .try_reserve_exact(fds.len())
                        .map_err(|_| SystemError::ENOMEM)?;
                    let table = ProcessManager::current_pcb().fd_table();
                    let table = table.read();
                    for fd in fds {
                        files.push(
                            table
                                .get_file_by_fd(i32::from_ne_bytes(*fd))
                                .ok_or(SystemError::EBADF)?,
                        );
                    }
                }
                SCM_CREDENTIALS if data.len() == size_of::<super::UCred>() => credentials = true,
                _ => return Err(SystemError::EINVAL),
            }
        }
        bytes = bytes.get(cmsg_align(hdr.cmsg_len)..).unwrap_or_default();
    }
    Ok((files, credentials))
}

/// Aligns a length to the alignment requirement for ancillary messages.
pub fn cmsg_align(len: usize) -> usize {
    let align = size_of::<usize>();
    (len + align - 1) & !(align - 1)
}

/// Control message buffer for writing ancillary data.
pub struct CmsgBuffer<'a> {
    pub ptr: usize,
    pub len: usize,
    pub write_off: &'a mut usize,
}

impl<'a> CmsgBuffer<'a> {
    /// Linux scm_detach_fds: deliver a successful prefix, never roll back a
    /// published fd. Ancillary failures do not discard the received payload.
    pub(super) fn put_rights(&mut self, msg_flags: &mut i32, rights: &[Arc<File>], cloexec: bool) {
        let hdr_len = size_of::<Cmsghdr>();
        let remaining = self.len.saturating_sub(*self.write_off);
        let fit = if self.ptr == 0 {
            0
        } else {
            (remaining.saturating_sub(hdr_len) / size_of::<i32>()).min(rights.len())
        };
        let current = ProcessManager::current_pcb();
        let table = current.fd_table();
        // SCM_RIGHTS delivery is a successful prefix, not an allocation that
        // may kill the receiver after publishing some descriptors. Capture
        // its creator before descriptor-table guards; admission failure is
        // reported by the existing MSG_CTRUNC contract below.
        let creator = crate::cgroup::memory::object_for_task(&current);
        let mut delivered = 0;
        for file in rights.iter().take(fit) {
            let Ok(reservation) =
                table.reserve::<1>(current.nofile_soft_limit(), 0, cloexec, &creator)
            else {
                break;
            };
            let offset = hdr_len + delivered * size_of::<i32>();
            if self
                .write_field(offset, &reservation.fd(0).to_ne_bytes())
                .is_err()
            {
                // Dropping this reservation only releases its unpublished slot.
                break;
            }
            reservation.commit_arc(file.clone());
            delivered += 1;
        }

        if delivered != 0 {
            let data_len = delivered * size_of::<i32>();
            // Header faults preserve the delivered fds and the old offset;
            // only an incomplete fd prefix implies MSG_CTRUNC.
            if self.write_rights_header(data_len).is_ok() {
                *self.write_off += (hdr_len + cmsg_align(data_len)).min(remaining);
            }
        }
        if delivered < rights.len() {
            *msg_flags |= MSG_CTRUNC;
        }
    }

    /// scm_detach_fds writes level, type, then length, stopping at the first
    /// fault. This differs from put(), which writes the header before data.
    fn write_rights_header(&self, data_len: usize) -> Result<(), SystemError> {
        let cmsg_len = size_of::<Cmsghdr>() + data_len;
        self.write_field(
            core::mem::offset_of!(Cmsghdr, cmsg_level),
            &SOL_SOCKET.to_ne_bytes(),
        )?;
        self.write_field(
            core::mem::offset_of!(Cmsghdr, cmsg_type),
            &SCM_RIGHTS.to_ne_bytes(),
        )?;
        self.write_field(
            core::mem::offset_of!(Cmsghdr, cmsg_len),
            &cmsg_len.to_ne_bytes(),
        )
    }

    /// Write just the current field, so an inaccessible later page does not
    /// prevent delivery of the writable prefix. Do not form a user Rust slice.
    fn write_field(&self, offset: usize, bytes: &[u8]) -> Result<(), SystemError> {
        let addr = self
            .ptr
            .checked_add(*self.write_off)
            .and_then(|addr| addr.checked_add(offset))
            .ok_or(SystemError::EFAULT)?;
        UserBuffer::new_protected(addr as *mut u8, bytes.len(), true)?
            .write_to_user(0, bytes)
            .map(|_| ())
    }

    /// Writes a control message following Linux put_cmsg semantics:
    /// - Writes if there is at least CMSG_LEN(full_len) space (no trailing padding required).
    /// - Copies at most what fits and sets MSG_CTRUNC if truncated.
    /// - Advances by min(CMSG_SPACE(full_len), remaining_space).
    pub fn put(
        &mut self,
        msg_flags: &mut i32,
        level: i32,
        cmsg_type: i32,
        full_len: usize,
        data: &[u8],
    ) -> Result<(), SystemError> {
        let hdr_len = size_of::<Cmsghdr>();
        if self.ptr == 0 || self.len < hdr_len {
            *msg_flags |= MSG_CTRUNC;
            return Ok(());
        }

        let remaining = self.len.saturating_sub(*self.write_off);
        if remaining < hdr_len {
            *msg_flags |= MSG_CTRUNC;
            return Ok(());
        }

        let cmsg_len_full = cmsg_align(hdr_len) + full_len;
        let mut cmsg_len_to_write = cmsg_len_full;
        if remaining < cmsg_len_full {
            *msg_flags |= MSG_CTRUNC;
            cmsg_len_to_write = remaining;
        }

        let hdr = Cmsghdr {
            cmsg_len: cmsg_len_to_write,
            cmsg_level: level,
            cmsg_type,
        };

        let hdr_bytes: &[u8] =
            unsafe { core::slice::from_raw_parts((&hdr as *const Cmsghdr) as *const u8, hdr_len) };
        self.write_field(0, hdr_bytes)?;

        let data_can_write = cmsg_len_to_write
            .saturating_sub(cmsg_align(hdr_len))
            .min(data.len());
        if data_can_write != 0 {
            self.write_field(cmsg_align(hdr_len), &data[..data_can_write])?;
        }

        let cmsg_space = cmsg_align(hdr_len) + cmsg_align(full_len);
        let advance = core::cmp::min(cmsg_space, remaining);
        *self.write_off += advance;
        Ok(())
    }
}
