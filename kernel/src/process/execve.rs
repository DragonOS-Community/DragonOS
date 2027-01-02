use super::exec_args::ExecArguments;
use super::trace::trace_sched_process_exec;
use crate::{
    arch::{interrupt::TrapFrame, ipc::signal::Signal, CurrentIrqArch},
    exception::InterruptArch,
    filesystem::vfs::{
        fcntl::AtFlags,
        open::{do_open_execat, do_open_execat_with_flags},
    },
    libs::rand::fill_random_bytes,
    mm::ucontext::AddressSpace,
    process::{
        abi::AtType,
        cred::{SUID_DUMPABLE, SUID_DUMP_DISABLE, SUID_DUMP_USER},
        exec::{
            load_binary_file_with_context, ExecContext, ExecInterpFlags, ExecParam, ExecParamFlags,
            ExecStackPointers, ExecStartInfo, LoadBinaryResult,
        },
        namespace::user_namespace::{from_kgid_munged, from_kuid_munged},
        pid::PidType,
        ptrace, ProcessControlBlock, ProcessFlags, ProcessManager, RawPid,
    },
    syscall::Syscall,
};
use alloc::{ffi::CString, string::String, sync::Arc};
use core::sync::atomic::Ordering;
use system_error::SystemError;

pub(crate) struct ExecFailure {
    error: SystemError,
    post_point_of_no_return: bool,
}

impl ExecFailure {
    pub(crate) fn error(&self) -> SystemError {
        self.error.clone()
    }

    /// May terminate the task. Call only after the caller's resource owners
    /// have been dropped: the terminal switch does not unwind their stack.
    pub(crate) fn finish(self) -> SystemError {
        if self.post_point_of_no_return {
            let fatal_pending = {
                let current = ProcessManager::current_pcb();
                Signal::fatal_signal_pending(&current)
            };
            if !fatal_pending {
                ProcessManager::exit(Signal::SIGSEGV as usize);
            }
        }
        self.error
    }
}

impl From<SystemError> for ExecFailure {
    fn from(error: SystemError) -> Self {
        Self {
            error,
            post_point_of_no_return: false,
        }
    }
}

/// 执行execve系统调用
///
/// ## 参数
/// - `path`: 要执行的文件路径
/// - `arguments`: 已捕获、计费并冻结的参数和环境快照
/// - `regs`: 陷入帧
///
/// ## 返回值
/// 成功时准备好新的用户帧，失败时由调用者释放资源后处理 ExecFailure。
pub(crate) fn do_execve(
    path: &str,
    arguments: ExecArguments,
    regs: &mut TrapFrame,
) -> Result<(), ExecFailure> {
    let file = do_open_execat(AtFlags::AT_FDCWD.bits(), path)?;
    let start = ExecStartInfo::new(file, path.into(), path.into(), ExecInterpFlags::empty());

    do_execve_with_info(start, arguments, regs)
}

pub(crate) fn do_execveat(
    dirfd: i32,
    path: &str,
    arguments: ExecArguments,
    flags: AtFlags,
    regs: &mut TrapFrame,
) -> Result<(), ExecFailure> {
    let file = do_open_execat_with_flags(dirfd, path, flags)?;
    let start = ExecStartInfo::new(
        file,
        exec_visible_name(dirfd, path),
        exec_initial_execfn(dirfd, path),
        exec_path_interp_flags(dirfd, path),
    );

    do_execve_with_info(start, arguments, regs)
}

pub(crate) fn do_execve_with_info(
    start: ExecStartInfo,
    arguments: ExecArguments,
    regs: &mut TrapFrame,
) -> Result<(), ExecFailure> {
    do_execve_internal(start, arguments, regs, ExecContext::new())
}

pub fn exec_visible_name(dirfd: i32, path: &str) -> String {
    if dirfd == AtFlags::AT_FDCWD.bits() || path.starts_with('/') {
        path.into()
    } else if path.is_empty() {
        alloc::format!("/dev/fd/{dirfd}")
    } else {
        alloc::format!("/dev/fd/{dirfd}/{path}")
    }
}

pub fn exec_initial_execfn(dirfd: i32, path: &str) -> String {
    exec_visible_name(dirfd, path)
}

fn exec_path_interp_flags(dirfd: i32, path: &str) -> ExecInterpFlags {
    if dirfd == AtFlags::AT_FDCWD.bits() || path.starts_with('/') {
        return ExecInterpFlags::empty();
    }

    let cloexec = ProcessManager::current_pcb()
        .fd_table()
        .read()
        .get_cloexec(dirfd);
    if cloexec {
        ExecInterpFlags::PATH_INACCESSIBLE
    } else {
        ExecInterpFlags::empty()
    }
}

/// execve的内部实现，支持递归执行（用于shebang）
///
/// ## 参数
/// - `file`: 已打开的可执行文件
/// - `arguments`: 已捕获、计费并冻结的参数和环境快照
/// - `regs`: 陷入帧
/// - `ctx`: 执行上下文，用于跟踪递归深度
#[inline(never)]
fn do_execve_internal(
    start: ExecStartInfo,
    arguments: ExecArguments,
    regs: &mut TrapFrame,
    ctx: ExecContext,
) -> Result<(), ExecFailure> {
    let exec_pcb = ProcessManager::current_pcb();
    exec_pcb.assert_no_credential_override();
    crate::cgroup::memory::high::prepare_for_task(&exec_pcb)?;
    // The final strings for this loader iteration are already known. Prepare
    // recoverable CPU metadata before any exec-update transaction is held.
    // Declaration order also releases exec_guard before this owner on errors.
    let mut stack_pointers =
        ExecStackPointers::prepare(arguments.args.len(), arguments.envs.len())?;
    // Prospective MM admission may reclaim or wait. Never do it while the
    // exec-update lock protects the irreversible exec transaction.
    let (address_space, exec_guard) = loop {
        let captured_ns = exec_pcb.objective_cred().user_ns.clone();
        let mm = AddressSpace::new_for_task(
            &exec_pcb,
            true,
            captured_ns.clone(),
            SUID_DUMP_DISABLE as u8,
        )?;
        let guard = exec_pcb.exec_update_write();
        let current_ns = exec_pcb.objective_cred().user_ns.clone();
        if Arc::ptr_eq(&captured_ns, &current_ns) {
            break (mm, guard);
        }
        drop(guard);
        drop(mm);
    };

    let mut param = ExecParam::new(
        start.file(),
        address_space.clone(),
        ExecParamFlags::EXEC,
        CString::new(start.filename()).map_err(|_| SystemError::EINVAL)?,
        CString::new(start.execfn()).map_err(|_| SystemError::EINVAL)?,
        start.interp_flags(),
        &arguments,
    )?;

    let old_vm = do_execve_switch_user_vm(address_space.clone());
    #[cfg(feature = "mm_selftest")]
    super::usermodehelper::selftest::installed(&address_space, old_vm.as_ref());

    // Capture sched_process_exec's old_pid before load_binary_file_with_context:
    // begin_new_exec -> de_thread may swap current's raw_pid with the old
    // thread-group leader when a non-leader thread calls execve.
    let old_pid = ProcessManager::current_pcb().raw_pid().data() as i32;

    let pre_exec_pcb = ProcessManager::current_pcb();
    let old_vpid = if !pre_exec_pcb.is_traced() {
        0
    } else {
        ptrace::ptracer_of(&pre_exec_pcb)
            .and_then(|tracer| {
                pre_exec_pcb.task_pid_nr_ns(PidType::PID, Some(tracer.active_pid_ns()))
            })
            .map(|p| p.data())
            .unwrap_or(0)
    };

    // Try to load the binary (internally begin_new_exec → de_thread may swap the PID)
    let load_result = load_binary_file_with_context(&mut param, &ctx);

    match load_result {
        Ok(LoadBinaryResult::Loaded(result)) => {
            let pcb = ProcessManager::current_pcb();
            let credentials = param
                .credentials
                .take()
                .expect("ELF loaded without begin_new_exec");
            let secure = credentials.secure;
            let cred = &credentials.next;
            let ns = &cred.user_ns;
            let auxv = &mut param.init_info_mut().auxv;
            auxv.insert(AtType::Uid as u8, from_kuid_munged(ns, cred.uid) as usize);
            auxv.insert(AtType::EUid as u8, from_kuid_munged(ns, cred.euid) as usize);
            auxv.insert(AtType::Gid as u8, from_kgid_munged(ns, cred.gid) as usize);
            auxv.insert(AtType::EGid as u8, from_kgid_munged(ns, cred.egid) as usize);
            auxv.insert(AtType::Secure as u8, usize::from(secure));
            // 正常ELF加载流程
            // 生成16字节随机数
            fill_random_bytes(&mut param.init_info_mut().rand_num);

            // 把proc_init_info写到用户栈上
            let mut ustack_message = unsafe {
                address_space
                    .write()
                    .user_stack_mut()
                    .expect("No user stack found")
                    .clone_info_only()
            };
            let stack_result = unsafe {
                param
                    .init_info_mut()
                    .push_at(&mut ustack_message, &mut stack_pointers)
            };
            let (user_sp, argv_ptr) = match stack_result {
                Ok(stack) => stack,
                Err(err) => return finish_exec_error(&param, old_vm.as_ref(), err),
            };
            address_space.write().user_stack = Some(ustack_message);

            commit_exec_futex_state(&pcb, old_vm.as_ref(), &address_space);

            // close-on-exec 必须属于成功 exec 的 commit 过程，不能留在 syscall wrapper 尾部。
            let fd_table = pcb.fd_table();
            let mut cursor = 0;
            while let Some((next, dropped)) = fd_table.take_next_cloexec(cursor) {
                cursor = next;
                if let Err(err) = dropped.finish_close() {
                    log::error!("execve close_on_exec flush failed: {:?}", err);
                }
            }

            // 重置所有信号处理器为默认行为(SIG_DFL)，禁用并清空备用信号栈。
            pcb.flush_signal_handlers(false);
            *pcb.sig_altstack_mut() = crate::arch::SigStackArch::new();

            // 清除 rseq 状态（execve 后需要重新注册）
            crate::process::rseq::rseq_execve(&pcb);

            let executable_path = param
                .file_ref()
                .inode()
                .absolute_path()
                .unwrap_or_else(|_| param.filename().to_string_lossy().into_owned());
            pcb.set_name(executable_path.rsplit('/').next().unwrap_or_default());
            pcb.set_execute_path(executable_path);
            pcb.set_cmdline_snapshot(Some(param.init_info().args.clone()));

            // vfork 父进程必须在 child 完成 exec commit 后再恢复。
            // 否则父子仍可能共享 files_struct，child 的 close_on_exec() 会污染父进程。
            if let Err(err) = Syscall::arch_do_execve(regs, &param, &result, user_sp, argv_ptr) {
                return finish_exec_error(&param, old_vm.as_ref(), err);
            }
            // Match begin_new_exec: establish dumpability from the old
            // identity, then let commit_creds tighten it on a capability gain.
            let dump = if address_space.exec_enforces_nondump() || credentials.old_ids_differ {
                SUID_DUMPABLE.load(Ordering::SeqCst) as u8
            } else {
                SUID_DUMP_USER as u8
            };
            address_space.set_dumpable(dump);
            if secure {
                pcb.set_pdeath_signal(Signal::INVALID);
            }
            if let Some(retire) = credentials.retire {
                pcb.commit_cred_locked(credentials.next, Some(retire));
            }
            // A successful exec does not inherit ptrace hardware debug state.
            exec_pcb.flush_ptrace_hw_debug_regs();
            if address_space.dumpable() != SUID_DUMP_USER as u8 {
                crate::perf::detach_task_tracepoints(&exec_pcb);
            }
            #[cfg(target_arch = "x86_64")]
            crate::mm::ucontext::uprobe::uprobe_apply_to_exec_mm(&pcb, &address_space);
            #[cfg(target_arch = "x86_64")]
            crate::mm::ucontext::uprobe::uprobe_registry_task_exec(&pcb, old_vm.as_ref());
            // The uprobe must first detach from the old mm before releasing the last user reference to that mm.
            if let Some(old_vm) = old_vm.as_ref() {
                pcb.preserve_maxrss(old_vm);
                old_vm.replace_departing_memory_owner(&pcb);
            }
            ProcessManager::release_old_user_vm_if_last(old_vm.as_ref());
            if let Some(completion) = pcb.thread.write_irqsave().vfork_done.take() {
                completion.complete_all();
            }
            // The exec_update lock covers the whole commit phase; drop it before publishing
            // trace/ptrace events so tracer callbacks and exec state updates never wait on each other.
            drop(exec_guard);
            // No exec/ptrace stop may retain task-local mapping teardown.
            drop(stack_pointers);
            // Linux keeps bprm->filename as the original exec-visible name
            // across shebang/interpreter rewrites. Complete vfork first so
            // trace callbacks cannot delay the parent after exec committed.
            trace_sched_process_exec(
                param.execfn().as_bytes(),
                pcb.raw_pid().data() as i32,
                old_pid,
            );

            // ptrace EVENT_EXEC: must fire after arch_do_execve writes the new entry registers (rip/rsp/rflags/cs).
            // During EXEC-stop, GETREGS reads the new rip (the new program entry), and SETREGS is not overwritten by arch_do_execve.
            if pcb.ptrace_event(ptrace::PtraceEvent::Exec, old_vpid)
                == ptrace::PtraceEventOutcome::Disabled
                && pcb.is_traced()
                && !pcb.flags().contains(ProcessFlags::PT_SEIZED)
            {
                // Traditional attach in non-SEIZE mode: deliver a bare SIGTRAP (SI_KERNEL) after a successful execve.
                let mut info = crate::ipc::signal_types::SigInfo::new(
                    Signal::SIGTRAP,
                    0,
                    crate::ipc::signal_types::SigCode::Kernel,
                    crate::ipc::signal_types::SigType::Kill {
                        pid: RawPid(0),
                        uid: 0,
                    },
                );
                let _ = Signal::SIGTRAP.send_signal_info_to_pcb(
                    Some(&mut info),
                    pcb.clone(),
                    PidType::PID,
                );
            }
            Ok(())
        }

        Ok(LoadBinaryResult::NeedReexec {
            next,
            interpreter_arg,
        }) => {
            // Shebang场景：需要递归执行解释器
            // 恢复旧的地址空间
            do_execve_restore_user_vm(old_vm);
            ProcessManager::release_old_user_vm_if_last(Some(param.vm()));
            #[cfg(feature = "mm_selftest")]
            super::usermodehelper::selftest::restored(param.vm(), true, false);
            drop(exec_guard);
            // Release the script's temporary deny before loading its interpreter.
            drop(param);
            drop(stack_pointers);
            drop(address_space);
            // 增加递归深度并递归调用
            let new_ctx = ctx.increment_depth();

            // The loader returns only bounded script metadata. All large CPU
            // storage/freeze runs after the transaction and prospective MM drop.
            let rewritten = if let Some(ref optional) = interpreter_arg {
                arguments.rewrite(&[
                    next.filename().as_bytes(),
                    optional.as_bytes(),
                    start.filename().as_bytes(),
                ])?
            } else {
                arguments.rewrite(&[next.filename().as_bytes(), start.filename().as_bytes()])?
            };
            drop(arguments);
            do_execve_internal(next, rewritten, regs, new_ctx)
        }

        Err(e) => finish_exec_error(&param, old_vm.as_ref(), e),
    }
}

/// Finish an exec error according to the point-of-no-return boundary.
///
/// DragonOS switches to the prospective address space before loading the
/// binary, unlike Linux. Switch back to the old address space so fatal exit can
/// clean the old robust list and clear_child_tid. A post-PONR error must still
/// never resume the old userspace image.
fn finish_exec_error(
    param: &ExecParam,
    old_vm: Option<&Arc<AddressSpace>>,
    error: SystemError,
) -> Result<(), ExecFailure> {
    let post_point_of_no_return = param.point_of_no_return();
    do_execve_restore_user_vm(old_vm.cloned());
    // The prospective mm has exactly one user reference, also for a NULL-mm
    // caller. Release it only after restoring the original task/root state.
    ProcessManager::release_old_user_vm_if_last(Some(param.vm()));
    #[cfg(feature = "mm_selftest")]
    super::usermodehelper::selftest::restored(param.vm(), false, post_point_of_no_return);
    if let Some(old_vm) = old_vm {
        // DragonOS publishes the prospective mm before ELF validation. If a
        // concurrent ENABLE scanned that temporary mm, a recoverable exec
        // failure must provide the complementary replay after restoring the
        // old mm. Post-PONR failures terminate instead of resuming userspace,
        // so replaying immediately before task-exit teardown would be wasted.
        #[cfg(target_arch = "x86_64")]
        if !post_point_of_no_return {
            let current = ProcessManager::current_pcb();
            crate::mm::ucontext::uprobe::uprobe_apply_to_exec_mm(&current, old_vm);
        }
    }

    Err(ExecFailure {
        error,
        post_point_of_no_return,
    })
}

/// 切换用户虚拟内存空间
///
/// 该函数用于在执行系统调用 `execve` 时切换用户进程的虚拟内存空间。
///
/// # 参数
/// - `new_vm`: 新的用户地址空间，类型为 `Arc<AddressSpace>`。
///
/// # 返回值
/// - 返回旧的用户地址空间的引用，类型为 `Option<Arc<AddressSpace>>`。
///
/// # 错误处理
/// 如果地址空间切换失败，函数会触发断言失败，并输出错误信息。
fn do_execve_switch_user_vm(new_vm: Arc<AddressSpace>) -> Option<Arc<AddressSpace>> {
    do_execve_restore_user_vm(Some(new_vm))
}

/// None restores a kernel caller without attributing its borrowed mm to it.
fn do_execve_restore_user_vm(new_vm: Option<Arc<AddressSpace>>) -> Option<Arc<AddressSpace>> {
    let pcb = ProcessManager::current_pcb();
    let (old_user, retired_loaded) =
        pcb.with_task_lock_irqsave(|| do_execve_switch_user_vm_locked(new_vm, &pcb));
    // Never release a potentially final hardware owner under task/basic locks.
    if let Some(mm) = retired_loaded {
        crate::mm::lazy_mm_drop::enqueue(mm);
    }
    old_user
}

fn do_execve_switch_user_vm_locked(
    new_vm: Option<Arc<AddressSpace>>,
    pcb: &Arc<ProcessControlBlock>,
) -> (Option<Arc<AddressSpace>>, Option<Arc<AddressSpace>>) {
    let irq_guard = unsafe { CurrentIrqArch::save_and_disable_irq() };
    let cpu = crate::smp::core::smp_get_processor_id();
    let target = new_vm
        .clone()
        .unwrap_or_else(crate::mm::IDLE_PROCESS_ADDRESS_SPACE);
    let old_loaded = crate::mm::tlb::tlb_state_loaded_mm();
    let mut basic = pcb.basic_mut();
    #[cfg(feature = "mm_selftest")]
    let restoring_none = new_vm.is_none();
    let old_user = unsafe { basic.replace_user_vm(new_vm) };
    target.active_cpus_set(cpu);
    drop(basic);
    unsafe { target.make_current() };
    core::sync::atomic::compiler_fence(Ordering::SeqCst);
    if let Some(old) = old_loaded.as_ref() {
        if !Arc::ptr_eq(old, &target) {
            old.active_cpus_clear(cpu);
        }
    }
    // old_loaded keeps the displaced owner alive through this replacement.
    unsafe { crate::mm::tlb::tlb_state_set_loaded_mm(target.clone()) };
    #[cfg(feature = "mm_selftest")]
    if restoring_none {
        super::usermodehelper::selftest::restoring_none_root(&target);
    }
    let retired_loaded = old_loaded.filter(|old| !Arc::ptr_eq(old, &target));
    drop(irq_guard);
    (old_user, retired_loaded)
}

fn commit_exec_futex_state(
    pcb: &Arc<ProcessControlBlock>,
    old_vm: Option<&Arc<AddressSpace>>,
    new_vm: &Arc<AddressSpace>,
) {
    let Some(old_vm) = old_vm else {
        return;
    };

    let replaced = do_execve_switch_user_vm(old_vm.clone())
        .expect("successful user exec must replace the new address space");
    assert!(Arc::ptr_eq(&replaced, new_vm));

    // Both registrations belong to the old mm. A missing robust list does not
    // imply that clear_child_tid is unset (for example after a libc-less exec).
    ProcessManager::release_task_futex_state(pcb);

    let replaced = do_execve_switch_user_vm(new_vm.clone())
        .expect("futex cleanup must leave the old address space installed");
    assert!(Arc::ptr_eq(&replaced, old_vm));
    crate::libs::futex::pi_futex::resume_after_exec(pcb);
}
