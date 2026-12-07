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
    if #[cfg(all(target_os = "none", not(all(target_arch = "x86_64", feature = "pvm"))))] {
        use core::sync::atomic::AtomicU8;

        static PANIC_COUNTER: AtomicU8 = AtomicU8::new(0);
    }
}

#[cfg(target_os = "none")]
use core::panic::PanicInfo;

#[cfg(all(target_os = "none", not(all(target_arch = "x86_64", feature = "pvm"))))]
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
    }
}

/// 全局的panic处理函数
///
#[cfg(all(target_os = "none", not(all(target_arch = "x86_64", feature = "pvm"))))]
#[panic_handler]
pub fn panic(info: &PanicInfo) -> ! {
    PANIC_COUNTER.fetch_add(1, core::sync::atomic::Ordering::Relaxed);
    error!(
        "Kernel Panic Occurred. raw_pid: {}",
        process::ProcessManager::current_pid().data()
    );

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
    struct UnwindTest;
    impl Drop for UnwindTest {
        fn drop(&mut self) {
            log::info!("Drop UnwindTest");
        }
    }
    log::error!("Test unwind");
    let res1 = unwinding::panic::catch_unwind(|| {
        let _unwind_test = UnwindTest;
        log::error!("Test panic...");
        panic!("Test panic");
    });
    assert!(res1.is_err());
    let res2 = unwinding::panic::catch_unwind(|| {
        let _unwind_test = UnwindTest;
        log::error!("Test no panic...");
        0
    });
    assert!(res2.is_ok());
}
