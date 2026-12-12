use crate::{
    arch::{
        init::{early_setup_arch, setup_arch, setup_arch_post},
        time::time_init,
        CurrentIrqArch, CurrentSMPArch, CurrentSchedArch,
    },
    driver::{
        acpi::acpi_init, base::init::driver_init, serial::serial_early_init,
        video::VideoRefreshManager,
    },
    exception::{bottom_half::irq_bottom_half_init, init::irq_init, InterruptArch},
    filesystem::{cgroup2::cgroup2_init, vfs::vcore::vfs_init},
    init::init_intertrait,
    libs::{
        futex::futex::Futex,
        lib_ui::{
            screen_manager::{scm_init, scm_reinit},
            textui::textui_init,
        },
        printk::early_init_logging,
    },
    mm::init::mm_init,
    process::{kthread::kthread_init, process_init, ProcessManager},
    rcu,
    sched::SchedArch,
    smp::{early_smp_init, SMPArch},
    syscall::{syscall_init, Syscall},
    time::{
        clocksource::clocksource_boot_finish, timekeeping::timekeeping_init, timer::timer_init,
    },
};
use log::warn;

use super::{
    boot::{boot_callback_except_early, boot_callbacks},
    cmdline::kenrel_cmdline_param_manager,
    version_info::get_kernel_build_info,
};

/// The entry point for the kernel
///
/// 前面可能会有一个架构相关的函数
pub fn start_kernel() -> ! {
    // 进入内核后，中断应该是关闭的
    assert!(!CurrentIrqArch::is_irq_enabled());

    do_start_kernel();

    CurrentSchedArch::initial_setup_sched_local();

    CurrentSchedArch::enable_sched_local();

    ProcessManager::arch_idle_func();
}

#[inline(never)]
fn do_start_kernel() {
    init_before_mem_init();

    // Print kernel version information after early init
    print_kernel_version();

    unsafe { mm_init() };

    init_platform_after_mm();
    init_bootstrap_task();
    early_smp_init().expect("early smp init failed");
    irq_init().expect("irq init failed");
    #[cfg(not(target_arch = "riscv64"))]
    setup_arch().expect("setup_arch failed");

    CurrentSMPArch::prepare_cpus().expect("prepare_cpus failed");
    // Bootstrap uses safe static PID limits; finalize CPU-scaled policy only
    // after the possible CPU set is known, before userspace can write sysctl.
    crate::process::pid::init_pid_limits();

    // sched_init();
    // 初始化中断下半部（softirq、bottom_half、tasklet）
    irq_bottom_half_init().expect("bottom half subsystem init failed");
    crate::filesystem::procfs::kmsg::kmsg_notification_init();
    Syscall::init().expect("syscall init failed");
    timekeeping_init();
    time_init();
    timer_init();
    kthread_init();
    setup_arch_post().expect("setup_arch_post failed");
    clocksource_boot_finish();
    #[cfg(target_arch = "x86_64")]
    crate::driver::clocksource::kvm_clock::init_boot_wall_clock();
    init_kernel_services();

    #[cfg(all(target_arch = "x86_64", feature = "kvm"))]
    if crate::arch::vm::vmx::vmx_init().is_err() {
        log::warn!("vmx init failed, will not be enabled");
    }
}

pub(crate) fn init_platform_after_mm() {
    if scm_reinit().is_ok() {
        if let Err(e) = textui_init() {
            warn!("Failed to init textui: {:?}", e);
        }
    }
    kenrel_cmdline_param_manager().init();
    boot_callback_except_early().expect("failed to initialize boot parameters");
    init_intertrait();
    syscall_init().expect("syscall init failed");
    vfs_init().expect("vfs init failed");
    driver_init().expect("driver init failed");
    acpi_init().expect("acpi init failed");
}

pub(crate) fn init_bootstrap_task() {
    crate::sched::sched_init();
    process_init();
    rcu::init();
    if let Err(e) = cgroup2_init() {
        warn!("cgroup2 init failed: {:?}", e);
    }
}

pub(crate) fn init_kernel_services() {
    #[cfg(target_arch = "x86_64")]
    crate::mm::page::init_zero_page();
    #[cfg(all(feature = "mm_frame_stats", target_arch = "x86_64"))]
    crate::arch::mm::LockedFrameAllocator::init_tracker();
    Futex::init();
    crate::bpf::init_bpf_system();
    crate::debug::jump_label::static_keys_init();
}

/// 在内存管理初始化之前，执行的初始化
#[inline(never)]
fn init_before_mem_init() {
    serial_early_init().expect("serial early init failed");

    let video_ok = unsafe { VideoRefreshManager::video_init().is_ok() };
    scm_init(video_ok);

    early_init_logging();

    early_setup_arch().expect("setup_arch failed");

    boot_callbacks()
        .init_kernel_cmdline()
        .inspect_err(|e| {
            log::error!("Failed to init kernel cmdline: {:?}", e);
        })
        .ok();
    kenrel_cmdline_param_manager().early_init();
}

/// Print kernel version information similar to Linux boot message
#[inline(never)]
fn print_kernel_version() {
    let info = get_kernel_build_info();

    // Log version information similar to Linux format
    log::info!(
        "DragonOS release {} version {} ({}) #{}",
        info.release,
        info.version,
        info.compiler_info.split(' ').next().unwrap_or("unknown"),
        info.git_commit,
    );

    log::info!(
        "build time: {} | git branch: {} | git commit: {} | build: {}@{}",
        info.build_time,
        info.git_branch,
        info.git_commit,
        info.build_user,
        info.build_host,
    );
}
