use crate::{
    arch::interrupt::TrapFrame,
    process::ProcessManager,
    sched::loadavg,
    smp::{core::smp_get_processor_id, cpu::ProcessorId},
    time::timer::run_local_timer,
};

use super::timer::{clock, timer_tick_maintenance};

pub(crate) fn run_global_maintenance() {
    timer_tick_maintenance();
    loadavg::calc_global_load(clock());
    run_local_timer();
}

/// # 函数的功能
/// 用于周期滴答的事件处理
pub fn tick_handle_periodic(trap_frame: &TrapFrame) {
    let cpu_id = smp_get_processor_id();

    tick_periodic(cpu_id, trap_frame);
}

fn tick_periodic(cpu_id: ProcessorId, trap_frame: &TrapFrame) {
    crate::sched::clock::SchedClock::tick(cpu_id);
    crate::rcu::scheduler_tick();
    ProcessManager::update_process_times(trap_frame.is_from_user());
}
