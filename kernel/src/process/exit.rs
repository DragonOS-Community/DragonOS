use super::{
    abi::WaitOption,
    dec_visible_thread_count,
    resource::{RUsage, RUsageWho},
    ProcessControlBlock, ProcessFlags, ProcessManager, RawPid, PTRACE_RELATION_LOCK,
};
use crate::{
    arch::ipc::signal::{SigChildCode, SigFlags, Signal},
    driver::tty::tty_core::TtyCore,
    ipc::{process_signal::ReapTransition, signal_types::SignalFlags},
    process::{
        cred::Kuid, namespace::user_namespace::from_kuid_munged, pid::PidType, ptrace,
        wait::WaitSelector,
    },
    syscall::user_access::UserBufferWriter,
};
use alloc::{
    sync::{Arc, Weak},
    vec::Vec,
};
use core::sync::atomic::Ordering;
use system_error::SystemError;

/// 将内核中保存的 wstatus（已经按 wait4 语义左移过的编码值）
/// 转换为 waitid 语义下的 si_status（低 8 位退出码）。
#[inline(always)]
fn wstatus_to_waitid_status(raw_wstatus: i32) -> i32 {
    (raw_wstatus >> 8) & 0xff
}

#[inline(always)]
pub(crate) fn wstatus_to_waitid_exit_info(raw_wstatus: i32) -> (i32, i32) {
    let signal = raw_wstatus & 0x7f;
    if signal == 0 {
        (
            wstatus_to_waitid_status(raw_wstatus),
            SigChildCode::Exited.into(),
        )
    } else if (raw_wstatus & 0x80) != 0 {
        (signal, SigChildCode::Dumped.into())
    } else {
        (signal, SigChildCode::Killed.into())
    }
}

/// Complete a ptrace zombie claim and notify its natural parent.  The caller
/// owns `TraceClaimed`; the autoreap/report decision is committed before the
/// state becomes visible to competing natural waiters.
fn complete_ptrace_claim_after_ack(child_pcb: &Arc<ProcessControlBlock>) {
    let Some(real_parent) = child_pcb.real_parent_pcb() else {
        child_pcb.release_trace_zombie_claim();
        return;
    };
    let exit_signal = child_pcb.exit_signal.load(Ordering::SeqCst);

    let (autoreap, send_sigchld) = if exit_signal == Signal::SIGCHLD as i32 {
        let disp = real_parent.sighand().handler(Signal::SIGCHLD);
        let ignored = disp.as_ref().map(|sa| sa.is_ignore()).unwrap_or(false);
        let no_cldwait = disp
            .as_ref()
            .map(|sa| sa.flags().contains(SigFlags::SA_NOCLDWAIT))
            .unwrap_or(false);
        if ignored {
            (true, false)
        } else if no_cldwait {
            (true, true)
        } else {
            (false, true)
        }
    } else if exit_signal > 0 {
        (false, true)
    } else {
        (false, false)
    };

    // Keep TraceClaimed until the disposition decision is final. Publishing
    // Zombie before this point would allow a natural waiter to reap between
    // the decision and the owner's autoreap transition.
    if autoreap {
        child_pcb.finish_trace_zombie_claim();
        unsafe { ProcessManager::release(child_pcb.raw_pid()) };
    } else {
        child_pcb.release_trace_zombie_claim();
    }
    if send_sigchld {
        if let Err(e) =
            crate::ipc::kill::send_signal_to_pcb(real_parent.clone(), Signal::from(exit_signal))
        {
            log::warn!(
                "complete_ptrace_claim_after_ack: deliver {:?} to {:?} failed: {:?}",
                Signal::from(exit_signal),
                real_parent.raw_pid(),
                e
            );
        }
    }

    ProcessManager::wake_wait_parent(&real_parent);
}

/// mt-exec: forbid early reaping while de_thread is waiting for the old leader to complete the PID/TID swap
fn reap_blocked_by_group_exec(child_pcb: &Arc<ProcessControlBlock>) -> bool {
    child_pcb
        .process_signal()
        .reap_blocked_by_group_exec(child_pcb)
}

fn delay_group_leader(child_pcb: &Arc<ProcessControlBlock>) -> bool {
    child_pcb.is_thread_group_leader() && child_pcb.thread_group_has_live_nonleader_threads()
}

/// 检查子进程的 exit_signal 是否与等待选项匹配
///
/// 根据 Linux wait 语义：
/// - __WALL: 等待所有子进程，忽略 exit_signal
/// - __WCLONE: 只等待"克隆"子进程（exit_signal != SIGCHLD）
/// - 默认（无 __WCLONE）: 只等待"正常"子进程（exit_signal == SIGCHLD）
fn child_matches_wait_options(
    child_pcb: &Arc<ProcessControlBlock>,
    options: WaitOption,
    relation: WaitRelation,
) -> bool {
    if relation == WaitRelation::Ptraced {
        return true;
    }

    // __WALL 匹配所有子进程
    if options.contains(WaitOption::WALL) {
        return true;
    }

    let child_exit_signal = child_pcb.exit_signal.load(Ordering::SeqCst);
    let is_clone_child = child_exit_signal != Signal::SIGCHLD as i32;
    let wants_clone = options.contains(WaitOption::WCLONE);

    // 子进程类型必须与等待选项匹配
    is_clone_child == wants_clone
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum WaitRelation {
    Natural,
    Ptraced,
}

#[derive(Clone, Copy)]
struct WaitRelations(u8);

impl WaitRelations {
    const NATURAL: u8 = 1 << 0;
    const PTRACED: u8 = 1 << 1;

    fn empty() -> Self {
        Self(0)
    }

    fn insert(&mut self, relation: WaitRelation) {
        self.0 |= match relation {
            WaitRelation::Natural => Self::NATURAL,
            WaitRelation::Ptraced => Self::PTRACED,
        };
    }

    fn contains(self, relation: WaitRelation) -> bool {
        let bit = match relation {
            WaitRelation::Natural => Self::NATURAL,
            WaitRelation::Ptraced => Self::PTRACED,
        };
        self.0 & bit != 0
    }
}

struct WaitCandidate {
    child: Arc<ProcessControlBlock>,
    relations: WaitRelations,
}

fn push_wait_candidate(
    candidates: &mut Vec<WaitCandidate>,
    child: Arc<ProcessControlBlock>,
    relation: WaitRelation,
) {
    let raw_pid = child.raw_pid();
    if let Some(candidate) = candidates.iter_mut().find(|p| p.child.raw_pid() == raw_pid) {
        candidate.relations.insert(relation);
        return;
    }

    let mut relations = WaitRelations::empty();
    relations.insert(relation);
    candidates.push(WaitCandidate { child, relations });
}

// Wait invariants:
// - Natural children and ptrace tracees are separate relations. A task that is
//   present in both sets must be considered through ptrace first, matching Linux
//   wait_consider_task() for children traced by the caller's thread group.
// - `children` is a scan index; `wait_parent_pcb` is the thread-level owner used
//   by __WNOTHREAD. Reparent and ptrace unlink paths must wake the concrete
//   parent and its group leader via ProcessManager::wake_wait_parent().
// - `ProcessState::Exited` carries the wait status; `ExitState::Zombie` publishes
//   wait visibility; `try_mark_dead_from_zombie()` is the only non-WNOWAIT reap
//   ownership transition. WNOWAIT must not release or account child rusage.
// - DragonOS does not yet model Linux EXIT_TRACE. Ptrace wait support is limited
//   to the current ptrace relation list and basic exit/stop reporting; full
//   ptrace detach/real-parent cascade semantics require a separate design.
fn wait_candidate_children(options: WaitOption) -> Vec<WaitCandidate> {
    let current = ProcessManager::current_pcb();
    let leader = get_thread_group_leader(&current);

    // New children are normally inserted on the thread-group leader, but Linux
    // reparenting can hand a dying thread's children to another live thread in
    // the same group. Scan the whole group and let is_eligible_child() enforce
    // __WNOTHREAD's exact wait parent check.
    let natural_owners = ProcessManager::thread_group_tasks_snapshot(leader.clone());

    let mut candidates = Vec::new();
    for waiter in natural_owners {
        let parent_ns = waiter.active_pid_ns();
        for pid in waiter.children.read().iter().copied() {
            if let Some(pcb) = ProcessManager::find_task_by_pid_ns(pid, &parent_ns) {
                push_wait_candidate(&mut candidates, pcb, WaitRelation::Natural);
            }
        }
    }

    let ptrace_waiters = if options.contains(WaitOption::WNOTHREAD) {
        vec![current]
    } else {
        ProcessManager::thread_group_tasks_snapshot(leader)
    };
    for waiter in ptrace_waiters {
        for pid in ptrace::tracees_of(&waiter) {
            if let Some(pcb) = ProcessManager::find(pid) {
                push_wait_candidate(&mut candidates, pcb, WaitRelation::Ptraced);
            }
        }
    }
    candidates
}

fn fill_wait_rusage(child_pcb: &Arc<ProcessControlBlock>, kwo: &mut KernelWaitOption) -> RUsage {
    let usage = child_pcb
        .get_rusage(RUsageWho::RUsageBoth)
        .unwrap_or_default();
    if let Some(ret_rusage) = kwo.ret_rusage.as_deref_mut() {
        *ret_rusage = usage;
    }
    usage
}

fn account_reaped_child_rusage(child_rusage: &RUsage) {
    ProcessManager::current_pcb().add_child_rusage(child_rusage);
}

/// 内核wait4时的参数
#[derive(Debug)]
pub struct KernelWaitOption<'a> {
    pub selector: WaitSelector,
    pub options: WaitOption,
    pub ret_status: i32,
    pub ret_info: Option<WaitIdInfo>,
    pub ret_rusage: Option<&'a mut RUsage>,
    pub no_task_error: Option<SystemError>,
}

#[derive(Debug, Clone)]
#[allow(dead_code)]
pub struct WaitIdInfo {
    pub pid: RawPid,
    pub uid: u32,
    pub status: i32,
    pub cause: i32,
}

impl KernelWaitOption<'_> {
    pub fn new(selector: WaitSelector, options: WaitOption) -> Self {
        Self {
            selector,
            options,
            ret_status: 0,
            ret_info: None,
            ret_rusage: None,
            no_task_error: None,
        }
    }
}

pub fn kernel_wait4(
    pid: i32,
    options: WaitOption,
    rusage_buf: Option<&mut RUsage>,
) -> Result<(usize, i32), SystemError> {
    let selector = WaitSelector::from_wait4_pid(pid)?;

    // 构造参数
    let mut kwo = KernelWaitOption::new(selector, options);

    kwo.options.insert(WaitOption::WEXITED);
    kwo.ret_rusage = rusage_buf;

    // 调用do_wait，执行等待
    let r = do_wait(&mut kwo, false)?;

    Ok((r, kwo.ret_status))
}

/// Wait for a direct helper child to exit and reap it even if the supervising
/// kernel thread has a pending signal. Only positive PIDs are accepted; user
/// wait(2) retains its ordinary interruptible behavior.
pub(crate) fn kernel_wait4_uninterruptible(pid: i32) -> Result<(usize, i32), SystemError> {
    if pid <= 0 {
        return Err(SystemError::EINVAL);
    }
    let mut kwo = KernelWaitOption::new(WaitSelector::from_wait4_pid(pid)?, WaitOption::WEXITED);
    let reaped = do_wait(&mut kwo, true)?;
    Ok((reaped, kwo.ret_status))
}

/// waitid 的内核实现：基于 do_wait，返回 0，必要时写回 siginfo 与 rusage
pub fn kernel_waitid(
    pid_selector: WaitSelector,
    mut infop: Option<UserBufferWriter<'_>>, // PosixSigInfo
    mut options: WaitOption,
    rusage_buf: Option<&mut RUsage>,
    pidfd_nonblock: bool,
) -> Result<bool, SystemError> {
    let original_options = options;
    if pidfd_nonblock {
        options.insert(WaitOption::WNOHANG);
    }

    // 构造参数
    let mut kwo = KernelWaitOption::new(pid_selector, options);
    kwo.ret_rusage = rusage_buf;
    // waitid 不强制 WEXITED，由调用者通过 options 指定

    // 走通用等待
    let wait_ret = do_wait(&mut kwo, false)?;
    if wait_ret == 0 && pidfd_nonblock && !original_options.contains(WaitOption::WNOHANG) {
        return Err(SystemError::EAGAIN_OR_EWOULDBLOCK);
    }

    // 写回 siginfo（若提供）
    if let Some(mut writer) = infop.take() {
        // log::debug!(
        //     "kernel_waitid: about to write PosixSigInfo, sizeof={} bytes, user_buf_size={} bytes",
        //     core::mem::size_of::<PosixSigInfo>(),
        //     writer.size()
        // );
        use crate::ipc::signal_types::{PosixSigInfo, PosixSiginfoFields, PosixSiginfoSigchld};
        // Linux waitid() writes an all-zero siginfo when WNOHANG finds no event.
        // Zero the whole union, not just the small _kill variant, so fields such
        // as _sigchld.si_status cannot leak stale stack bytes.
        let mut si = unsafe { core::mem::zeroed::<PosixSigInfo>() };
        if let Some(info) = &kwo.ret_info {
            si.si_signo = Signal::SIGCHLD as i32; // SIGCHLD
            si.si_errno = 0;
            si.si_code = info.cause; // CLD_*
            si._sifields = PosixSiginfoFields {
                _sigchld: PosixSiginfoSigchld {
                    si_pid: info.pid.data() as i32,
                    si_uid: info.uid,
                    si_status: info.status,
                    _padding: 0,
                    si_utime: 0,
                    si_stime: 0,
                },
            };
        }
        writer.copy_one_to_user(&si, 0)?;
        // if let Some(info) = &kwo.ret_info {
        //     log::debug!(
        //         "kernel_waitid: wrote siginfo: signo={}, code={}, pid={}, status={}",
        //         si.si_signo,
        //         si.si_code,
        //         info.pid.data(),
        //         info.status
        //     );
        // } else {
        //     log::debug!(
        //         "kernel_waitid: wrote empty siginfo (no event): signo=0, code=0"
        //     );
        // }
    }

    Ok(kwo.ret_info.is_some())
}

/// 检查子进程是否可以被当前线程等待
///
/// 根据 Linux wait 语义：
/// - 默认情况下，线程组中的任何线程都可以等待同一线程组中任何线程 fork 的子进程
/// - 如果指定了 __WNOTHREAD，则只能等待当前线程自己的 wait 子进程
///
/// # 参数
/// - `child_pcb`: 要检查的子进程
/// - `options`: 等待选项
///
/// # 返回值
/// 返回 true 如果当前线程可以等待该子进程
fn is_eligible_child(child_pcb: &Arc<ProcessControlBlock>, options: WaitOption) -> bool {
    let current = ProcessManager::current_pcb();
    let current_tgid = current.raw_tgid();

    if options.contains(WaitOption::WNOTHREAD) {
        let wait_parent = match child_pcb.wait_parent_pcb() {
            Some(p) => p,
            None => return false,
        };
        Arc::ptr_eq(&wait_parent, &current)
    } else {
        // 获取子进程的 real_parent
        let child_parent = match child_pcb.real_parent_pcb() {
            Some(p) => p,
            None => {
                // log::warn!(
                //     "is_eligible_child: child {:?} has no real parent",
                //     child_pcb.raw_pid()
                // );
                return false;
            }
        };
        // 默认情况：线程组中的任何线程都可以等待同一线程组中任何线程创建的子进程
        // 检查子进程的 real_parent 的 tgid 是否与当前线程的 tgid 相同
        let res = child_parent.raw_tgid() == current_tgid;
        if !res {
            // log::warn!(
            //     "is_eligible_child failed: child={:?} child_parent={:?} (tgid={:?}) current={:?} (tgid={:?})",
            //     child_pcb.raw_pid(),
            //     child_parent.raw_pid(),
            //     child_parent.raw_tgid(),
            //     current.raw_pid(),
            //     current_tgid
            // );
        }
        res
    }
}

/// 获取当前线程组 leader 的 PCB
///
/// 用于在 wait 时遍历整个线程组的 children
fn get_thread_group_leader(pcb: &Arc<ProcessControlBlock>) -> Arc<ProcessControlBlock> {
    let ti = pcb.thread.read_irqsave();
    ti.group_leader().unwrap_or_else(|| pcb.clone())
}

fn wait_visible_pid(child_pcb: &Arc<ProcessControlBlock>) -> RawPid {
    let current = ProcessManager::current_pcb();
    let leader = get_thread_group_leader(&current);
    child_pcb
        .task_pid_nr_ns(PidType::PID, Some(leader.active_pid_ns()))
        .unwrap_or(RawPid(0))
}

fn waitid_visible_uid(child_pcb: &Arc<ProcessControlBlock>) -> u32 {
    let child_uid = child_pcb.objective_cred().uid.data();
    let current_user_ns = ProcessManager::current_cred().user_ns.clone();
    from_kuid_munged(&current_user_ns, Kuid::new(child_uid))
}

fn waitid_info(child_pcb: &Arc<ProcessControlBlock>, status: i32, cause: i32) -> WaitIdInfo {
    WaitIdInfo {
        pid: wait_visible_pid(child_pcb),
        uid: waitid_visible_uid(child_pcb),
        status,
        cause,
    }
}

enum CandidateDecision {
    Ready(Result<usize, SystemError>),
    Pending { can_change: bool },
    Ineligible,
}

struct ScanDecision {
    ready: Option<Result<usize, SystemError>>,
    has_eligible: bool,
    has_future_event: bool,
}

impl ScanDecision {
    fn new() -> Self {
        Self {
            ready: None,
            has_eligible: false,
            has_future_event: false,
        }
    }

    fn observe(&mut self, decision: CandidateDecision) {
        match decision {
            CandidateDecision::Ready(result) => {
                self.ready = Some(result);
            }
            CandidateDecision::Pending { can_change } => {
                self.has_eligible = true;
                self.has_future_event |= can_change;
            }
            CandidateDecision::Ineligible => {}
        }
    }
}

fn relation_is_eligible(
    child_pcb: &Arc<ProcessControlBlock>,
    relation: WaitRelation,
    options: WaitOption,
) -> bool {
    match relation {
        WaitRelation::Natural => is_eligible_child(child_pcb, options),
        WaitRelation::Ptraced => {
            let current = ProcessManager::current_pcb();
            ptrace::is_wait_tracee_of(child_pcb, &current, options)
        }
    }
}

fn report_wait_event(
    child_pcb: &Arc<ProcessControlBlock>,
    relation: WaitRelation,
    kwo: &mut KernelWaitOption,
) -> CandidateDecision {
    if !relation_is_eligible(child_pcb, relation, kwo.options) {
        return CandidateDecision::Ineligible;
    }
    // A TGID lookup can select the old leader immediately before de_thread
    // publishes exit_signal = -1.  It is no longer the natural-child leader,
    // but the same PID may already resolve to the promoted exec task.  Retry
    // instead of turning this transient identity snapshot into ECHILD.
    if relation == WaitRelation::Natural && !child_pcb.is_thread_group_leader() {
        return CandidateDecision::Pending { can_change: true };
    }
    if !child_matches_wait_options(child_pcb, kwo.options, relation) {
        // de_thread changes the old leader from a SIGCHLD child to a detached
        // thread while transferring the visible TGID to the exec task.  The
        // PID lookup and this exit_signal load are not covered by Linux's
        // tasklist_lock in DragonOS, so a waiter can transiently select the
        // old leader and then observe its post-handoff exit_signal.  Keep the
        // candidate retryable until the explicit group-exec transaction is
        // complete; the next scan will resolve the promoted leader.
        if relation == WaitRelation::Natural && reap_blocked_by_group_exec(child_pcb) {
            return CandidateDecision::Pending { can_change: true };
        }
        return CandidateDecision::Ineligible;
    }

    // exit_notify publishes ProcessState::Exited before the release-store that
    // makes ExitState::Zombie visible. Observe Zombie first (Acquire), then read
    // the scheduler state so the wait status cannot come from an older snapshot.
    let is_zombie = child_pcb.is_zombie();
    let state = child_pcb.sched_info().state();

    // Linux wait_consider_task() checks zombie before stopped/continued.
    // A zombie leader with live subthreads is still an eligible child even when
    // the caller did not request WEXITED; otherwise waitid(WSTOPPED|WNOHANG)
    // would incorrectly report ECHILD while the thread group can still change.
    let delayed_zombie = is_zombie
        && (delay_group_leader(child_pcb)
            || match relation {
                WaitRelation::Natural => child_pcb.process_signal().natural_reap_blocked(child_pcb),
                WaitRelation::Ptraced => reap_blocked_by_group_exec(child_pcb),
            });
    // Visibility gating: a ptraced zombie is invisible to the natural parent until
    // the tracer acknowledges it (Ptraced relation). Aligned with Linux
    // wait_task_zombie: a ptraced child may only be reaped by the tracer first; the
    // real_parent cannot reap before the tracer detaches (otherwise it would reap
    // first and the tracer would never see the exit).
    if is_zombie && !delayed_zombie && child_pcb.is_ptraced() && relation != WaitRelation::Ptraced {
        return CandidateDecision::Pending { can_change: true };
    }
    if is_zombie && !delayed_zombie && kwo.options.contains(WaitOption::WEXITED) {
        let Some(task_wstatus) = state.raw_wstatus().map(|status| status as i32) else {
            return CandidateDecision::Pending { can_change: false };
        };
        // Linux wait_task_zombie() exposes signal->group_exit_code after
        // SIGNAL_GROUP_EXIT for both natural and ptrace zombie waits.
        let raw_wstatus = child_pcb
            .process_signal()
            .group_exit_code_if_set()
            .map(|status| status as i32)
            .unwrap_or(task_wstatus);
        let consume = !kwo.options.contains(WaitOption::WNOWAIT);

        if child_pcb.is_ptraced()
            && relation == WaitRelation::Ptraced
            && !kwo.options.contains(WaitOption::WNOWAIT)
        {
            // Linux wait_task_zombie() first cmpxchg's EXIT_ZOMBIE to
            // EXIT_TRACE.  Claim before unlink so neither a natural waiter nor
            // another tracer thread can consume the same zombie.
            let waiter = ProcessManager::current_pcb();
            let need_cascade =
                match ptrace::claim_and_unlink_wait_zombie(child_pcb, &waiter, kwo.options) {
                    ptrace::PtraceZombieClaim::Claimed { need_cascade } => need_cascade,
                    ptrace::PtraceZombieClaim::Blocked => {
                        return CandidateDecision::Pending { can_change: true };
                    }
                    ptrace::PtraceZombieClaim::Lost => return CandidateDecision::Ineligible,
                };

            let pid = wait_visible_pid(child_pcb);
            let (status, cause) = wstatus_to_waitid_exit_info(raw_wstatus);
            let rusage = fill_wait_rusage(child_pcb, kwo);
            kwo.no_task_error = None;
            kwo.ret_status = raw_wstatus;
            kwo.ret_info = Some(waitid_info(child_pcb, status, cause));

            if need_cascade {
                // ptracer != real_parent (external debugger): notify real_parent and
                // keep the zombie so real_parent can reap it again via the Natural branch.
                complete_ptrace_claim_after_ack(child_pcb);
            } else {
                // Nonleaders and leaders traced by their parent are released
                // after the tracer consumes their exit.
                child_pcb.finish_trace_zombie_claim();
                if child_pcb.is_thread_group_leader() {
                    account_reaped_child_rusage(&rusage);
                }
                unsafe { ProcessManager::release(child_pcb.raw_pid()) };
            }
            return CandidateDecision::Ready(Ok(pid.into()));
        }

        // Natural reap (including an already-unlinked former ptraced zombie): use the
        // transactional try_reap_natural_child (which internally handles autoreap /
        // group-exec arbitration / mark-dead).
        let transition = child_pcb
            .process_signal()
            .try_reap_natural_child(child_pcb, consume);
        let expected = if consume {
            ReapTransition::Reaped
        } else {
            ReapTransition::Reportable
        };
        if transition == ReapTransition::Blocked {
            return CandidateDecision::Pending { can_change: true };
        }
        if transition != expected {
            return CandidateDecision::Ineligible;
        }

        let pid = wait_visible_pid(child_pcb);
        let (status, cause) = wstatus_to_waitid_exit_info(raw_wstatus);
        let child_rusage = fill_wait_rusage(child_pcb, kwo);
        kwo.no_task_error = None;
        kwo.ret_status = raw_wstatus;
        kwo.ret_info = Some(waitid_info(child_pcb, status, cause));

        if consume {
            account_reaped_child_rusage(&child_rusage);
            unsafe { ProcessManager::release(child_pcb.raw_pid()) };
        }

        return CandidateDecision::Ready(Ok(pid.into()));
    }

    // ptrace-stop branch: pure ptrace-traps (syscall-stop's SIGTRAP|0x80, EVENT_STOP's
    // (event<<8)|SIGTRAP, signal-delivery-stop) carry a richer exit_code than the
    // sighand's stop_signal, so it must come from the per-tracee PtraceState (aligned
    // with Linux task->exit_code).
    // LISTENING is suppressed inside consume_stop_report (aligned with exit.c:1232 JOBCTL_LISTENING).
    if relation == WaitRelation::Ptraced && state.is_stopped() {
        let consume = !kwo.options.contains(WaitOption::WNOWAIT);
        let waiter = ProcessManager::current_pcb();
        if let Some(exit_code) =
            ptrace::consume_wait_ptrace_stop_report(child_pcb, &waiter, kwo.options, consume)
        {
            let cause = SigChildCode::Trapped.into();
            kwo.no_task_error = None;
            kwo.ret_info = Some(waitid_info(child_pcb, exit_code, cause));
            kwo.ret_status = (exit_code << 8) | 0x7f;
            fill_wait_rusage(child_pcb, kwo);
            return CandidateDecision::Ready(Ok(wait_visible_pid(child_pcb).into()));
        }
    }

    // group-stop branch (Natural relation): use the transactional sighand
    // group_stop_event (replacing stop_consume_test — the sighand has no
    // stop_exit_code field; the stop signal number lives in stop_signal).
    // traced-stop gating: avoids the same stop being consumed twice — by the
    // tracer (ptrace-stop branch) and by the real_parent (this branch) after
    // attaching to a group-stopped tracee.
    let stop_requested =
        relation == WaitRelation::Ptraced || kwo.options.contains(WaitOption::WSTOPPED);
    let in_ptrace_stop = child_pcb.is_in_ptrace_stop();
    if state.is_stopped() && stop_requested && relation != WaitRelation::Ptraced && !in_ptrace_stop
    {
        let consume = !kwo.options.contains(WaitOption::WNOWAIT);
        if let Some(stop_signal) = child_pcb.process_signal().group_stop_event(consume) {
            let stopsig = stop_signal as i32;
            let cause = SigChildCode::Stopped.into();
            kwo.no_task_error = None;
            kwo.ret_info = Some(waitid_info(child_pcb, stopsig, cause));
            kwo.ret_status = (stopsig << 8) | 0x7f;
            fill_wait_rusage(child_pcb, kwo);
            return CandidateDecision::Ready(Ok(wait_visible_pid(child_pcb).into()));
        }
    }

    if kwo.options.contains(WaitOption::WCONTINUED)
        && child_pcb.process_signal().flags_test_and_clear(
            SignalFlags::CLD_CONTINUED,
            !kwo.options.contains(WaitOption::WNOWAIT),
        )
    {
        kwo.no_task_error = None;
        kwo.ret_info = Some(waitid_info(
            child_pcb,
            Signal::SIGCONT as i32,
            SigChildCode::Continued.into(),
        ));
        kwo.ret_status = 0xffff;
        fill_wait_rusage(child_pcb, kwo);
        return CandidateDecision::Ready(Ok(wait_visible_pid(child_pcb).into()));
    }

    let can_change = if is_zombie {
        delayed_zombie
            && (relation == WaitRelation::Natural
                || kwo.options.contains(WaitOption::WEXITED)
                || kwo.options.contains(WaitOption::WCONTINUED))
    } else {
        true
    };
    CandidateDecision::Pending { can_change }
}

fn report_candidate_relation(
    child_pcb: &Arc<ProcessControlBlock>,
    relation: WaitRelation,
    kwo: &mut KernelWaitOption,
    scan: &mut ScanDecision,
) -> bool {
    let decision = report_wait_event(child_pcb, relation, kwo);
    let ready = matches!(decision, CandidateDecision::Ready(_));
    scan.observe(decision);
    ready
}

fn report_candidate(
    candidate: &WaitCandidate,
    kwo: &mut KernelWaitOption,
    scan: &mut ScanDecision,
) -> bool {
    // A tracee that is also a natural child should be observed through the
    // ptrace relation first, matching Linux's wait_consider_task() switch to
    // ptrace semantics for children traced by the caller's thread group.
    if candidate.relations.contains(WaitRelation::Ptraced)
        && report_candidate_relation(&candidate.child, WaitRelation::Ptraced, kwo, scan)
    {
        return true;
    }
    if candidate.relations.contains(WaitRelation::Natural)
        && report_candidate_relation(&candidate.child, WaitRelation::Natural, kwo, scan)
    {
        return true;
    }
    false
}

fn scan_wait_candidates<F>(
    kwo: &mut KernelWaitOption,
    candidates: &[WaitCandidate],
    mut matches_selector: F,
) -> ScanDecision
where
    F: FnMut(&Arc<ProcessControlBlock>) -> bool,
{
    let mut scan = ScanDecision::new();
    for candidate in candidates {
        if !matches_selector(&candidate.child) {
            continue;
        }
        if report_candidate(candidate, kwo, &mut scan) {
            break;
        }
    }
    scan
}

fn scan_result_or_wait(scan: ScanDecision) -> Result<Option<usize>, SystemError> {
    if let Some(result) = scan.ready {
        return result.map(Some);
    }
    if !scan.has_eligible || !scan.has_future_event {
        return Err(SystemError::ECHILD);
    }
    Ok(None)
}

/// 参考 https://code.dragonos.org.cn/xref/linux-6.1.9/kernel/exit.c#1573
fn do_wait(kwo: &mut KernelWaitOption, uninterruptible_pid: bool) -> Result<usize, SystemError> {
    kwo.no_task_error = Some(SystemError::ECHILD);
    let retval = match kwo.selector.clone() {
        WaitSelector::Pid(pid) => {
            let current = ProcessManager::current_pcb();
            let wait_queue_owner = current.process_signal();
            let check_child = |kwo: &mut KernelWaitOption| -> Result<Option<usize>, SystemError> {
                // A PID selects at most one TGID leader and one tracee.
                // Keep both references stable across an exec identity handoff.
                let natural = pid.thread_group_leader_task();
                let tracee = pid
                    .pid_task(PidType::PID)
                    .filter(|task| ptrace::is_wait_tracee_of(task, &current, kwo.options));
                let mut targets = [
                    (natural, WaitRelation::Natural),
                    (tracee, WaitRelation::Ptraced),
                ];
                // Match report_candidate's ptrace precedence for a dual relation.
                if let [(Some(child), _), (Some(traced), _)] = &targets {
                    if Arc::ptr_eq(child, traced) {
                        targets.swap(0, 1);
                    }
                }
                let mut scan = ScanDecision::new();
                for (target, relation) in targets {
                    if let Some(task) = target {
                        if report_candidate_relation(&task, relation, kwo, &mut scan) {
                            break;
                        }
                    }
                }

                scan_result_or_wait(scan)
            };

            loop {
                if let Some(pid) = check_child(kwo)? {
                    break Ok(pid);
                }
                if kwo.options.contains(WaitOption::WNOHANG) {
                    break Ok(0);
                }

                let mut ready: Option<Result<Option<usize>, SystemError>> = None;
                let mut child_ready = || match check_child(kwo) {
                    Ok(Some(pid)) => {
                        ready = Some(Ok(Some(pid)));
                        true
                    }
                    Ok(None) => false,
                    Err(err) => {
                        ready = Some(Err(err));
                        true
                    }
                };
                let wait_res = if uninterruptible_pid {
                    wait_queue_owner
                        .child_wait_queue()
                        .wait_event_uninterruptible(&mut child_ready, None::<fn()>)
                } else {
                    wait_queue_owner
                        .child_wait_queue()
                        .wait_event_interruptible(&mut child_ready, None::<fn()>)
                };

                match wait_res {
                    Ok(()) => {
                        if let Some(r) = ready.take() {
                            break r.map(|pid| pid.unwrap_or(0));
                        }
                        if !uninterruptible_pid
                            && ProcessManager::current_pcb().has_pending_signal_fast()
                        {
                            break Err(SystemError::ERESTARTSYS);
                        }
                        // 伪唤醒，继续等待
                        continue;
                    }
                    Err(e) => break Err(e),
                }
            }
        }
        WaitSelector::Any => {
            let current = ProcessManager::current_pcb();
            let wait_queue_owner = current.process_signal();
            loop {
                if kwo.options.contains(WaitOption::WNOHANG) {
                    let candidates = wait_candidate_children(kwo.options);
                    let scan = scan_wait_candidates(kwo, &candidates, |_| true);
                    break scan_result_or_wait(scan).map(|pid| pid.unwrap_or(0));
                }

                let mut ready: Option<Result<Option<usize>, SystemError>> = None;

                let wait_res = wait_queue_owner
                    .child_wait_queue()
                    .wait_event_interruptible(
                        || {
                            let candidates = wait_candidate_children(kwo.options);
                            let scan = scan_wait_candidates(kwo, &candidates, |_| true);
                            match scan_result_or_wait(scan) {
                                Ok(Some(pid)) => {
                                    ready = Some(Ok(Some(pid)));
                                    true
                                }
                                Ok(None) => false,
                                Err(err) => {
                                    ready = Some(Err(err));
                                    true
                                }
                            }
                        },
                        None::<fn()>,
                    );

                match wait_res {
                    Ok(()) => {
                        if let Some(r) = ready.take() {
                            break r.map(|pid| pid.unwrap_or(0));
                        }
                        if ProcessManager::current_pcb().has_pending_signal_fast() {
                            break Err(SystemError::ERESTARTSYS);
                        }
                        continue;
                    }
                    Err(e) => break Err(e),
                }
            }
        }
        WaitSelector::Pgid(Some(pgid)) => {
            let current = ProcessManager::current_pcb();
            let wait_queue_owner = current.process_signal();
            loop {
                if kwo.options.contains(WaitOption::WNOHANG) {
                    let candidates = wait_candidate_children(kwo.options);
                    let scan = scan_wait_candidates(kwo, &candidates, |pcb| {
                        let child_pgrp = pcb.task_pgrp();
                        match &child_pgrp {
                            Some(cp) => Arc::ptr_eq(cp, &pgid),
                            None => false,
                        }
                    });
                    break scan_result_or_wait(scan).map(|pid| pid.unwrap_or(0));
                }

                let mut ready: Option<Result<Option<usize>, SystemError>> = None;
                let wait_res = wait_queue_owner
                    .child_wait_queue()
                    .wait_event_interruptible(
                        || {
                            let candidates = wait_candidate_children(kwo.options);
                            let scan = scan_wait_candidates(kwo, &candidates, |pcb| {
                                let child_pgrp = pcb.task_pgrp();
                                match &child_pgrp {
                                    Some(cp) => Arc::ptr_eq(cp, &pgid),
                                    None => false,
                                }
                            });
                            match scan_result_or_wait(scan) {
                                Ok(Some(pid)) => {
                                    ready = Some(Ok(Some(pid)));
                                    true
                                }
                                Ok(None) => false,
                                Err(err) => {
                                    ready = Some(Err(err));
                                    true
                                }
                            }
                        },
                        None::<fn()>,
                    );

                match wait_res {
                    Ok(()) => {
                        if let Some(r) = ready.take() {
                            break r.map(|pid| pid.unwrap_or(0));
                        }
                        if ProcessManager::current_pcb().has_pending_signal_fast() {
                            break Err(SystemError::ERESTARTSYS);
                        }
                        continue;
                    }
                    Err(e) => break Err(e),
                }
            }
        }

        WaitSelector::Pgid(None) => Err(SystemError::ECHILD),
    };

    return retval;
}

impl ProcessControlBlock {
    fn dec_visible_thread_count_if_accounted(&self) {
        if self.take_visible_thread_accounted() {
            dec_visible_thread_count();
        }
    }

    /// 参考 https://code.dragonos.org.cn/xref/linux-6.6.21/kernel/exit.c#143
    pub(super) fn __exit_signal(&self) {
        if self.flags().contains(ProcessFlags::PID_UNHASHED) {
            return;
        }
        self.flags().insert(ProcessFlags::PID_UNHASHED);

        let signal_state = self.process_signal();
        if let Some(this) = self.self_ref.upgrade() {
            // Pending transactions may be canceled by their owner. A committed
            // old-leader handoff must never be cleared from an exit cleanup
            // path; de_thread completes it uninterruptibly.
            let _ = signal_state.try_cancel_group_exec(&this);
        }

        let group_dead = self.is_thread_group_leader();
        let mut sig_guard = self.sig_info_mut();
        // Linux __exit_signal releases records at reap, not at the final PCB
        // Arc drop. pidfd/ptrace observers must not retain user signal quota.
        sig_guard.sig_pending_mut().flush();
        let mut tty: Option<Arc<TtyCore>> = None;
        // log::debug!(
        //     "Process {} is exiting, group_dead: {}, state: {:?}",
        //     self.raw_pid(),
        //     group_dead,
        //     self.sched_info().state()
        // );
        if group_dead {
            tty = sig_guard.tty();
            sig_guard.set_tty(None);
        } else {
            // todo: 通知那些等待当前线程组退出的进程
        }
        // PGID/SID unhashing takes PID_MEMBERSHIP_LOCK. Release the per-PCB
        // signal-info lock first to preserve the global membership -> sig_info
        // lock order used by fork(), setpgid(), setsid(), and tty cleanup.
        drop(sig_guard);
        self.__unhash_process(group_dead);

        if group_dead {
            signal_state.lock_irqsave().flush();
        }

        drop(tty);
    }

    /// 参考 https://code.dragonos.org.cn/xref/linux-6.6.21/kernel/exit.c#123
    fn __unhash_process(&self, group_dead: bool) {
        self.dec_visible_thread_count_if_accounted();
        self.detach_pid(PidType::PID);
        // Unlike Linux's leader-only TGID index, DragonOS registers every
        // thread here. Each published member must release its own link.
        self.detach_pid(PidType::TGID);
        if group_dead {
            self.detach_pid(PidType::PGID);
            self.detach_pid(PidType::SID);
        }

        // 从线程组中移除。非组长线程离开 group_tasks 后，线程组 rusage 仍需保留其 CPU 时间。
        let thread_group_leader = self.threads_read_irqsave().group_leader();
        // Settle before acquiring relation/membership locks. Their inner
        // aggregation below must not acquire pi/rq locks in reverse order.
        self.thread_cputime_ns();
        // CPU timer measurement ends at PID unhash, not at the first exit
        // notification. Retire registrations without fabricating expiry.
        self.cpu_event_domain().retire();
        if group_dead {
            self.process_signal().cpu_event_domain().retire();
        }
        let exit_rusage = self.exit_resource_snapshot();
        let mut notify_leader = None;
        if let Some(leader) = thread_group_leader {
            if !group_dead {
                let signal_state = self.process_signal();
                // Match exit_notify's lock order. A ptrace attach/detach cannot
                // race between the last-sibling observation and natural-parent
                // notification ownership being claimed.
                let _relation_guard = PTRACE_RELATION_LOCK.lock_irqsave();
                let leader_is_ptraced = ptrace::ptracer_of_locked(&leader).is_some();
                let (wake_pidfd, token) =
                    signal_state.try_claim_natural_parent_notify_with(&leader, || {
                        let mut leader_threads = leader.threads_write_irqsave();
                        leader.add_exited_thread_group_cputime(self.settled_cputime());
                        leader.add_exited_thread_group_rusage(&exit_rusage);
                        leader_threads.group_tasks.retain(|pcb| {
                            pcb.upgrade().is_some() && !Weak::ptr_eq(pcb, &self.self_ref)
                        });
                        let empty = leader_threads.group_tasks.is_empty();
                        (true, !leader_is_ptraced && empty && leader.is_zombie())
                    });
                drop(_relation_guard);

                if wake_pidfd {
                    if let Some(pid) = leader.task_pid_ptr(PidType::PID) {
                        pid.wake_pidfd_pollers();
                    }
                }

                notify_leader = token.map(|token| (leader.clone(), token));
            }
        }

        self.mark_identity_unhash_complete();
        if !group_dead {
            if let Some(me) = self.self_ref.upgrade() {
                self.process_signal().complete_group_exec_task(&me);
            }
        }

        if let Some((leader, token)) = notify_leader {
            ProcessManager::notify_natural_parent_owned(&leader, token);
        }
    }
}
