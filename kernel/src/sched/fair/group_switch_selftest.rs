//! Private two-level witness. Calls the production pick path; never schedules.
use super::*;
use crate::{arch::CurrentIrqArch, exception::InterruptArch, smp::cpu::ProcessorId};
use system_error::SystemError;

#[derive(Default)]
pub(crate) struct Report {
    pub(crate) setup: bool,
    pub(crate) blocked_branch: bool,
    pub(crate) leaf_switch: bool,
    pub(crate) migration_sibling: bool,
    pub(crate) current_accounting: bool,
    pub(crate) token_preserved: bool,
    pub(crate) b_eligible: bool,
    pub(crate) edf_b: bool,
    pub(crate) winner_b: bool,
    pub(crate) cleanup: bool,
    pub(crate) old_token: i64,
    pub(crate) observed_token: i64,
    pub(crate) deadline: u64,
}

impl Report {
    pub(crate) fn ok(&self) -> bool {
        self.setup
            && self.blocked_branch
            && self.current_accounting
            && self.leaf_switch
            && self.migration_sibling
            && self.token_preserved
            && self.b_eligible
            && self.edf_b
            && self.winner_b
            && self.cleanup
    }
}

// Bind only unpublished CPU-zero queues to the synthetic runqueue.
fn bandwidth_walk() -> Result<bool, SystemError> {
    let cpu = ProcessorId::new(0);
    let rq = Arc::try_new(CpuRunQueue::new(cpu)).map_err(|_| SystemError::ENOMEM)?;
    let top = TaskGroup::try_new(None)?;
    let first = TaskGroup::try_new(Some(top.clone()))?;
    let second = TaskGroup::try_new(Some(top.clone()))?;
    let nested = TaskGroup::try_new(Some(second.clone()))?;
    let mut children = alloc::vec::Vec::new();
    children
        .try_reserve_exact(3)
        .map_err(|_| SystemError::ENOMEM)?;
    children.extend([Arc::downgrade(&first), Weak::new(), Arc::downgrade(&second)]);
    let mut branch = alloc::vec::Vec::new();
    branch
        .try_reserve_exact(1)
        .map_err(|_| SystemError::ENOMEM)?;
    branch.push(Arc::downgrade(&nested));
    *top.children[0].lock_irqsave() = children;
    *second.children[0].lock_irqsave() = branch;

    let order = [&top, &second, &nested, &first];
    for group in order {
        group.cfs[0].force_mut().set_rq(Arc::downgrade(&rq));
    }
    let mut rq_guard = rq.self_lock();
    let locked = &mut rq_guard.locked();
    let mut ok = true;
    for _ in 0..2 {
        let mut expected = order.iter();
        top.walk_throttle_tree(locked, |group, queue| {
            ok &= expected
                .next()
                .is_some_and(|g| core::ptr::eq(Arc::as_ptr(g), group))
                && core::ptr::eq(Arc::as_ptr(&group.cfs[0]), queue)
                && queue.throttle_next.is_none();
        });
        ok &= expected.next().is_none() && order.iter().all(|g| g.cfs[0].throttle_next.is_none());
    }
    Ok(ok)
}

// The queues are private and have never been linked into a live rq.
fn shared_group_load() -> Result<bool, SystemError> {
    let group = TaskGroup::try_new(None)?;
    let first = &group.cfs[0];
    let second = &group.cfs[1];
    let shares = group.shares();
    for queue in [first, second] {
        queue.force_mut().avg.load_avg = 128;
        queue.force_mut().update_task_group_load_avg();
    }
    let mut ok = first.group_shares() == shares / 2 && second.group_shares() == shares / 2;
    first.force_mut().avg.load_avg = 129;
    first.force_mut().update_task_group_load_avg();
    ok &= group.load.load_avg.load(Ordering::Relaxed) == 256;
    let queue = CpuRunQueue::new(ProcessorId::new(0));
    let mut guard = queue.self_lock();
    let mut rq = guard.locked();
    for _ in 0..2 {
        first.retire_group(&mut rq, &group.entities[0]);
        ok &= group.load.load_avg.load(Ordering::Relaxed) == 128 && second.group_shares() == shares;
    }
    Ok(ok)
}

// Bind only unpublished CPU-zero queues to the synthetic runqueue.
fn blocked_branch() -> Result<bool, SystemError> {
    const PERIOD: u64 = 1 << 20;
    let cpu = ProcessorId::new(0);
    let rq = Arc::try_new(CpuRunQueue::new(cpu)).map_err(|_| SystemError::ENOMEM)?;
    let top = TaskGroup::try_new(None)?;
    let bottom = TaskGroup::try_new(Some(top.clone()))?;
    let root = rq.cfs_rq();
    let parent = top.cfs_rq(cpu);
    let child = bottom.cfs_rq(cpu);
    let entity = bottom.entity(cpu);
    let task = FairSchedEntity::try_new().map_err(|_| SystemError::ENOMEM)?;
    task.force_mut().bind_task(&child, Some(&entity));
    let ancestor = top.entity(cpu);
    ancestor.force_mut().set_cfs(Arc::downgrade(&root));
    for queue in [&root, &parent, &child] {
        queue.force_mut().set_rq(Arc::downgrade(&rq));
    }
    let queues = [&child, &parent, &root];
    let mut guard = rq.self_lock();
    let locked = &mut guard.locked();
    // A throttled child keeps its old weight until the parent can apply
    // the new shares. An off-queue entity must not change runnable weight.
    let shares = bottom.shares();
    entity.force_mut().load.update_load_set(2 * shares);
    child.force_mut().throttled_count = 1;
    parent.force_mut().update_cfs_group(locked, &entity);
    let mut ok = entity.load.weight == 2 * shares;
    child.force_mut().throttled_count = 0;
    parent.force_mut().update_cfs_group(locked, &entity);
    ok &= entity.load.weight == shares && parent.load.weight == 0;

    let in_order = |rq: &mut LockedRunQueue<'_>| {
        let mut expected = queues.iter();
        let mut matches = true;
        let retired = rq.state.cfs_pelt_queues.sweep(|entry| {
            matches &= expected
                .next()
                .is_some_and(|q| entry.as_ptr() == Arc::as_ptr(q));
            PeltDisposition::Keep
        });
        matches && expected.next().is_none() && retired.is_none()
    };
    locked.register_cfs_pelt_queue(&child);
    locked.register_cfs_pelt_queue(&child);
    ok &= in_order(locked);
    // Attach blocked history, with no live task on the private queues.
    locked.state.clock_pelt = PERIOD;
    for queue in queues {
        queue.force_mut().update_self_load_avg(PERIOD);
    }
    root.force_mut().attach_entity_load_avg(&ancestor);
    parent.force_mut().attach_entity_load_avg(&entity);
    task.force_mut().avg.load_avg = 128;
    task.force_mut().avg.util_avg = 128;
    task.force_mut().avg.runnable_avg = 128;
    child.force_mut().attach_entity_load_avg(&task);
    child.force_mut().update_task_group_load_avg();
    for queue in [&parent, &child] {
        queue.force_mut().throttled_count = 1;
        queue.force_mut().throttled_clock_pelt = PERIOD;
    }
    locked.state.clock_pelt = 9 * PERIOD;
    let frozen = CompletelyFairScheduler::update_blocked_averages(locked);
    ok &= frozen.is_none()
        && queues.iter().all(|q| q.pelt_node.is_none())
        && child.avg.last_update_time == PERIOD
        && bottom.load.load_avg.load(Ordering::Relaxed) == 128;
    for queue in [&parent, &child] {
        queue.force_mut().throttled_count = 0;
        queue.force_mut().throttled_clock_pelt_time = 8 * PERIOD;
    }
    locked.state.clock_pelt += 32 * PERIOD;
    let resumed = CompletelyFairScheduler::update_blocked_averages(locked);
    let contribution = child.tg_load_avg_contrib;
    ok &= resumed.is_none()
        && queues.iter().all(|q| q.pelt_node.is_none())
        && child.avg.last_update_time == 33 * PERIOD
        && child.propagate == 0
        && parent.propagate == 0
        && entity.avg.last_update_time == 33 * PERIOD
        && ancestor.avg.last_update_time == 41 * PERIOD
        && [&entity, &ancestor]
            .iter()
            .all(|se| se.avg.load_avg > 0 && se.avg.runnable_avg > 0 && se.avg.util_avg > 0)
        && (1..128).contains(&contribution)
        && bottom.load.load_avg.load(Ordering::Relaxed) == contribution;

    // Retirement can precede the last dequeue. Only the first eligible
    // retirement may subtract the outstanding blocked contribution.
    child.force_mut().h_nr_running = 1;
    child.retire_group(locked, &entity);
    ok &= child.pelt_node.is_none() && bottom.load.load_avg.load(Ordering::Relaxed) == contribution;
    task.force_mut()
        .update_load_avg(child.force_mut(), 33 * PERIOD);
    child.force_mut().detach_entity_load_avg(&task);
    child.force_mut().h_nr_running = 0;
    bottom.retired.store(true, Ordering::Release);
    top.retired.store(true, Ordering::Release);
    CompletelyFairScheduler::retire_ancestors(locked, Some(bottom.clone()));
    ok &= child.pelt_node.is_some() && bottom.load.load_avg.load(Ordering::Relaxed) == 0;
    CompletelyFairScheduler::retire_ancestors(locked, Some(bottom.clone()));
    ok &= bottom.load.load_avg.load(Ordering::Relaxed) == 0 && child.tg_load_avg_contrib == 0;
    ok &= entity.avg.last_update_time == 0 && parent.avg.util_avg == 0;
    ok &= ancestor.avg.last_update_time == 0 && root.avg.util_avg == 0;
    // Queue and entity sums round independently during decay. Allow any
    // residual history to expire before checking that the list is empty.
    locked.state.clock_pelt += 2048 * PERIOD;
    let drained = CompletelyFairScheduler::update_blocked_averages(locked);
    ok &= drained.is_none() && queues.iter().all(|q| q.pelt_node.is_some());
    // Reuse all three nodes and splice two levels before a listed root.
    locked.register_cfs_pelt_queue(&root);
    locked.register_cfs_pelt_queue(&child);
    ok &= in_order(locked);
    // A frozen child must retain both empty ancestors. No propagation
    // takes place, so only the postorder links prevent premature recycling.
    child.force_mut().throttled_count = 1;
    let retained = CompletelyFairScheduler::update_blocked_averages(locked);
    ok &= retained.is_none() && in_order(locked);
    child.force_mut().throttled_count = 0;
    let recycled = CompletelyFairScheduler::update_blocked_averages(locked);
    ok &= recycled.is_none() && queues.iter().all(|q| q.pelt_node.is_some());
    drop(guard);
    Ok(ok)
}

// Use an unpublished queue so the synthetic clock never reaches a live rq.
fn placement() -> Result<bool, SystemError> {
    let mut queue = CfsRunQueue::try_new().map_err(|_| SystemError::ENOMEM)?;
    let resident = FairSchedEntity::try_new().map_err(|_| SystemError::ENOMEM)?;
    let mut arriving = FairSchedEntity::try_new().map_err(|_| SystemError::ENOMEM)?;
    let slice = SYSCTL_SHCED_BASE_SLICE.load(Ordering::SeqCst);
    let base = 8_000_000_000;
    queue.min_vruntime = base;
    arriving.slice.store(0, Ordering::Relaxed);
    queue.place_entity(&arriving, EnqueueFlag::ENQUEUE_INITIAL);
    let mut ok = arriving.slice.load(Ordering::Relaxed) == slice
        && arriving.vruntime() == base
        && arriving.deadline() == base + slice / 2;
    resident.set_position(base, base + slice);
    queue.inner_enqueue_entity(&resident);
    queue.nr_running = 1;
    for lag in [-100, 100] {
        Arc::get_mut(&mut arriving).unwrap().vlag = lag;
        arriving.slice.store(0, Ordering::Relaxed);
        queue.place_entity(&arriving, EnqueueFlag::ENQUEUE_WAKEUP);
        let expected = base.wrapping_add_signed(-2 * lag);
        ok &= arriving.slice.load(Ordering::Relaxed) == slice
            && arriving.vruntime() == expected
            && arriving.deadline() == expected + slice;
    }
    queue.inner_dequeue_entity(&resident);
    queue.nr_running = 0;
    queue.min_vruntime = u64::MAX - 5;
    let entity = Arc::get_mut(&mut arriving).unwrap();
    entity.load.update_load_set(2 * LoadWeight::NICE_0_LOAD);
    let delta = entity.calculate_delta_fair(slice);
    entity.load.inv_weight = 0;
    queue.place_entity(&arriving, EnqueueFlag::ENQUEUE_WAKEUP);
    ok &= arriving.vruntime() == queue.min_vruntime
        && arriving.deadline() == queue.min_vruntime.wrapping_add(delta);
    Ok(ok)
}

fn virtual_time_wrap(queue_owner: &CpuRunQueue) -> Result<bool, SystemError> {
    let mut queue = CfsRunQueue::try_new().map_err(|_| SystemError::ENOMEM)?;
    let running = FairSchedEntity::try_new().map_err(|_| SystemError::ENOMEM)?;
    let queued = FairSchedEntity::try_new().map_err(|_| SystemError::ENOMEM)?;
    let mut guard = queue_owner.self_lock();
    let rq = &guard.locked();
    for entity in [&running, &queued] {
        entity.force_mut().load.weight = LoadWeight::NICE_0_LOAD;
        entity.force_mut().on_rq = OnRq::Queued;
    }
    // Relative to zero the floor is -11 and equal-weight tasks are at -4 and 6.
    queue.min_vruntime = u64::MAX - 10;
    running.vruntime.store(u64::MAX - 3, Ordering::Relaxed);
    running.deadline.store(5, Ordering::Relaxed);
    queued.vruntime.store(6, Ordering::Relaxed);
    queue.set_current(Arc::downgrade(&running));
    queue.inner_enqueue_entity(&queued);
    queue.update_deadline(rq, &running);
    queue.update_min_vruntime();
    let mut ok = running.deadline() == 5
        && queue.min_vruntime == running.vruntime()
        && queue.vruntime_snapshot().average() == 1
        && queue.entity_eligible(&running)
        && !queue.entity_eligible(&queued);
    queue.inner_dequeue_entity(&queued);

    running.vruntime.store(6, Ordering::Relaxed);
    running.deadline.store(u64::MAX - 1, Ordering::Relaxed);
    queue.update_deadline(rq, &running);
    ok &= running.deadline() == 6 + running.slice.load(Ordering::Relaxed);
    Ok(ok)
}

fn current_accounting(other: &FairSchedEntity) -> Result<bool, SystemError> {
    let mut queue = CfsRunQueue::try_new().map_err(|_| SystemError::ENOMEM)?;
    let entity = FairSchedEntity::try_new().map_err(|_| SystemError::ENOMEM)?;
    queue.load.weight = LoadWeight::NICE_0_LOAD;
    queue.h_nr_running = 1;
    const PERIOD: u64 = 1 << 20;

    let mut ok = !queue.is_curr(other);
    queue.set_current(Arc::downgrade(&entity));
    ok &= queue.is_curr(&entity) && !queue.is_curr(other);
    ok &= queue.update_self_load_avg(PERIOD) != 0 && queue.avg.util_sum > 0;

    let current = entity.force_mut();
    current.on_rq = OnRq::Queued;
    ok &= current.update_load_avg(&mut queue, PERIOD) && current.avg.util_sum == queue.avg.util_sum;
    // A queued entity contributes runnable time even when it isn't running.
    queue.set_current(Weak::new());
    current.avg = SchedulerAvg::default();
    ok &= current.update_load_avg(&mut queue, PERIOD)
        && current.avg.runnable_sum > 0
        && current.avg.util_sum == 0;
    current.on_rq = OnRq::None;
    queue.set_current(Arc::downgrade(&entity));

    // The current entity advances the floor only while runnable.
    let floor = queue.min_vruntime + PERIOD;
    entity.vruntime.store(floor, Ordering::Relaxed);
    entity.force_mut().on_rq = OnRq::Queued;
    queue.update_min_vruntime_with_current(Some(&entity));
    ok &= queue.min_vruntime == floor;
    entity.force_mut().on_rq = OnRq::None;
    entity.vruntime.store(floor + PERIOD, Ordering::Relaxed);
    queue.update_min_vruntime();
    ok &= queue.min_vruntime == floor && queue.pick_next_entity().is_none();

    // Keep runnable work but expire the weak current reference.
    drop(entity);
    queue.update_min_vruntime();
    ok &= queue.min_vruntime == floor && queue.pick_next_entity().is_none();
    queue.avg = SchedulerAvg::default();
    ok &= !queue.is_curr(other);
    ok &= queue.update_self_load_avg(PERIOD) != 0
        && queue.avg.runnable_sum > 0
        && queue.avg.util_sum == 0;
    ok &= queue.update_self_load_avg(PERIOD / 2) == 0 && queue.avg.last_update_time == PERIOD / 2;
    Ok(ok)
}

// Exercise the idle decision with private flags and a private CPU mask.
// Never send an IPI or change the live idle task's reschedule request.
fn idle_wakeup(rq: &mut LockedRunQueue<'_>, task: &Arc<ProcessControlBlock>) -> bool {
    use crate::{
        libs::cpumask::AtomicCpuMask,
        process::{ProcessFlags, ProcessManager},
        sched::SchedClass::{Fair, Idle, Realtime, Stop},
    };

    let mask = AtomicCpuMask::new();
    mask.set(rq.cpu());
    rq.set_current(task);
    task.flags().remove(ProcessFlags::NEED_SCHEDULE);
    let mut ok = rq.suppress_wakeup(Idle, Fair)
        && !rq.suppress_wakeup(Fair, Fair)
        && !rq.suppress_wakeup(Idle, Stop)
        && !rq.suppress_wakeup(Idle, Realtime);
    task.flags().insert(ProcessFlags::NEED_SCHEDULE);
    ok &= !rq.suppress_wakeup(Idle, Fair);
    task.flags().remove(ProcessFlags::NEED_SCHEDULE);

    rq.set_current(&ProcessManager::idle_pcb()[0]);
    rq.publish_runnable(0, &mask);
    ok &= mask.get(rq.cpu());
    rq.publish_runnable(2, &mask);
    ok &= !mask.get(rq.cpu()) && !rq.suppress_wakeup(Idle, Fair);
    rq.nr_running.store(0, Ordering::Relaxed);
    rq.state.overload = false;
    rq.state.current = None;
    ok
}

pub(crate) fn run() -> Result<Report, SystemError> {
    if !CurrentIrqArch::is_irq_enabled() {
        return Err(SystemError::EINVAL);
    }
    // All fallible preparation and final resource destruction run IRQ-on.
    // This existing helper never attaches PID links or publishes the task.
    let first = crate::process::pid::unpublished_task_for_selftest()?;
    let second = crate::process::pid::unpublished_task_for_selftest()?;
    let rq =
        Arc::try_new(CpuRunQueue::new(ProcessorId::new(0))).map_err(|_| SystemError::ENOMEM)?;
    let child = Arc::try_new(CfsRunQueue::try_new().map_err(|_| SystemError::ENOMEM)?)
        .map_err(|_| SystemError::ENOMEM)?;
    let group = FairSchedEntity::try_new().map_err(|_| SystemError::ENOMEM)?;
    let competitor = FairSchedEntity::try_new().map_err(|_| SystemError::ENOMEM)?;
    let root = rq.cfs_rq();
    let one = first.sched_info().sched_entity();
    let two = second.sched_info().sched_entity();
    let dead_tasks = [Arc::downgrade(&first), Arc::downgrade(&second)];
    let dead_entities = [
        Arc::downgrade(&one),
        Arc::downgrade(&two),
        Arc::downgrade(&group),
        Arc::downgrade(&competitor),
    ];
    let dead_queues = [Arc::downgrade(&root), Arc::downgrade(&child)];
    let dead_rq = Arc::downgrade(&rq);
    let mut report = Report {
        blocked_branch: bandwidth_walk()? && shared_group_load()? && blocked_branch()?,
        current_accounting: current_accounting(&one)? && placement()? && virtual_time_wrap(&rq)?,
        ..Report::default()
    };
    let retired;
    {
        let mut guard = rq.self_lock();
        let locked = &mut guard.locked();
        root.force_mut().set_rq(Arc::downgrade(&rq));
        child.force_mut().set_rq(Arc::downgrade(&rq));
        group.force_mut().init_group(child.clone(), &root, None);
        one.force_mut().bind_task(&child, Some(&group));
        two.force_mut().bind_task(&child, Some(&group));
        competitor.force_mut().set_cfs(Arc::downgrade(&root));
        first.sched_info().set_on_cpu(Some(locked.cpu()));
        second.sched_info().set_on_cpu(Some(locked.cpu()));
        first
            .sched_info()
            .set_state(crate::process::ProcessState::Runnable);
        second
            .sched_info()
            .set_state(crate::process::ProcessState::Runnable);
        first.sched_info().set_on_rq(OnRq::Queued);
        second.sched_info().set_on_rq(OnRq::Queued);
        report.blocked_branch &= idle_wakeup(locked, &first);
        let owners = Arc::strong_count(&first);
        locked.set_current(&first);
        assert!(locked.is_current(&first));
        assert_eq!(Arc::strong_count(&first), owners + 1);
        // Private count only: add_nr_running() would alter global loadavg.
        locked.nr_running.store(2, Ordering::Relaxed);
        let base = 1_000_000_000;
        let slice = SYSCTL_SHCED_BASE_SLICE.load(Ordering::SeqCst);
        root.force_mut().min_vruntime = base;
        child.force_mut().min_vruntime = base;
        for entity in [&group, &one, &two, &competitor] {
            let entity = entity.force_mut();
            entity.vruntime.store(base, Ordering::Relaxed);
            entity.deadline.store(base, Ordering::Relaxed);
            entity.exec_start = locked.clock_task();
            entity.on_rq = OnRq::Queued;
        }
        // Input is a just-exhausted old request. Only the real production
        // update_deadline generates the new request; no post-switch vlag write.
        group.force_mut().vlag = base as i64;
        // These synthetic queues have no TaskGroup linking them.
        locked.register_cfs_pelt_queue(&root);
        locked.register_cfs_pelt_queue(&child);
        root.force_mut().account_entity_enqueue(locked, &group);
        root.force_mut().set_current(Arc::downgrade(&group));
        root.force_mut().h_nr_running = 2;
        root.force_mut().update_deadline(locked, &group);
        one.deadline.store(base + slice, Ordering::Relaxed);
        one.force_mut().vlag = (base - 1) as i64;
        two.deadline.store(base + slice / 2, Ordering::Relaxed);
        child.force_mut().account_entity_enqueue(locked, &one);
        child.force_mut().account_entity_enqueue(locked, &two);
        child.force_mut().h_nr_running = 2;
        child.force_mut().set_current(Arc::downgrade(&one));
        child.force_mut().inner_enqueue_entity(&two);
        report.old_token = group.vlag;
        report.deadline = group.deadline();
        report.setup = SCHED_FEATURES.contains(SchedFeature::RUN_TO_PARITY)
            && child.is_curr(&one)
            && !child.is_curr(&two)
            && root.is_curr(&group)
            && slice > 1
            && group.deadline() > base
            && group.vlag != group.deadline() as i64
            && root.nr_running == 1
            && child.nr_running == 2
            && root.entities.leftmost().is_none()
            && child
                .pick_next_entity()
                .is_some_and(|e| Arc::ptr_eq(&e, &two));

        // Same entry and input will remain unchanged in the production fix.
        let selected = locked.pick_next_task(&first);
        report.leaf_switch = Arc::ptr_eq(&selected, &second)
            && !child.is_curr(&one)
            && child.is_curr(&two)
            && root.is_curr(&group)
            && child.current().is_some_and(|e| Arc::ptr_eq(&e, &two))
            && root.current().is_some_and(|e| Arc::ptr_eq(&e, &group));
        report.observed_token = group.vlag;
        report.token_preserved = group.vlag == report.old_token
            && group.deadline() == report.deadline
            && group.vruntime() == base;

        // Always observe B even when old code has already refreshed the token.
        competitor.force_mut().load.weight = 2 * LoadWeight::NICE_0_LOAD;
        competitor.force_mut().load.inv_weight = 0;
        root.force_mut().update_deadline(locked, &competitor);
        root.force_mut().account_entity_enqueue(locked, &competitor);
        root.force_mut().inner_enqueue_entity(&competitor);
        report.b_eligible = root.entity_eligible(&group)
            && root.entity_eligible(&competitor)
            && competitor.deadline() < group.deadline();
        report.edf_b = root
            .entities
            .pick_eevdf(Some(&group), |e| root.entity_eligible(e))
            .is_some_and(|e| Arc::ptr_eq(e, &competitor));
        report.winner_b = root
            .pick_eevdf_entity(Some(&group))
            .is_some_and(|e| Arc::ptr_eq(e, &competitor));

        // Leave just the running group at the root and migrate its current
        // leaf. Use the private CFS dequeue to avoid changing global load.
        root.force_mut().inner_dequeue_entity(&competitor);
        root.force_mut().account_entity_dequeue(locked, &competitor);
        competitor.force_mut().on_rq = OnRq::None;
        let owners = Arc::strong_count(&first);
        locked.set_current(&second);
        assert_eq!(Arc::strong_count(&first), owners - 1);
        assert!(locked.is_current(&second));
        second.sched_info().set_on_rq(OnRq::Migrating);
        child
            .force_mut()
            .dequeue_entity(locked, &two, DequeueFlag::DEQUEUE_MOVE);
        child.force_mut().h_nr_running = 1;
        root.force_mut().h_nr_running = 1;
        locked.nr_running.store(1, Ordering::Relaxed);

        // With no queued root entity, clearing current before selection
        // would hide the sibling even though it is runnable.
        // Dequeue must exclude the migrated current from the floor while
        // retaining the queued sibling and the group at the root.
        let sole_group = child.is_curr(&two)
            && !two.on_rq()
            && child.vruntime_snapshot().load == child.avg_load
            && root.is_curr(&group)
            && root.entities.leftmost().is_none()
            && child
                .entities
                .leftmost()
                .is_some_and(|se| Arc::ptr_eq(&se, &one));
        root.force_mut().set_current(Weak::new());
        let hidden = CompletelyFairScheduler::pick_next_task(locked).is_none();
        root.force_mut().set_current(Arc::downgrade(&group));
        let token = group.vlag;
        let sibling = CompletelyFairScheduler::pick_next_task(locked);
        if let Some(next) = sibling.filter(|_| report.leaf_switch) {
            CompletelyFairScheduler::switch_task(locked, &second, &next);
            report.migration_sibling = sole_group
                && hidden
                && Arc::ptr_eq(&next, &first)
                && root.is_curr(&group)
                && child.is_curr(&one)
                && group.vlag == token
                && two.timeline_node.is_some();
        }

        // Retrieve each real prepared node; retain every payload owner until
        // after unlocking, including any unexpected retired PELT node chain.
        root.force_mut().set_current(Weak::new());
        child.force_mut().set_current(Weak::new());
        for queue in [&root, &child] {
            while let Some(entity) = queue.entities.leftmost() {
                queue.force_mut().inner_dequeue_entity(&entity);
            }
        }
        for (queue, entity) in [(&root, &group), (&child, &one)] {
            queue.force_mut().account_entity_dequeue(locked, entity);
            entity.force_mut().on_rq = OnRq::None;
        }
        retired = locked.state.cfs_pelt_queues.sweep(|entry| {
            entry
                .upgrade()
                .map_or(PeltDisposition::Retire, PeltDisposition::Recycle)
        });
        let owners = Arc::strong_count(&second);
        locked.state.current = None;
        assert_eq!(Arc::strong_count(&second), owners - 1);
        locked.nr_running.store(0, Ordering::Relaxed);
        root.force_mut().h_nr_running = 0;
        child.force_mut().h_nr_running = 0;
        first.sched_info().set_on_cpu(None);
        second.sched_info().set_on_cpu(None);
        first.sched_info().set_on_rq(OnRq::None);
        second.sched_info().set_on_rq(OnRq::None);
        report.cleanup = retired.is_none()
            && root.entities.leftmost().is_none()
            && child.entities.leftmost().is_none()
            && root.nr_running == 0
            && child.nr_running == 0
            && root.load.weight == 0
            && child.load.weight == 0
            && root.pelt_node.is_some()
            && child.pelt_node.is_some()
            && [&group, &competitor, &one, &two]
                .iter()
                .all(|e| e.timeline_node.is_some());
        one.force_mut().set_cfs(Weak::new());
        two.force_mut().set_cfs(Weak::new());
        root.force_mut().set_rq(Weak::new());
        child.force_mut().set_rq(Weak::new());
        drop(guard);
    }
    drop(retired);
    drop((one, two, group, competitor, root, child, rq));
    drop((first, second)); // Normal PCB Drop; no bypass or escaped owner.
    report.cleanup &= dead_tasks.iter().all(|p| p.upgrade().is_none())
        && dead_entities.iter().all(|e| e.upgrade().is_none())
        && dead_queues.iter().all(|q| q.upgrade().is_none())
        && dead_rq.upgrade().is_none();
    Ok(report)
}
