//! Optional physical frame accounting. Writers run under the global buddy lock.
//! The static tag table covers the first handoff from the global buddy.
use alloc::string::String;
use core::fmt::Write;
use system_error::SystemError;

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
    Dma,
    CompactProbe,
    Compact,
    Stack,
    SlabRefill,
    DirectHeap,
}
const NAMES: [&str; 16] = [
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
    "dma",
    "compact_probe",
    "compact",
    "stack",
    "slab_refill",
    "direct_heap",
];

// One group is the smallest reportable block (512 KiB on x86-64).
const GROUP: usize = 128;
const PENDING: u32 = 1 << 31;
const SEEN: u8 = 1 << 7;
const REPORTED: u8 = 1 << 6;
const SOURCE: u8 = !(SEEN | REPORTED);
const _: () = assert!(NAMES.len() <= SOURCE as usize);

#[derive(Clone, Copy)]
struct Window {
    epoch: u32,
    first: u64,
    reused: u64,
    reused_after_report: u64,
    reported: u64,
    excluded: u64,
}

impl Window {
    const EMPTY: Self = Self {
        epoch: 0,
        first: 0,
        reused: 0,
        reused_after_report: 0,
        reported: 0,
        excluded: 0,
    };
}

#[derive(Clone, Copy)]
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

#[derive(Clone, Copy)]
pub(crate) struct Snapshot {
    counts: [Counts; NAMES.len()],
    total: Counts,
    skipped_alloc: u64,
    skipped_free: u64,
    unmatched: u64,
    duplicate: u64,
    window: Window,
}

impl Snapshot {
    pub(crate) fn report(self) -> String {
        // Allocate once for typical counters to keep the observer off smaller slab classes.
        let mut out = String::with_capacity(1024);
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
        let w = self.window;
        if w.epoch != 0 {
            let _ = writeln!(
                out,
                "window={} first={} reused={} reused_after_report={} reported={} excluded={}",
                w.epoch, w.first, w.reused, w.reused_after_report, w.reported, w.excluded
            );
        }
        out
    }
}

pub(crate) struct Tracker<const N: usize = TAGS, const G: usize = { TAGS / GROUP }> {
    groups: [u32; G],
    tags: [u8; N],
    pub(crate) snapshot: Snapshot,
}

impl<const N: usize, const G: usize> Tracker<N, G> {
    pub(crate) const fn new() -> Self {
        const { assert!(G == N.div_ceil(GROUP)) };
        const EMPTY: Counts = Counts {
            allocated: 0,
            freed: 0,
            peak: 0,
        };
        Self {
            groups: [0; G],
            tags: [0; N],
            snapshot: Snapshot {
                counts: [EMPTY; NAMES.len()],
                total: EMPTY,
                skipped_alloc: 0,
                skipped_free: 0,
                unmatched: 0,
                duplicate: 0,
                window: Window::EMPTY,
            },
        }
    }

    /// Start at the explicit observation boundary, without scanning the
    /// tag table or disturbing live ownership inherited from a snapshot.
    pub(crate) fn start_window(&mut self) -> Result<(), SystemError> {
        let epoch = self.snapshot.window.epoch + 1;
        if epoch == PENDING {
            return Err(SystemError::EOVERFLOW);
        }
        self.snapshot.window = Window {
            epoch,
            ..Window::EMPTY
        };
        Ok(())
    }

    /// Only the original isolated range completed the device round trip.
    /// The used ring alone cannot confirm host reclamation.
    pub(crate) fn finish_report(&mut self, address: PhysAddr, pages: usize, completed: bool) {
        let w = &mut self.snapshot.window;
        if !completed || w.epoch == 0 {
            return;
        }
        let first = PhysPageFrame::new(address).ppn();
        if PhysPageFrame::from_ppn(first).phys_address() != address
            || !first.is_multiple_of(GROUP)
            || !pages.is_multiple_of(GROUP)
            || first.checked_add(pages).is_none_or(|end| end > N)
        {
            w.excluded += pages as u64;
            return;
        }
        w.reported += pages as u64;
        for stamp in &mut self.groups[first / GROUP..(first + pages) / GROUP] {
            if *stamp == w.epoch {
                *stamp |= PENDING;
            }
        }
    }

    // A report can cover a much larger extent than an allocation. Defer
    // per-page work until the first delivery from each affected group.
    fn prepare_groups(&mut self, range: &core::ops::Range<usize>) {
        let epoch = self.snapshot.window.epoch;
        for index in range.start / GROUP..range.end.div_ceil(GROUP) {
            let stamp = self.groups[index];
            if stamp == epoch {
                continue;
            }
            let start = index * GROUP;
            let tags = &mut self.tags[start..N.min(start + GROUP)];
            if stamp == (epoch | PENDING) {
                for tag in tags {
                    if *tag & SEEN != 0 {
                        *tag |= REPORTED;
                    }
                }
            } else {
                for tag in tags {
                    *tag &= SOURCE;
                }
            }
            self.groups[index] = epoch;
        }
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
            self.snapshot.window.excluded += n;
            return;
        };
        if self.tags[range.clone()]
            .iter()
            .any(|&tag| tag & SOURCE != 0)
        {
            self.snapshot.duplicate += n;
            self.snapshot.window.excluded += n;
            return;
        }
        let owner = source as u8 + 1;
        if self.snapshot.window.epoch == 0 {
            self.tags[range].fill(owner);
        } else {
            self.prepare_groups(&range);
            let w = &mut self.snapshot.window;
            for tag in &mut self.tags[range] {
                if *tag & SEEN == 0 {
                    w.first += 1;
                } else {
                    w.reused += 1;
                    w.reused_after_report += u64::from(*tag & REPORTED != 0);
                }
                *tag = owner | SEEN;
            }
        }
        self.snapshot.counts[source as usize].add(n);
        self.snapshot.total.add(n);
    }

    pub(crate) fn free(&mut self, address: PhysAddr, count: PageFrameCount) {
        let Some(range) = self.range(address, count) else {
            self.snapshot.skipped_free += count.data() as u64;
            self.snapshot.window.excluded += count.data() as u64;
            return;
        };
        for tag in &mut self.tags[range] {
            let owner = *tag & SOURCE;
            if owner == 0 {
                // Frames predating the tracker or from uninstrumented paths.
                self.snapshot.unmatched += 1;
                self.snapshot.window.excluded += 1;
            } else {
                self.snapshot.counts[usize::from(owner - 1)].freed += 1;
                self.snapshot.total.freed += 1;
                *tag &= !SOURCE;
            }
        }
    }
}

#[cfg(feature = "mm_selftest")]
pub(super) fn selftest() -> bool {
    let mut tracker = Tracker::<8, 1>::new();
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
    // A captured run can be handed to a DMA consumer and returned in pieces.
    // Its original source remains stable until each component is released.
    tracker.allocate(frame(0), two, Source::Compact);
    tracker.free(frame(0), PageFrameCount::ONE);
    tracker.allocate(frame(0), PageFrameCount::ONE, Source::CompactProbe);
    tracker.free(frame(0), PageFrameCount::ONE);
    tracker.allocate(frame(0), PageFrameCount::ONE, Source::Dma);
    tracker.free(frame(0), PageFrameCount::ONE);
    tracker.free(frame(1), PageFrameCount::ONE);
    for source in [Source::Stack, Source::SlabRefill, Source::DirectHeap] {
        tracker.allocate(frame(0), PageFrameCount::ONE, source);
        tracker.free(frame(0), PageFrameCount::ONE);
        let counts = tracker.snapshot.counts[source as usize];
        if counts.allocated != 1 || counts.freed != 1 || counts.peak != 1 {
            return false;
        }
    }
    let s = tracker.snapshot;
    let file = s.counts[Source::File as usize];
    let table = s.counts[Source::Table as usize];
    s.duplicate == 2
        && s.skipped_alloc == 2
        && s.skipped_free == 2
        && s.unmatched == 1
        && s.total.allocated == 13
        && s.total.freed == 13
        && s.total.peak == 4
        && s.counts[Source::Compact as usize].freed == 2
        && s.counts[Source::CompactProbe as usize].freed == 1
        && s.counts[Source::Dma as usize].freed == 1
        && file.allocated == 4
        && file.freed == 4
        && file.peak == 4
        && table.allocated == 2
        && table.freed == 2
        && table.peak == 2
        && tracker.tags.iter().all(|&t| t == 0)
        && window_selftest()
}

#[cfg(feature = "mm_selftest")]
fn window_selftest() -> bool {
    let mut t = Tracker::<256, 2>::new();
    let frame = |n| PhysPageFrame::from_ppn(n).phys_address();
    let one = PageFrameCount::ONE;
    let two = PageFrameCount::new(2);
    t.allocate(frame(128), one, Source::File);
    if t.start_window().is_err() {
        return false;
    }
    // A conflict at the end must leave the first tag unseen.
    t.allocate(frame(127), two, Source::Other);
    t.free(frame(128), one);
    t.allocate(frame(127), two, Source::Table);
    t.free(frame(127), one);
    t.finish_report(frame(0), GROUP, true);
    t.finish_report(frame(0), GROUP, true);
    t.free(frame(128), one);
    t.allocate(frame(127), two, Source::Dma);
    t.free(frame(127), one);
    t.allocate(frame(127), one, Source::File);
    t.free(frame(127), one);
    t.finish_report(frame(0), GROUP, true);
    let w = t.snapshot.window;
    if (
        w.first,
        w.reused,
        w.reused_after_report,
        w.reported,
        w.excluded,
    ) != (2, 3, 1, 384, 2)
        || t.start_window().is_err()
    {
        return false;
    }
    t.free(frame(128), one);
    t.allocate(frame(127), two, Source::AnonWrite);
    t.free(frame(127), two);
    let w = t.snapshot.window;
    if (
        w.epoch,
        w.first,
        w.reused,
        w.reused_after_report,
        w.excluded,
    ) != (2, 2, 0, 0, 0)
        || t.snapshot.total.allocated != t.snapshot.total.freed
    {
        return false;
    }
    t.finish_report(frame(0), 2 * GROUP, false);
    t.finish_report(frame(1), GROUP, true);
    t.finish_report(PhysAddr::new(1), GROUP, true);
    t.finish_report(frame(128), 2 * GROUP, true);
    t.finish_report(frame(0), 1, true);
    t.allocate(frame(127), two, Source::File);
    t.free(frame(127), two);
    let w = t.snapshot.window;
    if (w.reported, w.reused_after_report, w.excluded) != (0, 0, 513) {
        return false;
    }
    t.finish_report(frame(0), 2 * GROUP, true);
    t.allocate(frame(128), one, Source::Table);
    t.allocate(frame(127), one, Source::File);
    let w = t.snapshot.window;
    if (w.reported, w.reused, w.reused_after_report) != (256, 4, 2) {
        return false;
    }
    t.snapshot.window.epoch = PENDING - 1;
    t.start_window() == Err(SystemError::EOVERFLOW) && t.snapshot.window.first == 2
}
