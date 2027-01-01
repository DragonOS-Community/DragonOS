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
mod enabled {
    use super::*;
    use crate::{
        arch::kprobe::KProbeContext,
        perf::{tracepoint::Subscription, util::PerfProbeConfig, BasicPerfEbpfCallBack},
        tracepoint::{TracePoint, TracePointCallBackFunc, TracePointEvent},
    };
    use alloc::{string::String, sync::Arc};
    use core::mem::{offset_of, size_of};

    // SAFETY: Syscall::handle runs in task context, never from NMI or MCE.
    crate::unsafe_define_maskable_static_key_false!(SYSCALL_KEY);
    static ENTRY: TracePoint = TracePoint::new(
        &SYSCALL_KEY,
        SYSCALL,
        "kprobes",
        false,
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
        ENTRY.emit_event(false, |consumers| consumers.submit(&record));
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
        let target = crate::perf::tracepoint::resolve_task(args.pid)?;
        ENTRY.init_raw_callbacks()?;
        TracepointPerfEvent::new(args, &ENTRY, target.as_ref(), false)
    }

    impl Subscription {
        pub(in crate::perf) fn callback(
            self: &Arc<Self>,
            program: BasicPerfEbpfCallBack,
        ) -> Result<Arc<dyn TracePointCallBackFunc>, SystemError> {
            Ok(Arc::try_new(Callback(self.clone(), program)).map_err(|_| SystemError::ENOMEM)?)
        }
    }

    struct Callback(Arc<Subscription>, BasicPerfEbpfCallBack);
    impl TracePointCallBackFunc for Callback {
        fn call(&self, event: &TracePointEvent<'_>) -> bool {
            if !self.0.matches(event) {
                return true;
            }
            let mut private = [0; size_of::<KProbeContext>()];
            private.copy_from_slice(event.entry);
            self.1.call(&mut private);
            true
        }
    }
}
