use core::mem::offset_of;
#[cfg(not(test))]
use core::ptr::addr_of_mut;

#[cfg(not(test))]
use super::mmu::invalidate_page;

#[cfg(not(test))]
use super::super::init::pvh::param;
#[cfg(test)]
#[path = "../init/pvh/param.rs"]
mod param;
use param::{E820Type, HvmMemmapTableEntry, HvmModlistEntry, HvmStartInfo};

pub(super) const PAGE_SIZE: usize = 1 << crate::arch::x86_64::paging::PAGE_SHIFT;
pub(super) const GPA_LIMIT: u64 = 1 << crate::arch::x86_64::paging::PHYSICAL_BITS;
const V0_HEADER_SIZE: usize = offset_of!(HvmStartInfo, memmap_paddr);

#[cfg(not(test))]
extern "C" {
    static mut pvm_boot_fixmap_pt: u64;
}

#[cfg(not(test))]
pub(super) fn fixmap_leaf_address() -> u64 {
    addr_of_mut!(pvm_boot_fixmap_pt) as u64
}

pub(super) fn read_start_info(
    gpa: u64,
    mut read: impl FnMut(u64, &mut [u8]) -> Option<()>,
) -> Option<HvmStartInfo> {
    let mut header = [0u8; size_of::<HvmStartInfo>()];
    let (prefix, _) = header.split_at_mut(8);
    read(gpa, prefix)?;
    let magic = u32::from_le_bytes(prefix[..4].try_into().ok()?);
    if magic != HvmStartInfo::XEN_HVM_START_MAGIC_VALUE {
        return None;
    }
    let version = u32::from_le_bytes(prefix[4..].try_into().ok()?);
    let length = if version == 0 {
        V0_HEADER_SIZE
    } else {
        header.len()
    };
    read(gpa.checked_add(8)?, &mut header[8..length])?;
    Some(unsafe { header.as_ptr().cast::<HvmStartInfo>().read_unaligned() })
}

pub(super) struct BootMemoryMap<const CAPACITY: usize> {
    entries: [HvmMemmapTableEntry; CAPACITY],
    len: usize,
}

pub(super) fn read_command_line(
    mut gpa: u64,
    output: &mut [u8],
    mut read: impl FnMut(u64, &mut [u8]) -> Option<()>,
) -> Option<usize> {
    if gpa == 0 {
        return Some(0);
    }
    let mut len = 0;
    while len < output.len() {
        let room = PAGE_SIZE - ((gpa as usize) & (PAGE_SIZE - 1));
        let limit = output.len().min(len + room);
        let chunk = &mut output[len..limit];
        read(gpa, chunk)?;
        if let Some(end) = chunk.iter().position(|&byte| byte == 0) {
            let length = len + end;
            core::str::from_utf8(&output[..length]).ok()?;
            return Some(length + 1);
        }
        gpa = gpa.checked_add(chunk.len() as u64)?;
        len = limit;
    }
    None
}

pub(super) fn visit_module_payloads(
    info: &HvmStartInfo,
    maximum: usize,
    mut read: impl FnMut(u64, &mut [u8]) -> Option<()>,
    mut reserve: impl FnMut(u64, u64) -> Option<()>,
) -> Option<u64> {
    const ENTRY_SIZE: usize = size_of::<HvmModlistEntry>();
    let count = info.nr_modules as usize;
    if count == 0 {
        return Some(0);
    }
    let bytes = count.checked_mul(ENTRY_SIZE)? as u64;
    let mut gpa = info.modlist_paddr;
    if gpa == 0 || count > maximum || gpa.checked_add(bytes)? > GPA_LIMIT {
        return None;
    }
    for _ in 0..count {
        let mut record = [0u8; ENTRY_SIZE];
        read(gpa, &mut record)?;
        gpa += ENTRY_SIZE as u64;
        let entry = unsafe { record.as_ptr().cast::<HvmModlistEntry>().read_unaligned() };
        if entry.paddr != 0 && entry.size != 0 {
            reserve(entry.paddr, entry.size)?;
        }
    }
    Some(bytes)
}

impl<const CAPACITY: usize> BootMemoryMap<CAPACITY> {
    pub(super) fn read(
        info: &HvmStartInfo,
        direct_limit: u64,
        mut read: impl FnMut(u64, &mut [u8]) -> Option<()>,
    ) -> Option<Self> {
        const ENTRY_SIZE: usize = size_of::<HvmMemmapTableEntry>();
        let count = info.memmap_entries as usize;
        let mut gpa = info.memmap_paddr;
        if info.version == 0
            || gpa == 0
            || count == 0
            || count > CAPACITY
            || gpa.checked_add(count.checked_mul(ENTRY_SIZE)? as u64)? > GPA_LIMIT
        {
            return None;
        }

        let mut map = Self {
            entries: [HvmMemmapTableEntry::default(); CAPACITY],
            len: 0,
        };
        for _ in 0..count {
            let mut bytes = [0u8; ENTRY_SIZE];
            read(gpa, &mut bytes)?;
            gpa += ENTRY_SIZE as u64;
            let entry = unsafe {
                bytes
                    .as_ptr()
                    .cast::<HvmMemmapTableEntry>()
                    .read_unaligned()
            };
            if entry.size == 0 {
                continue;
            }
            let end = entry.addr.checked_add(entry.size)?;
            if end > GPA_LIMIT || (entry.type_ == E820Type::Ram as u32 && end > direct_limit) {
                return None;
            }
            map.entries[map.len] = entry;
            map.len += 1;
        }
        map.normalize()?;
        let available = map.ram_ranges().next().is_some();
        available.then_some(map)
    }

    pub(super) fn entries(&self) -> &[HvmMemmapTableEntry] {
        &self.entries[..self.len]
    }

    pub(super) fn ram_ranges(&self) -> impl Iterator<Item = core::ops::Range<u64>> + '_ {
        self.entries()
            .iter()
            .filter(|entry| entry.type_ == E820Type::Ram as u32)
            .filter_map(|entry| {
                let start = entry.addr.next_multiple_of(PAGE_SIZE as u64);
                let end = (entry.addr + entry.size) & !(PAGE_SIZE as u64 - 1);
                (start < end).then_some(start..end)
            })
    }

    fn normalize(&mut self) -> Option<()> {
        self.entries[..self.len].sort_unstable_by_key(|entry| entry.addr);
        let mut used = 0;
        for index in 0..self.len {
            let entry = self.entries[index];
            if used != 0 {
                let previous = &mut self.entries[used - 1];
                let end = previous.addr + previous.size;
                if previous.type_ == entry.type_ && entry.addr <= end {
                    previous.size = end.max(entry.addr + entry.size) - previous.addr;
                    continue;
                }
                if entry.addr < end {
                    return None;
                }
            }
            self.entries[used] = entry;
            used += 1;
        }
        self.len = used;
        Some(())
    }
}

fn read_pages(
    mut gpa: u64,
    mut output: &mut [u8],
    mut read_page: impl FnMut(u64, usize, &mut [u8]) -> Option<()>,
) -> Option<()> {
    if gpa.checked_add(output.len() as u64)? > GPA_LIMIT {
        return None;
    }
    while !output.is_empty() {
        let offset = (gpa as usize) & (PAGE_SIZE - 1);
        let length = output.len().min(PAGE_SIZE - offset);
        let (chunk, remaining) = output.split_at_mut(length);
        read_page(gpa - offset as u64, offset, chunk)?;
        gpa += length as u64;
        output = remaining;
    }
    Some(())
}

#[cfg(not(test))]
pub(super) unsafe fn read_phys(fixmap: u64, gpa: u64, output: &mut [u8]) -> Option<()> {
    const READ_ONLY_LEAF: u64 = 1 | (1 << 5) | (1 << 63);
    let leaf = addr_of_mut!(pvm_boot_fixmap_pt);
    if leaf.read_volatile() != 0 {
        return None;
    }
    read_pages(gpa, output, |page, offset, chunk| {
        leaf.write_volatile(page | READ_ONLY_LEAF);
        invalidate_page(fixmap);
        let source = (fixmap as *const u8).wrapping_add(offset);
        for (index, byte) in chunk.iter_mut().enumerate() {
            *byte = source.wrapping_add(index).read_volatile();
        }
        leaf.write_volatile(0);
        invalidate_page(fixmap);
        Some(())
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const DIRECT_LIMIT: u64 = 1 << 30;

    fn store_entry(dst: &mut [u8], addr: u64, size: u64, kind: E820Type) {
        dst[..8].copy_from_slice(&addr.to_le_bytes());
        dst[8..16].copy_from_slice(&size.to_le_bytes());
        dst[16..20].copy_from_slice(&(kind as u32).to_le_bytes());
    }

    fn header(version: u32, map_gpa: u64, count: u32) -> [u8; 56] {
        let mut bytes = [0u8; 56];
        bytes[..4].copy_from_slice(&HvmStartInfo::XEN_HVM_START_MAGIC_VALUE.to_le_bytes());
        bytes[4..8].copy_from_slice(&version.to_le_bytes());
        bytes[40..48].copy_from_slice(&map_gpa.to_le_bytes());
        bytes[48..52].copy_from_slice(&count.to_le_bytes());
        bytes
    }

    #[test]
    fn reads_cross_page_header_and_records_then_normalizes() {
        let mut memory = [0u8; 4 * PAGE_SIZE];
        let handoff = PAGE_SIZE - 4;
        let table = 3 * PAGE_SIZE - 9;
        memory[handoff..handoff + 56].copy_from_slice(&header(2, table as u64, 4));
        store_entry(&mut memory[table..], 0x3000, 0x2000, E820Type::Ram);
        store_entry(
            &mut memory[table + 24..],
            0x5000,
            0x2000,
            E820Type::Reserved,
        );
        store_entry(&mut memory[table + 48..], 0x2000, 0x2000, E820Type::Ram);
        store_entry(&mut memory[table + 72..], 0x8000, 0, E820Type::Ram);

        let mut pages = Vec::new();
        let mut read = |gpa, output: &mut [u8]| {
            read_pages(gpa, output, |page, offset, chunk| {
                assert!(offset + chunk.len() <= PAGE_SIZE);
                pages.push(page as usize / PAGE_SIZE);
                let start = page as usize + offset;
                chunk.copy_from_slice(&memory[start..start + chunk.len()]);
                Some(())
            })
        };
        let info = read_start_info(handoff as u64, &mut read).unwrap();
        let map = BootMemoryMap::<4>::read(&info, DIRECT_LIMIT, &mut read).unwrap();
        assert_eq!(map.entries().len(), 2);
        assert_eq!(
            (map.entries()[0].addr, map.entries()[0].size),
            (0x2000, 0x3000)
        );
        assert_eq!(map.entries()[1].type_, E820Type::Reserved as u32);
        assert_eq!(pages, [0, 1, 1, 2, 3, 3, 3, 3]);
    }

    #[test]
    fn v0_never_reads_the_optional_memory_map_fields() {
        let bytes = header(0, 0xdead, 17);
        let info = read_start_info(0, |gpa, output| {
            let start = gpa as usize;
            output.copy_from_slice(bytes[..V0_HEADER_SIZE].get(start..start + output.len())?);
            Some(())
        })
        .unwrap();
        assert_eq!(info.memmap_entries, 0);
        assert!(BootMemoryMap::<1>::read(&info, DIRECT_LIMIT, |_, _| panic!()).is_none());
    }

    #[test]
    fn command_line_is_bounded_and_reads_no_page_after_the_terminator() {
        let mut output = [0u8; 5];
        let start = PAGE_SIZE as u64 - 2;
        let mut spans = Vec::new();
        let len = read_command_line(start, &mut output, |gpa, chunk| {
            spans.push((gpa, chunk.len()));
            let offset = (gpa - start) as usize;
            chunk.copy_from_slice(&b"abc\0!"[offset..offset + chunk.len()]);
            Some(())
        });
        assert_eq!(len, Some(4));
        assert_eq!(spans, [(start, 2), (start + 2, 3)]);
        assert_eq!(read_command_line(0, &mut output, |_, _| panic!()), Some(0));
        assert!(read_command_line(start, &mut output, |_, chunk| {
            chunk.fill(b'x');
            Some(())
        })
        .is_none());
    }

    #[test]
    fn command_line_checks_utf8_after_assembling_all_pages() {
        let start = PAGE_SIZE as u64 - 1;
        let mut output = [0u8; 4];
        for (source, expected) in [([0xe8, 0xaf, 0x95, 0], Some(4)), ([0xe8, 0xaf, 0, 0], None)] {
            let len = read_command_line(start, &mut output, |gpa, chunk| {
                let offset = (gpa - start) as usize;
                chunk.copy_from_slice(&source[offset..offset + chunk.len()]);
                Some(())
            });
            assert_eq!(len, expected);
            if let Some(len) = len {
                assert_eq!(&output[..len], "试\0".as_bytes());
            }
        }
    }

    #[test]
    fn module_reader_visits_payload_extent_without_reading_payload() {
        let info = HvmStartInfo {
            nr_modules: 2,
            modlist_paddr: 0x1800,
            ..HvmStartInfo::default()
        };
        let mut extents = Vec::new();
        let consumed = visit_module_payloads(
            &info,
            2,
            |gpa, record| {
                assert!((0x1800..0x1840).contains(&gpa));
                if gpa == 0x1800 {
                    record[..8].copy_from_slice(&0x4000u64.to_le_bytes());
                    record[8..16].copy_from_slice(&0x1234u64.to_le_bytes());
                }
                Some(())
            },
            |start, len| {
                extents.push((start, len));
                Some(())
            },
        );
        assert_eq!(consumed, Some(64));
        assert_eq!(extents, [(0x4000, 0x1234)]);
        assert!(visit_module_payloads(&info, 1, |_, _| panic!(), |_, _| panic!()).is_none());
    }

    #[test]
    fn rejects_range_and_capacity_failures_before_reading() {
        for (gpa, count) in [(0, 1), (0x1000, 0), (0x1000, 3), (GPA_LIMIT - 8, 1)] {
            let info = HvmStartInfo {
                version: 1,
                memmap_paddr: gpa,
                memmap_entries: count,
                ..HvmStartInfo::default()
            };
            assert!(BootMemoryMap::<2>::read(&info, DIRECT_LIMIT, |_, _| panic!()).is_none());
        }
        assert!(read_pages(GPA_LIMIT - 1, &mut [0; 2], |_, _, _| panic!()).is_none());
    }

    #[test]
    fn rejects_conflicting_ranges_and_unusable_ram() {
        let info = HvmStartInfo {
            version: 1,
            memmap_paddr: 0x1000,
            memmap_entries: 2,
            ..HvmStartInfo::default()
        };
        for (addr, size, kind) in [
            (0x2000, 0x4000, E820Type::Reserved),
            (u64::MAX - 1, 2, E820Type::Ram),
            (DIRECT_LIMIT - 0x1000, 0x2000, E820Type::Ram),
        ] {
            assert!(
                BootMemoryMap::<2>::read(&info, DIRECT_LIMIT, |gpa, output| {
                    if gpa == info.memmap_paddr {
                        store_entry(output, 0x1000, 0x3000, E820Type::Ram);
                    } else {
                        store_entry(output, addr, size, kind);
                    }
                    Some(())
                })
                .is_none()
            );
        }
        assert!(BootMemoryMap::<2>::read(&info, DIRECT_LIMIT, |_, output| {
            store_entry(output, 0x1001, 0x1000, E820Type::Ram);
            Some(())
        })
        .is_none());
    }
}
