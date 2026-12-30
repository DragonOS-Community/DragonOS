use crate::{
    libs::spinlock::SpinLock,
    process::preempt::PreemptGuard,
    smp::core::smp_get_processor_id,
    time::Instant,
    tracepoint::{TraceEntry, TracePointMap},
};
use alloc::{collections::VecDeque, format, string::String, vec::Vec};
use hashbrown::HashMap;
use system_error::SystemError;

#[derive(Debug, Clone)]
pub(crate) struct TraceStamp {
    micros: i64,
    cpu: u32,
}

impl TraceStamp {
    pub(crate) fn capture() -> Self {
        let _preempt = PreemptGuard::new();
        Self {
            micros: Instant::now().total_micros(),
            cpu: smp_get_processor_id().data(),
        }
    }
}

#[derive(Debug, Clone)]
pub(crate) struct TraceRecord {
    payload: Vec<u8>,
    stamp: TraceStamp,
}

/// The live text trace buffer, with source metadata kept outside each event payload.
pub struct TracePipeRaw {
    max_record: usize,
    event_buf: VecDeque<TraceRecord>,
    overruns: usize,
}

impl TracePipeRaw {
    pub const fn new(max_record: usize) -> Self {
        Self {
            max_record,
            event_buf: VecDeque::new(),
            overruns: 0,
        }
    }

    /// Push a new event into the trace pipe buffer.
    pub(crate) fn push_event(&mut self, payload: Vec<u8>, stamp: TraceStamp) {
        if self.event_buf.len() == self.max_record {
            self.overruns = self.overruns.saturating_add(1);
            if self.event_buf.pop_front().is_none() {
                return;
            }
        }
        self.event_buf.push_back(TraceRecord { payload, stamp });
    }

    /// Clear the trace pipe buffer.
    pub fn clear(&mut self) {
        self.event_buf.clear();
        self.overruns = 0;
    }

    /// Create a snapshot of the current state of the trace pipe buffer.
    pub fn snapshot(&self) -> TracePipeSnapshot {
        TracePipeSnapshot {
            records: self.event_buf.clone(),
            overruns: self.overruns,
        }
    }

    pub(crate) fn pop(&mut self) -> Option<TraceRecord> {
        self.event_buf.pop_front()
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.event_buf.is_empty()
    }
}

#[derive(Debug, Clone)]
pub struct TracePipeSnapshot {
    records: VecDeque<TraceRecord>,
    overruns: usize,
}

impl TracePipeSnapshot {
    /// The formatted string representation to be used as a header for the trace pipe output.
    fn default_fmt_str(&self) -> String {
        let show = "#
#
#                                _-----=> irqs-off/BH-disabled
#                               / _----=> need-resched
#                              | / _---=> hardirq/softirq
#                              || / _--=> preempt-depth
#                              ||| / _-=> migrate-disable
#                              |||| /     delay
#           TASK-PID     CPU#  |||||  TIMESTAMP  FUNCTION
#              | |         |   |||||     |         |
";
        format!(
            "# tracer: nop\n#\n# entries-in-buffer/entries-written: {}/{}   #P:{}\n{}",
            self.records.len(),
            // Linux get_total_entries_cpu counts unread events plus overwrites.
            self.records.len().saturating_add(self.overruns),
            crate::smp::cpu::smp_cpu_manager()
                .online_cpus()
                .iter_cpu()
                .count(),
            show
        )
    }
    pub(crate) fn format_text(
        &self,
        tracepoints: &TracePointMap,
        cmdlines: &TraceCmdLineCacheSnapshot,
    ) -> Result<String, SystemError> {
        let mut text = self.default_fmt_str();
        for record in &self.records {
            let line =
                TraceEntryParser::parse(tracepoints, |pid| cmdlines.lookup(pid).copied(), record);
            text.try_reserve(line.len())
                .map_err(|_| SystemError::ENOMEM)?;
            text.push_str(&line);
        }
        Ok(text)
    }
}

/// Keep one comm per PID. Renames do not change the FIFO eviction order.
pub struct TraceCmdLineCache {
    names: HashMap<u32, [u8; 16]>,
    order: VecDeque<u32>,
    max_record: usize,
}

impl TraceCmdLineCache {
    pub const fn new(max_record: usize) -> Self {
        Self {
            names: HashMap::with_hasher(hashbrown::hash_map::DefaultHashBuilder::new()),
            order: VecDeque::new(),
            max_record,
        }
    }

    pub(crate) fn comm(name: impl AsRef<[u8]>) -> [u8; 16] {
        let name = name.as_ref();
        let mut bytes = [0u8; 16];
        let mut len = name.len().min(15);
        while len > 0 && len < name.len() && name[len] & 0xc0 == 0x80 {
            len -= 1;
        }
        bytes[..len].copy_from_slice(&name[..len]);
        bytes
    }

    pub(crate) fn insert(&mut self, id: u32, comm: [u8; 16]) {
        if self.max_record == 0 || id == 0 {
            return;
        }
        if let Some(name) = self.names.get_mut(&id) {
            *name = comm;
            return;
        }
        // Keep the old mapping if we cannot cache this name. The trace
        // event itself can still be delivered.
        if self.names.try_reserve(1).is_err() {
            return;
        }
        if self.order.len() == self.max_record {
            self.evict_oldest();
        } else if self.order.try_reserve(1).is_err() {
            return;
        }
        self.names.insert(id, comm);
        self.order.push_back(id);
    }

    fn evict_oldest(&mut self) {
        if let Some(pid) = self.order.pop_front() {
            self.names.remove(&pid);
        }
    }

    #[cfg(test)]
    fn get(&self, id: u32) -> Option<&str> {
        self.lookup(id)
            .and_then(|bytes| core::str::from_utf8(Self::name(bytes)).ok())
    }

    pub(crate) fn lookup(&self, id: u32) -> Option<&[u8; 16]> {
        self.names.get(&id)
    }

    fn name(bytes: &[u8; 16]) -> &[u8] {
        let len = bytes
            .iter()
            .position(|byte| *byte == 0)
            .unwrap_or(bytes.len());
        &bytes[..len]
    }

    /// Get the maximum number of records in the cache.
    pub fn max_record(&self) -> usize {
        self.max_record
    }

    /// Avoid allocating or sorting while holding the producer lock.
    pub(crate) fn try_copy(
        cache: &SpinLock<Self>,
    ) -> Result<TraceCmdLineCacheSnapshot, SystemError> {
        let mut entries = Vec::new();
        loop {
            let source = cache.lock();
            let len = source.names.len();
            if entries.capacity() >= len {
                entries.extend(source.names.iter().map(|(&pid, &name)| (pid, name)));
                break;
            }
            drop(source);
            entries.try_reserve(len).map_err(|_| SystemError::ENOMEM)?;
        }
        entries.sort_unstable_by_key(|entry| entry.0);
        Ok(TraceCmdLineCacheSnapshot(entries))
    }
}

pub(crate) struct TraceCmdLineCacheSnapshot(Vec<(u32, [u8; 16])>);

impl TraceCmdLineCacheSnapshot {
    fn lookup(&self, pid: u32) -> Option<&[u8; 16]> {
        let i = self.0.binary_search_by_key(&pid, |entry| entry.0).ok()?;
        Some(&self.0[i].1)
    }

    pub(crate) fn format_text(&self) -> Result<String, SystemError> {
        use core::fmt::Write;

        let mut text = String::new();
        for (pid, bytes) in &self.0 {
            let bytes = TraceCmdLineCache::name(bytes);
            // At most ten decimal digits, a space and a newline. Only invalid
            // names may expand when displayed as UTF-8.
            match core::str::from_utf8(bytes) {
                Ok(name) => {
                    text.try_reserve(12 + name.len())
                        .map_err(|_| SystemError::ENOMEM)?;
                    writeln!(text, "{pid} {name}").unwrap();
                }
                Err(_) => {
                    text.try_reserve(12 + 3 * bytes.len())
                        .map_err(|_| SystemError::ENOMEM)?;
                    writeln!(text, "{pid} {}", core::bstr::ByteStr::new(bytes)).unwrap();
                }
            }
        }
        Ok(text)
    }
}

#[cfg(test)]
mod cmdline_cache_tests {
    use super::TraceCmdLineCache;

    #[test]
    fn truncates_at_utf8_boundary_and_keeps_nul_space() {
        let mut cache = TraceCmdLineCache::new(4);
        cache.insert(1, TraceCmdLineCache::comm("abcdefghijklmnop"));
        assert_eq!(cache.get(1), Some("abcdefghijklmno"));

        cache.insert(2, TraceCmdLineCache::comm("abcdefghijklmn界"));
        assert_eq!(cache.get(2), Some("abcdefghijklmn"));
    }

    #[test]
    fn rename_reuses_the_slot_without_evicting_another_pid() {
        let mut cache = TraceCmdLineCache::new(2);
        cache.insert(1, TraceCmdLineCache::comm("old"));
        cache.insert(2, TraceCmdLineCache::comm("second"));
        cache.insert(1, TraceCmdLineCache::comm("new"));
        assert_eq!(cache.get(1), Some("new"));
        assert_eq!(cache.get(2), Some("second"));
        cache.insert(3, TraceCmdLineCache::comm("third"));
        assert_eq!(cache.get(1), None);
        assert_eq!(cache.get(2), Some("second"));
        assert_eq!(cache.get(3), Some("third"));
    }

    #[test]
    fn invalid_cached_bytes_do_not_panic() {
        let mut cache = TraceCmdLineCache::new(1);
        let mut invalid = [0u8; 16];
        invalid[0] = 0xff;
        cache.insert(1, invalid);
        assert_eq!(cache.get(1), None);
    }

    #[test]
    fn idle_tasks_and_disabled_caches_do_not_create_entries() {
        let mut disabled = TraceCmdLineCache::new(0);
        disabled.insert(1, TraceCmdLineCache::comm("ignored"));
        assert_eq!(disabled.get(1), None);

        let mut cache = TraceCmdLineCache::new(4);
        cache.insert(0, TraceCmdLineCache::comm("idle"));
        assert_eq!(cache.get(0), None);
    }
}

pub(crate) struct TraceEntryParser;

impl TraceEntryParser {
    /// Parse the trace entry and return a formatted string.
    pub(crate) fn parse(
        tracepoint_map: &TracePointMap,
        lookup: impl FnOnce(u32) -> Option<[u8; 16]>,
        record: &TraceRecord,
    ) -> String {
        let entry = &record.payload;
        let trace_entry = unsafe { &*(entry.as_ptr() as *const TraceEntry) };
        let id = trace_entry.type_ as u32;
        let tracepoint = tracepoint_map.get(&id).expect("TracePoint not found");
        let fmt_func = tracepoint.fmt_func();
        let offset = core::mem::size_of::<TraceEntry>();
        let str = fmt_func(&entry[offset..]);

        // Copy the packed field to a local variable to avoid unaligned reference
        let pid = trace_entry.pid;
        let name = lookup(pid as u32);
        let pname = name
            .as_ref()
            .map(TraceCmdLineCache::name)
            .unwrap_or(b"<...>");
        let pname = core::bstr::ByteStr::new(pname);

        let secs = record.stamp.micros / 1_000_000;
        let usec_rem = record.stamp.micros % 1_000_000;

        format!(
            "{:>16}-{:<7} [{:03}] {} {:5}.{:06}: {}({})\n",
            pname,
            pid,
            record.stamp.cpu,
            trace_entry.trace_print_lat_fmt(),
            secs,
            usec_rem,
            tracepoint.name(),
            str
        )
    }
}
