use super::Result;
use crate::filesystem::page_cache::PageCache;
use crate::libs::mutex::{Mutex, MutexGuard};
use crate::perf::util::PerfProbeConfig;
use crate::process::{ProcessControlBlock, ProcessManager, RawPid};
use crate::tracepoint::{TracePoint, TracePointCallBackFunc};
use crate::{
    filesystem::vfs::{FilePrivateData, FileSystem, IndexNode},
    perf::{util::PerfProbeArgs, PerfEventOps},
};
use alloc::sync::{Arc, Weak};
use alloc::{string::String, vec::Vec};
use core::any::Any;
use core::sync::atomic::{AtomicBool, Ordering};
use system_error::SystemError;
#[cfg(feature = "ebpf")]
use {
    super::MemoryAllocationError,
    crate::filesystem::vfs::file::File,
    crate::perf::{BasicPerfEbpfCallBack, TraceEventKind},
    core::sync::atomic::AtomicUsize,
};

/// Capture the opening task's view of the target. A weak identity cannot
/// match a later task that happens to reuse the same numeric TID.
pub(super) struct Subscription {
    task: Option<Weak<ProcessControlBlock>>,
    cpu: i32,
    closed: AtomicBool,
}

impl Subscription {
    fn new(args: &PerfProbeArgs) -> Result<Arc<Self>> {
        let task = match args.pid {
            -1 => None,
            0 => Some(ProcessManager::current_pcb()),
            pid => Some(
                ProcessManager::find_task_by_vpid(RawPid::from(pid as usize))
                    .ok_or(SystemError::ESRCH)?,
            ),
        };
        Arc::try_new(Self {
            task: task.as_ref().map(Arc::downgrade),
            cpu: args.cpu,
            closed: AtomicBool::new(false),
        })
        .map_err(|_| SystemError::ENOMEM)
    }

    #[cfg(feature = "ebpf")]
    pub(super) fn matches_current(&self) -> bool {
        !self.closed.load(Ordering::Acquire)
            && (self.cpu < 0 || crate::smp::core::smp_get_processor_id().data() == self.cpu as u32)
            && self
                .task
                .as_ref()
                .is_none_or(|task| task.as_ptr() == Arc::as_ptr(&ProcessManager::current_pcb()))
    }
}

pub struct TracepointPerfEvent {
    subscription: Arc<Subscription>,
    args: PerfProbeArgs,
    tp: &'static TracePoint,
    state: Mutex<PerfTracepointState>,
    enable_ref_held: AtomicBool,
}

struct PerfTracepointState {
    enabled: bool,
    callbacks: Vec<(usize, Arc<dyn TracePointCallBackFunc>)>,
}

impl core::fmt::Debug for TracepointPerfEvent {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("TracepointPerfEvent")
            .field("args", &self.args)
            .field("tracepoint", &self.tp)
            .finish()
    }
}

impl TracepointPerfEvent {
    pub(super) fn new(args: PerfProbeArgs, tp: &'static TracePoint) -> Result<Self> {
        let enabled = !args.disabled;
        Ok(Self {
            subscription: Subscription::new(&args)?,
            args,
            tp,
            state: Mutex::new(PerfTracepointState {
                enabled,
                callbacks: Vec::new(),
            }),
            enable_ref_held: AtomicBool::new(false),
        })
    }
}

impl IndexNode for TracepointPerfEvent {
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
impl TracePointPerfCallBack {
    fn call(&self, entry: &[u8]) {
        if !self.0.matches_current() {
            return;
        }
        // rbpf passes an empty context slice as a NULL pointer to the JIT'd
        // program; any ctx dereference then panics the kernel with a fault on
        // a low address. Linux never gives a tracing program an empty ctx, so
        // refuse to run instead of crashing.
        if entry.is_empty() {
            log::warn!("tracepoint BPF callback skipped: empty entry (NULL ctx)");
            return;
        }
        // rbpf requires an exclusive context. Never manufacture `&mut` from the
        // shared canonical record: each BPF program gets an isolated copy.
        let mut private_entry = Vec::new();
        if private_entry.try_reserve_exact(entry.len()).is_err() {
            return;
        }
        private_entry.extend_from_slice(entry);
        self.1.call(&mut private_entry);
    }
}

#[cfg(feature = "ebpf")]
impl TracePointCallBackFunc for TracePointPerfCallBack {
    fn call(&self, entry: &[u8]) {
        TracePointPerfCallBack::call(self, entry)
    }
}

impl PerfEventOps for TracepointPerfEvent {
    fn begin_release(&self) {
        self.subscription.closed.store(true, Ordering::Release);
    }

    #[cfg(feature = "ebpf")]
    fn set_bpf_prog(&self, bpf_prog: Arc<File>) -> Result<(), MemoryAllocationError> {
        static CALLBACK_ID: AtomicUsize = AtomicUsize::new(0);

        let mut state = self.state.lock();
        let callback: Arc<dyn TracePointCallBackFunc> = match self.args.type_ {
            #[cfg(target_arch = "x86_64")]
            super::PERF_TYPE_KPROBE => {
                if !state.callbacks.is_empty() {
                    return Err(SystemError::EEXIST.into());
                }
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
        let id = CALLBACK_ID.fetch_add(1, Ordering::Relaxed);
        state
            .callbacks
            .try_reserve(1)
            .map_err(|_| SystemError::ENOMEM)?;
        if self.enable_ref_held.load(Ordering::Acquire) {
            self.tp.register_raw_callback(id, callback.clone())?;
        } else if state.enabled {
            // An initially enabled event has no work until SET_BPF.
            self.tp.enable_raw_callbacks(&[(id, callback.clone())])?;
            self.enable_ref_held.store(true, Ordering::Release);
        }

        // Capacity was reserved before any external publication, so this cannot allocate.
        state.callbacks.push((id, callback));

        log::info!(
            "Registered BPF program for tracepoint: {}:{} with ID: {}",
            self.tp.system(),
            self.tp.name(),
            id
        );
        Ok(())
    }

    fn enable(&self) -> Result<()> {
        log::info!(
            "Enabling tracepoint event: {}:{}",
            self.tp.system(),
            self.tp.name()
        );
        let mut state = self.state.lock();
        if state.enabled {
            return Ok(());
        }
        if state.callbacks.is_empty() {
            state.enabled = true;
            return Ok(());
        }
        self.tp.enable_raw_callbacks(&state.callbacks)?;
        state.enabled = true;
        self.enable_ref_held.store(true, Ordering::Release);
        Ok(())
    }

    fn disable(&self) -> Result<()> {
        let mut state = self.state.lock();
        if !state.enabled {
            return Ok(());
        }
        if self.enable_ref_held.load(Ordering::Acquire) {
            self.tp.disable_raw_callbacks(&state.callbacks)?;
        }
        state.enabled = false;
        self.enable_ref_held.store(false, Ordering::Release);
        Ok(())
    }

    fn readable(&self) -> bool {
        self.args.type_ != super::PERF_TYPE_KPROBE
    }
}

impl Drop for TracepointPerfEvent {
    fn drop(&mut self) {
        if self.enable_ref_held.load(Ordering::Acquire) {
            panic!("enabled tracepoint perf event dropped before sleepable release");
        }
    }
}

/// Creates a new `TracepointPerfEvent` for the given tracepoint ID.
pub fn perf_event_open_tracepoint(args: PerfProbeArgs) -> Result<TracepointPerfEvent> {
    args.validate_probe_scope()?;
    let PerfProbeConfig::Raw(config) = args.config else {
        return Err(SystemError::EINVAL);
    };
    // Linux matches the entire perf_event_attr.config against the event ID.
    let id = u32::try_from(config).map_err(|_| SystemError::EINVAL)?;
    let tp = crate::debug::tracing::tracing_events_manager()
        .tracepoint_map()
        .get(&id)
        .ok_or(SystemError::EINVAL)?;
    TracepointPerfEvent::new(args, tp)
}
