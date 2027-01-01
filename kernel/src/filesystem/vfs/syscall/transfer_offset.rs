//! Explicit file positions for splice and copy_file_range.
use super::super::file::{File, FileMode};
use crate::syscall::user_access::{UserBufferReader, UserBufferWriter};
use system_error::SystemError;

// Like Linux fdget, reject path-only descriptors before accessing offsets.
// Reuse the mode snapshots for the later access checks.
pub(super) fn modes(input: &File, output: &File) -> Result<(FileMode, FileMode), SystemError> {
    let modes = (input.mode(), output.mode());
    if (modes.0 | modes.1).contains(FileMode::FMODE_PATH) {
        return Err(SystemError::EBADF);
    }
    Ok(modes)
}

// Copy before interpreting the value. Each syscall defines the ordering of
// descriptor, user memory, flag and file checks.
pub(super) fn read(ptr: *mut i64) -> Result<Option<i64>, SystemError> {
    if ptr.is_null() {
        return Ok(None);
    }
    let reader = UserBufferReader::new(ptr, size_of::<i64>(), true)?;
    reader.read_one_from_user::<i64>(0).map(Some)
}

pub(super) fn position(raw: Option<i64>) -> Result<Option<usize>, SystemError> {
    raw.map(|offset| usize::try_from(offset).map_err(|_| SystemError::EINVAL))
        .transpose()
}

pub(super) fn advance(
    ptr: *mut i64,
    start: Option<usize>,
    count: usize,
) -> Result<(), SystemError> {
    if let Some(start) = start {
        let end = (start + count) as i64;
        UserBufferWriter::new(ptr, size_of::<i64>(), true)?.copy_one_to_user(&end, 0)?;
    }
    Ok(())
}
