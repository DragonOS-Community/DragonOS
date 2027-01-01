//! Syscall tracepoints aligned with Linux 6.6 `include/trace/events/syscalls.h`.
//!
//! Syscall payload offsets match Linux syscall_trace_enter/exit and
//! perf_call_bpf_enter/exit on 64-bit architectures.
//!
//! sys_enter:
//! ```text
//! offset 0..8   : struct trace_entry (common_type/flags/preempt_count/pid)
//! offset 8      : int id (syscall nr, 4 bytes)
//! offset 12..16 : padding
//! offset 16..64 : unsigned long args[6]
//! ```
//!
//! sys_exit:
//! ```text
//! offset 0..8   : struct trace_entry
//! offset 8      : int id (syscall nr, 4 bytes)
//! offset 12..16 : padding
//! offset 16     : long ret
//! ```
//!
//! DragonOS packs the payload after the 8-byte `TraceEntry`, so an explicit
//! padding field keeps `args` and `ret` at offset 16 exactly like Linux.

use crate::arch::interrupt::TrapFrame;
use crate::arch::syscall::nr::{SYS_EXECVE, SYS_WRITE};
use crate::unsafe_define_event_trace;

// Dispatch passes all six registers, including unused slots. Materialize the
// tracing ABI only when a record consumer actually needs the payload.
fn raw_args(args: &[usize]) -> [u64; 6] {
    core::array::from_fn(|i| args[i] as u64)
}

// SAFETY: sys_enter_execve is emitted from syscall process context and is not
// reachable from x86 NMI/MCE handlers.
unsafe_define_event_trace!(
    sys_enter_execve,
    TP_system(syscalls),
    TP_PROTO(args: &[usize], frame: &TrapFrame),
    TP_user_mode(frame.is_from_user()),
    TP_task_raw_count(true),
    TP_STRUCT__entry {
        id: i32,
        __pad: u32,
        args: [u64; 6],
    },
    TP_fast_assign {
        id: SYS_EXECVE as i32,
        __pad: 0,
        args: raw_args(args),
    },
    TP_ident(__entry),
    TP_printk({
        format!(
            "id: {}, args: {:?}",
            __entry.id, __entry.args
        )
    })
);

// SAFETY: sys_exit_execve is emitted from syscall process context and is not
// reachable from x86 NMI/MCE handlers.
unsafe_define_event_trace!(
    sys_exit_execve,
    TP_system(syscalls),
    TP_PROTO(id: i32, ret: i64, frame: &TrapFrame),
    TP_user_mode(frame.is_from_user()),
    TP_task_raw_count(true),
    TP_STRUCT__entry {
        id: i32,
        __pad: u32,
        ret: i64,
    },
    TP_fast_assign {
        id: id,
        __pad: 0,
        ret: ret,
    },
    TP_ident(__entry),
    TP_printk({
        format!("id: {}, ret: {}", __entry.id, __entry.ret)
    })
);

// SAFETY: sys_enter_write is emitted from syscall process context and is not
// reachable from x86 NMI/MCE handlers.
unsafe_define_event_trace!(
    sys_enter_write,
    TP_system(syscalls),
    TP_PROTO(args: &[usize], frame: &TrapFrame),
    TP_user_mode(frame.is_from_user()),
    TP_task_raw_count(true),
    TP_STRUCT__entry {
        id: i32,
        __pad: u32,
        args: [u64; 6],
    },
    TP_fast_assign {
        id: SYS_WRITE as i32,
        __pad: 0,
        args: raw_args(args),
    },
    TP_ident(__entry),
    TP_printk({
        format!(
            "id: {}, args: {:?}",
            __entry.id, __entry.args
        )
    })
);
