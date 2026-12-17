use crate::{
    process::ProcessControlBlock,
    sched::{cputime::Tick, loadavg},
    smp::cpu::ProcessorId,
};
use alloc::sync::Arc;

use super::timer::{clock, timer_tick_maintenance};

pub(crate) fn run_global_maintenance() {
    timer_tick_maintenance();
    loadavg::calc_global_load(clock());
}

pub(crate) fn tick_handle_periodic(
    cpu_id: ProcessorId,
    charge: Tick<'_>,
    current: &Arc<ProcessControlBlock>,
) {
    crate::sched::clock::SchedClock::tick(cpu_id);
    crate::rcu::scheduler_tick(cpu_id, current);
    crate::sched::scheduler_tick(cpu_id, charge, current);
}
