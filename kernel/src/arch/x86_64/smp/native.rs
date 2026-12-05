#![allow(function_casts_as_integer)]

use core::{
    hint::spin_loop,
    sync::atomic::{compiler_fence, fence, Ordering},
};

use kdepends::memoffset::offset_of;
use log::debug;
use raw_cpuid::CpuId;
use system_error::SystemError;

use crate::{
    arch::{
        interrupt::ipi::{ipi_send_smp_init, ipi_send_smp_init_deassert, ipi_send_smp_startup},
        mm::{LowAddressRemapping, X86_64MMArch},
        process::table::TSSManager,
        CurrentIrqArch, CurrentTimeArch, MMArch,
    },
    exception::InterruptArch,
    mm::{MemoryManagementArch, PhysAddr, VirtAddr, IDLE_PROCESS_ADDRESS_SPACE},
    process::ProcessManager,
    smp::{
        core::smp_get_processor_id,
        cpu::{smp_cpu_manager, ProcessorId},
        init::smp_ap_start_stage2,
    },
    time::TimeArch,
};

use super::X86_64SMPArch;

extern "C" {
    /// AP处理器启动时，会将CR3设置为这个值
    pub static mut __APU_START_CR3: u64;
    fn _apu_boot_start();
    fn _apu_boot_end();
}

const AP_INIT_ASSERT_DELAY_NS_LEGACY: usize = 10_000_000;
const AP_STARTUP_RETRY_DELAY_NS_MODERN: usize = 20_000;
const AP_STARTUP_RETRY_DELAY_NS_LEGACY: usize = 500_000;

#[repr(C)]
struct ApStartStackInfo {
    vaddr: usize,
}

/// AP处理器启动时执行
#[no_mangle]
unsafe extern "C" fn smp_ap_start() -> ! {
    CurrentIrqArch::interrupt_disable();

    let vaddr = if let Some(t) = smp_cpu_manager()
        .cpuhp_state(smp_get_processor_id())
        .thread()
    {
        t.kernel_stack_force_ref().stack_max_address().data() - 16
    } else {
        // 没有设置ap核心的栈，那么就进入死循环。
        loop {
            spin_loop();
        }
    };
    compiler_fence(core::sync::atomic::Ordering::SeqCst);
    let v = ApStartStackInfo { vaddr };
    smp_init_switch_stack(&v);
}

#[unsafe(naked)]
unsafe extern "sysv64" fn smp_init_switch_stack(st: &ApStartStackInfo) -> ! {
    core::arch::naked_asm!(concat!("
        mov rsp, [rdi + {off_rsp}]
        mov rbp, [rdi + {off_rsp}]
        jmp {stage1}
    "),
        off_rsp = const(offset_of!(ApStartStackInfo, vaddr)),
        stage1 = sym smp_ap_start_stage1);
}

unsafe extern "C" fn smp_ap_start_stage1() -> ! {
    let id = smp_get_processor_id();
    debug!("smp_ap_start_stage1: id: {}\n", id.data());
    X86_64MMArch::init_current_cpu_nxe();
    // CR0.WP is per-CPU; establish write protection before this AP runs tasks.
    X86_64MMArch::enable_kernel_wp();

    let current_idle = ProcessManager::idle_pcb()[smp_get_processor_id().data() as usize].clone();

    let tss = TSSManager::current_tss();

    tss.set_rsp(
        x86::Ring::Ring0,
        current_idle.kernel_stack().stack_max_address().data() as u64,
    );
    if let Some(ist_top) = crate::arch::x86_64::interrupt::ist::double_fault_stack_top(id.data()) {
        tss.set_ist(0, ist_top);
    }
    TSSManager::load_tr();

    CurrentIrqArch::arch_ap_early_irq_init().expect("arch_ap_early_irq_init failed");

    smp_ap_start_stage2();
}

impl X86_64SMPArch {
    pub(super) fn finish_native_ap_startup() -> Result<(), SystemError> {
        // AP核心启动完毕，取消低地址映射
        let mm = IDLE_PROCESS_ADDRESS_SPACE();
        let mut gather = crate::mm::mmu_gather::MmuGather::gather_all_online();
        {
            let mut inner = mm.write();
            let _pt_edit = mm.page_table_edit();
            unsafe {
                LowAddressRemapping::unmap_at_low_address(
                    &mut inner.user_mapper.utable,
                    &mut gather,
                );
            }
        }
        // AP startup loads this CR3 directly. Do not rely on active_cpus or
        // loaded-mm tracking, and never wait for remote CPUs under MM locks.
        gather.finish();
        return Ok(());
    }

    pub(super) fn start_native_cpu(cpu_id: ProcessorId) -> Result<(), SystemError> {
        Self::copy_smp_start_code();
        let init_assert_delay_ns = Self::ap_init_assert_delay_ns();

        fence(Ordering::SeqCst);
        ipi_send_smp_init(cpu_id)?;
        Self::busy_wait_ns(init_assert_delay_ns);
        fence(Ordering::SeqCst);
        ipi_send_smp_init_deassert(cpu_id)?;
        fence(Ordering::SeqCst);
        ipi_send_smp_startup(cpu_id)?;

        Self::busy_wait_ns(Self::startup_retry_delay_ns(init_assert_delay_ns));
        fence(Ordering::SeqCst);
        ipi_send_smp_startup(cpu_id)?;

        fence(Ordering::SeqCst);

        return Ok(());
    }
}

impl X86_64SMPArch {
    const SMP_CODE_START: usize = 0x20000;

    #[inline(always)]
    fn ap_init_assert_delay_ns() -> usize {
        let cpuid = CpuId::new();
        let Some(feature_info) = cpuid.get_feature_info() else {
            return AP_INIT_ASSERT_DELAY_NS_LEGACY;
        };
        let Some(vendor_info) = cpuid.get_vendor_info() else {
            return AP_INIT_ASSERT_DELAY_NS_LEGACY;
        };

        let family_id = feature_info.family_id() as u32;
        let display_family = if family_id == 0x0f {
            family_id + feature_info.extended_family_id() as u32
        } else {
            family_id
        };

        match vendor_info.as_str() {
            "GenuineIntel" if display_family == 0x06 => 0,
            "AuthenticAMD" if display_family >= 0x0f => 0,
            "HygonGenuine" if display_family >= 0x18 => 0,
            _ => AP_INIT_ASSERT_DELAY_NS_LEGACY,
        }
    }

    #[inline(always)]
    fn startup_retry_delay_ns(init_assert_delay_ns: usize) -> usize {
        if init_assert_delay_ns == 0 {
            AP_STARTUP_RETRY_DELAY_NS_MODERN
        } else {
            AP_STARTUP_RETRY_DELAY_NS_LEGACY
        }
    }

    #[inline(always)]
    fn busy_wait_ns(ns: usize) {
        let expire = CurrentTimeArch::cal_expire_cycles(ns);
        while CurrentTimeArch::get_cycles() < expire {
            spin_loop();
        }
    }

    /// 复制SMP启动代码到0x20000处
    fn copy_smp_start_code() -> (VirtAddr, usize) {
        let apu_boot_size = Self::start_code_size();

        fence(Ordering::SeqCst);
        unsafe {
            core::ptr::copy(
                _apu_boot_start as *const u8,
                Self::SMP_CODE_START as *mut u8,
                apu_boot_size,
            )
        };
        fence(Ordering::SeqCst);

        return (VirtAddr::new(Self::SMP_CODE_START), apu_boot_size);
    }

    fn start_code_size() -> usize {
        let apu_boot_start = _apu_boot_start as usize;
        let apu_boot_end = _apu_boot_end as usize;
        let apu_boot_size = apu_boot_end - apu_boot_start;
        return apu_boot_size;
    }
}

#[allow(static_mut_refs)]
pub(super) fn prepare_native_ap_root() {
    // 写入APU_START_CR3，这个值会在AP处理器启动时设置到CR3寄存器
    // 直接使用 table_paddr() 方法，无需获取锁
    let addr = IDLE_PROCESS_ADDRESS_SPACE().table_paddr();
    let vaddr = unsafe {
        MMArch::phys_2_virt(PhysAddr::new(&mut __APU_START_CR3 as *mut u64 as usize)).unwrap()
    };
    let ptr = vaddr.data() as *mut u64;
    unsafe { *ptr = addr.data() as u64 };

    // 添加低地址映射
    unsafe {
        LowAddressRemapping::remap_at_low_address(
            &mut IDLE_PROCESS_ADDRESS_SPACE().write().user_mapper.utable,
        )
    };
}
