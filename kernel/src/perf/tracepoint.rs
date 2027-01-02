use super::Result;
use crate::filesystem::page_cache::PageCache;
use crate::libs::mutex::{Mutex, MutexGuard};
use crate::perf::util::PerfProbeConfig;
use crate::process::{ProcessControlBlock, ProcessManager, RawPid};
use crate::tracepoint::{TracePoint, TracePointCallBackFunc, TracePointEvent};
use crate::{
    filesystem::vfs::{FilePrivateData, FileSystem, IndexNode},
    perf::{util::PerfProbeArgs, PerfEventOps},
};
use alloc::sync::{Arc, Weak};
use alloc::{string::String, vec::Vec};
use core::any::Any;
use core::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use system_error::SystemError;
#[cfg(feature = "ebpf")]
use {
    super::MemoryAllocationError,
    crate::filesystem::vfs::file::File,
    crate::perf::{BasicPerfEbpfCallBack, TraceEventKind},
};

// Only tasks with open tracepoint fds need a list. Include disabled fds:
// a later ENABLE must not revive an event detached by a protected exec.
struct TaskEvents {
    target: Weak<ProcessControlBlock>,
    events: Vec<Weak<super::PerfEventCore>>,
}

static TASK_EVENTS: Mutex<Vec<TaskEvents>> = Mutex::new(Vec::new());

/// The target's exec_update read lock covers registration and initial enable.
pub(super) fn track(
    target: &Arc<ProcessControlBlock>,
    core: &Arc<super::PerfEventCore>,
) -> Result<()> {
    let mut tasks = TASK_EVENTS.lock();
    if let Some(task) = tasks
        .iter_mut()
        .find(|t| t.target.as_ptr() == Arc::as_ptr(target))
    {
        task.events
            .try_reserve(1)
            .map_err(|_| SystemError::ENOMEM)?;
        task.events.push(Arc::downgrade(core));
        return Ok(());
    }
    let mut events = Vec::new();
    events
        .try_reserve_exact(1)
        .map_err(|_| SystemError::ENOMEM)?;
    events.push(Arc::downgrade(core));
    tasks.try_reserve(1).map_err(|_| SystemError::ENOMEM)?;
    tasks.push(TaskEvents {
        target: Arc::downgrade(target),
        events,
    });
    Ok(())
}

fn remove_task(tasks: &mut Vec<TaskEvents>, index: usize) -> TaskEvents {
    let task = tasks.swap_remove(index);
    if tasks.is_empty() {
        *tasks = Vec::new();
    }
    task
}

/// Called by the sleepable release worker, never in the final file drop.
pub(super) fn untrack(core: &Arc<super::PerfEventCore>) {
    let Some(event) = core
        .event
        .as_any_ref()
        .downcast_ref::<TracepointPerfEvent>()
    else {
        return;
    };
    let Some(target) = &event.subscription.task else {
        return;
    };
    let mut tasks = TASK_EVENTS.lock();
    let Some(i) = tasks.iter().position(|t| t.target.ptr_eq(target)) else {
        return;
    };
    let events = &mut tasks[i].events;
    if let Some(j) = events.iter().position(|e| e.as_ptr() == Arc::as_ptr(core)) {
        events.swap_remove(j);
        if events.is_empty() {
            remove_task(&mut tasks, i);
        }
    }
}

/// Like perf_event_exit_task(), preserve final counts but end task monitoring.
/// The exec writer excludes new opens. Never hold the registry across SRCU.
pub(crate) fn detach_task_tracepoints(target: &Arc<ProcessControlBlock>) {
    let task = {
        let mut tasks = TASK_EVENTS.lock();
        let Some(i) = tasks
            .iter()
            .position(|t| t.target.as_ptr() == Arc::as_ptr(target))
        else {
            return;
        };
        remove_task(&mut tasks, i)
    };
    for event in task.events {
        if let Some(core) = event.upgrade() {
            core.event.begin_release();
            if PerfEventOps::release(core.event.as_ref()).is_err() {
                crate::text_patch::fatal_text_invariant();
            }
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum CounterAccess {
    Privileged,
    CountOnly,
    TaskRawCount,
}

/// Linux checks kernel access before tracepoint data and CPU scope.
/// The caller already determined that the opener lacks perfmon privilege.
pub(super) fn check_counter_access(
    attr: &crate::include::bindings::linux_bpf::perf_event_attr,
    pid: i32,
) -> Result<CounterAccess> {
    use crate::include::bindings::linux_bpf::perf_event_sample_format::PERF_SAMPLE_RAW;

    let level = super::PERF_EVENT_PARANOID.load(Ordering::Relaxed);
    if (level > 1 && attr.exclude_kernel() == 0) || attr.namespaces() != 0 {
        return Err(SystemError::EACCES);
    }
    if level >= 0 && attr.sample_type & PERF_SAMPLE_RAW as u64 != 0 {
        if pid == -1 {
            return Err(SystemError::EPERM);
        }
        // Check the event-specific exception at the single ID lookup below.
        return Ok(CounterAccess::TaskRawCount);
    }
    if level > 0 && pid == -1 {
        return Err(SystemError::EACCES);
    }
    Ok(CounterAccess::CountOnly)
}

/// Capture the opening task's view of the target. A weak identity cannot
/// match a later task that happens to reuse the same numeric TID.
pub(super) struct Subscription {
    task: Option<Weak<ProcessControlBlock>>,
    cpu: i32,
    closed: AtomicBool,
    exclude_kernel: bool,
    hits: AtomicU64,
}

pub(super) fn resolve_task(pid: i32) -> Result<Option<Arc<ProcessControlBlock>>> {
    match pid {
        -1 => Ok(None),
        0 => Ok(Some(ProcessManager::current_pcb())),
        pid => ProcessManager::find_task_by_vpid(RawPid::from(pid as usize))
            .map(Some)
            .ok_or(SystemError::ESRCH),
    }
}

impl Subscription {
    fn new(args: &PerfProbeArgs, task: Option<&Arc<ProcessControlBlock>>) -> Result<Arc<Self>> {
        Arc::try_new(Self {
            task: task.map(Arc::downgrade),
            cpu: args.cpu,
            closed: AtomicBool::new(false),
            exclude_kernel: args.exclude_kernel,
            hits: AtomicU64::new(0),
        })
        .map_err(|_| SystemError::ENOMEM)
    }

    pub(super) fn matches(&self, event: &TracePointEvent<'_>) -> bool {
        !self.closed.load(Ordering::Acquire)
            && (self.cpu < 0 || event.cpu == self.cpu as u32)
            && self
                .task
                .as_ref()
                .is_none_or(|task| core::ptr::eq(task.as_ptr(), event.task))
    }
}

impl TracePointCallBackFunc for Subscription {
    fn is_counter(&self) -> bool {
        true
    }

    fn call(&self, event: &TracePointEvent<'_>) -> bool {
        if (!self.exclude_kernel || event.user_mode) && self.matches(event) {
            self.hits.fetch_add(1, Ordering::Relaxed);
        }
        true
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum EventKind {
    Counter,
    Tracepoint,
    EntryProbe,
}

pub struct TracepointPerfEvent {
    subscription: Arc<Subscription>,
    kind: EventKind,
    #[cfg(feature = "ebpf")]
    count_only: bool,
    tp: &'static TracePoint,
    state: Mutex<PerfTracepointState>,
}

struct PerfTracepointState {
    // Entry probes may be armed before their program arrives. Static programs
    // stay attached independently of the counter's enable state.
    active: Option<EventKind>,
    program: Option<Arc<dyn TracePointCallBackFunc>>,
}

impl Drop for PerfTracepointState {
    fn drop(&mut self) {
        if self.active == Some(EventKind::Counter) || self.program.is_some() {
            panic!("attached tracepoint perf event dropped before sleepable release");
        }
    }
}

impl core::fmt::Debug for TracepointPerfEvent {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("TracepointPerfEvent")
            .field("kind", &self.kind)
            .field("tracepoint", &self.tp)
            .finish()
    }
}

impl TracepointPerfEvent {
    pub(super) fn new(
        args: PerfProbeArgs,
        tp: &'static TracePoint,
        target: Option<&Arc<ProcessControlBlock>>,
        count_only: bool,
    ) -> Result<Self> {
        debug_assert!(!count_only || args.scalar_tracepoint);
        let kind = if args.scalar_tracepoint {
            EventKind::Counter
        } else if args.type_ == super::PERF_TYPE_KPROBE {
            EventKind::EntryProbe
        } else {
            EventKind::Tracepoint
        };
        Ok(Self {
            subscription: Subscription::new(&args, target)?,
            kind,
            #[cfg(feature = "ebpf")]
            count_only,
            tp,
            state: Mutex::new(PerfTracepointState {
                active: (!args.disabled && kind == EventKind::EntryProbe).then_some(kind),
                program: None,
            }),
        })
    }
}

impl IndexNode for TracepointPerfEvent {
    fn rw_hint(&self, set: Option<u8>) -> Option<u8> {
        Some(crate::filesystem::anon_inode::rw_hint(set))
    }

    fn read_at(
        &self,
        _offset: usize,
        _len: usize,
        _buf: &mut [u8],
        _data: MutexGuard<FilePrivateData>,
    ) -> core::result::Result<usize, crate::mm::allocation::MemoryAllocationError> {
        panic!("read_at not implemented for TracepointPerfEvent")
    }

    fn write_at(
        &self,
        _offset: usize,
        _len: usize,
        _buf: &[u8],
        _data: MutexGuard<FilePrivateData>,
    ) -> core::result::Result<usize, crate::mm::allocation::MemoryAllocationError> {
        panic!("write_at not implemented for TracepointPerfEvent")
    }

    fn fs(&self) -> Arc<dyn FileSystem> {
        panic!("fs not implemented for TracepointPerfEvent");
    }

    fn as_any_ref(&self) -> &dyn Any {
        self
    }

    fn list(&self) -> Result<Vec<String>> {
        Err(SystemError::ENOSYS)
    }

    fn page_cache(&self) -> Option<Arc<PageCache>> {
        None
    }

    fn absolute_path(&self) -> core::result::Result<String, SystemError> {
        Ok(format!(
            "tracepoint: {}:{}",
            self.tp.system(),
            self.tp.name()
        ))
    }
}

#[cfg(feature = "ebpf")]
struct TracePointPerfCallBack(Arc<Subscription>, BasicPerfEbpfCallBack);

#[cfg(feature = "ebpf")]
impl TracePointCallBackFunc for TracePointPerfCallBack {
    fn call(&self, event: &TracePointEvent<'_>) -> bool {
        if !self.0.matches(event) {
            return true;
        }
        let entry = event.entry;
        // rbpf passes an empty context slice as a NULL pointer to the JIT'd
        // program; any ctx dereference then panics the kernel with a fault on
        // a low address. Linux never gives a tracing program an empty ctx, so
        // refuse to run instead of crashing.
        if entry.is_empty() {
            log::warn!("tracepoint BPF callback skipped: empty entry (NULL ctx)");
            return false;
        }
        // rbpf requires an exclusive context. Never manufacture `&mut` from the
        // shared canonical record: each BPF program gets an isolated copy.
        // Keep short records on the stack. Bound the stack cost independently
        // of the event schema and preserve the full length of dynamic records.
        let mut inline = [0u8; 64];
        let mut owned = Vec::new();
        let private_entry = if let Some(bytes) = inline.get_mut(..entry.len()) {
            bytes.copy_from_slice(entry);
            bytes
        } else {
            if owned.try_reserve_exact(entry.len()).is_err() {
                return false;
            }
            owned.extend_from_slice(entry);
            owned.as_mut_slice()
        };
        self.1
            .call_with_result(private_entry)
            .is_some_and(|value| value & 1 != 0)
    }
}

impl PerfEventOps for TracepointPerfEvent {
    fn begin_release(&self) {
        self.subscription.closed.store(true, Ordering::Release);
    }

    #[cfg(feature = "ebpf")]
    fn set_bpf_prog(&self, bpf_prog: Arc<File>) -> Result<(), MemoryAllocationError> {
        // A scalar-only fd never acquires access to the raw record, even
        // after being passed to another task or a later sysctl change.
        if self.count_only {
            return Err(SystemError::EPERM.into());
        }
        let mut state = self.state.lock();
        if self.subscription.closed.load(Ordering::Acquire) {
            return Err(SystemError::ESRCH.into());
        }
        if state.program.is_some() {
            return Err(SystemError::EEXIST.into());
        }
        let callback: Arc<dyn TracePointCallBackFunc> = match self.kind {
            #[cfg(target_arch = "x86_64")]
            EventKind::EntryProbe => {
                let program = BasicPerfEbpfCallBack::new(&bpf_prog, TraceEventKind::Kprobe)?;
                self.subscription.callback(program)?
            }
            _ => {
                let program = BasicPerfEbpfCallBack::new(
                    &bpf_prog,
                    TraceEventKind::Tracepoint {
                        record_size: self.tp.fixed_size(),
                    },
                )?;
                Arc::try_new(TracePointPerfCallBack(self.subscription.clone(), program))
                    .map_err(|_| MemoryAllocationError::Physical)?
            }
        };
        if self.kind != EventKind::EntryProbe || state.active.is_some() {
            self.tp.enable_raw_callback(callback.clone())?;
        }
        state.program = Some(callback);
        Ok(())
    }

    fn enable(&self) -> Result<()> {
        let mut state = self.state.lock();
        if self.subscription.closed.load(Ordering::Acquire) || state.active.is_some() {
            return Ok(());
        }
        match self.kind {
            EventKind::Counter => self.tp.enable_raw_callback(self.subscription.clone())?,
            EventKind::EntryProbe => {
                if let Some(callback) = &state.program {
                    self.tp.enable_raw_callback(callback.clone())?;
                }
            }
            EventKind::Tracepoint => return Ok(()),
        }
        state.active = Some(self.kind);
        Ok(())
    }

    fn disable(&self) -> Result<()> {
        let mut state = self.state.lock();
        match state.active {
            Some(EventKind::Counter) => self.tp.disable_raw_callback(self.subscription.as_ref())?,
            Some(EventKind::EntryProbe) => {
                if let Some(callback) = &state.program {
                    self.tp.disable_raw_callback(callback.as_ref())?;
                }
            }
            _ => return Ok(()),
        }
        state.active = None;
        Ok(())
    }

    fn release(&self) -> Result<()> {
        self.disable()?;
        let mut state = self.state.lock();
        if self.kind != EventKind::EntryProbe {
            if let Some(program) = &state.program {
                self.tp.disable_raw_callback(program.as_ref())?;
            }
        }
        state.program = None;
        Ok(())
    }

    fn read_event(&self, len: usize, buf: &mut [u8]) -> Result<usize> {
        if self.kind != EventKind::Counter {
            return Err(SystemError::EOPNOTSUPP_OR_ENOTSUP);
        }
        if len < size_of::<u64>() || buf.len() < size_of::<u64>() {
            return Err(SystemError::ENOSPC);
        }
        buf[..size_of::<u64>()]
            .copy_from_slice(&self.subscription.hits.load(Ordering::Relaxed).to_ne_bytes());
        Ok(size_of::<u64>())
    }

    fn reset(&self) -> Result<()> {
        if self.kind != EventKind::Counter {
            return Err(SystemError::ENOSYS);
        }
        self.subscription.hits.store(0, Ordering::Relaxed);
        Ok(())
    }

    fn readable(&self) -> bool {
        self.kind != EventKind::EntryProbe
    }
}

/// Creates a new `TracepointPerfEvent` for the given tracepoint ID.
pub(super) fn perf_event_open_tracepoint(
    args: PerfProbeArgs,
    target: Option<&Arc<ProcessControlBlock>>,
    access: CounterAccess,
) -> Result<TracepointPerfEvent> {
    let PerfProbeConfig::Raw(config) = args.config else {
        return Err(SystemError::EINVAL);
    };
    // Linux matches the entire perf_event_attr.config against the event ID.
    let id = u32::try_from(config).map_err(|_| SystemError::EINVAL)?;
    let tp = crate::debug::tracing::tracing_events_manager()
        .tracepoint_map()
        .get(&id)
        .ok_or(SystemError::EINVAL)?;
    if access == CounterAccess::TaskRawCount && !tp.task_raw_count {
        return Err(SystemError::EPERM);
    }
    TracepointPerfEvent::new(args, tp, target, access != CounterAccess::Privileged)
}
