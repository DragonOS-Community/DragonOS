use system_error::SystemError;

use crate::{
    filesystem::vfs::{fcntl::AtFlags, file::FileFlags, open::do_sys_open, MAX_PATHLEN},
    syscall::user_access::vfs_check_and_clone_cstr,
};

use super::InodeMode;

/// Performs the actual file opening operation.
///
/// # Arguments
/// * `path` - Pointer to the path string
/// * `o_flags` - File opening flags
/// * `mode` - File mode/permissions
/// * `follow_symlink` - Whether to follow symbolic links
///
/// # Returns
/// File descriptor on success, or error code on failure.
pub(super) fn do_open(path: *const u8, o_flags: u32, mode: u32) -> Result<usize, SystemError> {
    let path = vfs_check_and_clone_cstr(path, Some(MAX_PATHLEN))?
        .into_string()
        .map_err(|_| SystemError::EINVAL)?;

    // Linux语义(fs/open.c build_open_flags)：未定义的flag位被静默忽略而非报EINVAL
    let open_flags: FileFlags = FileFlags::from_bits_truncate(o_flags);
    let mode = InodeMode::from_bits(mode).ok_or(SystemError::EINVAL)?;
    return do_sys_open(AtFlags::AT_FDCWD.bits(), &path, open_flags, mode);
}
