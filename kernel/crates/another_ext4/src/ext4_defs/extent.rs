//! The Defination of Ext4 Extent (Header, Index)
//!
//! Extents are arranged as a tree. Each node of the tree begins with a struct
//! [`ExtentHeader`].
//!
//! If the node is an interior node (eh.depth > 0), the header is followed by
//! eh.entries_count instances of struct [`ExtentIndex`]; each of these index
//! entries points to a block containing more nodes in the extent tree.
//!
//! If the node is a leaf node (eh.depth == 0), then the header is followed by
//! eh.entries_count instances of struct [`Extent`]; these instances point
//! to the file's data blocks. The root node of the extent tree is stored in
//! inode.i_block, which allows for the first four extents to be recorded without
//! the use of extra metadata blocks.

use super::crc::crc32;
use super::MetadataChecksumSeed;
use crate::constants::BLOCK_SIZE;
use crate::prelude::*;

/// Compute the CRC32C checksum for an extent block (non-root node).
///
/// Linux formula: `crc32c(csum_seed, eh_data[0..tail_offset])`
/// where `csum_seed = crc32c(crc32c(uuid_seed, inum_le), igen_le)`
/// and `tail_offset = sizeof(header) + sizeof(extent) * eh_max`.
///
/// For a 4096-byte block: tail is the last 4 bytes.
pub fn extent_block_checksum(
    seed: MetadataChecksumSeed,
    ino: u32,
    ino_gen: u32,
    block: &[u8],
) -> u32 {
    let csum = seed.crc32c(&ino.to_le_bytes());
    let csum = crc32(csum, &ino_gen.to_le_bytes());

    let tail_offset = BLOCK_SIZE - core::mem::size_of::<ExtentTail>();
    crc32(csum, &block[..tail_offset])
}

/// The extent tail structure, stored at the end of each extent block.
#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct ExtentTail {
    pub checksum: u32,
}

// Extent nodes may start at any byte offset. Keep the on-disk records
// byte-aligned and access their integer fields by value.
#[derive(Debug, Default, Clone, Copy)]
#[repr(C, packed)]
pub struct ExtentHeader {
    /// Magic number, 0xF30A.
    magic: u16,

    /// Number of valid entries following the header.
    entries_count: u16,

    /// Maximum number of entries that could follow the header.
    max_entries_count: u16,

    /// Depth of this extent node in the extent tree.
    /// 0 = this extent node points to data blocks;
    /// otherwise, this extent node points to other extent nodes.
    /// The extent tree can be at most 5 levels deep:
    /// a logical block number can be at most 2^32,
    /// and the smallest n that satisfies 4*(((blocksize - 12)/12)^n) >= 2^32 is 5.
    depth: u16,

    /// Generation of the tree. (Used by Lustre, but not standard ext4).
    generation: u32,
}

impl ExtentHeader {
    const EXTENT_MAGIC: u16 = 0xF30A;

    pub fn new(entries_count: u16, max_entries_count: u16, depth: u16, generation: u32) -> Self {
        Self {
            magic: Self::EXTENT_MAGIC,
            entries_count,
            max_entries_count,
            depth,
            generation,
        }
    }

    /// 获取extent header的条目数
    pub fn entries_count(&self) -> u16 {
        self.entries_count
    }

    /// Check extent header magic number.
    pub fn check_magic(&self) -> bool {
        self.magic == Self::EXTENT_MAGIC
    }

    /// 设置extent header的条目数
    pub fn set_entries_count(&mut self, count: u16) {
        self.entries_count = count;
    }

    /// 获取extent header的最大条目数
    pub fn max_entries_count(&self) -> u16 {
        self.max_entries_count
    }

    /// 获取extent header的深度
    pub fn depth(&self) -> u16 {
        self.depth
    }

    /// 设置extent header的深度
    pub fn set_depth(&mut self, depth: u16) {
        self.depth = depth;
    }

    /// 获取extent header的生成号
    pub fn generation(&self) -> u32 {
        self.generation
    }

    /// 设置extent header的生成号
    pub fn set_generation(&mut self, generation: u32) {
        self.generation = generation;
    }
}

#[derive(Debug, Default, Clone, Copy)]
#[repr(C, packed)]
pub struct ExtentIndex {
    /// This index node covers file blocks from ‘block’ onward.
    pub first_block: u32,

    /// Lower 32-bits of the block number of the extent node that is
    /// the next level lower in the tree. The tree node pointed to
    /// can be either another internal node or a leaf node, described below.
    pub leaf_lo: u32,

    /// Upper 16-bits of the previous field.
    pub leaf_hi: u16,

    pub padding: u16,
}

impl ExtentIndex {
    /// Create a new extent index with the start logic block number and
    /// the physical block number of the child node
    pub fn new(first_block: LBlockId, leaf: PBlockId) -> Self {
        Self {
            first_block,
            leaf_lo: leaf as u32,
            leaf_hi: (leaf >> 32) as u16,
            padding: 0,
        }
    }

    /// The start logic block number that this extent index covers
    pub fn start_lblock(&self) -> LBlockId {
        self.first_block
    }

    /// The physical block number of the extent node that is the next level lower in the tree
    pub fn leaf(&self) -> PBlockId {
        ((self.leaf_hi as PBlockId) << 32) | self.leaf_lo as PBlockId
    }
}

#[derive(Debug, Default, Clone, Copy)]
#[repr(C, packed)]
pub struct Extent {
    /// First file block number that this extent covers.
    first_block: u32,

    /// Number of blocks covered by extent.
    /// If the value of this field is <= 32768, the extent is initialized.
    /// If the value of the field is > 32768, the extent is uninitialized
    /// and the actual extent length is ee_len - 32768.
    /// Therefore, the maximum length of a initialized extent is 32768 blocks,
    /// and the maximum length of an uninitialized extent is 32767.
    block_count: u16,

    /// Upper 16-bits of the block number to which this extent points.
    start_hi: u16,

    /// Lower 32-bits of the block number to which this extent points.
    start_lo: u32,
}

impl Extent {
    /// Extent with `block_count` greater than 32768 is considered unwritten.
    const INIT_MAX_LEN: u16 = 32768;

    /// Create a new extent with start logic block number, start physical block number, and block count
    pub fn new(start_lblock: LBlockId, start_pblock: PBlockId, block_count: u16) -> Self {
        Self {
            first_block: start_lblock,
            block_count,
            start_hi: (start_pblock >> 32) as u16,
            start_lo: start_pblock as u32,
        }
    }

    /// The start logic block number that this extent covers
    pub fn start_lblock(&self) -> LBlockId {
        self.first_block
    }

    /// Set the start logic block number that this extent covers
    pub fn set_start_lblock(&mut self, start_lblock: LBlockId) {
        self.first_block = start_lblock;
    }

    /// The start physical block number to which this extent points
    pub fn start_pblock(&self) -> PBlockId {
        self.start_lo as PBlockId | ((self.start_hi as PBlockId) << 32)
    }

    /// Set the start physical block number to which this extent points
    pub fn set_start_pblock(&mut self, start_pblock: PBlockId) {
        self.start_hi = (start_pblock >> 32) as u16;
        self.start_lo = start_pblock as u32;
    }

    /// The actual number of blocks covered by this extent
    pub fn block_count(&self) -> LBlockId {
        (if self.block_count <= Self::INIT_MAX_LEN {
            self.block_count
        } else {
            self.block_count - Self::INIT_MAX_LEN
        }) as LBlockId
    }

    /// Set the number of blocks covered by this extent
    pub fn set_block_count(&mut self, block_count: LBlockId) {
        let unwritten = self.is_unwritten();
        self.block_count = block_count as u16;
        if unwritten {
            self.block_count |= Self::INIT_MAX_LEN;
        }
    }

    /// Check if the extent is unwritten
    pub fn is_unwritten(&self) -> bool {
        self.block_count > Self::INIT_MAX_LEN
    }

    /// Mark the extent as unwritten
    pub fn mark_unwritten(&mut self) {
        self.block_count |= Self::INIT_MAX_LEN;
    }

    /// Check whether the `ex2` extent can be appended to the `ex1` extent
    pub fn can_append(ex1: &Extent, ex2: &Extent) -> bool {
        if ex1.is_unwritten() != ex2.is_unwritten()
            || ex1.block_count() == 0
            || ex2.block_count() == 0
        {
            return false;
        }
        let Some(count) = ex1.block_count().checked_add(ex2.block_count()) else {
            return false;
        };
        let max = Self::INIT_MAX_LEN as LBlockId - u32::from(ex1.is_unwritten());
        count <= max
            && ex1.start_lblock().checked_add(ex1.block_count()) == Some(ex2.start_lblock())
            && ex1.start_lblock().checked_add(count).is_some()
            && ex1.start_pblock().checked_add(ex1.block_count() as u64) == Some(ex2.start_pblock())
            && ex1
                .start_pblock()
                .checked_add(count as u64)
                .is_some_and(|end| end <= 1 << 48)
    }
}

/// When only `first_block` field in `Extent` and `ExtentIndex` are used, they can
/// both be interpreted as the common type `FakeExtent`. This provides convenience
/// to some tree operations.
#[derive(Debug, Clone, Copy)]
#[repr(C, packed)]
pub struct FakeExtent {
    /// The `first_block` field in `Extent` and `ExtentIndex`
    first_block: u32,
    /// Ignored field, should not be accessed
    protected: [u8; 8],
}

impl From<Extent> for FakeExtent {
    fn from(extent: Extent) -> Self {
        unsafe { mem::transmute(extent) }
    }
}

impl From<ExtentIndex> for FakeExtent {
    fn from(extent_index: ExtentIndex) -> Self {
        unsafe { mem::transmute(extent_index) }
    }
}

// Each entry view covers one complete on-disk slot. Derive it from the
// backing slice, not from a reference whose bounds end at the header.
const ENTRY_SIZE: usize = size_of::<Extent>();
const _: () = {
    assert!(size_of::<ExtentHeader>() == 12);
    assert!(ENTRY_SIZE == 12);
    assert!(size_of::<ExtentIndex>() == ENTRY_SIZE);
    assert!(size_of::<FakeExtent>() == ENTRY_SIZE);
};

fn entry_bytes(raw: &[u8], pos: usize) -> &[u8; ENTRY_SIZE] {
    &raw[size_of::<ExtentHeader>()..].as_chunks::<ENTRY_SIZE>().0[pos]
}

fn entry_bytes_mut(raw: &mut [u8], pos: usize) -> &mut [u8; ENTRY_SIZE] {
    &mut raw[size_of::<ExtentHeader>()..]
        .as_chunks_mut::<ENTRY_SIZE>()
        .0[pos]
}

/// Interpret an immutable byte slice as an extent node. Provide methods to
/// access the extent header and the following extents or extent indices.
///
/// The underlying `raw_data` could be of `[u32;15]` (root node) or a
/// data block `[u8;BLOCK_SIZE]` (other node).
pub struct ExtentNode<'a> {
    raw_data: &'a [u8],
}

impl<'a> ExtentNode<'a> {
    /// Interpret a byte slice as an extent node
    pub fn from_bytes(raw_data: &'a [u8]) -> Self {
        assert!(raw_data.len() >= size_of::<ExtentHeader>());
        Self { raw_data }
    }

    /// Get an immutable reference to the extent header.
    pub fn header(&self) -> &'a ExtentHeader {
        // SAFETY: from_bytes guarantees a full header. All bit patterns are valid.
        unsafe { &*self.raw_data.as_ptr().cast::<ExtentHeader>() }
    }

    pub fn entry_capacity(&self) -> usize {
        Self::entry_capacity_for(self.raw_data.len())
    }

    pub(crate) const fn entry_capacity_for(node_size: usize) -> usize {
        (node_size - size_of::<ExtentHeader>()) / size_of::<Extent>()
    }

    /// Get an immutable reference to the extent at a given position.
    pub fn extent_at(&self, pos: usize) -> &'a Extent {
        let bytes = entry_bytes(self.raw_data, pos);
        // SAFETY: Extent is byte-aligned, fills one slot and accepts any bit pattern.
        unsafe { &*bytes.as_ptr().cast::<Extent>() }
    }

    /// Get an immutable reference to the extent index at a given position.
    pub fn extent_index_at(&self, pos: usize) -> &'a ExtentIndex {
        let bytes = entry_bytes(self.raw_data, pos);
        // SAFETY: ExtentIndex is byte-aligned, fills one slot and accepts any bit pattern.
        unsafe { &*bytes.as_ptr().cast::<ExtentIndex>() }
    }

    /// Find the extent that covers the given logical block number.
    ///
    /// Return `Ok(index)` if found, and `eh.extent_at(index)` is the extent that covers
    /// the given logical block number. Return `Err(index)` if not found, and `index` is the
    /// position where the new extent should be inserted.
    pub fn search_extent(&self, lblock: LBlockId) -> core::result::Result<usize, usize> {
        // debug!("Search extent: {}", lblock);
        let mut i = 0;
        while i < self.header().entries_count as usize {
            let extent = self.extent_at(i);
            if extent.start_lblock() <= lblock {
                if extent.start_lblock() + (extent.block_count() as LBlockId) > lblock {
                    let res = if extent.is_unwritten() { Err(i) } else { Ok(i) };
                    // debug!("Search res: {:?}", res);
                    return res;
                }
                i += 1;
            } else {
                break;
            }
        }

        // debug!("Search res: {:?}", res);
        Err(i)
    }

    /// Find physical coverage, including unwritten extents. Unlike read lookup,
    /// an unwritten extent owns blocks and must not be treated as an empty slot.
    /// The caller validates the node's ordering and extent lengths first.
    pub fn search_allocated_extent(&self, lblock: LBlockId) -> core::result::Result<usize, usize> {
        for index in 0..self.header().entries_count() as usize {
            let extent = self.extent_at(index);
            let Some(offset) = lblock.checked_sub(extent.start_lblock()) else {
                return Err(index);
            };
            if offset < extent.block_count() {
                return Ok(index);
            }
        }
        Err(self.header().entries_count() as usize)
    }

    /// Find the extent index that covers the given logical block number. The extent index
    /// gives the next lower node to search.
    ///
    /// Return `Ok(index)` if found, and `eh.extent_index_at(index)` is the target extent index.
    /// Return `Err(index)` if not found, and `index` is the position where the new extent index
    /// should be inserted.
    pub fn search_extent_index(&self, lblock: LBlockId) -> core::result::Result<usize, usize> {
        // debug!("Search extent index: {}", lblock);
        if self.header().entries_count == 0 {
            return Err(0);
        }
        let mut i = 0;
        while i < self.header().entries_count as usize {
            let extent_index = self.extent_index_at(i);
            if extent_index.start_lblock() > lblock {
                break;
            }
            i += 1;
        }

        if i == 0 {
            Err(0)
        } else {
            Ok(i - 1)
        }
    }

    pub fn print(&self) {
        debug!("Extent header {:?}", self.header());
        let mut i = 0;
        while i < self.header().entries_count() as usize {
            if self.header().depth == 0 {
                let ext = self.extent_at(i);
                debug!(
                    "extent[{}] start_lblock={}, start_pblock={}, len={}",
                    i,
                    ext.start_lblock(),
                    ext.start_pblock(),
                    ext.block_count()
                );
            } else {
                let ext_idx = self.extent_index_at(i);
                debug!(
                    "extent_index[{}] start_lblock={}, leaf={}",
                    i,
                    ext_idx.start_lblock(),
                    ext_idx.leaf()
                )
            }
            i += 1;
        }
    }
}

/// Interpret a mutable byte slice as an extent node. Provide methods to
/// modify the extent header and the following extents or extent indices.
///
/// The underlying `raw_data` could be of `[u8;15]` (root node) or a
/// data block `[u8;BLOCK_SIZE]` (other node).
pub struct ExtentNodeMut<'a> {
    raw_data: &'a mut [u8],
}

impl<'a> ExtentNodeMut<'a> {
    /// Interpret a byte slice as an extent node
    pub fn from_bytes(raw_data: &'a mut [u8]) -> Self {
        assert!(raw_data.len() >= size_of::<ExtentHeader>());
        Self { raw_data }
    }

    /// Interpret self as immutable extent node
    pub fn as_immut(&self) -> ExtentNode<'_> {
        ExtentNode {
            raw_data: self.raw_data,
        }
    }

    /// Get an immutable reference to the extent header.
    pub fn header(&self) -> &ExtentHeader {
        self.as_immut().header()
    }

    /// Get a mutable reference to the extent header
    pub fn header_mut(&mut self) -> &mut ExtentHeader {
        // SAFETY: the slice exclusively owns a full, byte-aligned header.
        unsafe { &mut *self.raw_data.as_mut_ptr().cast::<ExtentHeader>() }
    }

    /// Get an immutable reference to the extent at a given position.
    pub fn extent_at(&self, pos: usize) -> &Extent {
        self.as_immut().extent_at(pos)
    }

    /// Get a mutable reference to the extent at a given position
    pub fn extent_mut_at(&mut self, pos: usize) -> &mut Extent {
        let bytes = entry_bytes_mut(self.raw_data, pos);
        // SAFETY: Extent is byte-aligned, fills one slot and accepts any bit pattern.
        unsafe { &mut *bytes.as_mut_ptr().cast::<Extent>() }
    }

    /// Get an immutable reference to the extent pos at a given position
    pub fn extent_index_at(&self, pos: usize) -> &ExtentIndex {
        self.as_immut().extent_index_at(pos)
    }

    /// Get a mutable reference to the extent pos at a given position
    pub fn extent_index_mut_at(&mut self, pos: usize) -> &mut ExtentIndex {
        let bytes = entry_bytes_mut(self.raw_data, pos);
        // SAFETY: ExtentIndex is byte-aligned, fills one slot and accepts any bit pattern.
        unsafe { &mut *bytes.as_mut_ptr().cast::<ExtentIndex>() }
    }

    /// Get an immutable reference to the extent or extent index at a given position,
    /// ignore the detailed type information
    pub fn fake_extent_at(&self, pos: usize) -> &FakeExtent {
        let bytes = entry_bytes(self.raw_data, pos);
        // SAFETY: FakeExtent is byte-aligned, fills one slot and accepts any bit pattern.
        unsafe { &*bytes.as_ptr().cast::<FakeExtent>() }
    }

    /// Get a mutable reference to the extent or extent index at a given position,
    /// ignore the detailed type information
    pub fn fake_extent_mut_at(&mut self, pos: usize) -> &mut FakeExtent {
        let bytes = entry_bytes_mut(self.raw_data, pos);
        // SAFETY: FakeExtent is byte-aligned, fills one slot and accepts any bit pattern.
        unsafe { &mut *bytes.as_mut_ptr().cast::<FakeExtent>() }
    }

    /// Remove the last entry from this node.
    ///
    /// Extent nodes are packed arrays.  Decreasing `eh_entries` is sufficient:
    /// bytes beyond the new entry count are not part of the tree and are
    /// deliberately left untouched, matching ext4's on-disk convention.
    pub fn remove_last_entry(&mut self) -> bool {
        let entries = self.header().entries_count();
        if entries == 0 {
            return false;
        }
        self.header_mut().set_entries_count(entries - 1);
        true
    }

    /// Initialize the extent node
    pub fn init(&mut self, depth: u16, generation: u32) {
        let max_entries_count = ExtentNode::entry_capacity_for(self.raw_data.len());
        *self.header_mut() = ExtentHeader::new(0, max_entries_count as u16, depth, generation);
    }

    /// Insert a new extent into current node.
    ///
    /// Return `Ok(())` if the insertion is successful. Return `Err(extents)` if
    /// the insertion failed and `extents` is a vector of split extents, which
    /// should be inserted into a new node.
    ///
    /// This function requires this extent node to be a leaf node.
    pub fn insert_extent(
        &mut self,
        extent: &Extent,
        pos: usize,
    ) -> core::result::Result<(), Vec<FakeExtent>> {
        // Only check for unwritten extent if pos is within current entries
        if pos < self.header().entries_count() as usize && self.extent_at(pos).is_unwritten() {
            // The position has an uninitialized extent
            *self.extent_mut_at(pos) = *extent;
            return Ok(());
        }
        // The position has a valid extent or is at the end
        if self.header().entries_count() < self.header().max_entries_count() {
            return self.insert_extent_preserving(extent, pos);
        }
        // The extent node is full
        // There may be some unwritten extents, we could find the first
        // unwritten extent and adjust the extents.
        let mut unwritten = None;
        for i in 0..self.header().entries_count() as usize {
            if self.extent_at(i).is_unwritten() {
                unwritten = Some(i);
                break;
            }
        }
        if let Some(unwritten) = unwritten {
            // There is an uninitialized extent, we could adjust the extents.
            if unwritten < pos {
                // Move the extents from `unwritten` to `pos`
                let mut i = unwritten;
                while i < pos {
                    *self.extent_mut_at(i) = *self.extent_at(i + 1);
                    i += 1;
                }
            } else {
                // Move the extents from `pos` to `unwritten`
                let mut i = unwritten;
                while i > pos {
                    *self.extent_mut_at(i) = *self.extent_at(i - 1);
                    i -= 1;
                }
            }
            *self.extent_mut_at(pos) = *extent;
            return Ok(());
        }
        self.insert_extent_preserving(extent, pos)
    }

    /// Insert at a validated, non-overlapping leaf position without replacing
    /// any allocation (including unwritten extents). A full node returns its
    /// right half using the same split contract as `insert_extent`.
    pub fn insert_extent_preserving(
        &mut self,
        extent: &Extent,
        pos: usize,
    ) -> core::result::Result<(), Vec<FakeExtent>> {
        if self.header().entries_count() < self.header().max_entries_count() {
            let mut index = self.header().entries_count() as usize;
            while index > pos {
                *self.extent_mut_at(index) = *self.extent_at(index - 1);
                index -= 1;
            }
            *self.extent_mut_at(pos) = *extent;
            self.header_mut().entries_count += 1;
            return Ok(());
        }
        // All physical mappings remain valid, even when they read as zeros.
        // Split the node, return the extents in the right half
        let mut split = Vec::new();
        let mid = self.header().entries_count() as usize * 2 / 3;
        // If `pos` is on the right side, insert it to `split`
        for i in mid..self.header().entries_count() as usize {
            if i == pos {
                split.push((*extent).into());
            }
            split.push(*self.fake_extent_at(i));
        }
        if pos == self.header().entries_count() as usize {
            split.push((*extent).into());
        }
        // Update header
        self.header_mut().entries_count = mid as u16;
        // If `pos` is on the left side, insert it
        if pos < mid {
            self.insert_extent_preserving(extent, pos)
                .expect("Must Succeed");
        }
        // Return the right half
        Err(split)
    }

    /// Insert a new extent index into current node.
    ///
    /// Return `Ok(())` if the insertion is successful. Return `Err(extent_indexs)` if
    /// the insertion failed and `extent_indexs` is a vector of split extent indexs,
    /// which should be inserted into a new node.
    ///
    /// This function requires this extent node to be a inner node.
    pub fn insert_extent_index(
        &mut self,
        extent_index: &ExtentIndex,
        pos: usize,
    ) -> core::result::Result<(), Vec<FakeExtent>> {
        if self.header().entries_count() < self.header().max_entries_count() {
            // The extent node is not full
            // Insert the extent index and move the following extent indexs
            let mut i = self.header().entries_count() as usize;
            while i > pos {
                *self.extent_index_mut_at(i) = *self.extent_index_at(i - 1);
                i -= 1;
            }
            *self.extent_index_mut_at(pos) = *extent_index;
            self.header_mut().entries_count += 1;
            return Ok(());
        }
        // The extent node is full
        // Split the node, return the extent indexs in the right half
        let mut split = Vec::<FakeExtent>::new();
        let mid = self.header().entries_count() as usize * 2 / 3;
        // If `pos` is on the right side, insert it to `split`
        for i in mid..self.header().entries_count() as usize {
            if i == pos {
                split.push((*extent_index).into());
            }
            split.push(*self.fake_extent_at(i));
        }
        if pos == self.header().entries_count() as usize {
            split.push((*extent_index).into());
        }
        // Update header
        self.header_mut().entries_count = mid as u16;
        // If `pos` is on the left side, insert it
        if pos < mid {
            self.insert_extent_index(extent_index, pos)
                .expect("Must Succeed");
        }
        // Return the right half
        Err(split)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unaligned_extent_nodes_round_trip_leaf_and_index_entries() {
        #[repr(align(4))]
        struct Buffer([u8; 62]);

        let mut buf = Buffer([0xab; 62]);
        // Start one byte past a known aligned address, even under Miri.
        let raw = &mut buf.0[1..61];
        let mut leaf = ExtentNodeMut::from_bytes(raw);
        leaf.init(0, 42);
        leaf.insert_extent(&Extent::new(3, 0x1234_5678_9abc, 2), 0)
            .unwrap();
        leaf.insert_extent(&Extent::new(1, 100, 1), 0).unwrap();
        let view = leaf.as_immut();
        assert!(view.header().check_magic());
        assert_eq!(view.header().generation(), 42);
        assert_eq!(view.header().max_entries_count(), 4);
        assert_eq!(view.extent_at(1).start_pblock(), 0x1234_5678_9abc);
        assert_eq!(view.extent_at(1).block_count(), 2);

        let mut parent = ExtentNodeMut::from_bytes(raw);
        parent.init(1, 0);
        parent
            .insert_extent_index(&ExtentIndex::new(3, 0xabcd_0123_4567), 0)
            .unwrap();
        *parent.fake_extent_mut_at(1) = *parent.fake_extent_at(0);
        parent.header_mut().set_entries_count(2);
        parent.extent_index_mut_at(1).first_block = 8;
        let view = ExtentNode::from_bytes(raw);
        assert_eq!(view.header().depth(), 1);
        assert_eq!(view.extent_index_at(1).start_lblock(), 8);
        assert_eq!(view.extent_index_at(1).leaf(), 0xabcd_0123_4567);
        assert_eq!((buf.0[0], buf.0[61]), (0xab, 0xab));
    }

    fn unwritten(start: u32, physical: u64, count: u16) -> Extent {
        let mut extent = Extent::new(start, physical, count);
        extent.mark_unwritten();
        extent
    }

    #[test]
    fn allocated_lookup_preserves_unwritten_coverage_and_read_classification() {
        let mut raw = [0u8; 60];
        let mut node = ExtentNodeMut::from_bytes(&mut raw);
        node.init(0, 0);
        node.insert_extent_preserving(&unwritten(10, 100, 3), 0)
            .unwrap();
        node.insert_extent_preserving(&Extent::new(15, 200, 2), 1)
            .unwrap();
        let node = ExtentNode::from_bytes(&raw);
        for block in 10..13 {
            assert_eq!(node.search_allocated_extent(block), Ok(0));
            assert_eq!(node.search_extent(block), Err(0));
        }
        assert_eq!(node.search_allocated_extent(9), Err(0));
        assert_eq!(node.search_allocated_extent(13), Err(1));
        assert_eq!(node.search_allocated_extent(14), Err(1));
        assert_eq!(node.search_allocated_extent(15), Ok(1));
        assert_eq!(node.search_allocated_extent(16), Ok(1));
        assert_eq!(node.search_allocated_extent(17), Err(2));
    }

    #[test]
    fn preserving_insert_keeps_unwritten_entries_before_and_after_position() {
        for position in 0..=2 {
            let mut raw = [0u8; 60];
            let mut node = ExtentNodeMut::from_bytes(&mut raw);
            node.init(0, 0);
            node.insert_extent_preserving(&unwritten(2, 100, 1), 0)
                .unwrap();
            node.insert_extent_preserving(&unwritten(6, 200, 1), 1)
                .unwrap();
            let logical = [0, 4, 8][position];
            node.insert_extent_preserving(&Extent::new(logical, 300, 1), position)
                .unwrap();
            assert_eq!(node.header().entries_count(), 3);
            let entries: Vec<_> = (0..3).map(|i| *node.extent_at(i)).collect();
            assert!(entries
                .windows(2)
                .all(|pair| pair[0].start_lblock() < pair[1].start_lblock()));
            assert_eq!(
                entries
                    .iter()
                    .filter(|extent| extent.is_unwritten())
                    .count(),
                2
            );
            assert!(entries.iter().any(|extent| extent.start_pblock() == 100));
            assert!(entries.iter().any(|extent| extent.start_pblock() == 200));
        }
    }

    #[test]
    fn full_preserving_insert_splits_without_discarding_unwritten_allocations() {
        for position in 0..=4 {
            let mut raw = [0u8; 60];
            let mut node = ExtentNodeMut::from_bytes(&mut raw);
            node.init(0, 0);
            for index in 0..4 {
                node.insert_extent_preserving(
                    &unwritten(2 + index as u32 * 4, 100 + index as u64, 1),
                    index,
                )
                .unwrap();
            }
            let logical = position as u32 * 4;
            let split = node
                .insert_extent_preserving(&Extent::new(logical, 300, 1), position)
                .unwrap_err();
            let mut entries: Vec<Extent> = (0..node.header().entries_count() as usize)
                .map(|index| *node.extent_at(index))
                .collect();
            entries.extend(
                split
                    .into_iter()
                    .map(|entry| unsafe { mem::transmute::<FakeExtent, Extent>(entry) }),
            );
            assert_eq!(entries.len(), 5);
            assert!(entries
                .windows(2)
                .all(|pair| pair[0].start_lblock() < pair[1].start_lblock()));
            assert_eq!(
                entries
                    .iter()
                    .filter(|extent| extent.is_unwritten())
                    .count(),
                4
            );
            for physical in 100..104 {
                assert_eq!(
                    entries
                        .iter()
                        .filter(|extent| extent.start_pblock() == physical)
                        .count(),
                    1
                );
            }
        }
    }

    #[test]
    fn merge_requires_same_state_checked_adjacency_and_state_length_limit() {
        assert!(Extent::can_append(
            &Extent::new(0, 100, 32767),
            &Extent::new(32767, 32867, 1)
        ));
        assert!(!Extent::can_append(
            &Extent::new(0, 100, 32768),
            &Extent::new(32768, 32868, 1)
        ));
        assert!(Extent::can_append(
            &unwritten(0, 100, 32766),
            &unwritten(32766, 32866, 1)
        ));
        assert!(!Extent::can_append(
            &unwritten(0, 100, 32767),
            &unwritten(32767, 32867, 1)
        ));
        assert!(!Extent::can_append(
            &Extent::new(0, 100, 1),
            &unwritten(1, 101, 1)
        ));
        assert!(!Extent::can_append(
            &unwritten(0, 100, 1),
            &Extent::new(1, 101, 1)
        ));
        assert!(!Extent::can_append(
            &Extent::new(0, 100, 1),
            &Extent::new(2, 101, 1)
        ));
        assert!(!Extent::can_append(
            &Extent::new(0, 100, 1),
            &Extent::new(1, 102, 1)
        ));
        assert!(!Extent::can_append(
            &Extent::new(u32::MAX, 100, 1),
            &Extent::new(0, 101, 1)
        ));
        assert!(!Extent::can_append(
            &Extent::new(u32::MAX - 1, 100, 1),
            &Extent::new(u32::MAX, 101, 1)
        ));
        assert!(!Extent::can_append(
            &Extent::new(0, (1 << 48) - 2, 1),
            &Extent::new(1, (1 << 48) - 1, 2)
        ));
        assert!(!Extent::can_append(
            &Extent::new(0, 100, 0),
            &Extent::new(0, 100, 1)
        ));
    }

    #[test]
    fn extent_header_magic_check_works() {
        let mut header = ExtentHeader::new(0, 0, 0, 0);
        assert!(header.check_magic());
        header.magic = 0;
        assert!(!header.check_magic());
    }

    #[test]
    fn insert_extent_preserves_entries_after_insert_pos() {
        let mut raw = [0u8; 60];
        let mut node = ExtentNodeMut::from_bytes(&mut raw);
        node.init(0, 0);
        node.insert_extent(&Extent::new(0, 100, 1), 0).unwrap();
        node.insert_extent(&Extent::new(2, 200, 1), 1).unwrap();
        node.insert_extent(&Extent::new(1, 150, 1), 1).unwrap();

        assert_eq!(node.header().entries_count(), 3);
        assert_eq!(node.extent_at(0).start_lblock(), 0);
        assert_eq!(node.extent_at(1).start_lblock(), 1);
        assert_eq!(node.extent_at(2).start_lblock(), 2);
        assert_eq!(node.extent_at(2).start_pblock(), 200);
    }

    #[test]
    fn insert_extent_index_preserves_entries_after_insert_pos() {
        let mut raw = [0u8; 60];
        let mut node = ExtentNodeMut::from_bytes(&mut raw);
        node.init(1, 0);
        node.insert_extent_index(&ExtentIndex::new(0, 100), 0)
            .unwrap();
        node.insert_extent_index(&ExtentIndex::new(2, 200), 1)
            .unwrap();
        node.insert_extent_index(&ExtentIndex::new(1, 150), 1)
            .unwrap();

        assert_eq!(node.header().entries_count(), 3);
        assert_eq!(node.extent_index_at(0).start_lblock(), 0);
        assert_eq!(node.extent_index_at(1).start_lblock(), 1);
        assert_eq!(node.extent_index_at(2).start_lblock(), 2);
        assert_eq!(node.extent_index_at(2).leaf(), 200);
    }

    #[test]
    fn search_extent_index_empty_node_returns_err_zero() {
        let mut raw = [0u8; 60];
        let mut node_mut = ExtentNodeMut::from_bytes(&mut raw);
        node_mut.init(1, 0);
        let node = ExtentNode::from_bytes(&raw);
        assert_eq!(node.search_extent_index(0), Err(0));
    }
}
