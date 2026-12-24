use super::Result;
use crate::filesystem::page_cache::PageCache;
use crate::libs::mutex::{Mutex, MutexGuard};
use crate::perf::util::PerfProbeConfig;
use crate::tracepoint::{TracePoint, TracePointCallBackFunc};
use crate::{
    filesystem::vfs::{FilePrivateData, FileSystem, IndexNode},
    perf::{util::PerfProbeArgs, PerfEventOps},
};
use alloc::sync::Arc;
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

pub struct TracepointPerfEvent {
    #[cfg(all(target_arch = "x86_64", feature = "ebpf"))]
    pub(super) subscription: Option<Arc<super::entry_probe::Subscription>>,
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
    pub fn new(args: PerfProbeArgs, tp: &'static TracePoint) -> TracepointPerfEvent {
        let enabled = args.type_ == super::PERF_TYPE_KPROBE && !args.disabled;
        TracepointPerfEvent {
            #[cfg(all(target_arch = "x86_64", feature = "ebpf"))]
            subscription: None,
            args,
            tp,
            state: Mutex::new(PerfTracepointState {
                enabled,
                callbacks: Vec::new(),
            }),
            enable_ref_held: AtomicBool::new(false),
        }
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
pub struct TracePointPerfCallBack(BasicPerfEbpfCallBack);

#[cfg(feature = "ebpf")]
impl TracePointPerfCallBack {
    fn call(&self, entry: &[u8]) {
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
        let mut private_entry = entry.to_vec();
        self.0.call(&mut private_entry);
    }
}

#[cfg(feature = "ebpf")]
impl TracePointCallBackFunc for TracePointPerfCallBack {
    fn call(&self, entry: &[u8]) {
        TracePointPerfCallBack::call(self, entry)
    }
}

impl PerfEventOps for TracepointPerfEvent {
    #[cfg(all(target_arch = "x86_64", feature = "ebpf"))]
    fn begin_release(&self) {
        if let Some(subscription) = &self.subscription {
            subscription.close();
        }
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
                let subscription = self.subscription.as_ref().ok_or(SystemError::EINVAL)?;
                let program = BasicPerfEbpfCallBack::new(&bpf_prog, TraceEventKind::Kprobe)?;
                subscription.callback(program)?
            }
            _ => {
                let program = BasicPerfEbpfCallBack::new(
                    &bpf_prog,
                    TraceEventKind::Tracepoint {
                        record_size: self.tp.fixed_size(),
                    },
                )?;
                Arc::try_new(TracePointPerfCallBack(program))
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
            // An initially enabled function entry has no work until SET_BPF.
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
        #[cfg(all(target_arch = "x86_64", feature = "ebpf"))]
        if self.subscription.is_some() && state.callbacks.is_empty() {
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
    let tp_id = match args.config {
        PerfProbeConfig::Raw(tp_id) => tp_id as u32,
        _ => {
            panic!("Invalid PerfProbeConfig for TracepointPerfEvent");
        }
    };
    let tp_manager = crate::debug::tracing::tracing_events_manager();
    let tp_map = tp_manager.tracepoint_map();
    let tp = tp_map.get(&tp_id).ok_or(SystemError::ENOENT)?;
    Ok(TracepointPerfEvent::new(args, tp))
}
