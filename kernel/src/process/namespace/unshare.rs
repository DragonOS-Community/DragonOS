use alloc::sync::Arc;

use system_error::SystemError;

use crate::{
    filesystem::fs::FsStruct,
    process::{
        cred::{ns_capable, CAPFlags, Cred},
        fork::CloneFlags,
        lock_fs_refs_copy,
        namespace::nsproxy::{create_new_namespaces, NsProxy, PreparedNamespaceInstall},
        FsRefsReadGuard, ProcessControlBlock, ProcessManager,
    },
};

/// 参考 https://code.dragonos.org.cn/xref/linux-6.6.21/kernel/fork.c#3385
pub fn ksys_unshare(flags: CloneFlags) -> Result<(), SystemError> {
    let flags = normalize_unshare_flags(flags);

    // 检查 unshare 标志位
    check_unshare_flags(flags)?;

    let current_pcb = ProcessManager::current_pcb();
    let mut recovery = crate::mm::allocation::AllocationRecoveryState::new();
    loop {
        let new_cred = unshare_user_cred(flags, &current_pcb)?.map(Cred::new_arc);
        // Retain completed candidates outside the topology barrier, even if
        // a later preparation step fails. No committed install is retried.
        let mut new_fs = None;
        let mut new_nsproxy = None;
        let fs_refs = lock_fs_refs_copy();
        let attempt = (|| {
            new_fs = unshare_fs_struct(flags, &current_pcb, &fs_refs)?;
            new_nsproxy = unshare_nsproxy_namespaces(
                flags,
                &current_pcb,
                new_cred.as_deref(),
                new_fs.as_ref(),
            )?;
            prepare_unshare_install(
                &current_pcb,
                flags,
                &mut new_fs,
                new_nsproxy.clone(),
                new_cred.clone(),
                &fs_refs,
            )
        })();
        match attempt {
            Ok(Some(prepared)) => return prepared.commit(&current_pcb, fs_refs),
            Ok(None) => {
                drop(fs_refs);
                return Ok(());
            }
            Err(error) => {
                drop(fs_refs);
                if flags.contains(CloneFlags::CLONE_NEWPID) {
                    if let Some(candidate) = new_nsproxy.as_ref() {
                        candidate.pid_ns_for_children.discard_unpublished();
                    }
                }
                drop(new_fs);
                drop(new_nsproxy);
                drop(new_cred);
                error.recover(&mut recovery)?;
            }
        }
    }
}

fn prepare_unshare_install(
    current: &Arc<ProcessControlBlock>,
    flags: CloneFlags,
    new_fs: &mut Option<Arc<FsStruct>>,
    new_nsproxy: Option<Arc<NsProxy>>,
    new_cred: Option<Arc<Cred>>,
    fs_refs: &FsRefsReadGuard,
) -> Result<Option<PreparedNamespaceInstall>, crate::mm::allocation::MemoryAllocationError> {
    let detach_sysvsem = flags.intersects(CloneFlags::CLONE_SYSVSEM | CloneFlags::CLONE_NEWIPC);
    // Match Linux's conditional install: a no-op must not allocate RCU retire
    // storage or republish the same nsproxy. SYSVSEM detachment is itself work.
    if new_fs.is_none() && new_nsproxy.is_none() && new_cred.is_none() && !detach_sysvsem {
        return Ok(None);
    }
    let new_nsproxy = new_nsproxy.unwrap_or_else(|| current.nsproxy());
    PreparedNamespaceInstall::prepare_for_unshare(
        current,
        new_nsproxy,
        new_fs,
        new_cred,
        detach_sysvsem,
        fs_refs,
    )
    .map(Some)
}

#[inline(always)]
fn normalize_unshare_flags(mut flags: CloneFlags) -> CloneFlags {
    if flags.contains(CloneFlags::CLONE_NEWUSER) {
        flags |= CloneFlags::CLONE_THREAD | CloneFlags::CLONE_FS;
    }
    if flags.contains(CloneFlags::CLONE_VM) {
        flags |= CloneFlags::CLONE_SIGHAND;
    }
    if flags.contains(CloneFlags::CLONE_SIGHAND) {
        flags |= CloneFlags::CLONE_THREAD;
    }
    if flags.contains(CloneFlags::CLONE_NEWNS) {
        flags |= CloneFlags::CLONE_FS;
    }
    flags
}

#[inline(never)]
fn unshare_user_cred(
    unshare_flags: CloneFlags,
    current_pcb: &Arc<crate::process::ProcessControlBlock>,
) -> Result<Option<Cred>, SystemError> {
    if !unshare_flags.contains(CloneFlags::CLONE_NEWUSER) {
        return Ok(None);
    }

    current_pcb.assert_no_credential_override();
    let mut new_cred = (*current_pcb.objective_cred()).clone();
    let new_user_ns =
        crate::process::namespace::user_namespace::UserNamespace::create_user_ns(&new_cred)?;
    crate::process::cred::set_cred_user_ns(&mut new_cred, new_user_ns);
    Ok(Some(new_cred))
}

#[inline(never)]
fn unshare_fs_struct(
    unshare_flags: CloneFlags,
    current_pcb: &Arc<crate::process::ProcessControlBlock>,
    _fs_refs: &crate::process::FsRefsReadGuard,
) -> Result<Option<Arc<FsStruct>>, crate::mm::allocation::MemoryAllocationError> {
    if !unshare_flags.contains(CloneFlags::CLONE_FS) {
        return Ok(None);
    }

    if !current_pcb.fs_struct_is_shared() {
        return Ok(None);
    }

    let current_fs = current_pcb.fs_struct();
    Ok(Some(FsStruct::try_clone_for(
        &current_fs,
        &crate::cgroup::memory::object_for_task(current_pcb),
    )?))
}

#[inline(never)]
fn unshare_nsproxy_namespaces(
    unshare_flags: CloneFlags,
    current_pcb: &Arc<crate::process::ProcessControlBlock>,
    new_cred: Option<&Cred>,
    _new_fs: Option<&Arc<FsStruct>>,
) -> Result<Option<Arc<NsProxy>>, SystemError> {
    const ALL_VALID_FLAGS: CloneFlags = CloneFlags::from_bits_truncate(
        CloneFlags::CLONE_NEWNS.bits()
            | CloneFlags::CLONE_NEWUTS.bits()
            | CloneFlags::CLONE_NEWIPC.bits()
            | CloneFlags::CLONE_NEWNET.bits()
            | CloneFlags::CLONE_NEWPID.bits()
            | CloneFlags::CLONE_NEWCGROUP.bits()
            | CloneFlags::CLONE_NEWTIME.bits(),
    );
    if !unshare_flags.intersects(ALL_VALID_FLAGS) {
        return Ok(None);
    }

    let user_ns = new_cred
        .map(|cred| cred.user_ns.clone())
        .unwrap_or_else(ProcessManager::current_user_ns);

    if !ns_capable(&user_ns, CAPFlags::CAP_SYS_ADMIN) {
        return Err(SystemError::EPERM);
    }

    let nsproxy = create_new_namespaces(&unshare_flags, current_pcb, user_ns)?;

    Ok(Some(nsproxy))
}

#[inline(never)]
fn check_unshare_flags(flags: CloneFlags) -> Result<(), SystemError> {
    // 检查无效的标志位
    const ALL_VALID_FLAGS: CloneFlags = CloneFlags::from_bits_truncate(
        CloneFlags::CLONE_NEWNS.bits()
            | CloneFlags::CLONE_NEWCGROUP.bits()
            | CloneFlags::CLONE_NEWUTS.bits()
            | CloneFlags::CLONE_NEWIPC.bits()
            | CloneFlags::CLONE_NEWUSER.bits()
            | CloneFlags::CLONE_NEWPID.bits()
            | CloneFlags::CLONE_NEWNET.bits()
            | CloneFlags::CLONE_NEWTIME.bits()
            | CloneFlags::CLONE_FS.bits()
            | CloneFlags::CLONE_FILES.bits()
            | CloneFlags::CLONE_SIGHAND.bits()
            | CloneFlags::CLONE_VM.bits()
            | CloneFlags::CLONE_THREAD.bits()
            | CloneFlags::CLONE_SYSVSEM.bits(),
    );

    if flags.intersects(!ALL_VALID_FLAGS) {
        return Err(SystemError::EINVAL);
    }

    let current_pcb = ProcessManager::current_pcb();

    // 如果请求 unshare CLONE_THREAD, CLONE_SIGHAND 或 CLONE_VM，
    // 必须确保线程组为空（即只有一个线程）
    if flags.intersects(CloneFlags::CLONE_THREAD | CloneFlags::CLONE_SIGHAND | CloneFlags::CLONE_VM)
        && !current_pcb.threads_read_irqsave().thread_group_empty()
    {
        return Err(SystemError::EINVAL);
    }

    // 如果请求 unshare CLONE_SIGHAND 或 CLONE_VM，
    // 必须确保信号处理结构的引用计数为1
    if flags.intersects(CloneFlags::CLONE_SIGHAND | CloneFlags::CLONE_VM)
        && current_pcb.sighand().is_shared()
    {
        return Err(SystemError::EINVAL);
    }

    // TODO: 如果请求 unshare CLONE_VM，
    // 必须确保当前进程是单线程进程
    // if flags.contains(CloneFlags::CLONE_VM) {
    //     if !current_pcb.thread_group_empty() {
    //         return Err(SystemError::EINVAL);
    //     }
    // }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::process::{KernelStack, ProcessControlBlock};

    fn test_pcb() -> Arc<ProcessControlBlock> {
        ProcessControlBlock::new_idle(0, KernelStack::new().unwrap())
    }

    #[test]
    fn no_state_unshare_does_not_prepare_an_install() {
        let pcb = test_pcb();
        let fs_refs = lock_fs_refs_copy();
        for flags in [CloneFlags::empty(), CloneFlags::CLONE_FS] {
            assert!(
                prepare_unshare_install(&pcb, flags, &mut None, None, None, &fs_refs)
                    .unwrap()
                    .is_none()
            );
        }
    }

    #[test]
    fn unshare_sysvsem_detaches_even_when_ipc_namespace_is_unchanged() {
        let pcb = test_pcb();
        let ipc_ns = pcb.nsproxy().ipc_ns.clone();
        let old_group = pcb.ensure_sem_undo_group(&ipc_ns).unwrap();
        let fs_refs = lock_fs_refs_copy();

        let prepared = prepare_unshare_install(
            &pcb,
            CloneFlags::CLONE_SYSVSEM,
            &mut None,
            None,
            None,
            &fs_refs,
        )
        .unwrap()
        .unwrap();
        prepared.commit(&pcb, fs_refs).unwrap();

        assert!(pcb.sem_undo_group().is_none());
        let replacement = pcb.ensure_sem_undo_group(&ipc_ns).unwrap();
        assert!(!Arc::ptr_eq(&replacement, &old_group));
        assert_eq!(old_group.task_owners_for_test(), 0);
        assert_eq!(old_group.replay_count_for_test(), 1);
    }

    #[test]
    fn unshare_newipc_detaches_once_when_sysvsem_is_also_present() {
        let pcb = test_pcb();
        let old_nsproxy = pcb.nsproxy();
        let old_group = pcb.ensure_sem_undo_group(&old_nsproxy.ipc_ns).unwrap();
        let mut new_inner = old_nsproxy.clone_inner();
        new_inner.ipc_ns = old_nsproxy
            .ipc_ns
            .copy_ipc_ns(
                &CloneFlags::CLONE_NEWIPC,
                old_nsproxy.ipc_ns.user_ns.clone(),
            )
            .unwrap();
        let new_ipc_ns = new_inner.ipc_ns.clone();
        let fs_refs = lock_fs_refs_copy();

        let prepared = prepare_unshare_install(
            &pcb,
            CloneFlags::CLONE_NEWIPC | CloneFlags::CLONE_SYSVSEM,
            &mut None,
            Some(Arc::new(new_inner)),
            None,
            &fs_refs,
        )
        .unwrap()
        .unwrap();
        prepared.commit(&pcb, fs_refs).unwrap();

        assert!(pcb.sem_undo_group().is_none());
        assert!(Arc::ptr_eq(&pcb.nsproxy().ipc_ns, &new_ipc_ns));
        assert_eq!(old_group.task_owners_for_test(), 0);
        assert_eq!(old_group.replay_count_for_test(), 1);
    }
}
