//! `/proc/cpuinfo` 文件操作
//! 提供 CPU 信息的只读接口

use crate::filesystem::procfs::template::configure_seq_file;
use crate::filesystem::vfs::OpenFileBehavior;
use crate::{
    filesystem::{
        procfs::{
            template::{Builder, FileOps, ProcFileBuilder},
            utils::proc_snapshot_operation,
        },
        vfs::{FilePrivateData, IndexNode, InodeMode},
    },
    smp::cpu::smp_cpu_manager,
};
use alloc::sync::{Arc, Weak};
use alloc::{format, string::String, vec::Vec};
use system_error::SystemError;

/// `/proc/cpuinfo` 文件
#[derive(Debug)]
pub struct CpuInfoFileOps;

impl CpuInfoFileOps {
    pub fn new_inode(parent: Weak<dyn IndexNode>) -> Arc<dyn IndexNode> {
        ProcFileBuilder::new(Self, InodeMode::S_IRUGO)
            .parent(parent)
            .build()
            .unwrap()
    }
}

impl FileOps for CpuInfoFileOps {
    fn configure_open_file(&self, _data: &FilePrivateData, behavior: &mut OpenFileBehavior) {
        configure_seq_file(behavior);
    }

    const SEEK_KIND: crate::filesystem::procfs::template::ProcfsSeekKind =
        crate::filesystem::procfs::template::ProcfsSeekKind::Seq;

    fn seq_operation(
        &self,
        operation: crate::filesystem::procfs::utils::ProcfsSeqOperation<'_>,
        data: &mut crate::libs::mutex::MutexGuard<crate::filesystem::vfs::FilePrivateData>,
    ) -> Result<usize, SystemError> {
        // `seq_file` (Linux `seq_open(&cpuinfo_op)`, `fs/proc/cpuinfo.c`): one
        // fd sees one rendered record.
        proc_snapshot_operation(operation, data, || {
            let mut content: Vec<u8> = vec![];
            let cpu_manager = smp_cpu_manager();

            // Walk every present CPU.
            for cpu_id in cpu_manager.present_cpus().iter_cpu() {
                // Render this CPU's record.
                let cpu_info = generate_cpu_info(cpu_id);
                content.extend_from_slice(cpu_info.as_bytes());

                // Blank line between CPU records, as Linux does.
                content.push(b'\n');
            }

            Ok(content)
        })
    }
}

/// 生成单个 CPU 的信息字符串
/// 当前使用的 raw_cpuid 库仅支持 x86_64 架构
/// 当在某个线程或核心上执行 CPUID 指令时，它返回的是 当前核心视角下的 CPU 信息。
/// 所以需要通过 sched_setaffinity() 把线程绑定到不同核心，然后在该线程执行 CPUID。
/// 但是目前还没实现sched_setaffinity系统调用
fn generate_cpu_info(cpu_id: crate::smp::cpu::ProcessorId) -> String {
    let mut info = String::new();

    #[cfg(target_arch = "x86_64")]
    {
        use raw_cpuid::CpuId;

        info.push_str(&format!("processor\t: {}\n", cpu_id.data()));

        let cpuid = CpuId::new();
        // CPUID.0:EAX = 支持的最大 basic leaf。Linux 的 /proc/cpuinfo
        // 中 “cpuid level” 字段直接取自这里。
        let cpuid_level = unsafe { core::arch::x86_64::__cpuid(0) }.eax;

        // 获取厂商信息
        if let Some(vendor_info) = cpuid.get_vendor_info() {
            let vendor_string = vendor_info.as_str();
            if vendor_string != "GenuineIntel" && vendor_string != "AuthenticAMD" {
                info.push_str("vendor_id\t: Unknown\n");
                return info;
            }
            info.push_str(&format!("vendor_id\t: {}\n", vendor_string));
        } else {
            info.push_str("vendor_id\t: Unknown\n");
            return info;
        }

        // CPUID.1 的版本信息。
        //
        // 合成规则与 Linux 一致（arch/x86/kernel/cpu/common.c）：
        //   - base family 为 0xf 时，family 还要加上 extended family；
        //   - family >= 6 时，model 由 extended model 与 base model 拼成。
        // 不能直接用 raw_cpuid 的 model_id()：它按 vendor 猜测规则，
        // 在 “vendor=AuthenticAMD、family=6” 的 KVM 客户机上会只返回
        // base model（例如把 Ivy Bridge 的 model 58 报成 10）。
        let cpu_version = cpuid.get_feature_info().map(|feature_info| {
            let base_family = feature_info.base_family_id();
            let family = if base_family == 0xf {
                base_family.wrapping_add(feature_info.extended_family_id())
            } else {
                base_family
            };
            let model = if family >= 0x6 {
                (feature_info.extended_model_id() << 4) | feature_info.base_model_id()
            } else {
                feature_info.base_model_id()
            };
            (family, model, feature_info.stepping_id())
        });

        if let Some((family, model, _)) = cpu_version {
            info.push_str(&format!("cpu family\t: {}\n", family));
            info.push_str(&format!("model\t\t: {}\n", model));
        }

        // 获取处理器品牌字符串
        if let Some(brand_string) = cpuid.get_processor_brand_string() {
            info.push_str(&format!("model name\t: {}\n", brand_string.as_str()));
        } else {
            info.push_str("model name\t: Unknown\n");
        }

        if let Some((_, _, stepping)) = cpu_version {
            info.push_str(&format!("stepping\t: {}\n", stepping));
        }

        // 微代码版本（在虚拟化环境中通常无法获取真实值 && raw_cpuid 库只支持amd cpu获取microcode）
        // info.push_str("microcode\t: 0xffffffff\n");

        // CPU 频率。
        // 某些虚拟化环境会返回 CPUID 0x16 但把 base frequency 填成 0，
        // 此时必须回退到已经由 kvm-clock/PIT 校准出的 TSC 频率，而不是
        // 直接把 0 暴露给用户态。
        let cpu_mhz = cpuid
            .get_processor_frequency_info()
            .map(|cpu_fre| cpu_fre.processor_base_frequency())
            .filter(|mhz| *mhz > 0)
            .map(|mhz| mhz as f64)
            .or_else(|| {
                let tsc_khz = crate::arch::driver::tsc::TSCManager::cpu_khz();
                if tsc_khz > 0 {
                    Some(tsc_khz as f64 / 1000.0)
                } else {
                    None
                }
            });
        if let Some(cpu_mhz) = cpu_mhz {
            info.push_str(&format!("cpu MHz\t\t: {:.3}\n", cpu_mhz));
        } else {
            info.push_str("cpu MHz\t\t: unknown\n");
        }

        // L3缓存大小
        if let Some(cache_params) = cpuid.get_cache_parameters() {
            for cache in cache_params {
                if cache.level() == 3 {
                    let cache_size =
                        cache.sets() * cache.associativity() * cache.coherency_line_size();
                    info.push_str(&format!("cache size\t: {} KB\n", cache_size / 1024));
                    break;
                }
            }
        } else {
            info.push_str("cache size\t: unknown\n");
        }

        let boot_data = &crate::arch::x86_64::smp::SMP_BOOT_DATA;

        // 物理 CPU 封装 ID、同封装逻辑处理器数量、core ID 以及每封装核心数。
        // 这些值由 CPUID 拓扑层级和 MADT 中的 APIC ID 推导，不能直接用
        // 当前 CPU 的 CPUID 结果代表其他逻辑 CPU。
        if let Some(topology) = crate::arch::x86_64::cpu::cpu_topology_entry(cpu_id.data()) {
            info.push_str(&format!("physical id\t: {}\n", topology.package_id));
            info.push_str(&format!(
                "siblings\t: {}\n",
                topology.package_siblings.iter_cpu().count()
            ));
            info.push_str(&format!("core id\t\t: {}\n", topology.core_id));
            info.push_str(&format!("cpu cores\t: {}\n", topology.cores_per_package));
        } else {
            info.push_str(&format!(
                "siblings\t: {}\n",
                smp_cpu_manager().present_cpus_count()
            ));
        }

        // APIC ID // 不确定是哪个
        let apic_id = boot_data.phys_id(cpu_id.data() as usize);
        info.push_str(&format!("apicid\t\t: {}\n", apic_id));
        info.push_str(&format!("initial apicid\t: {}\n", apic_id));

        // FPU 和其他特性
        if let Some(feature_info) = cpuid.get_feature_info() {
            info.push_str(&format!(
                "fpu\t\t: {}\n",
                if feature_info.has_fpu() { "yes" } else { "no" }
            ));
            // Linux 在 x86_64 下固定输出 fpu_exception: yes（CPU 报告有
            // FPU 时浮点异常由内核接管，见 arch/x86/kernel/cpu/proc.c）。
            info.push_str(&format!(
                "fpu_exception\t: {}\n",
                if feature_info.has_fpu() { "yes" } else { "no" }
            ));
            // CPUID.0:EAX，即 CPU 支持的最大 basic leaf。
            info.push_str(&format!("cpuid level\t: {}\n", cpuid_level));

            // wp 标志
            let cr0: u64;
            unsafe {
                core::arch::asm!("mov {}, cr0", out(reg) cr0);
            }
            let wp_enabled = (cr0 >> 16) & 1 != 0;
            info.push_str(&format!(
                "wp\t\t: {}\n",
                if wp_enabled { "yes" } else { "no" }
            ));

            // CPU 特性标志。
            //
            // 输出顺序与 Linux 6.6 的 x86_cap_flags 表一致：
            // CPUID.1:EDX -> CPUID.0x80000001 -> CPUID.1:ECX -> CPUID.7。
            // 只输出 CPUID 中真实置位的位；内核自己合成/门控的软件位
            // （如 pti、常量 TSC 等）不在本文件里臆造。
            info.push_str("flags\t\t: ");
            let mut flags: Vec<&str> = Vec::new();

            macro_rules! push_flag {
                ($cond:expr, $name:literal) => {
                    if $cond {
                        flags.push($name);
                    }
                };
            }

            // CPUID.1:EDX
            push_flag!(feature_info.has_fpu(), "fpu");
            push_flag!(feature_info.has_vme(), "vme");
            push_flag!(feature_info.has_de(), "de");
            push_flag!(feature_info.has_pse(), "pse");
            push_flag!(feature_info.has_tsc(), "tsc");
            push_flag!(feature_info.has_msr(), "msr");
            push_flag!(feature_info.has_pae(), "pae");
            push_flag!(feature_info.has_mce(), "mce");
            push_flag!(feature_info.has_cmpxchg8b(), "cx8");
            push_flag!(feature_info.has_apic(), "apic");
            push_flag!(feature_info.has_sysenter_sysexit(), "sep");
            push_flag!(feature_info.has_mtrr(), "mtrr");
            push_flag!(feature_info.has_pge(), "pge");
            push_flag!(feature_info.has_mca(), "mca");
            push_flag!(feature_info.has_cmov(), "cmov");
            push_flag!(feature_info.has_pat(), "pat");
            push_flag!(feature_info.has_pse36(), "pse36");
            push_flag!(feature_info.has_psn(), "psn");
            push_flag!(feature_info.has_clflush(), "clflush");
            push_flag!(feature_info.has_ds(), "ds");
            push_flag!(feature_info.has_acpi(), "acpi");
            push_flag!(feature_info.has_mmx(), "mmx");
            push_flag!(feature_info.has_fxsave_fxstor(), "fxsr");
            push_flag!(feature_info.has_sse(), "sse");
            push_flag!(feature_info.has_sse2(), "sse2");
            push_flag!(feature_info.has_ss(), "ss");
            push_flag!(feature_info.has_htt(), "ht");
            push_flag!(feature_info.has_tm(), "tm");
            push_flag!(feature_info.has_pbe(), "pbe");

            // CPUID.0x80000001：EDX 与 ECX
            if let Some(ext) = cpuid.get_extended_processor_and_feature_identifiers() {
                push_flag!(ext.has_syscall_sysret(), "syscall");
                push_flag!(ext.has_execute_disable(), "nx");
                push_flag!(ext.has_1gib_pages(), "pdpe1gb");
                push_flag!(ext.has_rdtscp(), "rdtscp");
                push_flag!(ext.has_64bit_mode(), "lm");
                push_flag!(ext.has_lahf_sahf(), "lahf_lm");
                push_flag!(ext.has_svm(), "svm");
                push_flag!(ext.has_sse4a(), "sse4a");
                push_flag!(ext.has_prefetchw(), "3dnowprefetch");
            }

            // CPUID.1:ECX
            push_flag!(feature_info.has_sse3(), "pni");
            push_flag!(feature_info.has_pclmulqdq(), "pclmulqdq");
            push_flag!(feature_info.has_monitor_mwait(), "monitor");
            push_flag!(feature_info.has_cpl(), "ds_cpl");
            push_flag!(feature_info.has_vmx(), "vmx");
            push_flag!(feature_info.has_smx(), "smx");
            push_flag!(feature_info.has_eist(), "est");
            push_flag!(feature_info.has_tm2(), "tm2");
            push_flag!(feature_info.has_ssse3(), "ssse3");
            push_flag!(feature_info.has_cmpxchg16b(), "cx16");
            push_flag!(feature_info.has_pdcm(), "pdcm");
            push_flag!(feature_info.has_pcid(), "pcid");
            push_flag!(feature_info.has_dca(), "dca");
            push_flag!(feature_info.has_sse41(), "sse4_1");
            push_flag!(feature_info.has_sse42(), "sse4_2");
            push_flag!(feature_info.has_x2apic(), "x2apic");
            push_flag!(feature_info.has_movbe(), "movbe");
            push_flag!(feature_info.has_popcnt(), "popcnt");
            push_flag!(feature_info.has_tsc_deadline(), "tsc_deadline_timer");
            push_flag!(feature_info.has_aesni(), "aes");
            push_flag!(feature_info.has_xsave(), "xsave");
            push_flag!(feature_info.has_oxsave(), "osxsave");
            push_flag!(feature_info.has_avx(), "avx");
            push_flag!(feature_info.has_f16c(), "f16c");
            push_flag!(feature_info.has_rdrand(), "rdrand");
            push_flag!(feature_info.has_hypervisor(), "hypervisor");

            // CPUID.7:0:EBX/ECX
            if let Some(ext) = cpuid.get_extended_feature_info() {
                push_flag!(ext.has_fsgsbase(), "fsgsbase");
                push_flag!(ext.has_bmi1(), "bmi1");
                push_flag!(ext.has_hle(), "hle");
                push_flag!(ext.has_avx2(), "avx2");
                push_flag!(ext.has_smep(), "smep");
                push_flag!(ext.has_bmi2(), "bmi2");
                push_flag!(ext.has_invpcid(), "invpcid");
                push_flag!(ext.has_rtm(), "rtm");
                push_flag!(ext.has_rdseed(), "rdseed");
                push_flag!(ext.has_adx(), "adx");
                push_flag!(ext.has_smap(), "smap");
                push_flag!(ext.has_clflushopt(), "clflushopt");
                push_flag!(ext.has_clwb(), "clwb");
                push_flag!(ext.has_sha(), "sha_ni");
                push_flag!(ext.has_umip(), "umip");
                push_flag!(ext.has_pku(), "pku");
                push_flag!(ext.has_ospke(), "ospke");
            }

            info.push_str(&flags.join(" "));
            info.push('\n');

            // Linux 无条件输出 bugs 行：没有检测到 CPU bug 时值为空。
            // DragonOS 尚未实现 CPU bug 汇总，这里保持与 Linux 相同的
            // 行格式（空值），避免依赖该行存在性的脚本解析失败。
            info.push_str("bugs\t\t:\n");

            // CPUID.1:EBX[15:8] 的单位是 8 字节，Linux 乘 8 后按字节输出。
            let clflush_size = feature_info.cflush_cache_line_size() as u32 * 8;
            info.push_str(&format!("clflush size\t: {}\n", clflush_size));
            info.push_str(&format!("cache_alignment\t: {}\n", clflush_size));
        }

        // BogoMIPS（基于TSC频率的简化计算）在虚拟机中无意义 暂时不实现
        // let tsc_khz = crate::arch::driver::tsc::TSCManager::cpu_khz();
        // if tsc_khz > 0 {
        //     let bogomips = (tsc_khz as f64 / 1000.0) * 2.0;
        //     info.push_str(&format!("bogomips\t: {:.2}\n", bogomips));
        // }

        // info.push_str("cache_alignment\t: 64\n");
        if let Some(processor_capacity_feature_info) = cpuid.get_processor_capacity_feature_info() {
            info.push_str(&format!(
                "address sizes\t: {} bits physical, {} bits virtual\n",
                processor_capacity_feature_info.physical_address_bits(),
                processor_capacity_feature_info.linear_address_bits()
            ));
        }
        // Linux 无条件输出 power management 行（无电源管理特性时值为空）。
        info.push_str("power management:\n");
    }

    info
}
