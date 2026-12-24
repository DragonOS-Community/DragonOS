//! Private two-level witness. Calls the production pick path; never schedules.
use super::*;
use crate::sched::CpuRunQueue;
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
fn private_group(
    parent: Option<Arc<TaskGroup>>,
    rq: &Arc<CpuRunQueue>,
) -> Result<Arc<TaskGroup>, SystemError> {
    TaskGroup::try_new_with(parent, |index| {
        if index == 0 {
            rq.clone()
        } else {
            crate::sched::cpu_rq(index)
        }
    })
}

fn bandwidth_walk() -> Result<bool, SystemError> {
    let cpu = ProcessorId::new(0);
    let rq = Arc::try_new(CpuRunQueue::new(cpu)).map_err(|_| SystemError::ENOMEM)?;
    let top = private_group(None, &rq)?;
    let first = private_group(Some(top.clone()), &rq)?;
    let second = private_group(Some(top.clone()), &rq)?;
    let nested = private_group(Some(second.clone()), &rq)?;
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

    let mut rq_guard = rq.self_lock();
    let locked = &mut rq_guard.locked();
    let mut ok = true;
    for _ in 0..2 {
        let mut expected = order.iter();
        top.walk_throttle_tree(locked, |group, queue| {
            ok &= expected
                .next()
                .is_some_and(|g| core::ptr::eq(Arc::as_ptr(g), group))
                && group.cfs[0].owns_state(queue)
                && queue.throttle_next.is_none();
        });
        ok &= expected.next().is_none()
            && order
                .iter()
                .all(|g| g.cfs[0].read(locked.key).throttle_next.is_none());
    }
    Ok(ok)
}

// The queues are private and have never been linked into a live rq.
fn shared_group_load() -> Result<bool, SystemError> {
    let rq =
        Arc::try_new(CpuRunQueue::new(ProcessorId::new(0))).map_err(|_| SystemError::ENOMEM)?;
    let group = TaskGroup::try_new_with(None, |_| rq.clone())?;
    let mut guard = rq.self_lock();
    let locked = &mut guard.locked();
    let first = &group.cfs[0];
    let second = &group.cfs[1];
    let shares = group.shares();
    for queue in [first, second] {
        queue.write(locked.key).avg.load_avg = 128;
        queue.write(locked.key).update_task_group_load_avg();
    }
    let mut ok = first.read(locked.key).group_shares() == shares / 2
        && second.read(locked.key).group_shares() == shares / 2;
    first.write(locked.key).avg.load_avg = 129;
    first.write(locked.key).update_task_group_load_avg();
    ok &= group.load.load_avg.load(Ordering::Relaxed) == 256;

    for _ in 0..2 {
        first.retire_group(locked, &group.entities[0]);
        ok &= group.load.load_avg.load(Ordering::Relaxed) == 128
            && second.read(locked.key).group_shares() == shares;
    }
    Ok(ok)
}

// Bind only unpublished CPU-zero queues to the synthetic runqueue.
fn blocked_branch() -> Result<bool, SystemError> {
    const PERIOD: u64 = 1 << 20;
    let cpu = ProcessorId::new(0);
    let rq = Arc::try_new(CpuRunQueue::new(cpu)).map_err(|_| SystemError::ENOMEM)?;
    let top = private_group(None, &rq)?;
    let bottom = private_group(Some(top.clone()), &rq)?;
    let root = rq.cfs_rq();
    root.init(Arc::downgrade(&rq), CfsState::new());
    let parent = top.cfs_rq(cpu);
    let child = bottom.cfs_rq(cpu);
    let entity = bottom.entity(cpu);
    let task = FairSchedEntity::try_new().map_err(|_| SystemError::ENOMEM)?;
    task.bind_task(&child, Some(&entity));
    let ancestor = top.entity(cpu);
    ancestor.set_cfs(Arc::downgrade(&root));

    let queues = [&child, &parent, &root];
    let mut guard = rq.self_lock();
    let locked = &mut guard.locked();
    // A throttled child keeps its old weight until the parent can apply
    // the new shares. An off-queue entity must not change runnable weight.
    let shares = bottom.shares();
    entity.set_weight(2 * shares);
    child.write(locked.key).throttled_count = 1;
    parent.write(locked.key).update_cfs_group(locked, &entity);
    let mut ok = entity.weight() == 2 * shares;
    child.write(locked.key).throttled_count = 0;
    parent.write(locked.key).update_cfs_group(locked, &entity);
    ok &= entity.weight() == shares && parent.read(locked.key).load.weight == 0;

    let in_order = |rq: &mut LockedRunQueue<'_>| {
        let mut expected = queues.iter();
        let mut matches = true;
        let retired = rq.state.cfs_pelt_queues.sweep(rq.key, |entry| {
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
        queue.write(locked.key).update_self_load_avg(PERIOD);
    }
    root.write(locked.key)
        .attach_entity_load_avg(&ancestor, &mut ancestor.avg.borrow_mut());
    parent
        .write(locked.key)
        .attach_entity_load_avg(&entity, &mut entity.avg.borrow_mut());
    task.avg.borrow_mut().load_avg = 128;
    task.avg.borrow_mut().util_avg = 128;
    task.avg.borrow_mut().runnable_avg = 128;
    child
        .write(locked.key)
        .attach_entity_load_avg(&task, &mut task.avg.borrow_mut());
    child.write(locked.key).update_task_group_load_avg();
    for queue in [&parent, &child] {
        queue.write(locked.key).throttled_count = 1;
        queue.write(locked.key).throttled_clock_pelt = PERIOD;
    }
    locked.state.clock_pelt = 9 * PERIOD;
    let frozen = CompletelyFairScheduler::update_blocked_averages(locked);
    ok &= frozen.is_none()
        && queues
            .iter()
            .all(|q| q.read(locked.key).pelt_node.is_none())
        && child.read(locked.key).avg.last_update_time == PERIOD
        && bottom.load.load_avg.load(Ordering::Relaxed) == 128;
    for queue in [&parent, &child] {
        queue.write(locked.key).throttled_count = 0;
        queue.write(locked.key).throttled_clock_pelt_time = 8 * PERIOD;
    }
    locked.state.clock_pelt += 32 * PERIOD;
    let resumed = CompletelyFairScheduler::update_blocked_averages(locked);
    let contribution = child.read(locked.key).tg_load_avg_contrib;
    ok &= resumed.is_none()
        && queues
            .iter()
            .all(|q| q.read(locked.key).pelt_node.is_none())
        && child.read(locked.key).avg.last_update_time == 33 * PERIOD
        && child.read(locked.key).propagate == 0
        && parent.read(locked.key).propagate == 0
        && entity.avg.borrow().last_update_time == 33 * PERIOD
        && ancestor.avg.borrow().last_update_time == 41 * PERIOD
        && [&entity, &ancestor].iter().all(|se| {
            se.avg.borrow().load_avg > 0
                && se.avg.borrow().runnable_avg > 0
                && se.avg.borrow().util_avg > 0
        })
        && (1..128).contains(&contribution)
        && bottom.load.load_avg.load(Ordering::Relaxed) == contribution;

    // Retirement can precede the last dequeue. Only the first eligible
    // retirement may subtract the outstanding blocked contribution.
    child.write(locked.key).h_nr_running = 1;
    child.retire_group(locked, &entity);
    ok &= child.read(locked.key).pelt_node.is_none()
        && bottom.load.load_avg.load(Ordering::Relaxed) == contribution;
    task.update_load_avg(
        &mut task.avg.borrow_mut(),
        &mut child.write(locked.key),
        33 * PERIOD,
    );
    child
        .write(locked.key)
        .detach_entity_load_avg(&task, &mut task.avg.borrow_mut());
    child.write(locked.key).h_nr_running = 0;
    bottom.retired.store(true, Ordering::Release);
    top.retired.store(true, Ordering::Release);
    CompletelyFairScheduler::retire_ancestors(locked, Some(bottom.clone()));
    ok &= child.read(locked.key).pelt_node.is_some()
        && bottom.load.load_avg.load(Ordering::Relaxed) == 0;
    CompletelyFairScheduler::retire_ancestors(locked, Some(bottom.clone()));
    ok &= bottom.load.load_avg.load(Ordering::Relaxed) == 0
        && child.read(locked.key).tg_load_avg_contrib == 0;
    ok &= entity.avg.borrow().last_update_time == 0 && parent.read(locked.key).avg.util_avg == 0;
    ok &= ancestor.avg.borrow().last_update_time == 0 && root.read(locked.key).avg.util_avg == 0;
    // Queue and entity sums round independently during decay. Allow any
    // residual history to expire before checking that the list is empty.
    locked.state.clock_pelt += 2048 * PERIOD;
    let drained = CompletelyFairScheduler::update_blocked_averages(locked);
    ok &= drained.is_none()
        && queues
            .iter()
            .all(|q| q.read(locked.key).pelt_node.is_some());
    // Reuse all three nodes and splice two levels before a listed root.read(locked.key).
    locked.register_cfs_pelt_queue(&root);
    locked.register_cfs_pelt_queue(&child);
    ok &= in_order(locked);
    // A frozen child must retain both empty ancestors. No propagation
    // takes place, so only the postorder links prevent premature recycling.
    child.write(locked.key).throttled_count = 1;
    let retained = CompletelyFairScheduler::update_blocked_averages(locked);
    ok &= retained.is_none() && in_order(locked);
    child.write(locked.key).throttled_count = 0;
    let recycled = CompletelyFairScheduler::update_blocked_averages(locked);
    ok &= recycled.is_none()
        && queues
            .iter()
            .all(|q| q.read(locked.key).pelt_node.is_some());
    drop(guard);
    Ok(ok)
}

// Use an unpublished queue so the synthetic clock never reaches a live rq.
fn placement() -> Result<bool, SystemError> {
    let mut queue = CfsState::try_new().map_err(|_| SystemError::ENOMEM)?;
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
        Arc::get_mut(&mut arriving)
            .unwrap()
            .vlag
            .store(lag, Ordering::Relaxed);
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
    entity.set_weight(2 * LoadWeight::NICE_0_LOAD);
    let delta = entity.calculate_delta_fair(slice);
    entity.inv_weight.store(0, Ordering::Relaxed);
    queue.place_entity(&arriving, EnqueueFlag::ENQUEUE_WAKEUP);
    ok &= arriving.vruntime() == queue.min_vruntime
        && arriving.deadline() == queue.min_vruntime.wrapping_add(delta);
    Ok(ok)
}

fn virtual_time_wrap(queue_owner: &CpuRunQueue) -> Result<bool, SystemError> {
    let mut queue = CfsState::try_new().map_err(|_| SystemError::ENOMEM)?;
    let running = FairSchedEntity::try_new().map_err(|_| SystemError::ENOMEM)?;
    let queued = FairSchedEntity::try_new().map_err(|_| SystemError::ENOMEM)?;
    let mut guard = queue_owner.self_lock();
    let rq = &guard.locked();
    for entity in [&running, &queued] {
        entity.set_weight(LoadWeight::NICE_0_LOAD);
        entity.queued.store(true, Ordering::Relaxed);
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
    let mut queue = CfsState::try_new().map_err(|_| SystemError::ENOMEM)?;
    let entity = FairSchedEntity::try_new().map_err(|_| SystemError::ENOMEM)?;
    queue.load.weight = LoadWeight::NICE_0_LOAD;
    queue.h_nr_running = 1;
    const PERIOD: u64 = 1 << 20;

    let mut ok = !queue.is_curr(other);
    queue.set_current(Arc::downgrade(&entity));
    ok &= queue.is_curr(&entity) && !queue.is_curr(other);
    ok &= queue.update_self_load_avg(PERIOD) != 0 && queue.avg.util_sum > 0;

    let current = &entity;
    current.queued.store(true, Ordering::Relaxed);
    ok &= current.update_load_avg(&mut current.avg.borrow_mut(), &mut queue, PERIOD)
        && current.avg.borrow().util_sum == queue.avg.util_sum;
    // A queued entity contributes runnable time even when it isn't running.
    queue.set_current(Weak::new());
    *current.avg.borrow_mut() = SchedulerAvg::default();
    ok &= current.update_load_avg(&mut current.avg.borrow_mut(), &mut queue, PERIOD)
        && current.avg.borrow().runnable_sum > 0
        && current.avg.borrow().util_sum == 0;
    current.queued.store(false, Ordering::Relaxed);
    queue.set_current(Arc::downgrade(&entity));

    // The current entity advances the floor only while runnable.
    let floor = queue.min_vruntime + PERIOD;
    entity.vruntime.store(floor, Ordering::Relaxed);
    entity.queued.store(true, Ordering::Relaxed);
    queue.update_min_vruntime_with_current(Some(&entity));
    ok &= queue.min_vruntime == floor;
    entity.queued.store(false, Ordering::Relaxed);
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
    let child = Arc::try_new(CfsRunQueue::new()).map_err(|_| SystemError::ENOMEM)?;
    child.init(
        Arc::downgrade(&rq),
        CfsState::try_new().map_err(|_| SystemError::ENOMEM)?,
    );
    let mut group = FairSchedEntity::try_new().map_err(|_| SystemError::ENOMEM)?;
    let competitor = FairSchedEntity::try_new().map_err(|_| SystemError::ENOMEM)?;
    let root = rq.cfs_rq();
    root.init(Arc::downgrade(&rq), CfsState::new());
    let one = first.sched_info().sched_entity();
    let two = second.sched_info().sched_entity();
    Arc::get_mut(&mut group)
        .unwrap()
        .init_group(child.clone(), &root, None);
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

        one.bind_task(&child, Some(&group));
        two.bind_task(&child, Some(&group));
        competitor.set_cfs(Arc::downgrade(&root));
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
        root.write(locked.key).min_vruntime = base;
        child.write(locked.key).min_vruntime = base;
        for entity in [&group, &one, &two, &competitor] {
            entity.vruntime.store(base, Ordering::Relaxed);
            entity.deadline.store(base, Ordering::Relaxed);
            entity.set_exec_start(locked.clock_task());
            entity.queued.store(true, Ordering::Relaxed);
        }
        // Input is a just-exhausted old request. Only the real production
        // update_deadline generates the new request; no post-switch vlag write.
        group.vlag.store(base as i64, Ordering::Relaxed);
        // These synthetic queues have no TaskGroup linking them.
        locked.register_cfs_pelt_queue(&root);
        locked.register_cfs_pelt_queue(&child);
        root.write(locked.key)
            .account_entity_enqueue(locked, &group);
        root.write(locked.key).set_current(Arc::downgrade(&group));
        root.write(locked.key).h_nr_running = 2;
        root.write(locked.key).update_deadline(locked, &group);
        one.deadline.store(base + slice, Ordering::Relaxed);
        one.vlag.store((base - 1) as i64, Ordering::Relaxed);
        two.deadline.store(base + slice / 2, Ordering::Relaxed);
        child.write(locked.key).account_entity_enqueue(locked, &one);
        child.write(locked.key).account_entity_enqueue(locked, &two);
        child.write(locked.key).h_nr_running = 2;
        child.write(locked.key).set_current(Arc::downgrade(&one));
        child.write(locked.key).inner_enqueue_entity(&two);
        report.old_token = group.vlag.load(Ordering::Relaxed);
        report.deadline = group.deadline();
        report.setup = SCHED_FEATURES.contains(SchedFeature::RUN_TO_PARITY)
            && child.read(locked.key).is_curr(&one)
            && !child.read(locked.key).is_curr(&two)
            && root.read(locked.key).is_curr(&group)
            && slice > 1
            && group.deadline() > base
            && group.vlag.load(Ordering::Relaxed) != group.deadline() as i64
            && root.read(locked.key).nr_running == 1
            && child.read(locked.key).nr_running == 2
            && root.read(locked.key).entities.leftmost().is_none()
            && child
                .read(locked.key)
                .pick_next_entity()
                .is_some_and(|e| Arc::ptr_eq(&e, &two));

        // Same entry and input will remain unchanged in the production fix.
        let selected = locked.pick_next_task(&first);
        report.leaf_switch = Arc::ptr_eq(&selected, &second)
            && !child.read(locked.key).is_curr(&one)
            && child.read(locked.key).is_curr(&two)
            && root.read(locked.key).is_curr(&group)
            && child
                .read(locked.key)
                .current()
                .is_some_and(|e| Arc::ptr_eq(&e, &two))
            && root
                .read(locked.key)
                .current()
                .is_some_and(|e| Arc::ptr_eq(&e, &group));
        report.observed_token = group.vlag.load(Ordering::Relaxed);
        report.token_preserved = group.vlag.load(Ordering::Relaxed) == report.old_token
            && group.deadline() == report.deadline
            && group.vruntime() == base;

        // Always observe B even when old code has already refreshed the token.
        competitor.set_weight(2 * LoadWeight::NICE_0_LOAD);

        root.write(locked.key).update_deadline(locked, &competitor);
        root.write(locked.key)
            .account_entity_enqueue(locked, &competitor);
        root.write(locked.key).inner_enqueue_entity(&competitor);
        report.b_eligible = root.read(locked.key).entity_eligible(&group)
            && root.read(locked.key).entity_eligible(&competitor)
            && competitor.deadline() < group.deadline();
        report.edf_b = root
            .read(locked.key)
            .entities
            .pick_eevdf(Some(&group), |e| root.read(locked.key).entity_eligible(e))
            .is_some_and(|e| Arc::ptr_eq(e, &competitor));
        report.winner_b = root
            .read(locked.key)
            .pick_eevdf_entity(Some(&group))
            .is_some_and(|e| Arc::ptr_eq(e, &competitor));

        // Leave just the running group at the root and migrate its current
        // leaf. Use the private CFS dequeue to avoid changing global load.
        root.write(locked.key).inner_dequeue_entity(&competitor);
        root.write(locked.key)
            .account_entity_dequeue(locked, &competitor);
        competitor.queued.store(false, Ordering::Relaxed);
        let owners = Arc::strong_count(&first);
        locked.set_current(&second);
        assert_eq!(Arc::strong_count(&first), owners - 1);
        assert!(locked.is_current(&second));
        second.sched_info().set_on_rq(OnRq::Migrating);
        child
            .write(locked.key)
            .dequeue_entity(locked, &two, DequeueFlag::DEQUEUE_MOVE);
        child.write(locked.key).h_nr_running = 1;
        root.write(locked.key).h_nr_running = 1;
        locked.nr_running.store(1, Ordering::Relaxed);

        // With no queued root entity, clearing current before selection
        // would hide the sibling even though it is runnable.
        // Dequeue must exclude the migrated current from the floor while
        // retaining the queued sibling and the group at the root.read(locked.key).
        let sole_group = child.read(locked.key).is_curr(&two)
            && !two.on_rq()
            && child.read(locked.key).vruntime_snapshot().load == child.read(locked.key).avg_load
            && root.read(locked.key).is_curr(&group)
            && root.read(locked.key).entities.leftmost().is_none()
            && child
                .read(locked.key)
                .entities
                .leftmost()
                .is_some_and(|se| Arc::ptr_eq(&se, &one));
        root.write(locked.key).set_current(Weak::new());
        let hidden = CompletelyFairScheduler::pick_next_task(locked).is_none();
        root.write(locked.key).set_current(Arc::downgrade(&group));
        let token = group.vlag.load(Ordering::Relaxed);
        let sibling = CompletelyFairScheduler::pick_next_task(locked);
        if let Some(next) = sibling.filter(|_| report.leaf_switch) {
            CompletelyFairScheduler::switch_task(locked, &second, &next);
            report.migration_sibling = sole_group
                && hidden
                && Arc::ptr_eq(&next, &first)
                && root.read(locked.key).is_curr(&group)
                && child.read(locked.key).is_curr(&one)
                && group.vlag.load(Ordering::Relaxed) == token
                && two.timeline_node.is_some();
        }

        // Retrieve each real prepared node; retain every payload owner until
        // after unlocking, including any unexpected retired PELT node chain.
        root.write(locked.key).set_current(Weak::new());
        child.write(locked.key).set_current(Weak::new());
        for queue in [&root, &child] {
            loop {
                let Some(entity) = queue.read(locked.key).entities.leftmost() else {
                    break;
                };
                queue.write(locked.key).inner_dequeue_entity(&entity);
            }
        }
        for (queue, entity) in [(&root, &group), (&child, &one)] {
            queue
                .write(locked.key)
                .account_entity_dequeue(locked, entity);
            entity.queued.store(false, Ordering::Relaxed);
        }
        retired = locked.state.cfs_pelt_queues.sweep(locked.key, |entry| {
            entry
                .upgrade()
                .map_or(PeltDisposition::Retire, PeltDisposition::Recycle)
        });
        let owners = Arc::strong_count(&second);
        locked.state.current = None;
        assert_eq!(Arc::strong_count(&second), owners - 1);
        locked.nr_running.store(0, Ordering::Relaxed);
        root.write(locked.key).h_nr_running = 0;
        child.write(locked.key).h_nr_running = 0;
        first.sched_info().set_on_cpu(None);
        second.sched_info().set_on_cpu(None);
        first.sched_info().set_on_rq(OnRq::None);
        second.sched_info().set_on_rq(OnRq::None);
        report.cleanup = retired.is_none()
            && root.read(locked.key).entities.leftmost().is_none()
            && child.read(locked.key).entities.leftmost().is_none()
            && root.read(locked.key).nr_running == 0
            && child.read(locked.key).nr_running == 0
            && root.read(locked.key).load.weight == 0
            && child.read(locked.key).load.weight == 0
            && root.read(locked.key).pelt_node.is_some()
            && child.read(locked.key).pelt_node.is_some()
            && [&group, &competitor, &one, &two]
                .iter()
                .all(|e| e.timeline_node.is_some());
        one.set_cfs(Weak::new());
        two.set_cfs(Weak::new());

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
