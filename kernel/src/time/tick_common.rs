use crate::{
    arch::interrupt::TrapFrame, process::ProcessControlBlock, sched::loadavg,
    smp::cpu::ProcessorId, time::timer::run_local_timer,
};
use alloc::sync::Arc;

use super::timer::{clock, timer_tick_maintenance};

pub(crate) fn run_global_maintenance() {
    timer_tick_maintenance();
    loadavg::calc_global_load(clock());
    run_local_timer();
}

pub(crate) fn tick_handle_periodic(
    cpu_id: ProcessorId,
    trap_frame: &TrapFrame,
    current: &Arc<ProcessControlBlock>,
) {
    crate::sched::clock::SchedClock::tick(cpu_id);
    crate::rcu::scheduler_tick(cpu_id, current);
    crate::sched::scheduler_tick(cpu_id, trap_frame.is_from_user(), current);
}
