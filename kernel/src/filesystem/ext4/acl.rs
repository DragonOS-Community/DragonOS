//! Linux ext4 ACL disk values use short entries for tags without an ID.
use alloc::vec::Vec;
use kdepends::another_ext4;
use system_error::SystemError;

use crate::filesystem::vfs::posix_acl::{Entry, PosixAcl, Tag};

pub(super) fn from_disk(value: &[u8]) -> Result<Option<PosixAcl>, SystemError> {
    let (version, mut data) = value.split_at_checked(4).ok_or(SystemError::EINVAL)?;
    if version == 2u32.to_le_bytes() {
        // Older DragonOS wrote the system-call representation verbatim.
        return PosixAcl::from_xattr(value);
    }
    if version != 1u32.to_le_bytes() {
        return Err(SystemError::EINVAL);
    }
    if data.is_empty() {
        return Ok(None);
    }
    let mut entries = Vec::new();
    entries
        .try_reserve_exact(data.len() / 4)
        .map_err(|_| SystemError::ENOMEM)?;
    while !data.is_empty() {
        let (head, rest) = data.split_at_checked(4).ok_or(SystemError::EINVAL)?;
        let tag = Tag::from_raw(u16::from_le_bytes([head[0], head[1]]))?;
        data = rest;
        let id = if tag.has_id() {
            let (id, rest) = data.split_at_checked(4).ok_or(SystemError::EINVAL)?;
            data = rest;
            u32::from_le_bytes(id.try_into().unwrap())
        } else {
            u32::MAX
        };
        entries.push(Entry {
            tag,
            perm: u16::from_le_bytes([head[2], head[3]]),
            id,
        });
    }
    PosixAcl::from_entries(entries).map(Some)
}

pub(super) fn to_disk(acl: &PosixAcl) -> Result<Vec<u8>, SystemError> {
    let mut value = Vec::new();
    let size = 4 + acl
        .entries()
        .iter()
        .map(|e| if e.tag.has_id() { 8 } else { 4 })
        .sum::<usize>();
    value
        .try_reserve_exact(size)
        .map_err(|_| SystemError::ENOMEM)?;
    value.extend_from_slice(&1u32.to_le_bytes());
    for entry in acl.entries() {
        value.extend_from_slice(&(entry.tag as u16).to_le_bytes());
        value.extend_from_slice(&entry.perm.to_le_bytes());
        if entry.tag.has_id() {
            value.extend_from_slice(&entry.id.to_le_bytes());
        }
    }
    Ok(value)
}

use crate::filesystem::vfs::{FileType, InodeMode};

pub(super) struct Inherited {
    mode: InodeMode,
    access: Option<Vec<u8>>,
    default: Option<Vec<u8>>,
}

impl Inherited {
    pub fn new(
        parent: Option<&PosixAcl>,
        ty: FileType,
        mode: InodeMode,
        requested: Option<InodeMode>,
    ) -> Result<Self, SystemError> {
        let mut attrs = Self {
            mode,
            access: None,
            default: None,
        };
        if let Some(acl) = parent {
            let (bits, extended) =
                acl.creation_permissions(requested.unwrap_or(mode).bits() as u16);
            attrs.mode =
                (mode & !InodeMode::S_IRWXUGO) | InodeMode::from_bits_truncate(bits as u32);
            if extended {
                let masked = acl.with_mode(bits)?;
                attrs.access = Some(to_disk(masked.as_ref().unwrap_or(acl))?);
            }
            if ty == FileType::Dir {
                attrs.default = Some(to_disk(acl)?);
            }
        }
        Ok(attrs)
    }

    pub fn creation(&self, ty: FileType, uid: u32, gid: u32) -> another_ext4::InodeCreation<'_> {
        another_ext4::InodeCreation {
            mode: another_ext4::InodeMode::from_bits_truncate(
                (InodeMode::from(ty) | self.mode).bits() as u16,
            ),
            owner: another_ext4::InodeOwner { uid, gid },
            access_acl: self.access.as_deref(),
            default_acl: self.default.as_deref(),
        }
    }
}
