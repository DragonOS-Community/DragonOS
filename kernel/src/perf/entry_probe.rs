//! x86-64 probes at declared function entries. A symbol lookup alone never
//! authorizes modifying executable kernel text.
use super::{tracepoint::TracepointPerfEvent, util::PerfProbeArgs};
use system_error::SystemError;

const SYSCALL: &str = "dragonos_kernel::syscall::Syscall::handle";

pub(super) fn open(args: PerfProbeArgs) -> Result<TracepointPerfEvent, SystemError> {
    if args.name != SYSCALL {
        // SAFETY: the linked symbol tables are immutable. Only check membership.
        return match unsafe { crate::debug::traceback::addr_from_symbol(&args.name) } {
            Some(_) => Err(SystemError::EOPNOTSUPP_OR_ENOTSUP),
            None => Err(SystemError::ENOENT),
        };
    }
    #[cfg(feature = "ebpf")]
    return enabled::open(args);
    #[cfg(not(feature = "ebpf"))]
    Err(SystemError::EOPNOTSUPP_OR_ENOTSUP)
}

#[cfg(feature = "ebpf")]
pub(crate) use enabled::syscall_entry;
#[cfg(feature = "ebpf")]
pub(super) use enabled::Subscription;

#[cfg(feature = "ebpf")]
mod enabled {
    use super::*;
    use crate::{
        arch::kprobe::KProbeContext,
        perf::{util::PerfProbeConfig, BasicPerfEbpfCallBack},
        process::{ProcessControlBlock, ProcessManager},
        tracepoint::{TracePoint, TracePointCallBackFunc},
    };
    use alloc::{
        string::String,
        sync::{Arc, Weak},
    };
    use core::{
        mem::{offset_of, size_of},
        sync::atomic::{AtomicBool, Ordering},
    };

    // SAFETY: Syscall::handle runs in task context, never from NMI or MCE.
    crate::unsafe_define_maskable_static_key_false!(SYSCALL_KEY);
    static ENTRY: TracePoint = TracePoint::new(
        &SYSCALL_KEY,
        SYSCALL,
        "kprobes",
        |_| String::new(),
        String::new,
        size_of::<KProbeContext>(),
    );

    #[inline(always)]
    pub(crate) fn syscall_entry(number: usize, count: usize) {
        if crate::maskable_static_branch_unlikely!(SYSCALL_KEY) {
            dispatch(number, count);
        }
    }

    #[inline(never)]
    fn dispatch(number: usize, count: usize) {
        // The x86-64 Rust entry has a hidden result pointer before the syscall
        // number and slice. Keep unavailable registers and kernel pointers zero.
        let mut record = [0u8; size_of::<KProbeContext>()];
        for (offset, value) in [
            (offset_of!(KProbeContext, rsi), number as u64),
            (offset_of!(KProbeContext, rcx), count as u64),
            (
                offset_of!(KProbeContext, cs),
                u64::from(x86::segmentation::cs().bits()),
            ),
            (
                offset_of!(KProbeContext, ss),
                u64::from(x86::segmentation::ss().bits()),
            ),
        ] {
            record[offset..offset + 8].copy_from_slice(&value.to_ne_bytes());
        }
        // SRCU protects the callback list, not CPU affinity. Pin once for
        // the whole event so all subscribers see the same CPU and keep
        // their per-CPU map accesses local until execution completes.
        let _pin = crate::process::preempt::PreemptGuard::new();
        ENTRY.for_each_raw_callback(|cb| cb.call(&record));
    }

    pub(super) fn open(args: PerfProbeArgs) -> Result<TracepointPerfEvent, SystemError> {
        args.validate_probe_scope()?;
        if args.config != PerfProbeConfig::Raw(0)
            || args.offset != 0
            || args.read_format != 0
            || args.pid > 0
        {
            return Err(SystemError::EOPNOTSUPP_OR_ENOTSUP);
        }
        ENTRY.init_raw_callbacks()?;
        let subscription = Arc::try_new(Subscription {
            task: (args.pid == 0).then(|| Arc::downgrade(&ProcessManager::current_pcb())),
            cpu: args.cpu,
            closed: AtomicBool::new(false),
        })
        .map_err(|_| SystemError::ENOMEM)?;
        let mut event = TracepointPerfEvent::new(args, &ENTRY);
        event.subscription = Some(subscription);
        Ok(event)
    }

    pub(in crate::perf) struct Subscription {
        task: Option<Weak<ProcessControlBlock>>,
        cpu: i32,
        closed: AtomicBool,
    }

    impl Subscription {
        pub(in crate::perf) fn close(&self) {
            self.closed.store(true, Ordering::Release);
        }

        pub(in crate::perf) fn callback(
            self: &Arc<Self>,
            program: BasicPerfEbpfCallBack,
        ) -> Result<Arc<dyn TracePointCallBackFunc>, SystemError> {
            Ok(Arc::try_new(Callback(self.clone(), program)).map_err(|_| SystemError::ENOMEM)?)
        }
    }

    struct Callback(Arc<Subscription>, BasicPerfEbpfCallBack);
    impl TracePointCallBackFunc for Callback {
        fn call(&self, entry: &[u8]) {
            let scope = &self.0;
            if scope.closed.load(Ordering::Acquire)
                || (scope.cpu >= 0
                    && crate::smp::core::smp_get_processor_id().data() != scope.cpu as u32)
                || scope.task.as_ref().is_some_and(|task| {
                    task.as_ptr() != Arc::as_ptr(&ProcessManager::current_pcb())
                })
            {
                return;
            }
            let mut private = [0; size_of::<KProbeContext>()];
            private.copy_from_slice(entry);
            self.1.call(&mut private);
        }
    }
}
