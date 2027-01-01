use crate::{
    debug::jump_label::{disable_maskable_key, enable_maskable_key, MaskableStaticFalseKey},
    libs::mutex::Mutex,
    process::{CurrentTask, ProcessControlBlock, ProcessManager},
    rcu::srcu::SrcuDomain,
};
use alloc::{boxed::Box, format, string::String, sync::Arc, vec::Vec};
use core::{
    any::Any,
    fmt::Debug,
    ptr,
    sync::atomic::{AtomicBool, AtomicPtr, AtomicU32, Ordering},
};
use system_error::SystemError;

#[derive(Debug)]
#[repr(C, packed)]
pub struct TraceEntry {
    pub type_: u16,
    pub flags: u8,
    pub preempt_count: u8,
    pub pid: i32,
}

impl TraceEntry {
    pub fn trace_print_lat_fmt(&self) -> String {
        // todo!("Implement IRQs off logic");
        let irqs_off = '.';
        let resched = '.';
        let hardsoft_irq = '.';
        let mut preempt_low = '.';
        if self.preempt_count & 0xf != 0 {
            preempt_low = ((b'0') + (self.preempt_count & 0xf)) as char;
        }
        let mut preempt_high = '.';
        if self.preempt_count >> 4 != 0 {
            preempt_high = ((b'0') + (self.preempt_count >> 4)) as char;
        }
        format!(
            "{}{}{}{}{}",
            irqs_off, resched, hardsoft_irq, preempt_low, preempt_high
        )
    }
}

pub struct TracePoint {
    name: &'static str,
    system: &'static str,
    key: &'static MaskableStaticFalseKey,
    id: AtomicU32,
    callbacks: AtomicPtr<TracePointSnapshot>,
    callback_update: Mutex<()>,
    enable_state: Mutex<TracePointEnableState>,
    trace_pipe_enabled: AtomicBool,
    trace_entry_fmt_func: fn(&[u8]) -> String,
    trace_print_func: fn() -> String,
    flags: u8,
    /// Linux TRACE_EVENT_FL_CAP_ANY for task counters, separate from record flags.
    pub(crate) task_raw_count: bool,
    fixed_size: usize,
}

// The callback vector is immutable after publication. Raw lists may be
// updated in place under callback_update so unlink never needs an allocation.
struct TracePointSnapshot {
    programs: AtomicPtr<RawCallback>,
    counters: AtomicPtr<RawCallback>,
    callbacks: Vec<TracePointFunc>,
}

impl TracePointSnapshot {
    fn new() -> Self {
        Self {
            callbacks: Vec::new(),
            programs: AtomicPtr::new(ptr::null_mut()),
            counters: AtomicPtr::new(ptr::null_mut()),
        }
    }

    fn try_clone(&self) -> Result<Self, SystemError> {
        let mut callbacks = Vec::new();
        callbacks
            .try_reserve_exact(self.callbacks.len())
            .map_err(|_| SystemError::ENOMEM)?;
        callbacks.extend(self.callbacks.iter().cloned());
        // The writer holds callback_update until publication. Retired heads
        // remain readable under SRCU but do not own the linked nodes.
        Ok(Self {
            callbacks,
            programs: AtomicPtr::new(self.programs.load(Ordering::Relaxed)),
            counters: AtomicPtr::new(self.counters.load(Ordering::Relaxed)),
        })
    }
}

/// The tracepoint owns linked nodes. Removal preserves next until every SRCU
/// reader that could have reached the node has left its read-side section.
struct RawCallback {
    callback: Arc<dyn TracePointCallBackFunc>,
    next: AtomicPtr<RawCallback>,
}

struct RawCallbacks<'a>(Option<&'a RawCallback>);

impl<'a> Iterator for RawCallbacks<'a> {
    type Item = &'a dyn TracePointCallBackFunc;

    fn next(&mut self) -> Option<Self::Item> {
        let node = self.0?;
        // SAFETY: the iterator cannot escape the tracepoint SRCU read section.
        self.0 = unsafe { node.next.load(Ordering::Acquire).as_ref() };
        Some(node.callback.as_ref())
    }
}

static TRACEPOINT_SRCU: AtomicPtr<SrcuDomain> = AtomicPtr::new(ptr::null_mut());

fn tracepoint_srcu() -> Result<&'static SrcuDomain, SystemError> {
    let ptr = TRACEPOINT_SRCU.load(Ordering::Acquire);
    if ptr.is_null() {
        Err(SystemError::ENODEV)
    } else {
        // SAFETY: the global tracepoint domain is intentionally never destroyed.
        Ok(unsafe { &*ptr })
    }
}

pub(crate) fn tracepoint_srcu_init() -> Result<(), SystemError> {
    if !TRACEPOINT_SRCU.load(Ordering::Acquire).is_null() {
        return Ok(());
    }
    let domain =
        Box::try_new(SrcuDomain::try_new("tracepoint")?).map_err(|_| SystemError::ENOMEM)?;
    let raw = Box::into_raw(domain);
    if TRACEPOINT_SRCU
        .compare_exchange(ptr::null_mut(), raw, Ordering::AcqRel, Ordering::Acquire)
        .is_err()
    {
        // SAFETY: another initializer won publication; this Box was never shared.
        unsafe { drop(Box::from_raw(raw)) };
    }
    Ok(())
}

struct TracepointDepthGuard<'a>(&'a ProcessControlBlock);

impl<'a> TracepointDepthGuard<'a> {
    fn enter(task: &'a ProcessControlBlock) -> Self {
        task.tracepoint_srcu_depth.fetch_add(1, Ordering::Relaxed);
        Self(task)
    }
}

fn tracepoint_read_held_by_current() -> bool {
    ProcessManager::current_pcb()
        .tracepoint_srcu_depth
        .load(Ordering::Relaxed)
        != 0
}

impl Drop for TracepointDepthGuard<'_> {
    fn drop(&mut self) {
        let previous = self.0.tracepoint_srcu_depth.fetch_sub(1, Ordering::Relaxed);
        assert!(previous != 0, "tracepoint SRCU depth underflow");
    }
}

#[derive(Debug)]
struct TracePointEnableState {
    users: usize,
    trace_pipe_enabled: bool,
}

impl core::fmt::Debug for TracePoint {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("TracePoint")
            .field("name", &self.name)
            .field("system", &self.system)
            .field("id", &self.id())
            .field("flags", &self.flags)
            .finish()
    }
}

#[derive(Debug)]
#[repr(C)]
pub struct CommonTracePointMeta {
    pub trace_point: &'static TracePoint,
    pub print_func: fn(),
}

#[derive(Debug, Clone)]
pub struct TracePointFunc {
    pub func: fn(),
    pub data: Arc<dyn Any + Send + Sync>,
}

/// A single dispatch uses the same task and pinned CPU for every subscriber.
pub struct TracePointEvent<'a> {
    pub task: &'a ProcessControlBlock,
    pub cpu: u32,
    pub user_mode: bool,
    pub entry: &'a [u8],
}

pub trait TracePointCallBackFunc: Send + Sync {
    /// A program can veto counter delivery. Counters run after all programs.
    fn call(&self, event: &TracePointEvent<'_>) -> bool;
    fn is_counter(&self) -> bool {
        false
    }
}

/// The two heads are sampled once under SRCU. When no program needs a payload
/// a concurrent attachment cannot enter the count-only dispatch.
pub(crate) struct TraceEventConsumers<'a> {
    pub(crate) task: &'a ProcessControlBlock,
    programs: RawCallbacks<'a>,
    counters: RawCallbacks<'a>,
    user_mode: bool,
}

impl TraceEventConsumers<'_> {
    pub(crate) fn submit(self, entry: &[u8]) {
        if self.programs.0.is_none() && self.counters.0.is_none() {
            return;
        }
        let _pin = crate::process::preempt::PreemptGuard::new();
        let event = TracePointEvent {
            task: self.task,
            cpu: crate::smp::core::smp_get_processor_id().data(),
            user_mode: self.user_mode,
            entry,
        };
        // Linux runs all attached programs, including those after a rejection.
        let mut accepted = true;
        for program in self.programs {
            accepted &= program.call(&event);
        }
        if accepted {
            for counter in self.counters {
                counter.call(&event);
            }
        }
    }
}

/// Field codec used by dynamic records and by fixed-record formatters.
///
/// The codec writes fields explicitly instead of copying a Rust structure's
/// object representation, so padding bytes never become part of the ABI.
pub trait TraceEventField: Copy {
    const SIZE: usize;
    const ALIGN: usize;
    const SIGNED: bool;
    const TYPE_NAME: &'static str;

    fn write_ne(self, dst: &mut [u8]) -> bool;
    fn read_ne(src: &[u8]) -> Option<Self>;
}

macro_rules! impl_trace_event_field {
    ($($ty:ty),* $(,)?) => {
        $(
            impl TraceEventField for $ty {
                const SIZE: usize = core::mem::size_of::<Self>();
                const ALIGN: usize = core::mem::align_of::<Self>();
                const SIGNED: bool = <$ty>::MIN != 0;
                const TYPE_NAME: &'static str = stringify!($ty);

                fn write_ne(self, dst: &mut [u8]) -> bool {
                    let bytes = self.to_ne_bytes();
                    if dst.len() != bytes.len() {
                        return false;
                    }
                    dst.copy_from_slice(&bytes);
                    true
                }

                fn read_ne(src: &[u8]) -> Option<Self> {
                    Some(<$ty>::from_ne_bytes(src.try_into().ok()?))
                }
            }
        )*
    };
}

impl_trace_event_field!(i8, i16, i32, i64, isize, u8, u16, u32, u64, usize);

macro_rules! impl_trace_array_field {
    ($item:ty, $len:expr) => {
        impl TraceEventField for [$item; $len] {
            const SIZE: usize = core::mem::size_of::<Self>();
            const ALIGN: usize = core::mem::align_of::<Self>();
            const SIGNED: bool = false;
            const TYPE_NAME: &'static str = stringify!([$item; $len]);

            fn write_ne(self, dst: &mut [u8]) -> bool {
                dst.len() == Self::SIZE
                    && self
                        .into_iter()
                        .zip(dst.chunks_exact_mut(<$item as TraceEventField>::SIZE))
                        .all(|(field, bytes)| field.write_ne(bytes))
            }

            fn read_ne(src: &[u8]) -> Option<Self> {
                if src.len() != Self::SIZE {
                    return None;
                }
                let mut value = [0; $len];
                for (field, bytes) in value
                    .iter_mut()
                    .zip(src.chunks_exact(<$item as TraceEventField>::SIZE))
                {
                    *field = <$item as TraceEventField>::read_ne(bytes)?;
                }
                Some(value)
            }
        }
    };
}

impl_trace_array_field!(u8, 16);
impl_trace_array_field!(u8, 64);
impl_trace_array_field!(u64, 6);

impl TracePoint {
    /// Minimum record length, excluding any dynamic string payload.
    pub const fn fixed_size(&self) -> usize {
        self.fixed_size
    }

    pub(crate) const fn new(
        key: &'static MaskableStaticFalseKey,
        name: &'static str,
        system: &'static str,
        task_raw_count: bool,
        fmt_func: fn(&[u8]) -> String,
        trace_print_func: fn() -> String,
        fixed_size: usize,
    ) -> Self {
        Self {
            name,
            system,
            key,
            id: AtomicU32::new(0),
            fixed_size,
            flags: 0,
            task_raw_count,
            trace_entry_fmt_func: fmt_func,
            trace_print_func,
            callbacks: AtomicPtr::new(ptr::null_mut()),
            callback_update: Mutex::new(()),
            enable_state: Mutex::new(TracePointEnableState {
                users: 0,
                trace_pipe_enabled: false,
            }),
            trace_pipe_enabled: AtomicBool::new(false),
        }
    }

    pub(crate) fn init_callbacks(
        &self,
        func: fn(),
        data: Box<dyn Any + Sync + Send>,
    ) -> Result<(), SystemError> {
        if !self.callbacks.load(Ordering::Acquire).is_null() {
            return Ok(());
        }
        let mut snapshot = TracePointSnapshot::new();
        snapshot
            .callbacks
            .try_reserve_exact(1)
            .map_err(|_| SystemError::ENOMEM)?;
        snapshot.callbacks.push(TracePointFunc {
            func,
            data: data.into(),
        });
        self.publish_initial_snapshot(snapshot)
    }

    /// Function entries have raw subscribers only. Initialize on first open.
    #[cfg(all(target_arch = "x86_64", feature = "ebpf"))]
    pub(crate) fn init_raw_callbacks(&self) -> Result<(), SystemError> {
        if !self.callbacks.load(Ordering::Acquire).is_null() {
            return Ok(());
        }
        self.publish_initial_snapshot(TracePointSnapshot::new())
    }

    fn publish_initial_snapshot(&self, snapshot: TracePointSnapshot) -> Result<(), SystemError> {
        let snapshot = Box::try_new(snapshot).map_err(|_| SystemError::ENOMEM)?;
        let raw = Box::into_raw(snapshot);
        if self
            .callbacks
            .compare_exchange(ptr::null_mut(), raw, Ordering::AcqRel, Ordering::Acquire)
            .is_err()
        {
            // SAFETY: this allocation was not published.
            unsafe { drop(Box::from_raw(raw)) };
        }
        Ok(())
    }

    fn update_callbacks(
        &self,
        change: impl FnOnce(&mut TracePointSnapshot) -> Result<(), SystemError>,
    ) -> Result<(), SystemError> {
        if tracepoint_read_held_by_current() {
            return Err(SystemError::EDEADLK_OR_EDEADLOCK);
        }
        let domain = tracepoint_srcu()?;
        domain.validate_update_context()?;
        let update = self.callback_update.lock();
        let old = self.callbacks.load(Ordering::Acquire);
        if old.is_null() {
            return Err(SystemError::ENODEV);
        }
        // SAFETY: callback_update serializes publication and old remains owned by the slot.
        let mut next = unsafe { &*old }.try_clone()?;
        change(&mut next)?;
        let next = Box::try_new(next).map_err(|_| SystemError::ENOMEM)?;
        let old = self.callbacks.swap(Box::into_raw(next), Ordering::AcqRel);
        drop(update);
        domain.synchronize_after_publication();
        // SAFETY: old was removed exactly once and the GP covers every prior reader.
        // Drop outside callback_update because callback-owned data may re-enter this tracepoint.
        unsafe { drop(Box::from_raw(old)) };
        Ok(())
    }

    /// Returns the name of the tracepoint.
    pub fn name(&self) -> &'static str {
        self.name
    }

    /// Returns the system of the tracepoint.
    pub fn system(&self) -> &'static str {
        self.system
    }

    /// Sets the ID of the tracepoint.
    pub(crate) fn set_id(&self, id: u32) {
        self.id.store(id, core::sync::atomic::Ordering::Relaxed);
    }

    /// Returns the ID of the tracepoint.
    pub fn id(&self) -> u32 {
        self.id.load(core::sync::atomic::Ordering::Relaxed)
    }

    /// Returns the flags of the tracepoint.
    pub fn flags(&self) -> u8 {
        self.flags
    }

    /// Returns the format function for the tracepoint.
    pub(crate) fn fmt_func(&self) -> fn(&[u8]) -> String {
        self.trace_entry_fmt_func
    }

    /// Returns a string representation of the format function for the tracepoint.
    ///
    /// You can use `cat /sys/kernel/debug/tracing/events/syscalls/sys_enter_openat/format` in linux
    /// to see the format of the tracepoint.
    pub fn print_fmt(&self) -> String {
        let post_str = (self.trace_print_func)();
        format!("name: {}\nID: {}\n{}\n", self.name(), self.id(), post_str)
    }

    /// Register a callback function to the tracepoint
    pub fn register(
        &self,
        func: fn(),
        data: Box<dyn Any + Sync + Send>,
    ) -> Result<(), SystemError> {
        let ptr = func as usize;
        let data: Arc<dyn Any + Sync + Send> = data.into();
        let retained = data.clone();
        let result = self.update_callbacks(|snapshot| {
            if snapshot
                .callbacks
                .iter()
                .any(|item| item.func as usize == ptr)
            {
                return Err(SystemError::EEXIST);
            }
            snapshot
                .callbacks
                .try_reserve(1)
                .map_err(|_| SystemError::ENOMEM)?;
            snapshot.callbacks.push(TracePointFunc { func, data });
            Ok(())
        });
        // Keep failed pre-publication cleanup from becoming a final Drop under
        // callback_update; arbitrary data destruction happens after return.
        drop(retained);
        result
    }

    /// Unregister a callback function from the tracepoint
    pub fn unregister(&self, func: fn()) -> Result<(), SystemError> {
        let func_ptr = func as usize;
        self.update_callbacks(|snapshot| {
            let index = snapshot
                .callbacks
                .iter()
                .position(|item| item.func as usize == func_ptr)
                .ok_or(SystemError::ENOENT)?;
            snapshot.callbacks.remove(index);
            Ok(())
        })
    }

    /// Iterate over all registered callback functions
    pub fn callback_list(&self, f: &dyn Fn(&TracePointFunc)) {
        let Ok(domain) = tracepoint_srcu() else {
            return;
        };
        let _guard = domain.read_lock_notrace();
        let current = CurrentTask::capture();
        let _depth = TracepointDepthGuard::enter(current.pcb());
        let snapshot = self.callbacks.load(Ordering::Acquire);
        if snapshot.is_null() {
            return;
        }
        // SAFETY: snapshot reclamation waits for this SRCU guard.
        for trace_func in unsafe { &*snapshot }.callbacks.iter() {
            f(trace_func);
        }
    }

    /// Counter insertion uses the head. Other operations look up the listener
    /// by allocation identity, which its owner keeps alive until unlink.
    fn raw_link<'a>(
        &'a self,
        callback: &dyn TracePointCallBackFunc,
        inserting: bool,
        _update: &'a crate::libs::mutex::MutexGuard<'_, ()>,
    ) -> Result<&'a AtomicPtr<RawCallback>, SystemError> {
        // SAFETY: callback_update pins the published snapshot for this borrow.
        let snapshot = unsafe { self.callbacks.load(Ordering::Acquire).as_ref() }
            .ok_or(SystemError::ENODEV)?;
        let mut link = if callback.is_counter() {
            if inserting {
                return Ok(&snapshot.counters);
            }
            &snapshot.counters
        } else {
            &snapshot.programs
        };
        // SAFETY: callback_update excludes unlink and retirement of every
        // currently linked node until the returned link is no longer used.
        while let Some(node) = unsafe { link.load(Ordering::Acquire).as_ref() } {
            if ptr::addr_eq(node.callback.as_ref(), callback) {
                break;
            }
            link = &node.next;
        }
        Ok(link)
    }

    pub(crate) fn enable_raw_callback(
        &self,
        callback: Arc<dyn TracePointCallBackFunc>,
    ) -> Result<(), SystemError> {
        if tracepoint_read_held_by_current() {
            return Err(SystemError::EDEADLK_OR_EDEADLOCK);
        }
        tracepoint_srcu()?.validate_update_context()?;
        let node = Box::try_new(RawCallback {
            callback,
            next: AtomicPtr::new(ptr::null_mut()),
        })
        .map_err(|_| SystemError::ENOMEM)?;
        let update = self.callback_update.lock();
        // Counter enablement is serialized by its event mutex. Every counter
        // runs after all programs, so counters need no ordering among themselves.
        // Programs retain attachment order.
        let link = self.raw_link(node.callback.as_ref(), true, &update)?;
        let current = link.load(Ordering::Relaxed);
        if !current.is_null() {
            if !node.callback.is_counter() {
                return Err(SystemError::EEXIST);
            }
            node.next.store(current, Ordering::Relaxed);
        }
        self.acquire_enable()?;
        link.store(Box::into_raw(node), Ordering::Release);
        Ok(())
    }

    pub(crate) fn disable_raw_callback(
        &self,
        callback: &dyn TracePointCallBackFunc,
    ) -> Result<(), SystemError> {
        if tracepoint_read_held_by_current() {
            return Err(SystemError::EDEADLK_OR_EDEADLOCK);
        }
        let domain = tracepoint_srcu()?;
        domain.validate_update_context()?;
        let update = self.callback_update.lock();
        let link = self.raw_link(callback, false, &update)?;
        let raw = link.load(Ordering::Relaxed);
        // SAFETY: callback_update keeps this node linked and alive.
        let node = unsafe { raw.as_ref() }.ok_or(SystemError::ENOENT)?;
        self.release_enable()?;
        link.store(node.next.load(Ordering::Relaxed), Ordering::Release);
        drop(update);
        domain.synchronize_after_publication();
        // SAFETY: this writer unlinked the Box and all prior readers have left.
        unsafe { drop(Box::from_raw(raw)) };
        Ok(())
    }

    pub(crate) fn emit_event(
        &self,
        user_mode: bool,
        format_record: impl FnOnce(TraceEventConsumers<'_>),
    ) {
        let Ok(domain) = tracepoint_srcu() else {
            return;
        };
        let current = CurrentTask::capture();
        let task = current.pcb();
        let needs_guard = task.tracepoint_srcu_depth.load(Ordering::Relaxed) == 0;
        let _guard = needs_guard.then(|| domain.read_lock_notrace());
        let _depth = needs_guard.then(|| TracepointDepthGuard::enter(task));
        // SAFETY: the read section also protects the published snapshot.
        let Some(snapshot) = (unsafe { self.callbacks.load(Ordering::Acquire).as_ref() }) else {
            return;
        };
        // SAFETY: unlinking waits for the enclosing or local SRCU reader.
        // Neither iterator can escape the formatting callback.
        let programs = RawCallbacks(unsafe { snapshot.programs.load(Ordering::Acquire).as_ref() });
        let counters = RawCallbacks(unsafe { snapshot.counters.load(Ordering::Acquire).as_ref() });
        let needs_payload = programs.0.is_some() || self.is_trace_pipe_enabled();
        let consumers = TraceEventConsumers {
            task,
            programs,
            counters,
            user_mode,
        };
        if needs_payload {
            format_record(consumers);
        } else {
            consumers.submit(&[]);
        }
    }

    /// Acquire one active consumer reference.
    pub fn acquire_enable(&self) -> Result<(), SystemError> {
        crate::text_patch::validate_control_context().map_err(SystemError::from)?;
        let mut state = self.enable_state.lock();
        let users = state
            .users
            .checked_add(1)
            .expect("tracepoint enable reference overflow");
        if state.users == 0 {
            enable_maskable_key(self.key).map_err(SystemError::from)?;
        }
        state.users = users;
        Ok(())
    }

    /// Release one active consumer reference.
    pub fn release_enable(&self) -> Result<(), SystemError> {
        crate::text_patch::validate_control_context().map_err(SystemError::from)?;
        let mut state = self.enable_state.lock();
        let users = state
            .users
            .checked_sub(1)
            .expect("tracepoint enable reference underflow");
        if users == 0 {
            disable_maskable_key(self.key).map_err(SystemError::from)?;
        }
        state.users = users;
        Ok(())
    }

    /// Set the tracefs recording owner state. Repeated writes are idempotent.
    pub fn set_trace_pipe_enabled(&self, enabled: bool) -> Result<(), SystemError> {
        crate::text_patch::validate_control_context().map_err(SystemError::from)?;
        let mut state = self.enable_state.lock();
        if state.trace_pipe_enabled == enabled {
            return Ok(());
        }

        if enabled {
            let users = state
                .users
                .checked_add(1)
                .expect("tracepoint enable reference overflow");
            if state.users == 0 {
                enable_maskable_key(self.key).map_err(SystemError::from)?;
            }
            state.users = users;
            state.trace_pipe_enabled = true;
            self.trace_pipe_enabled.store(true, Ordering::Release);
        } else {
            let users = state
                .users
                .checked_sub(1)
                .expect("tracepoint enable reference underflow");
            if users == 0 {
                disable_maskable_key(self.key).map_err(SystemError::from)?;
            }
            state.users = users;
            state.trace_pipe_enabled = false;
            self.trace_pipe_enabled.store(false, Ordering::Release);
        }
        Ok(())
    }

    /// Whether tracefs owns an active recording reference.
    pub fn is_trace_pipe_enabled(&self) -> bool {
        self.trace_pipe_enabled.load(Ordering::Acquire)
    }
}
