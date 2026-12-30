//! The Inode Table is a linear array of struct `Inode`. The table is sized to have
//! enough blocks to store at least `sb.inode_size * sb.inodes_per_group` bytes.
//!
//! The number of the block group containing an inode can be calculated as
//! `(inode_number - 1) / sb.inodes_per_group`, and the offset into the group's table is
//! `(inode_number - 1) % sb.inodes_per_group`. There is no inode 0.

use super::crc::*;
use super::AsBytes;
use super::{
    ExtentNode, ExtentNodeMut, MetadataChecksumSeed, XattrBlock, XattrEntries, XattrHeader,
};
use crate::constants::*;
use crate::prelude::*;
use crate::FileType;
use core::mem::offset_of;
use core::num::NonZeroU64;

bitflags! {
    #[derive(PartialEq, Eq, Debug, Clone, Copy)]
    pub struct InodeMode: u16 {
        // Premission
        const PERM_MASK = 0xFFF;
        const USER_READ = 0x100;
        const USER_WRITE = 0x80;
        const USER_EXEC = 0x40;
        const GROUP_READ = 0x20;
        const GROUP_WRITE = 0x10;
        const GROUP_EXEC = 0x8;
        const OTHER_READ = 0x4;
        const OTHER_WRITE = 0x2;
        const OTHER_EXEC = 0x1;
        // File type
        const TYPE_MASK = 0xF000;
        const FIFO = 0x1000;
        const CHARDEV = 0x2000;
        const DIRECTORY = 0x4000;
        const BLOCKDEV = 0x6000;
        const FILE = 0x8000;
        const SOFTLINK = 0xA000;
        const SOCKET = 0xC000;
    }
}

impl InodeMode {
    /// Enable read, write, and execute for all users.
    pub const ALL_RWX: InodeMode = InodeMode::from_bits_retain(0o777);
    /// Enable read and write for all users.
    pub const ALL_RW: InodeMode = InodeMode::from_bits_retain(0o666);

    /// Set an inode mode from a file type and permission bits.
    pub fn from_type_and_perm(file_type: FileType, perm: InodeMode) -> Self {
        (match file_type {
            FileType::RegularFile => InodeMode::FILE,
            FileType::Directory => InodeMode::DIRECTORY,
            FileType::CharacterDev => InodeMode::CHARDEV,
            FileType::BlockDev => InodeMode::BLOCKDEV,
            FileType::Fifo => InodeMode::FIFO,
            FileType::Socket => InodeMode::SOCKET,
            FileType::SymLink => InodeMode::SOFTLINK,
            _ => InodeMode::FILE,
        }) | (perm & InodeMode::PERM_MASK)
    }
    /// Get permission bits of an inode mode.
    pub fn perm(&self) -> InodeMode {
        *self & InodeMode::PERM_MASK
    }
    /// Get the file type of an inode mode.
    pub fn file_type(&self) -> FileType {
        match *self & InodeMode::TYPE_MASK {
            InodeMode::CHARDEV => FileType::CharacterDev,
            InodeMode::DIRECTORY => FileType::Directory,
            InodeMode::BLOCKDEV => FileType::BlockDev,
            InodeMode::FILE => FileType::RegularFile,
            InodeMode::FIFO => FileType::Fifo,
            InodeMode::SOCKET => FileType::Socket,
            InodeMode::SOFTLINK => FileType::SymLink,
            _ => FileType::Unknown,
        }
    }
}

#[repr(C)]
#[derive(Debug, Clone)]
pub struct Linux2 {
    /// Upper 16-bits of the block count. See the note attached to i_blocks_lo.
    l_blocks_hi: u16,
    /// Upper 16-bits of the extended attribute block.
    l_file_acl_hi: u16,
    /// Upper 16-bits of the Owner UID.
    l_uid_hi: u16,
    /// Upper 16-bits of the GID.
    l_gid_hi: u16,
    /// Lower 16-bits of the inode checksum.
    l_checksum_lo: u16,
    /// Reserved.
    l_reserved: u16,
}

/// The two words of an ext4 timestamp. Keep the epoch and fraction together
/// even when the value is pending in an inode cache or writeback request.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct InodeTime {
    base: u32,
    extra: u32,
}

impl InodeTime {
    const MIN: i64 = i32::MIN as i64;
    const MAX: i64 = (3i64 << 32) + i32::MAX as i64;

    /// Encode a normalized timestamp, applying Linux timestamp_truncate at
    /// both limits. Disk reads bypass this truncation.
    pub fn new(seconds: i64, nanos: u32) -> Self {
        let seconds = seconds.clamp(Self::MIN, Self::MAX);
        let nanos = if seconds == Self::MIN || seconds == Self::MAX {
            0
        } else {
            nanos
        };
        let epoch = (seconds - seconds as i32 as i64) >> 32;
        Self {
            base: seconds as u32,
            extra: (nanos << 2) | epoch as u32,
        }
    }

    pub fn seconds(self) -> i64 {
        self.base as i32 as i64 + (i64::from(self.extra & 3) << 32)
    }

    pub fn nanos(self) -> u32 {
        self.extra >> 2
    }

    fn write(self, base: &mut u32, extra: &mut u32, extended: bool) {
        // Linux ext4 narrows seconds to s32 before comparing the legacy
        // limits. Without the extra word only the low 32 bits survive.
        *base = self.base;
        if extended {
            *extra = self.extra;
        }
    }
}

impl From<u32> for InodeTime {
    fn from(seconds: u32) -> Self {
        Self::new(seconds.into(), 0)
    }
}

/// The I-node Structure.
///
/// In ext2 and ext3, the inode structure size was fixed at 128 bytes
/// (EXT2_GOOD_OLD_INODE_SIZE) and each inode had a disk record size of
/// 128 bytes. By default, ext4 inode records are 256 bytes, and (as of
/// October 2013) the inode structure is 156 bytes (i_extra_isize = 28).
///
/// Legacy read-only records are zero-extended in memory. Their checksum
/// still covers only the original disk record.
#[repr(C)]
#[derive(Debug, Clone)]
pub struct Inode {
    /// File mode.
    mode: u16,
    /// Lower 16-bits of Owner UID.
    uid: u16,
    /// Lower 32-bits of size in bytes.
    size: u32,
    /// Last access time, in seconds since the epoch.
    atime: u32,
    /// Last inode change time, in seconds since the epoch.
    ctime: u32,
    /// Last data modification time, in seconds since the epoch.
    mtime: u32,
    /// Deletion Time, in seconds since the epoch.
    dtime: u32,
    /// Lower 16-bits of GID.
    gid: u16,
    /// Hard link count.
    link_count: u16,
    /// Lower 32-bits of "512-byte block" count.
    block_count: u32,
    /// Inode flags.
    flags: u32,
    /// Os related fields 1.
    osd1: u32,
    /// Block map or extent tree.
    block: [u8; 60],
    /// File version (for NFS).
    generation: u32,
    /// Lower 32-bits of extended attribute block.
    file_acl: u32,
    /// Upper 32-bits of file/directory size.
    size_hi: u32,
    /// (Obsolete) fragment address.
    faddr: u32,
    /// Os related fields 2.
    osd2: Linux2,
    /// Size of this inode - 128. Alternately, the size of the extended inode
    /// fields beyond the original ext2 inode, including this field.
    extra_isize: u16,
    /// Upper 16-bits of the inode checksum.
    checksum_hi: u16,
    /// Extra change time bits. This provides sub-second precision.
    ctime_extra: u32,
    /// Extra modification time bits. This provides sub-second precision.
    mtime_extra: u32,
    /// Extra access time bits. This provides sub-second precision.
    atime_extra: u32,
    /// File creation time, in seconds since the epoch.
    crtime: u32,
    /// Extra file creation time bits. This provides sub-second precision.
    crtime_extra: u32,
    /// Upper 32-bits for version number.
    version_hi: u32,
    /// Project id
    projid: u32,
    /// Padding to fill the on-disk inode to 256 bytes (SB_GOOD_INODE_SIZE).
    /// Linux ext4 computes the inode checksum over the full inode_size bytes,
    /// so we must include this padding in the struct.
    _padding: [u8; 256 - 160],
}

/// Because `[u8; 60]` cannot derive `Default`, we implement it manually.
impl Default for Inode {
    fn default() -> Self {
        Self {
            mode: 0,
            uid: 0,
            size: 0,
            atime: 0,
            ctime: 0,
            mtime: 0,
            dtime: 0,
            gid: 0,
            link_count: 0,
            block_count: 0,
            flags: 0,
            osd1: 0,
            block: [0u8; 60],
            generation: 0,
            file_acl: 0,
            size_hi: 0,
            faddr: 0,
            osd2: Linux2 {
                l_blocks_hi: 0,
                l_file_acl_hi: 0,
                l_uid_hi: 0,
                l_gid_hi: 0,
                l_checksum_lo: 0,
                l_reserved: 0,
            },
            // extra_isize = bytes of extended inode fields beyond the 128-byte base.
            // Our defined fields end at projid (offset 160), so 160 - 128 = 32.
            extra_isize: Self::EXTRA_ISIZE,
            checksum_hi: 0,
            ctime_extra: 0,
            mtime_extra: 0,
            atime_extra: 0,
            crtime: 0,
            crtime_extra: 0,
            version_hi: 0,
            projid: 0,
            _padding: [0u8; 256 - 160],
        }
    }
}

unsafe impl AsBytes for Inode {}

impl Inode {
    pub(crate) fn from_legacy_record(record: &[u8]) -> Self {
        const _: () = assert!(offset_of!(Inode, extra_isize) == LEGACY_INODE_SIZE);
        let mut bytes = [0u8; SB_GOOD_INODE_SIZE];
        bytes[..LEGACY_INODE_SIZE].copy_from_slice(record);
        // SAFETY: Inode consists entirely of integer fields and byte arrays.
        unsafe { core::mem::transmute::<[u8; SB_GOOD_INODE_SIZE], Self>(bytes) }
    }

    /// Attribute storage follows the extended inode fields in the disk record.
    pub(crate) fn xattr_body(&self) -> Result<&[u8]> {
        let extra = usize::from(self.extra_isize);
        if extra == 0 {
            return Ok(&[]);
        }
        if extra % 4 != 0 {
            return Err(Ext4Error::new(ErrCode::EIO));
        }
        self.to_bytes()
            .get(128 + extra..)
            .ok_or_else(|| Ext4Error::new(ErrCode::EIO))
    }

    /// All fields of the on-disk inode are integers or byte arrays. The
    /// caller has built the complete replacement of the validated tail.
    pub(crate) fn replace_xattr_body(&mut self, body: &[u8]) -> Result<()> {
        let current = self.xattr_body()?;
        if body.len() != current.len() {
            return Err(Ext4Error::new(ErrCode::EIO));
        }
        let offset = size_of::<Self>() - body.len();
        unsafe {
            core::ptr::copy_nonoverlapping(
                body.as_ptr(),
                (self as *mut Self).cast::<u8>().add(offset),
                body.len(),
            );
        }
        Ok(())
    }

    const FLAG_EXTENTS: u32 = 0x00080000;

    pub fn mode(&self) -> InodeMode {
        InodeMode::from_bits_truncate(self.mode)
    }

    pub fn set_mode(&mut self, mode: InodeMode) {
        self.mode = mode.bits();
    }

    pub fn file_type(&self) -> FileType {
        self.mode().file_type()
    }

    pub fn is_file(&self) -> bool {
        self.file_type() == FileType::RegularFile
    }

    pub fn is_dir(&self) -> bool {
        self.file_type() == FileType::Directory
    }

    pub fn is_softlink(&self) -> bool {
        self.file_type() == FileType::SymLink
    }

    /// Return the inline i_block area (60 bytes).
    ///
    /// - For ext4, this area can store either extent root or fast symlink link content.
    pub fn inline_block(&self) -> &[u8; 60] {
        &self.block
    }

    /// Mutable inline i_block area (60 bytes).
    pub fn inline_block_mut(&mut self) -> &mut [u8; 60] {
        &mut self.block
    }

    pub fn perm(&self) -> InodeMode {
        self.mode().perm()
    }

    pub fn link_count(&self) -> u16 {
        self.link_count
    }

    pub fn set_link_count(&mut self, cnt: u16) {
        self.link_count = cnt;
    }

    pub fn uid(&self) -> u32 {
        self.uid as u32 | ((self.osd2.l_uid_hi as u32) << 16)
    }

    pub fn set_uid(&mut self, uid: u32) {
        self.uid = uid as u16;
        self.osd2.l_uid_hi = (uid >> 16) as u16;
    }

    pub fn gid(&self) -> u32 {
        self.gid as u32 | ((self.osd2.l_gid_hi as u32) << 16)
    }

    pub fn set_gid(&mut self, gid: u32) {
        self.gid = gid as u16;
        self.osd2.l_gid_hi = (gid >> 16) as u16;
    }

    pub fn size(&self) -> u64 {
        self.size as u64 | ((self.size_hi as u64) << 32)
    }

    pub fn set_size(&mut self, size: u64) {
        self.size = ((size << 32) >> 32) as u32;
        self.size_hi = (size >> 32) as u32;
    }

    fn stores_word(&self, offset: usize) -> bool {
        offset + size_of::<u32>() <= 128 + usize::from(self.extra_isize)
    }

    pub(crate) const EXTRA_ISIZE: u16 = 32;

    // The three legacy base words always exist. Creation time is different:
    // even a whole second needs its base word in the extended inode.
    fn time_expansion(&self, offset: usize, time: InodeTime) -> Option<u16> {
        let word = if time.extra != 0 {
            offset
        } else if offset == offset_of!(Self, crtime_extra) {
            offset_of!(Self, crtime)
        } else {
            return None;
        };
        (!self.stores_word(word)).then_some((word + size_of::<u32>() - 128) as u16)
    }

    pub(crate) fn required_time_extension(
        &self,
        atime: Option<InodeTime>,
        mtime: Option<InodeTime>,
        ctime: Option<InodeTime>,
        crtime: Option<InodeTime>,
    ) -> Option<u16> {
        if !self.short_time_fields() {
            return None;
        }
        // Test the furthest field first so one expansion covers the update.
        crtime
            .and_then(|t| self.time_expansion(offset_of!(Self, crtime_extra), t))
            .or_else(|| atime.and_then(|t| self.time_expansion(offset_of!(Self, atime_extra), t)))
            .or_else(|| mtime.and_then(|t| self.time_expansion(offset_of!(Self, mtime_extra), t)))
            .or_else(|| ctime.and_then(|t| self.time_expansion(offset_of!(Self, ctime_extra), t)))
    }

    fn prepare_time_fields(&mut self, offset: usize, time: InodeTime) {
        if let Some(required) = self.time_expansion(offset, time) {
            let _ = self.try_expand_extra_isize(required, None);
        }
    }

    // Match ext4_try_to_expand_extra_isize for unused space and inline
    // attributes. Never allocate an external block from a timestamp setter.
    #[cold]
    pub(crate) fn try_expand_extra_isize(
        &mut self,
        required: u16,
        overflow: Option<&mut XattrBlock>,
    ) -> Result<()> {
        let old = usize::from(self.extra_isize);
        // The high checksum word can be stale when the extra size is zero.
        if self.to_bytes()[128 + old.max(4)..].iter().all(|&b| b == 0) {
            self.extra_isize = Self::EXTRA_ISIZE;
            return Ok(());
        }
        let body = self.xattr_body()?;
        if !body.starts_with(&XattrHeader::XATTR_MAGIC.to_le_bytes()) {
            return Err(Ext4Error::new(ErrCode::ENOTSUP));
        }
        // Build and validate the entire replacement before touching the inode.
        let mut candidate = [0; 128];
        // Do not evict inline attributes to reserve unused future fields.
        let dest = &mut candidate[usize::from(required)..];
        XattrEntries::from_inode_body(body)?.repack_body(None, dest, overflow)?;
        self.replace_xattr_body(&candidate[old..])?;
        self.extra_isize = required;
        Ok(())
    }

    pub(crate) fn short_time_fields(&self) -> bool {
        !self.stores_word(offset_of!(Self, crtime_extra))
    }

    fn read_time(&self, base: u32, extra: u32, offset: usize) -> InodeTime {
        InodeTime {
            base,
            extra: if self.stores_word(offset) { extra } else { 0 },
        }
    }

    pub fn atime(&self) -> InodeTime {
        self.read_time(self.atime, self.atime_extra, offset_of!(Self, atime_extra))
    }

    pub fn set_atime(&mut self, time: InodeTime) {
        self.prepare_time_fields(offset_of!(Self, atime_extra), time);
        let extended = self.stores_word(offset_of!(Self, atime_extra));
        time.write(&mut self.atime, &mut self.atime_extra, extended);
    }

    pub fn ctime(&self) -> InodeTime {
        self.read_time(self.ctime, self.ctime_extra, offset_of!(Self, ctime_extra))
    }

    pub fn set_ctime(&mut self, time: InodeTime) {
        self.prepare_time_fields(offset_of!(Self, ctime_extra), time);
        let extended = self.stores_word(offset_of!(Self, ctime_extra));
        time.write(&mut self.ctime, &mut self.ctime_extra, extended);
    }

    pub fn mtime(&self) -> InodeTime {
        self.read_time(self.mtime, self.mtime_extra, offset_of!(Self, mtime_extra))
    }

    pub fn set_mtime(&mut self, time: InodeTime) {
        self.prepare_time_fields(offset_of!(Self, mtime_extra), time);
        let extended = self.stores_word(offset_of!(Self, mtime_extra));
        time.write(&mut self.mtime, &mut self.mtime_extra, extended);
    }

    pub fn crtime(&self) -> InodeTime {
        if !self.stores_word(offset_of!(Self, crtime)) {
            return InodeTime::default();
        }
        self.read_time(
            self.crtime,
            self.crtime_extra,
            offset_of!(Self, crtime_extra),
        )
    }

    pub fn set_crtime(&mut self, time: InodeTime) {
        self.prepare_time_fields(offset_of!(Self, crtime_extra), time);
        if !self.stores_word(offset_of!(Self, crtime)) {
            return;
        }
        let extended = self.stores_word(offset_of!(Self, crtime_extra));
        time.write(&mut self.crtime, &mut self.crtime_extra, extended);
    }

    pub fn dtime(&self) -> u32 {
        self.dtime
    }

    pub fn set_dtime(&mut self, dtime: u32) {
        self.dtime = dtime;
    }

    /// Next inode number in the legacy ext4 orphan list, or zero.
    ///
    /// Linux stores this pointer in `i_dtime` while an inode is orphaned.
    pub fn next_orphan(&self) -> InodeId {
        self.dtime
    }

    /// Set the next inode number in the legacy ext4 orphan list.
    ///
    /// This deliberately aliases `i_dtime`; callers must recompute the inode
    /// checksum before persisting the inode.
    pub fn set_next_orphan(&mut self, next: InodeId) {
        self.dtime = next;
    }

    /// Get the number of 512-byte blocks (`INODE_BLOCK_SIZE`) used by the inode.
    ///
    /// WARN: This is different from filesystem block (`BLOCK_SIZE`)!
    pub fn block_count(&self) -> u64 {
        self.block_count as u64 | ((self.osd2.l_blocks_hi as u64) << 32)
    }

    /// Get the number of filesystem blocks (`BLOCK_SIZE`) used by the inode.
    pub fn fs_block_count(&self) -> u64 {
        self.block_count() * INODE_BLOCK_SIZE as u64 / BLOCK_SIZE as u64
    }

    /// Set the number of 512-byte blocks (`INODE_BLOCK_SIZE`) used by the inode.
    ///
    /// WARN: This is different from filesystem block (`BLOCK_SIZE`)!
    pub fn set_block_count(&mut self, cnt: u64) {
        self.block_count = cnt as u32;
        self.osd2.l_blocks_hi = (cnt >> 32) as u16;
    }

    /// Set the number of filesystem blocks (`BLOCK_SIZE`) used by the inode.
    pub fn set_fs_block_count(&mut self, cnt: u64) {
        self.set_block_count(cnt * BLOCK_SIZE as u64 / INODE_BLOCK_SIZE as u64);
    }

    pub fn generation(&self) -> u32 {
        self.generation
    }

    pub fn set_generation(&mut self, generation: u32) {
        self.generation = generation;
    }

    pub fn flags(&self) -> u32 {
        self.flags
    }

    /// Whether `i_block` contains an extent root rather than inline/device data.
    pub fn uses_extents(&self) -> bool {
        self.flags & Self::FLAG_EXTENTS != 0
    }

    pub fn set_flags(&mut self, f: u32) {
        self.flags |= f;
    }

    pub fn xattr_block(&self) -> PBlockId {
        ((self.osd2.l_file_acl_hi as u64) << 32) | self.file_acl as u64
    }

    pub fn set_xattr_block(&mut self, block: PBlockId) {
        self.file_acl = block as u32;
        self.osd2.l_file_acl_hi = (block >> 32) as u16;
    }

    /* Extent methods */

    /// Get the immutable extent root node
    pub fn extent_root(&self) -> ExtentNode<'_> {
        ExtentNode::from_bytes(unsafe { core::slice::from_raw_parts(self.block.as_ptr(), 60) })
    }

    /// Get the mutable extent root node
    pub fn extent_root_mut(&mut self) -> ExtentNodeMut<'_> {
        ExtentNodeMut::from_bytes(unsafe {
            core::slice::from_raw_parts_mut(self.block.as_mut_ptr(), 60)
        })
    }

    /// Initialize the `flags` and `block` field of inode. Mark the
    /// inode to use extent for block mapping. Initialize the root
    /// node of the extent tree
    pub fn extent_init(&mut self) {
        self.set_flags(Self::FLAG_EXTENTS);
        self.extent_root_mut().init(0, 0);
    }

    /// Initialize the inline representation of a fast symbolic link.
    ///
    /// The trailing NUL is stored on disk but is not included in `i_size`.
    pub(crate) fn set_fast_symlink(&mut self, target: &[u8]) -> Result<()> {
        let disk_len = target
            .len()
            .checked_add(1)
            .ok_or_else(|| Ext4Error::new(ErrCode::ENAMETOOLONG))?;
        if !self.is_softlink() || disk_len > self.block.len() {
            return Err(Ext4Error::new(ErrCode::EINVAL));
        }

        self.block.fill(0);
        self.block[..target.len()].copy_from_slice(target);
        self.flags &= !Self::FLAG_EXTENTS;
        self.set_size(target.len() as u64);
        self.set_fs_block_count(0);
        Ok(())
    }

    /// Check if this inode is a device node (character or block device).
    pub fn is_device(&self) -> bool {
        matches!(
            self.file_type(),
            FileType::CharacterDev | FileType::BlockDev
        )
    }

    /// Get device number (major, minor) for character/block device nodes.
    ///
    /// Linux ext4 stores device numbers in i_block[0..1]:
    /// - If i_block[0] != 0: old format, decode from i_block[0]
    /// - If i_block[0] == 0: new format, decode from i_block[1]
    pub fn device(&self) -> (u32, u32) {
        let block0 =
            u32::from_le_bytes([self.block[0], self.block[1], self.block[2], self.block[3]]);
        let block1 =
            u32::from_le_bytes([self.block[4], self.block[5], self.block[6], self.block[7]]);

        if block0 != 0 {
            device::old_decode_dev(block0)
        } else {
            device::new_decode_dev(block1)
        }
    }

    /// Set device number (major, minor) for character/block device nodes.
    ///
    /// This stores the device number in i_block[0..1] using Linux ext4 format:
    /// - Old format if major < 256 && minor < 256
    /// - New format otherwise
    ///
    /// Note: This should only be called for device inodes, and extent_init()
    /// should NOT be called for device inodes.
    pub fn set_device(&mut self, major: u32, minor: u32) {
        // Clear i_block area
        self.block.fill(0);

        if device::old_valid_dev(major, minor) {
            // Old format: store in i_block[0]
            let encoded = device::old_encode_dev(major, minor);
            self.block[0..4].copy_from_slice(&encoded.to_le_bytes());
        } else {
            // New format: i_block[0] = 0, store in i_block[1]
            let encoded = device::new_encode_dev(major, minor);
            self.block[4..8].copy_from_slice(&encoded.to_le_bytes());
        }
    }
}

/// A combination of an `Inode` and its id
#[derive(Clone, Debug)]
pub struct InodeRef {
    pub id: InodeId,
    pub inode: Box<Inode>,
}

/// One-shot capability for reclaiming one specific unlinked inode lifetime.
///
/// The fields are private so callers cannot forge a request from a bare inode
/// number.  The type is intentionally not `Clone`: ownership must stay with the
/// canonical lifetime until physical eviction.
#[derive(Debug)]
pub struct InodeReclaimHandle {
    pub(crate) mount_id: NonZeroU64,
    pub(crate) inode_id: InodeId,
    pub(crate) generation: u32,
}

/// A failed physical reclaim together with its unconsumed capability.
#[derive(Debug)]
pub struct InodeReclaimError {
    error: Ext4Error,
    handle: InodeReclaimHandle,
}

impl InodeReclaimError {
    pub(crate) fn new(error: Ext4Error, handle: InodeReclaimHandle) -> Self {
        Self { error, handle }
    }

    pub fn into_parts(self) -> (Ext4Error, InodeReclaimHandle) {
        (self.error, self.handle)
    }
}

impl From<InodeReclaimError> for Ext4Error {
    fn from(failure: InodeReclaimError) -> Self {
        failure.error
    }
}

impl InodeReclaimHandle {
    pub(crate) fn new(mount_id: NonZeroU64, inode_id: InodeId, generation: u32) -> Self {
        Self {
            mount_id,
            inode_id,
            generation,
        }
    }

    pub fn inode_id(&self) -> InodeId {
        self.inode_id
    }
}

impl InodeRef {
    pub fn new(id: InodeId, inode: Box<Inode>) -> Self {
        Self { id, inode }
    }

    /// Verify the original checksum before a timestamp write may move
    /// inline attributes or activate the high checksum word.
    pub(crate) fn validate_extra_fields(
        &self,
        record_size: usize,
        seed: impl FnOnce() -> Option<MetadataChecksumSeed>,
    ) -> Result<()> {
        self.inode.xattr_body()?;
        if self.inode.extra_isize < Inode::EXTRA_ISIZE
            && seed().is_some_and(|seed| !self.verify_record_checksum(seed, record_size))
        {
            return Err(Ext4Error::new(ErrCode::EIO));
        }
        Ok(())
    }

    pub fn set_checksum(&mut self, seed: MetadataChecksumSeed) {
        let checksum = self.calculated_checksum(seed);
        self.inode.osd2.l_checksum_lo = checksum as u16;
        if self.inode.extra_isize >= 4 {
            self.inode.checksum_hi = (checksum >> 16) as u16;
        }
    }

    /// Return the checksum stored in the on-disk inode fields.
    pub fn checksum(&self) -> u32 {
        let low = u32::from(self.inode.osd2.l_checksum_lo);
        if self.inode.extra_isize >= 4 {
            low | (u32::from(self.inode.checksum_hi) << 16)
        } else {
            low
        }
    }

    /// Compute the Linux ext4 inode checksum without modifying the inode.
    pub fn calculated_checksum(&self, seed: MetadataChecksumSeed) -> u32 {
        self.record_checksum(seed, SB_GOOD_INODE_SIZE)
    }

    fn record_checksum(&self, seed: MetadataChecksumSeed, record_size: usize) -> u32 {
        // Linux treats both checksum fields as zero while calculating CRC32C.
        let mut inode = self.inode.as_ref().clone();
        inode.osd2.l_checksum_lo = 0;
        if inode.extra_isize >= 4 {
            inode.checksum_hi = 0;
        }
        let mut checksum = seed.crc32c(&self.id.to_le_bytes());
        checksum = crc32(checksum, &inode.generation.to_le_bytes());
        crc32(checksum, &inode.to_bytes()[..record_size])
    }

    /// Verify the stored checksum against the inode identity and filesystem UUID.
    pub fn verify_checksum(&self, seed: MetadataChecksumSeed) -> bool {
        self.verify_record_checksum(seed, SB_GOOD_INODE_SIZE)
    }

    pub(crate) fn verify_record_checksum(
        &self,
        seed: MetadataChecksumSeed,
        record_size: usize,
    ) -> bool {
        let expected = self.record_checksum(seed, record_size);
        self.checksum()
            == if self.inode.extra_isize >= 4 {
                expected
            } else {
                expected & 0xffff
            }
    }
}

#[derive(Debug, Clone)]
pub struct FileAttr<T = InodeTime> {
    pub ino: InodeId,
    pub size: u64,
    pub atime: T,
    pub mtime: T,
    pub ctime: T,
    pub crtime: InodeTime,
    pub blocks: u64,
    pub ftype: FileType,
    pub perm: InodeMode,
    pub links: u16,
    pub uid: u32,
    pub gid: u32,
    /// Device number (major, minor) for character/block devices.
    /// Only meaningful when ftype is CharacterDev or BlockDev.
    pub rdev: (u32, u32),
}

/// Device number encoding/decoding utilities compatible with Linux ext4.
///
/// Linux ext4 stores device numbers in i_block[0..1]:
/// - Old format: i_block[0] contains encoded dev (major < 256 && minor < 256)
/// - New format: i_block[0] = 0, i_block[1] contains encoded dev
pub mod device {
    /// Check if device number fits in old format (major < 256 && minor < 256).
    #[inline]
    pub const fn old_valid_dev(major: u32, minor: u32) -> bool {
        major < 256 && minor < 256
    }

    /// Encode device number in old format (16-bit).
    /// Layout: [major(8-bit)][minor(8-bit)]
    #[inline]
    pub const fn old_encode_dev(major: u32, minor: u32) -> u32 {
        ((major & 0xff) << 8) | (minor & 0xff)
    }

    /// Decode device number from old format.
    #[inline]
    pub const fn old_decode_dev(dev: u32) -> (u32, u32) {
        let major = (dev >> 8) & 0xff;
        let minor = dev & 0xff;
        (major, minor)
    }

    /// Encode device number in new format (32-bit).
    /// Layout: [minor_lo(8-bit)][major(12-bit)][minor_hi(12-bit)]
    #[inline]
    pub const fn new_encode_dev(major: u32, minor: u32) -> u32 {
        (minor & 0xff) | (major << 8) | ((minor & !0xff) << 12)
    }

    /// Decode device number from new format.
    #[inline]
    pub const fn new_decode_dev(dev: u32) -> (u32, u32) {
        let major = (dev & 0xfff00) >> 8;
        let minor = (dev & 0xff) | ((dev >> 12) & 0xfff00);
        (major, minor)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn retryable_reclaim_error_returns_its_one_shot_handle() {
        let failure = InodeReclaimError::new(
            Ext4Error::new(ErrCode::EAGAIN),
            InodeReclaimHandle::new(NonZeroU64::new(7).unwrap(), 37, 91),
        );
        let (error, handle) = failure.into_parts();
        assert_eq!(error.code(), ErrCode::EAGAIN);
        assert_eq!(handle.mount_id.get(), 7);
        assert_eq!(handle.inode_id, 37);
        assert_eq!(handle.generation, 91);
    }

    #[test]
    fn inode_times_match_linux_epoch_words() {
        let mut inode = Inode::default();
        for (seconds, nanos, base, extra) in [
            (-1, 123_456_789, u32::MAX, 0x1d6f_3454),
            (0x7fff_ffff, 999_999_999, 0x7fff_ffff, 0xee6b_27fc),
            (0x8000_0000, 1, 0x8000_0000, 5),
            (0x1_8000_0000, 0, 0x8000_0000, 2),
            (0x2_8000_0000, 0, 0x8000_0000, 3),
        ] {
            inode.set_mtime(InodeTime::new(seconds, nanos));
            assert_eq!((inode.mtime, inode.mtime_extra), (base, extra));
            assert_eq!(
                (inode.mtime().seconds(), inode.mtime().nanos()),
                (seconds, nanos)
            );
        }
        inode.set_mtime(123.into());
        assert_eq!(inode.mtime_extra, 0);
        for (input, seconds) in [
            (i64::MIN, -0x8000_0000),
            (-0x8000_0000, -0x8000_0000),
            (0x3_7fff_ffff, 0x3_7fff_ffff),
            (i64::MAX, 0x3_7fff_ffff),
        ] {
            let time = InodeTime::new(input, 1);
            assert_eq!((time.seconds(), time.nanos()), (seconds, 0));
        }
        inode.mtime = 0x8000_0000;
        inode.mtime_extra = 4;
        assert_eq!(inode.mtime().nanos(), 1);
    }

    #[test]
    fn activating_unused_time_fields_preserves_checksum_rules() {
        let seed = MetadataChecksumSeed::from_uuid(b"0123456789abcdef");
        let mut inode = InodeRef::new(
            42,
            Box::new(Inode {
                extra_isize: 0,
                checksum_hi: 0x1234,
                ..Inode::default()
            }),
        );
        inode.set_checksum(seed);
        inode.inode.mtime = 1;
        assert!(inode
            .validate_extra_fields(SB_GOOD_INODE_SIZE, || Some(seed))
            .is_err());
        inode.inode.mtime = 0;
        // A zero extra_isize does not shorten a 256-byte disk record.
        *inode.inode._padding.last_mut().unwrap() ^= 1;
        assert!(inode
            .validate_extra_fields(SB_GOOD_INODE_SIZE, || Some(seed))
            .is_err());
        *inode.inode._padding.last_mut().unwrap() ^= 1;
        inode
            .validate_extra_fields(SB_GOOD_INODE_SIZE, || Some(seed))
            .unwrap();
        assert_eq!(inode.inode.extra_isize, 0);
        let time = InodeTime::new(-1, 123);
        inode.inode.set_mtime(time);
        inode.set_checksum(seed);
        assert_eq!(inode.inode.mtime(), time);
        assert!(inode.verify_checksum(seed));
    }

    #[test]
    fn timestamp_fields_stop_before_inline_xattrs() {
        let seed = MetadataChecksumSeed::from_uuid(b"0123456789abcdef");
        let time = InodeTime::new(0x8000_0000, 999_999_999);
        let mut empty = Inode {
            extra_isize: 4,
            ..Inode::default()
        };
        empty.set_mtime(time);
        assert_eq!(empty.mtime(), time);
        for extra in [4, 8, 12, 16, 20, 24] {
            let mut inode = InodeRef::new(
                42,
                Box::new(Inode {
                    extra_isize: extra,
                    ..Inode::default()
                }),
            );
            // A whole second can still need an epoch, and crtime has no
            // legacy base word. Neither case depends on a nonzero fraction.
            let epoch = Some(InodeTime::new(0x8000_0000, 0));
            let whole = Some(InodeTime::new(-1, 0));
            assert_eq!(
                inode.inode.required_time_extension(None, epoch, None, None),
                (extra < 12).then_some(12)
            );
            assert_eq!(
                inode.inode.required_time_extension(None, None, None, whole),
                (extra < 20).then_some(20)
            );
            let body = vec![0x5a; 128 - usize::from(extra)];
            inode.inode.replace_xattr_body(&body).unwrap();
            inode.inode.set_atime(time);
            inode.inode.set_mtime(time);
            inode.inode.set_ctime(time);
            inode.inode.set_crtime(time);
            let whole = InodeTime::new(i32::MIN.into(), 0);
            for (value, end) in [
                (inode.inode.ctime(), 8),
                (inode.inode.mtime(), 12),
                (inode.inode.atime(), 16),
            ] {
                assert_eq!(value, if extra >= end { time } else { whole });
            }
            assert_eq!(
                inode.inode.crtime(),
                match extra {
                    24 => time,
                    20 => whole,
                    _ => InodeTime::default(),
                }
            );
            inode.set_checksum(seed);
            assert!(inode.verify_checksum(seed));
            assert_eq!(inode.inode.xattr_body().unwrap(), body);
        }
    }

    #[test]
    fn next_orphan_is_the_dtime_disk_field() {
        let mut inode = Inode::default();
        inode.set_next_orphan(123);
        assert_eq!(inode.next_orphan(), 123);
        assert_eq!(inode.dtime(), 123);

        inode.set_dtime(456);
        assert_eq!(inode.next_orphan(), 456);
    }

    #[test]
    fn fast_symlink_reserves_one_byte_for_the_trailing_nul() {
        let mut inode = Inode::default();
        inode.set_mode(InodeMode::SOFTLINK | InodeMode::ALL_RWX);
        inode.extent_init();

        let fast = [b'a'; 59];
        inode.set_fast_symlink(&fast).unwrap();
        assert_eq!(inode.size(), 59);
        assert_eq!(inode.fs_block_count(), 0);
        assert!(!inode.uses_extents());
        assert_eq!(&inode.inline_block()[..59], &fast);
        assert_eq!(inode.inline_block()[59], 0);

        let mut boundary = Inode::default();
        boundary.set_mode(InodeMode::SOFTLINK | InodeMode::ALL_RWX);
        boundary.extent_init();
        assert_eq!(
            boundary.set_fast_symlink(&[b'b'; 60]).unwrap_err().code(),
            ErrCode::EINVAL
        );
    }

    #[test]
    fn inode_checksum_can_be_verified_without_mutation() {
        let uuid = *b"0123456789abcdef";
        let seed = MetadataChecksumSeed::from_uuid(&uuid);
        let mut inode = InodeRef::new(42, Box::new(Inode::default()));
        inode.inode.set_generation(7);
        inode.inode.set_next_orphan(11);
        inode.set_checksum(seed);

        let stored = inode.checksum();
        assert!(inode.verify_checksum(seed));
        assert_eq!(inode.checksum(), stored);

        inode.inode.set_next_orphan(12);
        assert!(!inode.verify_checksum(seed));
        assert_eq!(inode.checksum(), stored);
    }

    // ==================== device module tests ====================

    mod device_encoding {
        use super::device::*;

        #[test]
        fn test_old_valid_dev_boundary() {
            // Valid old format
            assert!(old_valid_dev(0, 0));
            assert!(old_valid_dev(1, 3)); // /dev/null
            assert!(old_valid_dev(255, 255)); // max old format

            // Invalid old format
            assert!(!old_valid_dev(256, 0));
            assert!(!old_valid_dev(0, 256));
            assert!(!old_valid_dev(256, 256));
            assert!(!old_valid_dev(1000, 1000));
        }

        #[test]
        fn test_old_encode_decode_roundtrip() {
            let test_cases = [
                (0, 0),
                (1, 3),     // /dev/null
                (1, 5),     // /dev/zero
                (4, 0),     // /dev/tty0
                (8, 0),     // /dev/sda
                (8, 1),     // /dev/sda1
                (255, 255), // max
            ];

            for (major, minor) in test_cases {
                let encoded = old_encode_dev(major, minor);
                let (dec_major, dec_minor) = old_decode_dev(encoded);
                assert_eq!(
                    (dec_major, dec_minor),
                    (major, minor),
                    "old format roundtrip failed for ({}, {})",
                    major,
                    minor
                );
            }
        }

        #[test]
        fn test_old_encode_known_values() {
            // /dev/null: major=1, minor=3 -> 0x0103
            assert_eq!(old_encode_dev(1, 3), 0x0103);
            // /dev/zero: major=1, minor=5 -> 0x0105
            assert_eq!(old_encode_dev(1, 5), 0x0105);
            // /dev/sda: major=8, minor=0 -> 0x0800
            assert_eq!(old_encode_dev(8, 0), 0x0800);
        }

        #[test]
        fn test_new_encode_decode_roundtrip() {
            let test_cases = [
                (0, 0),
                (1, 256),        // minor exceeds old format
                (256, 0),        // major exceeds old format
                (256, 256),      // both exceed
                (8, 65536),      // large minor
                (259, 65536),    // virtio-blk style
                (4095, 1048575), // near max (12-bit major, 20-bit minor)
            ];

            for (major, minor) in test_cases {
                let encoded = new_encode_dev(major, minor);
                let (dec_major, dec_minor) = new_decode_dev(encoded);
                assert_eq!(
                    (dec_major, dec_minor),
                    (major, minor),
                    "new format roundtrip failed for ({}, {})",
                    major,
                    minor
                );
            }
        }

        #[test]
        fn test_new_format_also_works_for_small_values() {
            // New format should also correctly handle small values
            let test_cases = [(1, 3), (8, 0), (255, 255)];

            for (major, minor) in test_cases {
                let encoded = new_encode_dev(major, minor);
                let (dec_major, dec_minor) = new_decode_dev(encoded);
                assert_eq!((dec_major, dec_minor), (major, minor));
            }
        }

        #[test]
        fn test_format_discrimination() {
            // When old_valid_dev returns true, old format should be used
            // When old_valid_dev returns false, new format should be used
            // This tests the format selection logic

            // Small device: should use old format
            let (major, minor) = (1, 3);
            assert!(old_valid_dev(major, minor));

            // Large device: must use new format
            let (major, minor) = (8, 256);
            assert!(!old_valid_dev(major, minor));
        }
    }

    // ==================== Inode device methods tests ====================

    mod inode_device {
        use super::*;

        fn create_test_inode() -> Inode {
            Inode::default()
        }

        #[test]
        fn test_is_device() {
            let mut inode = create_test_inode();

            // Regular file
            inode.set_mode(InodeMode::FILE | InodeMode::ALL_RW);
            assert!(!inode.is_device());

            // Directory
            inode.set_mode(InodeMode::DIRECTORY | InodeMode::ALL_RWX);
            assert!(!inode.is_device());

            // Character device
            inode.set_mode(InodeMode::CHARDEV | InodeMode::ALL_RW);
            assert!(inode.is_device());

            // Block device
            inode.set_mode(InodeMode::BLOCKDEV | InodeMode::ALL_RW);
            assert!(inode.is_device());

            // FIFO
            inode.set_mode(InodeMode::FIFO | InodeMode::ALL_RW);
            assert!(!inode.is_device());

            // Socket
            inode.set_mode(InodeMode::SOCKET | InodeMode::ALL_RW);
            assert!(!inode.is_device());

            // Symlink
            inode.set_mode(InodeMode::SOFTLINK | InodeMode::ALL_RWX);
            assert!(!inode.is_device());
        }

        #[test]
        fn test_set_device_old_format() {
            let mut inode = create_test_inode();

            // /dev/null: major=1, minor=3
            inode.set_device(1, 3);

            // Verify i_block[0] is non-zero (old format)
            let block0 = u32::from_le_bytes([
                inode.block[0],
                inode.block[1],
                inode.block[2],
                inode.block[3],
            ]);
            assert_ne!(block0, 0, "Old format should have non-zero i_block[0]");

            // Verify i_block[1] is zero
            let block1 = u32::from_le_bytes([
                inode.block[4],
                inode.block[5],
                inode.block[6],
                inode.block[7],
            ]);
            assert_eq!(block1, 0, "Old format should have zero i_block[1]");

            // Verify roundtrip
            let (major, minor) = inode.device();
            assert_eq!((major, minor), (1, 3));
        }

        #[test]
        fn test_set_device_new_format() {
            let mut inode = create_test_inode();

            // Device with minor=256 (exceeds old format)
            inode.set_device(8, 256);

            // Verify i_block[0] is zero (new format marker)
            let block0 = u32::from_le_bytes([
                inode.block[0],
                inode.block[1],
                inode.block[2],
                inode.block[3],
            ]);
            assert_eq!(block0, 0, "New format should have zero i_block[0]");

            // Verify i_block[1] is non-zero
            let block1 = u32::from_le_bytes([
                inode.block[4],
                inode.block[5],
                inode.block[6],
                inode.block[7],
            ]);
            assert_ne!(block1, 0, "New format should have non-zero i_block[1]");

            // Verify roundtrip
            let (major, minor) = inode.device();
            assert_eq!((major, minor), (8, 256));
        }

        #[test]
        fn test_set_device_clears_block() {
            let mut inode = create_test_inode();

            // Fill block with garbage
            inode.block.fill(0xff);

            // Set device
            inode.set_device(1, 3);

            // Verify rest of block is cleared
            for i in 8..60 {
                assert_eq!(
                    inode.block[i], 0,
                    "block[{}] should be cleared after set_device",
                    i
                );
            }
        }

        #[test]
        fn test_device_roundtrip_various() {
            let mut inode = create_test_inode();

            let test_cases = [
                (1, 3),       // /dev/null (old format)
                (1, 5),       // /dev/zero (old format)
                (4, 64),      // /dev/ttyS0 (old format)
                (8, 0),       // /dev/sda (old format)
                (8, 16),      // /dev/sdb (old format)
                (8, 256),     // minor > 255 (new format)
                (254, 0),     // virtio-blk (old format)
                (259, 0),     // nvme (new format, major > 255)
                (259, 65536), // nvme with large minor (new format)
            ];

            for (major, minor) in test_cases {
                inode.set_device(major, minor);
                let (got_major, got_minor) = inode.device();
                assert_eq!(
                    (got_major, got_minor),
                    (major, minor),
                    "Device roundtrip failed for ({}, {})",
                    major,
                    minor
                );
            }
        }

        #[test]
        fn test_device_vs_extent_exclusivity() {
            let mut inode = create_test_inode();

            // Set as device
            inode.set_device(1, 3);
            let device_before = inode.device();

            // Now initialize extent (this would corrupt device data!)
            // This test documents the expected behavior: don't call extent_init on device inodes
            inode.extent_init();

            // After extent_init, device() will return garbage
            // This is expected - device inodes should never have extent_init called
            let device_after = inode.device();

            // The values will differ, demonstrating mutual exclusivity
            // In real usage, we must ensure device inodes never call extent_init
            assert_ne!(
                device_before, device_after,
                "extent_init should corrupt device data (this is expected)"
            );
        }
    }

    // ==================== FileAttr tests ====================

    mod file_attr {
        use super::*;

        #[test]
        fn test_file_attr_rdev_field() {
            let attr = FileAttr {
                ino: 123,
                size: 0,
                atime: InodeTime::default(),
                mtime: InodeTime::default(),
                ctime: InodeTime::default(),
                crtime: InodeTime::default(),
                blocks: 0,
                ftype: FileType::CharacterDev,
                perm: InodeMode::ALL_RW,
                links: 1,
                uid: 0,
                gid: 0,
                rdev: (1, 3), // /dev/null
            };

            assert_eq!(attr.rdev, (1, 3));
            assert_eq!(attr.ftype, FileType::CharacterDev);
        }

        #[test]
        fn test_file_attr_rdev_default_for_regular() {
            let attr = FileAttr {
                ino: 456,
                size: 1024,
                atime: InodeTime::default(),
                mtime: InodeTime::default(),
                ctime: InodeTime::default(),
                crtime: InodeTime::default(),
                blocks: 2,
                ftype: FileType::RegularFile,
                perm: InodeMode::ALL_RW,
                links: 1,
                uid: 0,
                gid: 0,
                rdev: (0, 0), // Not a device
            };

            assert_eq!(attr.rdev, (0, 0));
            assert_eq!(attr.ftype, FileType::RegularFile);
        }
    }

    // ==================== Linux compatibility tests ====================

    mod linux_compat {
        use super::device::*;

        /// Test values known from Linux systems
        #[test]
        fn test_linux_known_devices() {
            // These are actual device numbers from a typical Linux system
            let devices = [
                ("null", 1, 3),
                ("zero", 1, 5),
                ("full", 1, 7),
                ("random", 1, 8),
                ("urandom", 1, 9),
                ("tty", 5, 0),
                ("console", 5, 1),
                ("sda", 8, 0),
                ("sda1", 8, 1),
                ("sdb", 8, 16),
                ("loop0", 7, 0),
                ("loop1", 7, 1),
            ];

            for (name, major, minor) in devices {
                // All these fit in old format
                assert!(
                    old_valid_dev(major, minor),
                    "{} should fit in old format",
                    name
                );

                // Roundtrip test
                let encoded = old_encode_dev(major, minor);
                let (dec_maj, dec_min) = old_decode_dev(encoded);
                assert_eq!(
                    (dec_maj, dec_min),
                    (major, minor),
                    "Roundtrip failed for {}",
                    name
                );
            }
        }

        /// Test encoding matches Linux kernel's new_encode_dev
        #[test]
        fn test_new_encode_matches_linux() {
            // Linux kernel: (minor & 0xff) | (major << 8) | ((minor & ~0xff) << 12)
            // Test with known values

            // major=1, minor=256
            // Linux: (256 & 0xff) | (1 << 8) | ((256 & ~0xff) << 12)
            //      = 0 | 0x100 | (0x100 << 12)
            //      = 0x100 | 0x100000
            //      = 0x100100
            let encoded = new_encode_dev(1, 256);
            assert_eq!(encoded, 0x100100);

            // major=259, minor=0
            // Linux: (0 & 0xff) | (259 << 8) | ((0 & ~0xff) << 12)
            //      = 0 | 0x10300 | 0
            //      = 0x10300
            let encoded = new_encode_dev(259, 0);
            assert_eq!(encoded, 0x10300);
        }
    }
}
