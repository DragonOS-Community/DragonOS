//! Optional physical frame accounting. Writers run under the global buddy lock.
//! The tag table is prepared before taking that lock and never resized.
use alloc::{string::String, vec::Vec};
use core::fmt::Write;

use super::page_frame::{PageFrameCount, PhysPageFrame};
use crate::mm::PhysAddr;

const TAGS: usize = 1 << 20;
const MAX_BATCH: usize = 1024;

#[derive(Clone, Copy, Debug)]
#[repr(u8)]
pub(crate) enum Source {
    Other,
    AnonRead,
    AnonWrite,
    Populate,
    RemoteFault,
    KernelFault,
    Cow,
    File,
    Table,
    Migration,
}
const NAMES: [&str; 10] = [
    "other",
    "anon_read",
    "anon_write",
    "populate",
    "remote_fault",
    "kernel_fault",
    "cow",
    "file",
    "table",
    "migration",
];

#[derive(Default, Clone, Copy)]
struct Counts {
    allocated: u64,
    freed: u64,
    peak: u64,
}

impl Counts {
    fn add(&mut self, n: u64) {
        self.allocated += n;
        self.peak = self.peak.max(self.allocated - self.freed);
    }

    fn write(self, out: &mut String, name: &str) {
        let _ = writeln!(
            out,
            "{name} {} {} {} {}",
            self.allocated,
            self.freed,
            self.allocated - self.freed,
            self.peak
        );
    }
}

#[derive(Default, Clone, Copy)]
pub(crate) struct Snapshot {
    counts: [Counts; NAMES.len()],
    total: Counts,
    skipped_alloc: u64,
    skipped_free: u64,
    unmatched: u64,
    duplicate: u64,
}

impl Snapshot {
    pub(crate) fn report(self) -> String {
        let mut out = String::new();
        let _ = writeln!(
            out,
            "scope=locked_frame_allocator tags={TAGS} max_batch={MAX_BATCH}"
        );
        let _ = writeln!(
            out,
            "skipped_alloc={} skipped_free={} unmatched={} duplicate={}",
            self.skipped_alloc, self.skipped_free, self.unmatched, self.duplicate
        );
        let _ = writeln!(out, "source allocated freed live peak");
        self.total.write(&mut out, "total");
        for (name, counts) in NAMES.into_iter().zip(self.counts) {
            counts.write(&mut out, name);
        }
        out
    }
}

pub(crate) struct Tracker {
    tags: Vec<u8>,
    pub(crate) snapshot: Snapshot,
}

impl Tracker {
    pub(crate) fn new() -> Option<Self> {
        let mut tags = Vec::new();
        tags.try_reserve_exact(TAGS).ok()?;
        tags.resize(TAGS, 0);
        Some(Self {
            tags,
            snapshot: Snapshot::default(),
        })
    }

    // Reject the whole range on overflow. Never account a prefix of a run.
    fn range(&self, address: PhysAddr, count: PageFrameCount) -> Option<core::ops::Range<usize>> {
        let first = PhysPageFrame::new(address).ppn();
        let end = first.checked_add(count.data())?;
        (count.data() <= MAX_BATCH && end <= self.tags.len()).then_some(first..end)
    }

    pub(crate) fn allocate(&mut self, address: PhysAddr, count: PageFrameCount, source: Source) {
        let n = count.data() as u64;
        let Some(range) = self.range(address, count) else {
            self.snapshot.skipped_alloc += n;
            return;
        };
        let tags = &mut self.tags[range];
        if tags.iter().any(|&tag| tag != 0) {
            self.snapshot.duplicate += n;
            return;
        }
        tags.fill(source as u8 + 1);
        self.snapshot.counts[source as usize].add(n);
        self.snapshot.total.add(n);
    }

    pub(crate) fn free(&mut self, address: PhysAddr, count: PageFrameCount) {
        let Some(range) = self.range(address, count) else {
            self.snapshot.skipped_free += count.data() as u64;
            return;
        };
        for tag in &mut self.tags[range] {
            if *tag == 0 {
                // Frames predating the tracker or from uninstrumented paths.
                self.snapshot.unmatched += 1;
            } else {
                self.snapshot.counts[usize::from(*tag - 1)].freed += 1;
                self.snapshot.total.freed += 1;
                *tag = 0;
            }
        }
    }
}

#[cfg(feature = "mm_selftest")]
pub(super) fn selftest() -> bool {
    let mut tracker = Tracker {
        tags: alloc::vec![0; 8],
        snapshot: Snapshot::default(),
    };
    let frame = |n| PhysPageFrame::from_ppn(n).phys_address();
    let two = PageFrameCount::new(2);
    tracker.allocate(frame(0), PageFrameCount::new(4), Source::File);
    tracker.free(frame(0), two);
    tracker.allocate(frame(0), two, Source::Table);
    tracker.allocate(frame(1), two, Source::Other);
    tracker.allocate(frame(7), two, Source::Other);
    tracker.free(frame(7), two);
    tracker.free(frame(7), PageFrameCount::ONE);
    tracker.free(frame(2), two);
    tracker.free(frame(0), two);
    let s = tracker.snapshot;
    let file = s.counts[Source::File as usize];
    let table = s.counts[Source::Table as usize];
    s.duplicate == 2
        && s.skipped_alloc == 2
        && s.skipped_free == 2
        && s.unmatched == 1
        && s.total.allocated == 6
        && s.total.freed == 6
        && s.total.peak == 4
        && file.allocated == 4
        && file.freed == 4
        && file.peak == 4
        && table.allocated == 2
        && table.freed == 2
        && table.peak == 2
        && tracker.tags.iter().all(|&t| t == 0)
}
