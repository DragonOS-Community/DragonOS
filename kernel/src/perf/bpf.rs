use super::{PerfEventOps, Result};
use crate::arch::MMArch;
use crate::filesystem::page_cache::PageCache;
use crate::filesystem::vfs::{FilePrivateData, FileSystem, IndexNode};
use crate::include::bindings::linux_bpf::{
    perf_event_header, perf_event_mmap_page, perf_event_type,
};
use crate::libs::mutex::{Mutex, MutexGuard};
use crate::libs::spinlock::SpinLock;
use crate::mm::allocator::page_frame::PageFrameCount;
use crate::mm::page::{allocate_registered_intrinsic_unevictable_pages_exact, PageFlags};
use crate::mm::MemoryManagementArch;
use crate::perf::util::PerfProbeArgs;
use alloc::string::String;
use alloc::sync::Arc;
use alloc::vec::Vec;
use core::any::Any;
use core::fmt::Debug;
use core::sync::atomic::{AtomicU64, Ordering};
use system_error::SystemError;
const PAGE_SIZE: usize = MMArch::PAGE_SIZE;
#[derive(Debug)]
pub struct BpfPerfEvent {
    pub(super) inherit: bool,
    /// Serializes mmap backing construction without holding the event's
    /// data-plane spinlock across allocation or zeroing.
    setup_lock: Mutex<()>,
    data: SpinLock<BpfPerfEventData>,
}

#[derive(Debug)]
pub struct BpfPerfEventData {
    enabled: bool,
    mmap_page: RingPage,
    page_cache: Option<Arc<PageCache>>,
    mappings: usize,
    offset: usize,
}

// The event lock serializes producers and pins the mapping. Userspace
// accesses the metadata independently, so never borrow the whole backing.
#[derive(Debug, Default)]
struct RingPage {
    size: usize,
    ptr: usize,
    data_region_size: usize,
    head: usize,
    lost: u64,
}

const _: () = {
    assert!(core::mem::offset_of!(perf_event_mmap_page, data_head) == 1024);
    assert!(core::mem::offset_of!(perf_event_mmap_page, data_tail) == 1032);
    assert!(size_of::<LostSamples>() == 24);
    assert!(size_of::<SampleHeader>() == 12);
};

impl RingPage {
    /// # Safety
    /// The caller provides a private, page-aligned contiguous allocation
    /// and keeps it alive until the ring is detached under the event lock.
    unsafe fn init(start: usize, size: usize) -> Self {
        let metadata = &mut *(start as *mut perf_event_mmap_page);
        metadata.data_offset = PAGE_SIZE as u64;
        metadata.data_size = (size - PAGE_SIZE) as u64;
        metadata.data_tail = 0;
        metadata.data_head = 0;
        Self {
            size,
            ptr: start,
            data_region_size: size - PAGE_SIZE,
            ..Self::default()
        }
    }

    fn tail(&self) -> usize {
        // SAFETY: the active mapping is page aligned and the ABI guarantees
        // aligned 64-bit cursors. Acquire before reusing consumed bytes.
        unsafe {
            let metadata = self.ptr as *mut perf_event_mmap_page;
            AtomicU64::from_ptr(&raw mut (*metadata).data_tail).load(Ordering::Acquire) as usize
        }
    }

    fn readable(&self) -> bool {
        self.size != 0 && self.head != self.tail()
    }

    fn write_event(&mut self, data: &[u8]) -> Result<()> {
        if self.size == 0 {
            return Err(SystemError::ENOSPC);
        }
        let tail = self.tail();
        let before = self.head;
        if self.lost != 0 {
            if let Some(size) = self.record_size(tail, size_of::<LostSamples>()) {
                let lost = LostSamples {
                    header: perf_event_header {
                        type_: perf_event_type::PERF_RECORD_LOST as u32,
                        misc: 0,
                        size,
                    },
                    id: 0,
                    count: self.lost,
                };
                self.append(lost.as_bytes(), &[], size);
                self.lost = 0;
            }
        }
        let len = size_of::<SampleHeader>().saturating_add(data.len());
        if let Some(size) = self.record_size(tail, len) {
            let sample = SampleHeader {
                header: perf_event_header {
                    type_: perf_event_type::PERF_RECORD_SAMPLE as u32,
                    misc: 0,
                    size,
                },
                size: data.len() as u32,
            };
            self.append(sample.as_bytes(), data, size);
        } else {
            self.lost = self.lost.saturating_add(1);
        }
        if self.head != before {
            // SAFETY: same alignment and lifetime as tail(). Publish only
            // after completing all record bytes, including wrap padding.
            unsafe {
                let metadata = self.ptr as *mut perf_event_mmap_page;
                AtomicU64::from_ptr(&raw mut (*metadata).data_head)
                    .store(self.head as u64, Ordering::Release);
            }
        }
        Ok(())
    }

    fn record_size(&self, tail: usize, len: usize) -> Option<u16> {
        let available = self
            .data_region_size
            .checked_sub(self.head.wrapping_sub(tail))?;
        let end = self.head.wrapping_add(len) & (self.data_region_size - 1);
        let remaining = self.data_region_size - end;
        // Keep the next perf header contiguous, counting padding against
        // both the advertised record length and the available space.
        let size = if remaining < size_of::<perf_event_header>() {
            len.checked_add(remaining)?
        } else {
            len
        };
        u16::try_from(size).ok().filter(|_| size <= available)
    }

    fn append(&mut self, header: &[u8], data: &[u8], size: u16) {
        self.write_bytes(header);
        self.write_bytes(data);
        let padding = size as usize - header.len() - data.len();
        self.write_bytes(&[0; size_of::<perf_event_header>()][..padding]);
    }

    fn write_bytes(&mut self, bytes: &[u8]) {
        let start = self.head & (self.data_region_size - 1);
        let (first, second) = bytes.split_at(bytes.len().min(self.data_region_size - start));
        for (offset, part) in [(start, first), (0, second)] {
            // SAFETY: each half is bounded by the mapped data area. Byte
            // accesses do not claim exclusive ownership of shared memory.
            let dst = (self.ptr + PAGE_SIZE + offset) as *mut u8;
            unsafe { crate::mm::shared_bytes::write(dst, part) };
        }
        self.head = self.head.wrapping_add(bytes.len());
    }
}

impl BpfPerfEvent {
    pub fn new(args: PerfProbeArgs) -> Self {
        BpfPerfEvent {
            inherit: args.inherit,
            setup_lock: Mutex::new(()),
            data: SpinLock::new(BpfPerfEventData {
                enabled: false,
                mmap_page: RingPage::default(),
                page_cache: None,
                mappings: 0,
                offset: 0,
            }),
        }
    }
    pub fn do_mmap(&self, _start: usize, len: usize, offset: usize) -> Result<()> {
        // This implementation supports the normal perf data ring: one
        // metadata page followed by a power-of-two number of data pages.
        // Validate before constructing RingPage, whose internal invariants are
        // not a userspace error boundary.
        if offset != 0
            || !len.is_multiple_of(PAGE_SIZE)
            || len < 2 * PAGE_SIZE
            || !(len / PAGE_SIZE - 1).is_power_of_two()
        {
            return Err(SystemError::EINVAL);
        }

        let _setup = self.setup_lock.lock();
        {
            let mut data = self.data.lock();
            if data.mmap_page.size != 0 {
                return if data.mmap_page.size == len && data.offset == offset {
                    // Additional VMAs of the same perf event share the original
                    // backing; replacing it would invalidate live mappings.
                    data.mappings += 1;
                    Ok(())
                } else {
                    Err(SystemError::EINVAL)
                };
            }
        }

        let page_cache = PageCache::new_unowned(None, None);
        let batch = allocate_registered_intrinsic_unevictable_pages_exact(PageFrameCount::new(
            len / PAGE_SIZE,
        ))?;
        let phy_addr = batch.start_paddr();
        for page in batch.pages() {
            page.write().add_flags(PageFlags::PG_UPTODATE);
        }
        page_cache.adopt_preallocated_unevictable_batch(0, batch)?;
        let virt_addr = unsafe { MMArch::phys_2_virt(phy_addr) }.ok_or(SystemError::EFAULT)?;
        // create mmap page
        // SAFETY: the new contiguous batch is private until publication
        // below. The event retains its cache until the last mapping closes.
        let mmap_page = unsafe { RingPage::init(virt_addr.data(), len) };
        let mut data = self.data.lock();
        debug_assert_eq!(data.mmap_page.size, 0);
        data.page_cache = Some(page_cache);
        data.mmap_page = mmap_page;
        data.mappings = 1;
        data.offset = offset;
        Ok(())
    }

    pub fn write_event(&self, data: &[u8]) -> Result<()> {
        let mut inner_data = self.data.lock();
        inner_data.mmap_page.write_event(data)?;
        Ok(())
    }
}

impl IndexNode for BpfPerfEvent {
    fn rw_hint(&self, set: Option<u8>) -> Option<u8> {
        Some(crate::filesystem::anon_inode::rw_hint(set))
    }

    fn mmap(&self, start: usize, len: usize, offset: usize) -> Result<()> {
        self.do_mmap(start, len, offset)
    }

    fn read_at(
        &self,
        _offset: usize,
        _len: usize,
        _buf: &mut [u8],
        _data: MutexGuard<FilePrivateData>,
    ) -> core::result::Result<usize, crate::mm::allocation::MemoryAllocationError> {
        panic!("PerfEventInode does not support read")
    }

    fn write_at(
        &self,
        _offset: usize,
        _len: usize,
        _buf: &[u8],
        _data: MutexGuard<FilePrivateData>,
    ) -> core::result::Result<usize, crate::mm::allocation::MemoryAllocationError> {
        panic!("PerfEventInode does not support write")
    }

    fn fs(&self) -> Arc<dyn FileSystem> {
        panic!("PerfEventInode does not have a filesystem")
    }

    fn as_any_ref(&self) -> &dyn Any {
        self
    }
    fn list(&self) -> Result<Vec<String>> {
        Err(SystemError::ENOSYS)
    }

    fn page_cache(&self) -> Option<Arc<PageCache>> {
        self.data.lock().page_cache.clone()
    }

    fn absolute_path(&self) -> core::result::Result<String, SystemError> {
        Ok(String::from("bpf_perf_event"))
    }
}

impl PerfEventOps for BpfPerfEvent {
    fn enable(&self) -> Result<()> {
        self.data.lock().enabled = true;
        Ok(())
    }
    fn disable(&self) -> Result<()> {
        self.data.lock().enabled = false;
        Ok(())
    }
    fn readable(&self) -> bool {
        self.data.lock().mmap_page.readable()
    }

    fn mapping_opened(&self) {
        self.data.lock().mappings += 1;
    }

    fn mapping_closed(&self) -> bool {
        let mut data = self.data.lock();
        data.mappings -= 1;
        if data.mappings == 0 {
            // Detach the ring under the same lock used by poll and output.
            // Cache destruction can sleep and must run outside the lock.
            data.mmap_page = RingPage::default();
            let cache = data.page_cache.take();
            drop(data);
            drop(cache);
            return true;
        }
        false
    }

    fn mmap_size(&self) -> usize {
        self.data.lock().mmap_page.size
    }
}

pub fn perf_event_open_bpf(args: PerfProbeArgs) -> BpfPerfEvent {
    BpfPerfEvent::new(args)
}

/// The event type in our particular use case will be `PERF_RECORD_SAMPLE` or `PERF_RECORD_LOST`.
/// `PERF_RECORD_SAMPLE` indicating that there is an actual sample after this header.
/// And `PERF_RECORD_LOST` indicating that there is a record lost header following the perf event header.
#[repr(C)]
#[derive(Debug)]
pub struct LostSamples {
    pub header: perf_event_header,
    pub id: u64,
    pub count: u64,
}

impl LostSamples {
    pub fn as_bytes(&self) -> &[u8] {
        unsafe { core::slice::from_raw_parts(self as *const Self as *const u8, size_of::<Self>()) }
    }
}

#[repr(C)]
#[derive(Debug)]
pub struct SampleHeader {
    pub header: perf_event_header,
    pub size: u32,
}

impl SampleHeader {
    pub fn as_bytes(&self) -> &[u8] {
        unsafe { core::slice::from_raw_parts(self as *const Self as *const u8, size_of::<Self>()) }
    }
}
