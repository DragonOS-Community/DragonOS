//! POSIX ACL entries in filesystem ID space and the Linux xattr ABI.
use alloc::vec::Vec;
use system_error::SystemError;

pub(crate) const ACCESS: &[u8] = b"system.posix_acl_access";
pub(crate) const DEFAULT: &[u8] = b"system.posix_acl_default";

pub(crate) fn is_acl(name: &[u8]) -> bool {
    matches!(name, ACCESS | DEFAULT)
}

/// Translate named IDs at the syscall boundary. Internal copy-up and
/// filesystem operations always exchange IDs in the initial namespace.
pub(crate) fn map_named_ids(
    value: &mut [u8],
    mut map: impl FnMut(Tag, u32) -> Result<u32, SystemError>,
) -> Result<(), SystemError> {
    if value.is_empty() {
        return Ok(());
    }
    let (header, data) = value.split_at_mut_checked(4).ok_or(SystemError::EINVAL)?;
    if header != 2u32.to_le_bytes() {
        return Err(SystemError::EOPNOTSUPP_OR_ENOTSUP);
    }
    if !data.len().is_multiple_of(8) {
        return Err(SystemError::EINVAL);
    }
    for entry in data.chunks_exact_mut(8) {
        let tag = Tag::from_raw(u16::from_le_bytes([entry[0], entry[1]]))?;
        if tag.has_id() {
            let old = u32::from_le_bytes(entry[4..].try_into().unwrap());
            entry[4..].copy_from_slice(&map(tag, old)?.to_le_bytes());
        }
    }
    Ok(())
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u16)]
pub(crate) enum Tag {
    Owner = 1,
    User = 2,
    OwningGroup = 4,
    Group = 8,
    Mask = 16,
    Other = 32,
}

impl Tag {
    pub(crate) fn from_raw(raw: u16) -> Result<Self, SystemError> {
        match raw {
            1 => Ok(Self::Owner),
            2 => Ok(Self::User),
            4 => Ok(Self::OwningGroup),
            8 => Ok(Self::Group),
            16 => Ok(Self::Mask),
            32 => Ok(Self::Other),
            _ => Err(SystemError::EINVAL),
        }
    }

    pub(crate) fn has_id(self) -> bool {
        matches!(self, Self::User | Self::Group)
    }
}

#[derive(Clone, Copy, Debug)]
pub(crate) struct Entry {
    pub tag: Tag,
    pub perm: u16,
    pub id: u32,
}

#[derive(Debug)]
pub struct PosixAcl {
    entries: Vec<Entry>,
}

impl PosixAcl {
    pub(crate) fn from_entries(entries: Vec<Entry>) -> Result<Self, SystemError> {
        // Linux posix_acl_valid allows repeated named entries within each
        // class. A mask is mandatory if any named entry is present.
        let mut previous = None;
        let mut named = false;
        for entry in &entries {
            use Tag::*;
            let valid = match entry.tag {
                Owner => previous.is_none(),
                User | OwningGroup => matches!(previous, Some(Owner | User)),
                Group | Mask => matches!(previous, Some(OwningGroup | Group)),
                Other => previous == Some(Mask) || (!named && previous == Some(OwningGroup)),
            };
            if !valid || entry.perm > 7 || (entry.tag.has_id() && entry.id == u32::MAX) {
                return Err(SystemError::EINVAL);
            }
            named |= entry.tag.has_id();
            previous = Some(entry.tag);
        }
        if previous != Some(Tag::Other) {
            return Err(SystemError::EINVAL);
        }
        Ok(Self { entries })
    }

    pub(crate) fn entries(&self) -> &[Entry] {
        &self.entries
    }

    /// A stacked filesystem sees the IDs of this layer's mount. Project a
    /// private copy so other mount views continue to share the raw inode ACL.
    pub(crate) fn in_mount_view(
        &self,
        idmap: &super::mount::idmap::MountIdmap,
        fs_userns: &alloc::sync::Arc<crate::process::namespace::user_namespace::UserNamespace>,
    ) -> Result<Self, SystemError> {
        let mut entries = Vec::new();
        entries
            .try_reserve_exact(self.entries.len())
            .map_err(|_| SystemError::ENOMEM)?;
        for mut entry in self.entries.iter().copied() {
            let id = match entry.tag {
                Tag::User => idmap.uid_into_view(fs_userns, entry.id as usize),
                Tag::Group => idmap.gid_into_view(fs_userns, entry.id as usize),
                _ => None,
            };
            entry.id = id.map_or(u32::MAX, |id| id as u32);
            entries.push(entry);
        }
        Ok(Self { entries })
    }

    /// The VFS already handled the inode owner. A named user match takes
    /// precedence over groups, and one matching group must satisfy the
    /// whole request before the ACL mask is applied.
    pub(crate) fn allows_non_owner(
        &self,
        cred: &crate::process::cred::Cred,
        metadata: &super::Metadata,
        context: Option<&super::permission::InodeOpContext>,
        want: u16,
    ) -> bool {
        let idmap = context.and_then(|ctx| ctx.idmap.as_ref().map(|map| (ctx, map)));
        let in_group =
            |gid: usize| cred.fsgid.data() == gid || cred.groups.iter().any(|g| g.data() == gid);
        // In a validated ACL the optional mask immediately precedes OTHER.
        let mask = self
            .entries
            .iter()
            .rev()
            .nth(1)
            .filter(|entry| entry.tag == Tag::Mask)
            .map_or(7, |entry| entry.perm);
        let mut matched_group = false;
        for entry in &self.entries {
            match entry.tag {
                Tag::User => {
                    let uid = match idmap {
                        Some((ctx, map)) => map.uid_into_view(&ctx.fs_userns, entry.id as usize),
                        None => Some(entry.id as usize),
                    };
                    if uid == Some(cred.fsuid.data()) {
                        return want & !(entry.perm & mask) == 0;
                    }
                }
                Tag::OwningGroup | Tag::Group => {
                    let gid = match (entry.tag, idmap) {
                        (Tag::OwningGroup, _) => Some(metadata.gid),
                        (_, Some((ctx, map))) => {
                            map.gid_into_view(&ctx.fs_userns, entry.id as usize)
                        }
                        _ => Some(entry.id as usize),
                    };
                    if gid.is_some_and(in_group) {
                        matched_group = true;
                        if want & !(entry.perm & mask) == 0 {
                            return true;
                        }
                    }
                }
                Tag::Other => return !matched_group && want & !entry.perm == 0,
                Tag::Owner | Tag::Mask => {}
            }
        }
        false
    }

    /// Return rwx mode bits and whether the ACL must also be stored.
    pub(crate) fn mode(&self) -> (u16, bool) {
        let mut mode = 0;
        let mut extended = false;
        for entry in &self.entries {
            match entry.tag {
                Tag::Owner => mode |= entry.perm << 6,
                Tag::OwningGroup => mode |= entry.perm << 3,
                Tag::Other => mode |= entry.perm,
                Tag::Mask => {
                    mode = (mode & !0o070) | (entry.perm << 3);
                    extended = true;
                }
                Tag::User | Tag::Group => extended = true,
            }
        }
        (mode, extended)
    }

    /// Intersect the default ACL's permission classes with the creation request.
    pub(crate) fn creation_permissions(&self, requested: u16) -> (u16, bool) {
        let (allowed, extended) = self.mode();
        (allowed & requested, extended)
    }

    /// Linux __posix_acl_chmod_masq preserves named entries and updates
    /// GROUP_OBJ only when there is no mask.
    pub(crate) fn with_mode(&self, mode: u16) -> Result<Option<Self>, SystemError> {
        let (current, _) = self.mode();
        if current == mode & 0o777 {
            return Ok(None);
        }
        let has_mask = self.entries.iter().any(|entry| entry.tag == Tag::Mask);
        let mut entries = Vec::new();
        entries
            .try_reserve_exact(self.entries.len())
            .map_err(|_| SystemError::ENOMEM)?;
        for mut entry in self.entries.iter().copied() {
            match entry.tag {
                Tag::Owner => entry.perm = (mode >> 6) & 7,
                Tag::Mask => entry.perm = (mode >> 3) & 7,
                Tag::OwningGroup if !has_mask => entry.perm = (mode >> 3) & 7,
                Tag::Other => entry.perm = mode & 7,
                _ => {}
            }
            entries.push(entry);
        }
        Ok(Some(Self { entries }))
    }

    pub(crate) fn from_xattr(value: &[u8]) -> Result<Option<Self>, SystemError> {
        if value.is_empty() {
            return Ok(None);
        }
        let (version, data) = value.split_at_checked(4).ok_or(SystemError::EINVAL)?;
        if version != 2u32.to_le_bytes() {
            return Err(SystemError::EOPNOTSUPP_OR_ENOTSUP);
        }
        if data.is_empty() {
            return Ok(None);
        }
        if !data.len().is_multiple_of(8) {
            return Err(SystemError::EINVAL);
        }
        let mut entries = Vec::new();
        entries
            .try_reserve_exact(data.len() / 8)
            .map_err(|_| SystemError::ENOMEM)?;
        for bytes in data.chunks_exact(8) {
            let tag = Tag::from_raw(u16::from_le_bytes([bytes[0], bytes[1]]))?;
            entries.push(Entry {
                tag,
                perm: u16::from_le_bytes([bytes[2], bytes[3]]),
                id: if tag.has_id() {
                    u32::from_le_bytes(bytes[4..8].try_into().unwrap())
                } else {
                    u32::MAX
                },
            });
        }
        Self::from_entries(entries).map(Some)
    }

    pub(crate) fn write_xattr(&self, output: &mut [u8]) -> Result<usize, SystemError> {
        let size = 4 + self.entries.len() * 8;
        if output.is_empty() {
            return Ok(size);
        }
        let dest = output.get_mut(..size).ok_or(SystemError::ERANGE)?;
        dest[..4].copy_from_slice(&2u32.to_le_bytes());
        for (encoded, entry) in dest[4..].chunks_exact_mut(8).zip(&self.entries) {
            encoded[..2].copy_from_slice(&(entry.tag as u16).to_le_bytes());
            encoded[2..4].copy_from_slice(&entry.perm.to_le_bytes());
            encoded[4..].copy_from_slice(&entry.id.to_le_bytes());
        }
        Ok(size)
    }
}
