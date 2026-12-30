//! /proc/[pid]/status - 进程状态信息
//!
//! 显示进程的详细状态信息

use crate::filesystem::procfs::template::configure_readonly_seq_file;
use crate::filesystem::vfs::OpenFileBehavior;
use crate::libs::mutex::MutexGuard;
use crate::{
    filesystem::{
        procfs::{
            pid::ProcPidTarget,
            template::{Builder, FileOps, ProcFileBuilder},
            utils::{proc_snapshot_operation, trim_string},
        },
        vfs::{FilePrivateData, IndexNode, InodeMode},
    },
    process::{
        namespace::user_namespace::{from_kgid_munged, from_kuid_munged, UserNamespace},
        pid::PidType,
        RawPid,
    },
};
use alloc::{
    borrow::ToOwned,
    format,
    string::ToString,
    sync::{Arc, Weak},
    vec::Vec,
};
use system_error::SystemError;

/// /proc/[pid]/status 文件的 FileOps 实现
#[derive(Debug)]
pub struct StatusFileOps {
    target: ProcPidTarget,
}

impl StatusFileOps {
    pub fn new(target: ProcPidTarget) -> Self {
        Self { target }
    }

    pub fn new_inode(target: ProcPidTarget, parent: Weak<dyn IndexNode>) -> Arc<dyn IndexNode> {
        ProcFileBuilder::new(Self::new(target), InodeMode::S_IRUGO)
            .parent(parent)
            .build()
            .unwrap()
    }

    /// Render the contents of `status` for the task this node points at.
    ///
    /// This mirrors Linux 6.6 `proc_pid_status()`, where the inode's `struct pid`
    /// selects the task, so `/proc/<pid>/status` and `/proc/<pid>/task/<tid>/status`
    /// share one implementation (`Tgid` still comes from the thread group). The
    /// two selections differ only while `exec` hands the group over in de_thread.
    fn generate_status_content(&self, user_ns: &UserNamespace) -> Result<Vec<u8>, SystemError> {
        let pcb = self.target.task().ok_or(SystemError::ESRCH)?;
        let view_pid_ns = self.target.view_pid_ns();
        let mut name_buf = [0; super::PROC_KTHREAD_NAME_MAX];

        let (name, fd_table) = {
            let basic = pcb.basic();
            (
                super::snapshot_task_name(&pcb, &basic, &mut name_buf),
                basic.try_fd_table(),
            )
        };

        let sched_info_guard = pcb.sched_info();
        let state = sched_info_guard.state();
        let cpu_id = sched_info_guard
            .on_cpu()
            .map(|cpu| cpu.data() as i32)
            .unwrap_or(-1);
        // Preserve this pre-existing DragonOS field while Linux policy and
        // effective scheduler class are represented separately.
        let priority = match sched_info_guard.sched_class() {
            crate::sched::SchedClass::Stop => "STOP",
            crate::sched::SchedClass::Idle => "IDLE",
            _ => match sched_info_guard.policy() {
                crate::sched::LinuxSchedPolicy::Normal => "CFS",
                crate::sched::LinuxSchedPolicy::Fifo => "FIFO",
                crate::sched::LinuxSchedPolicy::Rr => "RR",
            },
        };
        let vrtime = pcb.sched_info().sched_entity.vruntime();
        let time = pcb.sched_info().sched_entity.sum_exec_runtime();
        let start_time = pcb.sched_info().sched_entity.exec_start();
        let tty = { pcb.sig_info_irqsave().tty() };

        // Linux escapes only newline and backslash in the status Name field.
        let mut pdata = Vec::with_capacity(b"Name:\t".len() + 2 * name.len());
        pdata.extend_from_slice(b"Name:\t");
        for &byte in name {
            match byte {
                b'\n' => pdata.extend_from_slice(b"\\n"),
                b'\\' => pdata.extend_from_slice(b"\\\\"),
                other => pdata.push(other),
            }
        }

        pdata.extend_from_slice(b"\nState:\t");
        pdata.extend_from_slice(super::linux_task_state(state).as_bytes());

        // Tgid
        //
        // Mirror Linux 6.6 `task_tgid_nr_ns()` in proc_pid_status(): the group
        // id is derived from the task pinned above, never from a second PID
        // lookup. Re-resolving the link here would emit `Tgid:\t0` while `Pid`
        // still names the task, if the thread detaches it in between.
        let tgid = pcb
            .task_pid_nr_ns(PidType::TGID, Some(view_pid_ns.clone()))
            .unwrap_or(RawPid::new(0));
        pdata.append(&mut format!("\nTgid:\t{}", tgid.data()).into());

        // Like Linux task_sig(): all live records and timer reservations for
        // this task's current real UID/user namespace, not its queue length.
        let cred = pcb.objective_cred();
        let pending_signals =
            crate::ipc::signal_quota::SignalAccount::usage(&cred.user_ns, cred.uid.data());
        let pending_limit = pcb
            .get_rlimit(crate::process::resource::RLimitID::Sigpending)
            .rlim_cur;
        pdata.append(&mut format!("\nSigQ:\t{}/{}", pending_signals, pending_limit).into());

        // Pid
        pdata.append(
            &mut format!("\nPid:\t{}", self.target.vpid().data())
                .as_bytes()
                .to_owned(),
        );

        // PPid
        pdata.append(
            &mut format!(
                "\nPPid:\t{}",
                pcb.parent_pcb()
                    .and_then(|p| p.task_pid_ptr(PidType::TGID))
                    .map(|pid| pid.pid_nr_ns(view_pid_ns).data() as isize)
                    .unwrap_or(0)
            )
            .as_bytes()
            .to_owned(),
        );

        // TracerPid (TID of the exact tracer task in the reader's PID namespace)
        let tracer_pid = crate::process::ptrace::ptracer_of(&pcb)
            .and_then(|t| t.task_pid_ptr(PidType::PID))
            .map(|pid| pid.pid_nr_ns(view_pid_ns).data() as isize)
            .unwrap_or(0);
        pdata.append(
            &mut format!("\nTracerPid:\t{}", tracer_pid)
                .as_bytes()
                .to_owned(),
        );

        // Match task_state: project the target's objective credentials
        // into the namespace of the task that opened this status file.
        let [uid, euid, suid, fsuid] =
            [cred.uid, cred.euid, cred.suid, cred.fsuid].map(|id| from_kuid_munged(user_ns, id));
        let [gid, egid, sgid, fsgid] =
            [cred.gid, cred.egid, cred.sgid, cred.fsgid].map(|id| from_kgid_munged(user_ns, id));
        pdata.extend_from_slice(
            format!("\nUid:\t{uid}\t{euid}\t{suid}\t{fsuid}\nGid:\t{gid}\t{egid}\t{sgid}\t{fsgid}")
                .as_bytes(),
        );

        // FDSize
        if matches!(state, crate::process::ProcessState::Exited(_)) {
            pdata.append(&mut format!("\nFDSize:\t{}", 0).into());
        } else {
            pdata.append(
                &mut format!(
                    "\nFDSize:\t{}",
                    fd_table
                        .map(|fd_table| fd_table.read().fd_open_count())
                        .unwrap_or(0)
                )
                .into(),
            );
        }

        // Tty
        let name = if let Some(tty) = tty {
            tty.core().name().clone()
        } else {
            "none".to_string()
        };
        pdata.append(&mut format!("\nTty:\t{}", name).as_bytes().to_owned());

        // 进程在 CPU 上的运行时间
        pdata.append(&mut format!("\nTime:\t{}", time).as_bytes().to_owned());
        // 进程开始运行的时间
        pdata.append(&mut format!("\nStime:\t{}", start_time).as_bytes().to_owned());
        // Kthread
        pdata.append(&mut format!("\nKthread:\t{}", pcb.is_kthread() as usize).into());
        pdata.append(&mut format!("\ncpu_id:\t{}", cpu_id).as_bytes().to_owned());
        pdata.append(&mut format!("\npriority:\t{}", priority).as_bytes().to_owned());

        pdata.append(&mut format!("\nvrtime:\t{}", vrtime).as_bytes().to_owned());

        // Like Linux get_task_mm(), pin the mm's users, not just its Arc:
        // exit/exec must not tear down mappings while this snapshot is taken.
        if let Some(user_vm) = pcb.active_vm() {
            let address_space_guard = user_vm.vm().read_guard_no_reservations();
            // Match stat/statm: count committed virtual mappings, including
            // untouched/PROT_NONE ranges, rather than resident physical pages.
            let size = address_space_guard.vma_usage_bytes() / 1024;
            let hiwater_vm = address_space_guard.mappings.peak_usage_bytes() / 1024;
            // 进程代码段的大小
            let text = (address_space_guard.end_code - address_space_guard.start_code) / 1024;
            // 进程数据段的大小
            let data = (address_space_guard.end_data - address_space_guard.start_data) / 1024;
            drop(address_space_guard);
            // The last mmput can take the mm write lock during teardown.
            drop(user_vm);
            pdata.append(
                &mut format!("\nVmPeak:\t{} kB", hiwater_vm)
                    .as_bytes()
                    .to_owned(),
            );
            pdata.append(&mut format!("\nVmSize:\t{} kB", size).as_bytes().to_owned());
            pdata.append(&mut format!("\nVmData:\t{} kB", data).as_bytes().to_owned());
            pdata.append(&mut format!("\nVmExe:\t{} kB", text).as_bytes().to_owned());
        }

        pdata.append(
            &mut format!("\nflags:\t{:#x}", pcb.flags().load().bits())
                .as_bytes()
                .to_owned(),
        );

        pdata.append(
            &mut format!("\nNoNewPrivs:\t{}", pcb.no_new_privs())
                .as_bytes()
                .to_owned(),
        );
        pdata.append(
            &mut format!("\nSeccomp:\t{}", pcb.seccomp_mode() as u8)
                .as_bytes()
                .to_owned(),
        );
        let seccomp_filters =
            crate::process::seccomp::SeccompFilter::chain_len(&pcb.seccomp_filter_lock());
        pdata.append(
            &mut format!("\nSeccomp_filters:\t{}", seccomp_filters)
                .as_bytes()
                .to_owned(),
        );

        pdata.extend_from_slice(crate::cgroup::cpuset::status(&pcb).as_bytes());

        // 去除多余的 \0 并在结尾添加 \0
        trim_string(&mut pdata);

        Ok(pdata)
    }
}

impl FileOps for StatusFileOps {
    fn configure_open_file(&self, _data: &FilePrivateData, behavior: &mut OpenFileBehavior) {
        configure_readonly_seq_file(behavior);
    }

    fn supports_read_iter_flags(&self) -> bool {
        false
    }

    const SEEK_KIND: crate::filesystem::procfs::template::ProcfsSeekKind =
        crate::filesystem::procfs::template::ProcfsSeekKind::Seq;

    fn seq_operation(
        &self,
        operation: crate::filesystem::procfs::utils::ProcfsSeqOperation<'_>,
        data: &mut MutexGuard<FilePrivateData>,
    ) -> Result<usize, SystemError> {
        // Linux serves `/proc/<pid>/status` through `single_open()`, so one fd
        // sees one record: EOF stays EOF even while `Time`/`Stime`/`vrtime`
        // keep growing, and repositioning re-renders.
        let FilePrivateData::Procfs(pdata) = &**data else {
            return Err(SystemError::EINVAL);
        };
        let user_ns = pdata.open_cred.user_ns.clone();
        proc_snapshot_operation(operation, data, || self.generate_status_content(&user_ns))
    }
}
