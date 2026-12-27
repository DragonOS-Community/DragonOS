//! Deterministic ownership checks for the existing process-lifecycle debug test.
//! These tasks are never scheduled or published in a running PID namespace.

use super::*;

pub(crate) fn task() -> Result<Arc<ProcessControlBlock>, SystemError> {
    let mut recovery = crate::mm::allocation::AllocationRecoveryState::new();
    let task = loop {
        let birth = (|| {
            let resources = crate::process::task::PreparedTaskResources::try_for_fork(
                &ProcessManager::current_pcb(),
                crate::process::fork::CloneFlags::empty(),
                &crate::cgroup::memory::object_for_task(&ProcessManager::current_pcb()),
            )?;
            let task =
                ProcessControlBlock::new("pid-lifetime-selftest".into(), None, false, resources)?;
            let creator = crate::cgroup::memory::object_for_task(&ProcessManager::current_pcb());
            let refs = crate::process::lock_fs_refs_copy();
            let fs = crate::filesystem::fs::FsStruct::try_new_for(
                task.nsproxy().mnt_namespace().root_inode(),
                &creator,
            )?;
            let retired = task.set_fs_struct(fs, &refs);
            assert!(retired.is_none());
            drop(refs);
            Ok::<_, crate::mm::allocation::MemoryAllocationError>(task)
        })();
        match birth {
            Ok(task) => break task,
            Err(error) => error.recover(&mut recovery)?,
        }
    };
    // PCB::new inherits a real parent; this fixture must not alter that
    // parent's children on Drop, including after a test PID has been reused.
    *task.parent_pcb.write() = Weak::new();
    *task.real_parent_pcb.write() = Weak::new();
    *task.wait_parent_pcb.write() = Weak::new();
    *task.fork_parent_pcb.write() = Weak::new();
    task.sig_info_mut().set_tty(None);
    Ok(task)
}

fn install_private_pid(task: &ProcessControlBlock, pid: Arc<Pid>, ns: &Arc<PidNamespace>) {
    task.pid.store(pid.pid_nr_ns(ns), Ordering::Release);
    task.init_task_pid(PidType::PID, pid);
}

fn retired(ns: &Arc<PidNamespace>, pid: &Arc<Pid>) -> bool {
    PidType::ALL.iter().all(|ty| !pid.has_task(*ty))
        && !pid.registered.load(Ordering::Acquire)
        && ns.find_pid_in_ns(pid.pid_nr_ns(ns)).is_none()
}

fn group_lifetime(leader_first: bool) -> Result<bool, SystemError> {
    let leader = task()?;
    let member = task()?;
    let unpublished = task()?;
    let ns = PidNamespace::new_root();
    let leader_pid = alloc_pid(&ns)?;
    install_private_pid(&leader, leader_pid.clone(), &ns);
    // Installing the private identity before the next fallible allocation
    // preserves normal PCB Drop rollback if allocating the member fails.
    let member_pid = alloc_pid(&ns)?;
    install_private_pid(&member, member_pid.clone(), &ns);
    leader.init_task_pid(PidType::TGID, leader_pid.clone());
    member.replace_process_signal(leader.process_signal());
    unpublished.replace_process_signal(leader.process_signal());
    member.exit_signal.store(-1, Ordering::Release);
    unpublished.exit_signal.store(-1, Ordering::Release);
    let baseline_weak = Arc::weak_count(&member);

    for ty in [PidType::PID, PidType::TGID] {
        leader.attach_pid(ty);
        member.attach_pid(ty);
    }
    #[cfg(feature = "mm_selftest")]
    {
        use crate::process::{
            abi::WaitOption, exit::kernel_waitid, wait::WaitSelector, ThreadInfo,
        };
        let _scope = crate::mm::oom::denial::Scope::enter(true);
        let _thread = ThreadInfo::new();
        // Private tasks have no children and are unrelated to the caller.
        leader.adopt_children()?;
        let wait = kernel_waitid(
            WaitSelector::Pid(leader_pid.clone()),
            None,
            WaitOption::WEXITED | WaitOption::WNOHANG,
            None,
            false,
        );
        if wait != Err(SystemError::ECHILD) {
            return Ok(false);
        }
    }
    // A failed, unpublished thread must not detach another task's shared
    // logical TGID. Also exercise a second cleanup through PCB::drop.
    unpublished.__exit_signal();
    drop(unpublished);
    let mut ok = leader_pid.tasks[PidType::TGID as usize]
        .lock_irqsave()
        .len()
        == 2;

    if leader_first {
        leader.__exit_signal();
        ok &= ns.find_pid_in_ns(leader_pid.pid_nr_ns(&ns)).is_some()
            && leader_pid.tasks[PidType::TGID as usize]
                .lock_irqsave()
                .len()
                == 1;
    }
    member.__exit_signal();
    ok &= member.pid_links[PidType::PID as usize].pid.read().is_none()
        && member.pid_links[PidType::TGID as usize]
            .pid
            .read()
            .is_none()
        && Arc::weak_count(&member) == baseline_weak
        && retired(&ns, &member_pid)
        && member
            .task_pid_ptr(PidType::TGID)
            .is_some_and(|pid| Arc::ptr_eq(&pid, &leader_pid));
    member.__exit_signal();
    ok &= Arc::weak_count(&member) == baseline_weak;
    if !leader_first {
        ok &= leader_pid.tasks[PidType::TGID as usize]
            .lock_irqsave()
            .len()
            == 1
            && ns.find_pid_in_ns(leader_pid.pid_nr_ns(&ns)).is_some();
        leader.__exit_signal();
    }
    ok &= retired(&ns, &leader_pid);

    // Always clean fixtures, even when run against the broken exit path.
    // A failing selftest must not itself leave namespace registration cycles.
    member.detach_pid(PidType::TGID);
    leader.detach_pid(PidType::TGID);
    free_pid(member_pid);
    free_pid(leader_pid);
    Ok(ok)
}

#[cfg(feature = "mm_selftest")]
fn heap_denied_pid_lifetime() -> Result<bool, SystemError> {
    use crate::mm::oom::denial::Scope;

    let ns = PidNamespace::new_root();
    // Exercise map growth separately: the identity allocation fails earlier.
    {
        let _scope = Scope::enter(true);
        let _transaction = pid_map_lock();
        if ns.prepare_pid_in_ns(None, pid_max()) != Err(SystemError::ENOMEM) {
            return Ok(false);
        }
    }
    let init = alloc_pid(&ns)?;
    let (failed, name, member) = {
        let _scope = Scope::enter(true);
        let _args = crate::process::fork::KernelCloneArgs::new();
        (
            alloc_pid(&ns),
            crate::process::fork::try_copy_fork_string("fork-name"),
            init.try_reserve_member(PidType::PID),
        )
    };
    let ok = matches!(failed, Err(SystemError::ENOMEM))
        && matches!(
            name,
            Err(crate::mm::allocation::MemoryAllocationError::Physical)
        )
        && member == Err(SystemError::ENOMEM)
        && init.is_child_reaper()
        && ns.pid_allocated() == 1;
    if let Ok(unexpected) = failed {
        free_pid(unexpected);
    }
    let retry = alloc_pid(&ns);
    let recovered = retry.is_ok() && ns.pid_allocated() == 2;
    let _scope = Scope::enter(true);
    if let Ok(pid) = retry {
        free_pid(pid);
    }
    free_pid(init);
    Ok(ok && recovered && ns.pid_allocated() == 0)
}

#[cfg(feature = "mm_selftest")]
fn heap_denied_adoption() -> Result<bool, SystemError> {
    let ns = PidNamespace::new_root();
    let reaper = task()?;
    let parent = task()?;
    let child = task()?;
    for task in [&reaper, &parent, &child] {
        install_private_pid(task, alloc_pid(&ns)?, &ns);
        task.attach_pid(PidType::PID);
    }
    ns.set_child_reaper(Arc::downgrade(&reaper));
    let pid = child.pid();
    {
        let _guard = crate::process::PTRACE_RELATION_LOCK.lock_irqsave();
        *child.wait_parent_pcb.write() = Arc::downgrade(&parent);
        pid.link_child_locked(&parent);
    }
    // The first adoption into an empty reaper used to grow several vectors.
    let _scope = crate::mm::oom::denial::Scope::enter(true);
    parent.adopt_children()?;
    let _guard = crate::process::PTRACE_RELATION_LOCK.lock_irqsave();
    let moved = parent.process_signal().child_count_locked() == 0
        && reaper.process_signal().child_count_locked() == 1
        && reaper
            .process_signal()
            .first_child_locked()
            .is_some_and(|first| Arc::ptr_eq(&first, &pid))
        && child
            .wait_parent_pcb()
            .is_some_and(|p| Arc::ptr_eq(&p, &reaper));
    pid.unlink_child_locked();
    Ok(moved && reaper.process_signal().first_child_locked().is_none())
}

pub(crate) fn selftest_membership_lifetime() -> Result<bool, SystemError> {
    #[cfg(feature = "mm_selftest")]
    if !heap_denied_pid_lifetime()? || !heap_denied_adoption()? {
        return Ok(false);
    }

    let member_first = group_lifetime(false)?;
    let leader_first = group_lifetime(true)?;

    let unpublished = task()?;
    let ns = PidNamespace::new_root();
    let pid = alloc_pid(&ns)?;
    install_private_pid(&unpublished, pid.clone(), &ns);
    // Models fork failing after alloc_pid but before attach_pid(PID).
    drop(unpublished);
    let rollback = retired(&ns, &pid);
    free_pid(pid);
    let namespace_rollback = PidNamespace::selftest_discard_unpublished()?;
    Ok(member_first && leader_first && rollback && namespace_rollback)
}
