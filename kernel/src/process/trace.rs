//! 进程/调度类 tracepoint 声明。
//!
//! 字段与 raw ABI 对齐 Linux 6.6 `include/trace/events/sched.h`。

use super::ProcessControlBlock;
use crate::unsafe_define_event_trace;

// SAFETY: sched_process_exec is emitted from the process exec path and is not
// reachable from x86 NMI/MCE handlers.
unsafe_define_event_trace!(
    sched_process_exec,
    TP_system(sched),
    TP_PROTO(filename: &[u8], pid: i32, old_pid: i32),
    TP_STRUCT__entry {
        __string(filename, filename),
        pid: i32,
        old_pid: i32,
    },
    TP_fast_assign {
        pid: pid,
        old_pid: old_pid,
    },
    TP_ident(__entry),
    TP_printk({
        let filename = alloc::string::String::from_utf8_lossy(__entry.filename);
        format!(
            "filename={} pid={} old_pid={}",
            filename, __entry.pid, __entry.old_pid
        )
    }),
    TP_print_fmt("\"filename=%s pid=%d old_pid=%d\", __get_str(filename), REC->pid, REC->old_pid")
);

// Keep the IRQ-disabling basic guard local to the name snapshot. Trace
// callbacks run after the guard drops and may fault on user memory.
fn exit_comm(task: &ProcessControlBlock) -> [u8; 16] {
    let basic = task.basic();
    let name = basic.name().as_bytes();
    let mut comm = [0u8; 16];
    let len = name.len().min(comm.len() - 1);
    comm[..len].copy_from_slice(&name[..len]);
    comm
}

// SAFETY: sched_process_exit is emitted from the process exit path
// (ProcessManager::exit) in process context and is not reachable from x86
// NMI/MCE handlers.
unsafe_define_event_trace!(
    sched_process_exit,
    TP_system(sched),
    TP_PROTO(task: &ProcessControlBlock),
    TP_STRUCT__entry {
        comm: [u8; 16],
        pid: i32,
        prio: i32,
    },
    TP_fast_assign {
        comm: exit_comm(task),
        pid: task.raw_pid().data() as i32,
        prio: task.sched_info().prio(),
    },
    TP_ident(__entry),
    TP_printk({
        let comm = core::str::from_utf8(&__entry.comm)
            .unwrap_or("")
            .trim_end_matches('\0');
        format!("comm={} pid={} prio={}", comm, __entry.pid, __entry.prio)
    })
);
