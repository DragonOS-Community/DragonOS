pub mod hook;
#[cfg(all(target_os = "none", not(all(target_arch = "x86_64", feature = "pvm"))))]
use alloc::boxed::Box;
use cfg_if::cfg_if;
#[cfg(all(target_os = "none", not(all(target_arch = "x86_64", feature = "pvm"))))]
use core::hint::spin_loop;

#[cfg(all(target_os = "none", not(all(target_arch = "x86_64", feature = "pvm"))))]
use log::error;

#[cfg(all(target_os = "none", not(all(target_arch = "x86_64", feature = "pvm"))))]
use crate::process;
use system_error::SystemError;

cfg_if! {
    if #[cfg(all(target_os = "none", not(target_arch = "x86_64")))] {
        use core::sync::atomic::AtomicU8;

        static PANIC_COUNTER: AtomicU8 = AtomicU8::new(0);
    }
}

#[cfg(target_os = "none")]
use core::panic::PanicInfo;

#[cfg(all(target_os = "none", not(target_arch = "x86_64")))]
const MAX_PANIC_COUNT: u8 = 2;

#[cfg(all(target_os = "none", not(all(target_arch = "x86_64", feature = "pvm"))))]
#[derive(Debug)]
struct PanicGuard;

#[cfg(all(target_os = "none", not(all(target_arch = "x86_64", feature = "pvm"))))]
impl PanicGuard {
    pub fn new() -> Self {
        crate::arch::panic_pre_work();
        Self
    }
}

#[cfg(all(target_os = "none", not(all(target_arch = "x86_64", feature = "pvm"))))]
impl Drop for PanicGuard {
    fn drop(&mut self) {
        crate::arch::panic_post_work();
        // The kernel catch boundary consumes the payload on the same task,
        // even if the scheduler migrated it while unwinding.
        #[cfg(target_arch = "x86_64")]
        process::ProcessManager::current_pcb()
            .flags()
            .remove(process::ProcessFlags::PANICKING);
    }
}

/// 全局的panic处理函数
///
#[cfg(all(target_os = "none", not(all(target_arch = "x86_64", feature = "pvm"))))]
#[panic_handler]
pub fn panic(info: &PanicInfo) -> ! {
    #[cfg(not(target_arch = "x86_64"))]
    PANIC_COUNTER.fetch_add(1, core::sync::atomic::Ordering::Relaxed);
    #[cfg(target_arch = "x86_64")]
    let pid = {
        use crate::{arch::CurrentIrqArch, exception::InterruptArch};

        // Keep local IRQ depth and the idle stack lookup on the same CPU.
        // Restore the original IRQ state only for a task that can unwind.
        let _irq = unsafe { CurrentIrqArch::save_and_disable_irq() };
        crate::debug::fatal::halt_if_active();
        if !info.can_unwind() || crate::arch::panic_requires_stop() {
            crate::debug::fatal::terminal_panic(info);
        }
        let Some(task) = process::ProcessControlBlock::panic_task() else {
            crate::debug::fatal::terminal_panic(info);
        };
        if !task.flags().try_begin_panic() {
            crate::debug::fatal::terminal_panic(info);
        }
        task.raw_pid()
    };
    #[cfg(not(target_arch = "x86_64"))]
    let pid = process::ProcessManager::current_pid();
    error!("Kernel Panic Occurred. raw_pid: {}", pid.data());

    match info.location() {
        Some(loc) => {
            println!(
                "Location:\n\tFile: {}\n\tLine: {}, Column: {}",
                loc.file(),
                loc.line(),
                loc.column()
            );
        }
        None => {
            println!("No location info");
        }
    }
    println!("Message:\n\t{}", info.message());
    #[cfg(not(target_arch = "x86_64"))]
    if PANIC_COUNTER.load(core::sync::atomic::Ordering::Relaxed) > MAX_PANIC_COUNT {
        println!(
            "Panic Counter: {}, too many panics, halt.",
            PANIC_COUNTER.load(core::sync::atomic::Ordering::Relaxed)
        );
        loop {}
    }

    #[cfg(not(target_arch = "loongarch64"))]
    if info.can_unwind() {
        let guard = Box::new(PanicGuard::new());
        hook::print_stack_trace();
        let _res = unwinding::panic::begin_panic(guard);
        // log::error!("panic unreachable: {:?}", _res.0);
    }
    if process::ProcessManager::initialized() {
        let current_pid = process::ProcessManager::current_pid();
        if current_pid.data() == 0 {
            println!("Current PCB:\n\t<idle task pid=0, cannot exit>");
            loop {
                spin_loop();
            }
        }

        println!(
            "Current PCB:\n\t{:?}",
            process::ProcessManager::current_pcb()
        );
        process::ProcessManager::exit(usize::MAX);
    } else {
        println!("Current PCB:\n\t<unavailable before process manager init>");
        loop {
            spin_loop();
        }
    }
}

#[cfg(all(target_os = "none", target_arch = "x86_64", feature = "pvm"))]
#[panic_handler]
fn panic(info: &PanicInfo) -> ! {
    crate::arch::x86_64::pvm::early_panic(info);
}

/// The wrapper of `unwinding::panic::begin_panic`. If the panic is
/// caught, it will return the result of the function.
/// If the panic is not caught, it will return an error.
#[cfg(not(target_arch = "loongarch64"))]
pub fn kernel_catch_unwind<R, F: FnOnce() -> R>(f: F) -> Result<R, SystemError> {
    let res = unwinding::panic::catch_unwind(f);
    match res {
        Ok(r) => Ok(r),
        Err(e) => {
            log::error!("Catch Unwind Error: {:?}", e);
            Err(SystemError::MAXERRNO)
        }
    }
}

#[cfg(not(target_arch = "loongarch64"))]
#[allow(unused)]
pub fn test_unwind() {
    use core::cell::Cell;

    struct Witness<'a>(&'a Cell<usize>);
    impl Drop for Witness<'_> {
        fn drop(&mut self) {
            self.0.set(self.0.get() + 1);
        }
    }

    let drops = Cell::new(0);
    let result = kernel_catch_unwind(|| {
        let _witness = Witness(&drops);
        panic!("task unwind selftest");
    });
    assert_eq!(result, Err::<(), _>(SystemError::MAXERRNO));
    assert_eq!(drops.get(), 1);
    assert_eq!(kernel_catch_unwind(|| 42), Ok(42));
}

#[cfg(all(
    feature = "panic_selftest",
    target_arch = "x86_64",
    not(feature = "pvm")
))]
pub(crate) static PANIC_IN_IDLE: core::sync::atomic::AtomicBool =
    core::sync::atomic::AtomicBool::new(false);
