use core::{
    cell::UnsafeCell,
    sync::atomic::{AtomicU64, Ordering},
};

use crate::{
    arch::CurrentIrqArch,
    exception::InterruptArch,
    libs::lazy_init::Lazy,
    mm::percpu::PerCpuVar,
    process::{ProcessControlBlock, ProcessManager},
    smp::{core::smp_get_processor_id, cpu::ProcessorId},
    time::jiffies::TICK_NESC,
};
use alloc::sync::Arc;

use super::{clock::SchedClock, cpu_irq_time, cpu_rq, prio::PrioUtil, SchedClass};

/// Linux cputime_adjust: retain tick classification while scaling to actual
/// scheduler runtime. The owner serializes calls with its previous-value lock.
#[derive(Debug, Default)]
pub(crate) struct AdjustedCpuTime {
    user_ns: u64,
    system_ns: u64,
}

impl AdjustedCpuTime {
    pub(crate) fn adjust(&mut self, runtime: u64, user: u64, system: u64) -> (u64, u64) {
        if self.user_ns.saturating_add(self.system_ns) < runtime {
            let system = if system == 0 {
                0
            } else if user == 0 {
                runtime
            } else {
                ((system as u128 * runtime as u128) / (system as u128 + user as u128)) as u64
            };
            let mut system = system.max(self.system_ns);
            let mut user = runtime - system;
            if user < self.user_ns {
                user = self.user_ns;
                system = runtime - user;
            }
            self.user_ns = user;
            self.system_ns = system;
        }
        (self.user_ns, self.system_ns)
    }
}

/// CPU 时间类型枚举（对齐 Linux kernel_stat.h 的 cpu_usage_stat）
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
#[allow(dead_code)]
pub enum CpuUsageStat {
    User = 0,
    Nice = 1,
    System = 2,
    Softirq = 3,
    Irq = 4,
    Idle = 5,
    IoWait = 6,
    Steal = 7,
    Guest = 8,
    GuestNice = 9,
}

pub const NR_CPU_STATS: usize = 10;

/// Linux 用户空间时间单位（ticks per second）
pub const USER_HZ: u64 = 100;

/// Linux task_sched_runtime(): only settle an entity still owned by this rq.
/// Membership/exit aggregation must instead read its settled atomic snapshot.
pub(crate) fn task_sched_runtime(task: &ProcessControlBlock) -> u64 {
    loop {
        let _pi = task.sched_info().pi_lock_irqsave();
        let Some(cpu) = task.sched_info().on_cpu() else {
            return task.cputime().sum_exec_runtime.load(Ordering::Relaxed);
        };
        if task.sched_info().on_rq() != super::OnRq::Queued {
            return task.cputime().sum_exec_runtime.load(Ordering::Relaxed);
        }
        let binding = cpu_rq(cpu.data() as usize);
        let (rq, _guard) = binding.self_lock();
        if task.sched_info().on_cpu() != Some(cpu) {
            continue;
        }
        if core::ptr::eq(Arc::as_ptr(&rq.current()), task)
            && task.sched_info().on_rq() == super::OnRq::Queued
        {
            rq.update_rq_clock();
            match task.sched_info().sched_class() {
                SchedClass::Fair => {
                    super::fair::CompletelyFairScheduler::update_current_chain(&rq.current())
                }
                SchedClass::Realtime => {
                    super::realtime::RealtimeScheduler::update_bandwidth(rq, SchedClass::Realtime)
                }
                SchedClass::Stop => rq.account_stop_runtime(task),
                SchedClass::Idle => {}
            }
        }
        return task.cputime().sum_exec_runtime.load(Ordering::Relaxed);
    }
}

/// 将纳秒转换为 USER_HZ 单位的 ticks
#[inline]
pub const fn ns_to_clock_t(ns: u64) -> u64 {
    // USER_HZ is 100, an exact divisor of nanoseconds per second.
    ns / (1_000_000_000 / USER_HZ)
}

// Keep accumulated multi-thread CPU time monotonic beyond the old ns*HZ
// overflow boundary. These checks execute at compile time on every platform.
const _: () = {
    assert!(ns_to_clock_t(9_999_999) == 0);
    assert!(ns_to_clock_t(10_000_000) == 1);
    assert!(ns_to_clock_t(u64::MAX / USER_HZ + 1) == (u64::MAX / USER_HZ + 1) / 10_000_000);
    assert!(ns_to_clock_t(u64::MAX) == u64::MAX / 10_000_000);
};

/// per-CPU 的内核 CPU 统计（对齐 Linux kernel_cpustat）
#[derive(Debug)]
pub struct KernelCpuStat {
    /// 各类 CPU 时间累计（单位：纳秒）
    pub cpustat: [AtomicU64; NR_CPU_STATS],
    // These two cursors are written only by this CPU with IRQs disabled.
    // Keep observation separate from consumption: tick accounting may retain
    // an unconsumed balance, including when the current limit is zero.
    observed_steal_time: AtomicU64,
    consumed_steal_time: AtomicU64,
}

impl KernelCpuStat {
    pub const fn new() -> Self {
        Self {
            cpustat: [const { AtomicU64::new(0) }; NR_CPU_STATS],
            observed_steal_time: AtomicU64::new(0),
            consumed_steal_time: AtomicU64::new(0),
        }
    }

    /// 累加指定类型的 CPU 时间（单位：ns）
    #[inline]
    pub fn account(&self, stat_type: CpuUsageStat, delta_ns: u64) {
        self.cpustat[stat_type as usize].fetch_add(delta_ns, Ordering::Relaxed);
    }

    /// 读取指定类型的累计时间（单位：ns）
    #[inline]
    #[allow(dead_code)]
    pub fn get(&self, stat_type: CpuUsageStat) -> u64 {
        self.cpustat[stat_type as usize].load(Ordering::Relaxed)
    }

    /// 获取所有统计的快照（用于 /proc/stat 导出）
    pub fn snapshot(&self) -> [u64; NR_CPU_STATS] {
        let mut result = [0u64; NR_CPU_STATS];
        for (item, stat) in result.iter_mut().zip(self.cpustat.iter()) {
            *item = stat.load(Ordering::Relaxed);
        }
        result
    }

    fn account_steal(&self, total: u64, max: u64) -> u64 {
        debug_assert!(!CurrentIrqArch::is_irq_enabled());
        let observed = self.observed_steal_time.load(Ordering::Relaxed);
        let consumed = self.consumed_steal_time.load(Ordering::Relaxed);
        self.observed_steal_time.store(total, Ordering::Relaxed);
        if total < observed {
            // A restored source must normally preserve its cumulative value.
            // If that contract is lost, discard the old balance rather than
            // underflowing or charging history from a different epoch.
            self.consumed_steal_time.store(total, Ordering::Relaxed);
            return 0;
        }
        let steal = total.saturating_sub(consumed).min(max);
        self.consumed_steal_time
            .store(consumed + steal, Ordering::Relaxed);
        if steal != 0 {
            self.account(CpuUsageStat::Steal, steal);
        }
        steal
    }
}

/// Cumulative steal is optional, and belongs to the target CPU, not the reader.
#[inline]
pub(super) fn steal_clock(cpu: ProcessorId) -> Option<u64> {
    #[cfg(target_arch = "x86_64")]
    return crate::arch::kvm_para::steal_time::read(cpu);

    #[cfg(not(target_arch = "x86_64"))]
    {
        let _ = cpu;
        None
    }
}

/// Linux rq accounting consumes the full published sample even when only part
/// fits in this clock update. Tick/usage accounting instead retains a balance.
#[inline]
pub(super) fn rq_steal_time(total: u64, previous: &mut u64, delta: u64) -> u64 {
    let steal = total.saturating_sub(*previous).min(delta);
    *previous = total;
    steal
}

static KERNEL_CPU_STAT: Lazy<PerCpuVar<KernelCpuStat>> = PerCpuVar::define_lazy();

/// 获取指定 CPU 的统计结构
#[inline]
pub fn kcpustat_cpu(cpu: ProcessorId) -> &'static KernelCpuStat {
    KERNEL_CPU_STAT.ensure();
    unsafe { KERNEL_CPU_STAT.get().force_get(cpu) }
}

/// 初始化 per-CPU 统计（应在调度器初始化时调用）
pub fn init_kernel_cpu_stat() {
    use crate::mm::percpu::PerCpu;

    let mut cpu_stats = alloc::vec::Vec::with_capacity(PerCpu::MAX_CPU_NUM as usize);
    for _ in 0..PerCpu::MAX_CPU_NUM as usize {
        cpu_stats.push(KernelCpuStat::new());
    }

    KERNEL_CPU_STAT.init(PerCpuVar::new(cpu_stats).unwrap());
}

pub fn irq_time_read(cpu: ProcessorId) -> u64 {
    cpu_irq_time(cpu).total.load(Ordering::Relaxed)
}

#[derive(Debug, Default)]
struct IrqTimeLocal {
    hardirq_delta: u64,
    softirq_delta: u64,
}

impl IrqTimeLocal {
    fn consume(&mut self, max: u64) -> (u64, u64) {
        let hard = self.hardirq_delta.min(max);
        let soft = self.softirq_delta.min(max - hard);
        self.hardirq_delta -= hard;
        self.softirq_delta -= soft;
        (hard, soft)
    }
}

#[derive(Debug)]
pub(crate) struct IrqTime {
    owner: ProcessorId,
    total: AtomicU64,
    local: UnsafeCell<IrqTimeLocal>,
}

// `total` is the only cross-CPU field and is atomic. `local` is accessed only
// by `owner` with local IRQs disabled, as enforced by `with_local()`.
unsafe impl Sync for IrqTime {}

impl IrqTime {
    pub(crate) fn new(owner: ProcessorId) -> Self {
        Self {
            owner,
            total: AtomicU64::new(0),
            local: UnsafeCell::new(IrqTimeLocal::default()),
        }
    }

    #[inline]
    fn with_local<R>(&self, f: impl FnOnce(&mut IrqTimeLocal) -> R) -> R {
        debug_assert_eq!(self.owner, smp_get_processor_id());
        debug_assert!(!CurrentIrqArch::is_irq_enabled());

        // SAFETY: each instance has one owner CPU. All callers run on that CPU
        // with IRQs disabled, so local fields cannot be accessed concurrently.
        f(unsafe { &mut *self.local.get() })
    }

    fn account_delta(&self, delta: u64, is_hardirq: bool) {
        self.total.fetch_add(delta, Ordering::Relaxed);
        self.with_local(|local| {
            // 根据中断类型分别记录
            if is_hardirq {
                local.hardirq_delta += delta;
            } else {
                local.softirq_delta += delta;
            }
        });
    }

    /// Keep the start sample on the stack while handlers temporarily enable IRQs.
    ///
    /// # Safety
    /// Enter on `cpu` with IRQs disabled. The callback must stay on this CPU
    /// and return with IRQs disabled for exclusive access to local counters.
    #[inline]
    pub(crate) unsafe fn account_softirq(cpu: ProcessorId, run: impl FnOnce()) {
        let start = SchedClock::local_clock_irq_disabled(cpu);
        run();
        let elapsed = SchedClock::local_clock_irq_disabled(cpu) - start;
        cpu_irq_time(cpu).account_delta(elapsed, false);
    }
}

pub(crate) enum Tick {
    #[cfg(target_arch = "x86_64")]
    Idle(u64),
    Current {
        user_tick: bool,
    },
}

impl KernelCpuStat {
    fn remaining_tick_time(&self, budget: u64, steal: u64, irq: &mut IrqTimeLocal) -> u64 {
        let (hard, soft) = irq.consume(u64::MAX - steal);
        if hard != 0 {
            self.account(CpuUsageStat::Irq, hard);
        }
        if soft != 0 {
            self.account(CpuUsageStat::Softirq, soft);
        }
        // Rounding can make the other time exceed the entire tick budget.
        budget.saturating_sub(steal + hard + soft)
    }

    fn account_idle(&self, iowait: usize, delta: u64) {
        let index = if iowait == 0 {
            CpuUsageStat::Idle
        } else {
            CpuUsageStat::IoWait
        };
        self.account(index, delta);
    }

    fn account_task(
        &self,
        cpu: ProcessorId,
        pcb: &Arc<ProcessControlBlock>,
        user: bool,
        delta: u64,
    ) {
        if user {
            let nice = PrioUtil::prio_to_nice(pcb.sched_info().static_prio());
            self.account(
                if nice > 0 {
                    CpuUsageStat::Nice
                } else {
                    CpuUsageStat::User
                },
                delta,
            );
            pcb.account_utime(delta);
        } else {
            // The daemon's system time belongs to SOFTIRQ in global statistics.
            let index = if crate::exception::softirq::is_current_softirqd(cpu, pcb) {
                CpuUsageStat::Softirq
            } else {
                CpuUsageStat::System
            };
            self.account(index, delta);
            pcb.account_stime(delta);
        }
        pcb.account_cgroup_cputime(user, delta);
        pcb.account_itimers(user, delta);
    }
}

pub(crate) fn account_tick(tick: Tick) {
    assert!(!CurrentIrqArch::is_irq_enabled());
    // Select the owner here, after checking IRQ state. The IRQ balance is
    // local to this CPU and must never be consumed on behalf of a remote CPU.
    let cpu = smp_get_processor_id();
    let stat = kcpustat_cpu(cpu);
    let ticks = match tick {
        #[cfg(target_arch = "x86_64")]
        Tick::Idle(count) => count,
        Tick::Current { .. } => 1,
    };
    let steal = steal_clock(cpu).map_or(0, |total| stat.account_steal(total, u64::MAX));
    let delta = cpu_irq_time(cpu)
        .with_local(|local| stat.remaining_tick_time(TICK_NESC as u64 * ticks, steal, local));
    if delta == 0 {
        return;
    }

    match tick {
        #[cfg(target_arch = "x86_64")]
        Tick::Idle(_) => {}
        Tick::Current { user_tick } => {
            let pcb = ProcessManager::current_pcb();
            if pcb.sched_info().sched_class() != SchedClass::Idle {
                return stat.account_task(cpu, &pcb, user_tick, delta);
            }
        }
    }
    // Idle time never advances a process CPU timer.
    stat.account_idle(cpu_rq(cpu.data() as usize).nr_iowait(), delta);
}

#[path = "cputime_selftest.rs"]
mod selftest;
pub(crate) use selftest::run_virtual_time_selftests;
