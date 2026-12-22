#![no_main] // <1>
#![no_std]
#![feature(alloc_error_handler)]
#![feature(allocator_api)]
#![feature(arbitrary_self_types)]
#![feature(const_for)]
#![feature(const_trait_impl)]
#![feature(core_intrinsics)]
#![feature(c_variadic)]
#![feature(c_void_variant)]
#![feature(fn_align)]
#![feature(linked_list_retain)]
#![feature(ptr_internals)]
#![feature(slice_pattern)]
#![feature(slice_ptr_get)]
#![feature(negative_impls)]
#![feature(sync_unsafe_cell)]
#![feature(linkage)]
#![feature(panic_can_unwind)]
// The kernel's object graph is one strongly-connected component, so proving
// `Send`/`Sync` for a type such as `File` walks an obligation chain of roughly
// 130 levels through it -- just past rustc's default budget of 128, which
// overflowed as `E0275` on riscv64 and loongarch64 once `/proc/net/arp` began
// pinning its network namespace per file. The budget is load-bearing rather
// than cosmetic: the generated code measurably differs between budgets (the
// kernel crate's `.text` grows by ~2.6% from 128 to 256), so it is not a cap
// that is never reached. 256 is the value rustc suggests for this diagnostic
// and sets the budget to about twice the measured depth. If it ever overflows
// again, measure the new depth and raise the limit; do not drop an edge from
// the type graph to fit the budget.
#![recursion_limit = "256"]
#![allow(
    static_mut_refs,
    non_local_definitions,
    internal_features,
    non_upper_case_globals
)]
// clippy的配置
#![deny(clippy::all)]
// 取消下面的注释以启用clippy对栈帧大小的检查
// #![deny(clippy::large_stack_frames)]
// #![deny(clippy::large_const_arrays)]

// DragonOS允许在函数中使用return语句（尤其是长函数时，我们推荐这么做）
#![allow(
    clippy::macro_metavars_in_unsafe,
    clippy::upper_case_acronyms,
    clippy::single_char_pattern,
    clippy::needless_return,
    clippy::needless_pass_by_ref_mut,
    clippy::let_and_return,
    clippy::bad_bit_mask
)]

#[cfg(test)]
#[macro_use]
extern crate std;

/// 导出x86_64架构相关的代码，命名为arch模块
#[macro_use]
mod arch;
#[macro_use]
mod libs;
#[macro_use]
mod include;
#[cfg(feature = "ebpf")]
mod bpf;
mod cbpf;
mod cgroup;
mod debug;
mod driver; // 如果driver依赖了libs，应该在libs后面导出
mod exception;
mod filesystem;
mod init;
mod ipc;
mod misc;
mod mm;
mod net;
mod perf;
mod process;
mod rcu;
mod sched;
mod security;
mod smp;
mod syscall;
mod text_patch;
mod time;
mod tracepoint;
#[cfg(target_arch = "x86_64")]
mod virt;

#[macro_use]
extern crate alloc;
#[macro_use]
extern crate atomic_enum;
#[macro_use]
extern crate bitflags;
extern crate elf;
#[macro_use]
extern crate lazy_static;
extern crate num;
#[macro_use]
extern crate num_derive;
extern crate smoltcp;
#[macro_use]
extern crate intertrait;
#[cfg(target_arch = "x86_64")]
extern crate x86;
#[macro_use]
extern crate kcmdline_macros;
extern crate klog_types;
#[cfg(any(target_arch = "x86_64", target_arch = "riscv64"))]
extern crate uefi;
#[cfg(any(target_arch = "x86_64", target_arch = "riscv64"))]
extern crate uefi_raw;
#[macro_use]
extern crate wait_queue_macros;

use crate::mm::allocator::kernel_allocator::KernelAllocator;

// 声明全局的分配器
#[cfg_attr(not(test), global_allocator)]
pub static KERNEL_ALLOCATOR: KernelAllocator = KernelAllocator;
