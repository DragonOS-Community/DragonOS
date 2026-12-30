use core::fmt;

use crate::{
    filesystem::{
        procfs::{
            template::{
                lookup_child_from_table, populate_children_from_table, DirOps, ProcDir,
                ProcDirBuilder,
            },
            Builder,
        },
        vfs::{permission::PermissionMask, IndexNode, InodeMode, Metadata},
    },
    process::{
        namespace::pid_namespace::PidNamespace,
        pid::{Pid, PidType},
        ProcessBasicInfo, ProcessControlBlock, ProcessState, RawPid, TASK_COMM_LEN,
    },
};
use alloc::sync::{Arc, Weak};
use system_error::SystemError;

mod cgroup;
mod children;
mod cmdline;
mod comm;
mod exe;
mod fd;
mod fdinfo;
mod id_map;
mod limits;
mod maps;
mod mem;
mod ns;
mod oom_score_adj;
pub mod stat;
mod statm;
mod status;
mod task;

use crate::filesystem::procfs::mount::{inode::MountProcFileOps, ProcMountRenderKind};
use cgroup::CgroupFileOps;
use cmdline::CmdlineFileOps;
use exe::ExeSymOps;
use fd::FdDirOps;
use fdinfo::FdInfoDirOps;
use id_map::{IdMapFileOps, SetgroupsFileOps};
use limits::LimitsFile;
use maps::MapsFileOps;
use mem::MemFileOps;
use ns::NsDirOps;
use oom_score_adj::{OomScoreAdjFileOps, OomScoreFileOps};
use stat::StatFileOps;
use statm::StatmFileOps;
use status::StatusFileOps;
use task::TaskDirOps;

// Linux proc_task_name() also exposes the longer diagnostic name of a kernel thread.
const PROC_KTHREAD_NAME_MAX: usize = 63;

fn proc_task_name_limit(task: &ProcessControlBlock) -> usize {
    if task.is_kthread() {
        PROC_KTHREAD_NAME_MAX
    } else {
        TASK_COMM_LEN - 1
    }
}

fn snapshot_task_name<'a>(
    task: &ProcessControlBlock,
    basic: &ProcessBasicInfo,
    buffer: &'a mut [u8; PROC_KTHREAD_NAME_MAX],
) -> &'a [u8] {
    let name = basic.name_bytes();
    let len = name.len().min(proc_task_name_limit(task));
    buffer[..len].copy_from_slice(&name[..len]);
    &buffer[..len]
}

// Linux 6.6 fs/proc/array.c uses the full label in status and its
// first character in stat. Keep both ABI fields on the same mapping.
fn linux_task_state(state: ProcessState) -> &'static str {
    match state {
        ProcessState::Runnable => "R (running)",
        ProcessState::Blocked(true) => "S (sleeping)",
        ProcessState::Blocked(false) | ProcessState::BlockedKillable => "D (disk sleep)",
        ProcessState::BlockedIdle => "I (idle)",
        ProcessState::Stopped => "T (stopped)",
        ProcessState::Exited(_) => "Z (zombie)",
    }
}

#[derive(Clone)]
pub(super) struct ProcPidTarget {
    view_pid_ns: Arc<PidNamespace>,
    pid: Arc<Pid>,
}

impl fmt::Debug for ProcPidTarget {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ProcPidTarget")
            .field("vpid", &self.vpid())
            .field("tgid", &self.tgid())
            .finish()
    }
}

impl ProcPidTarget {
    pub fn new(view_pid_ns: Arc<PidNamespace>, pid: Arc<Pid>) -> Self {
        Self { view_pid_ns, pid }
    }

    /// Resolve `nr` as a thread-group id, the way Linux `next_tgid()` does.
    ///
    /// Requires the `PIDTYPE_TGID` link, which only the group leader holds, so
    /// this resolves leaders only. Used for `/proc` directory *listing*, where
    /// Linux also lists leaders only (`next_tgid()` in `fs/proc/base.c`).
    pub fn from_tgid_in_ns(view_pid_ns: Arc<PidNamespace>, pid: RawPid) -> Option<Self> {
        let target_pid = view_pid_ns.find_pid_in_ns(pid)?;
        target_pid.pid_task(PidType::TGID)?;
        Some(Self::new(view_pid_ns, target_pid))
    }

    /// Resolve `nr` as a task id, the way Linux `proc_pid_lookup()` does.
    ///
    /// `find_task_by_pid_ns()` goes through `PIDTYPE_PID`, which every task
    /// (including a non-leader thread and a not-yet-reaped zombie) holds
    /// through its own `thread_pid`, so any task with a live PID link can be
    /// named by its tid. Used for `/proc/<nr>` *lookup*.
    pub fn from_pid_in_ns(view_pid_ns: Arc<PidNamespace>, pid: RawPid) -> Option<Self> {
        let target_pid = view_pid_ns.find_pid_in_ns(pid)?;
        target_pid.pid_task(PidType::PID)?;
        Some(Self::new(view_pid_ns, target_pid))
    }

    pub fn from_task(
        view_pid_ns: Arc<PidNamespace>,
        task: Arc<ProcessControlBlock>,
    ) -> Option<Self> {
        let pid = task.task_pid_ptr(PidType::PID)?;
        if pid.pid_nr_ns(&view_pid_ns).data() == 0 {
            return None;
        }
        Some(Self::new(view_pid_ns, pid))
    }

    pub fn view_pid_ns(&self) -> &Arc<PidNamespace> {
        &self.view_pid_ns
    }

    pub fn vpid(&self) -> RawPid {
        self.pid.pid_nr_ns(&self.view_pid_ns)
    }

    /// The task this node names, the way Linux `get_proc_task(inode)` resolves
    /// the proc inode. A `/proc/<tgid>` node names the group leader, a
    /// `/proc/<tid>` node the thread, and either can be gone.
    ///
    /// Files that report per-task state (`files`, `fs_struct`, `nsproxy`) read
    /// from here; files backed by state the whole group shares (`mm`,
    /// `sighand`, credentials) may use [`Self::thread_group_leader()`] instead,
    /// which is the same task for a `/proc/<tgid>` node.
    pub fn task(&self) -> Option<Arc<ProcessControlBlock>> {
        self.pid.pid_task(PidType::PID)
    }

    pub fn thread_group_leader(&self) -> Option<Arc<ProcessControlBlock>> {
        let task = self.task()?;
        let tgid = task.task_pid_ptr(PidType::TGID)?;
        tgid.pid_task(PidType::TGID)
    }

    pub fn thread_group_pid(&self) -> Option<Arc<Pid>> {
        self.thread_group_leader()?.task_pid_ptr(PidType::TGID)
    }

    pub(super) fn owner_uid_gid(&self) -> Option<(usize, usize)> {
        self.thread_group_leader()
            .map(|task| Self::task_owner_uid_gid(&task, true))
    }

    pub(super) fn named_task_owner_uid_gid(&self) -> Option<(usize, usize)> {
        self.task()
            .map(|task| Self::task_owner_uid_gid(&task, true))
    }

    // Linux keeps world-readable/executable PID directories task-owned even
    // when ordinary files are root-owned for a non-dumpable task.
    fn directory_owner_uid_gid(&self) -> Option<(usize, usize)> {
        self.thread_group_leader()
            .map(|task| Self::task_owner_uid_gid(&task, false))
    }

    fn task_owner_uid_gid(pcb: &ProcessControlBlock, check_dumpable: bool) -> (usize, usize) {
        if pcb.is_kthread() {
            return (0, 0);
        }
        // Keep owned snapshots, not exec_update_lock: exec holds its write
        // side while resolving paths such as /proc/self/fd/N.
        let cred = pcb.objective_cred();
        // Credential commits publish the dumpability downgrade first. Pair
        // with that publication before reading mm state, as ptrace does.
        core::sync::atomic::fence(core::sync::atomic::Ordering::SeqCst);
        if check_dumpable {
            let mm = pcb.basic().user_vm();
            let Some(mm) = mm else {
                return (0, 0);
            };
            if mm.dumpable() != crate::process::cred::SUID_DUMP_USER as u8 {
                let ns = mm.user_ns();
                return (
                    crate::process::namespace::user_namespace::make_kuid(&ns, 0)
                        .map(|id| id.data())
                        .unwrap_or(0),
                    crate::process::namespace::user_namespace::make_kgid(&ns, 0)
                        .map(|id| id.data())
                        .unwrap_or(0),
                );
            }
        }
        (cred.euid.data(), cred.egid.data())
    }

    /// Thread group id of this target in the view PID namespace.
    ///
    /// Re-resolves the `PidType::PID` link, so it yields 0 once the task
    /// detaches that link. A procfs file that has already pinned `task()` must
    /// derive `Tgid` from that task instead, the way Linux `proc_pid_status()`
    /// reuses the pinned task through `task_tgid_nr_ns()`.
    pub fn tgid(&self) -> RawPid {
        self.thread_group_pid()
            .map(|pid| pid.pid_nr_ns(&self.view_pid_ns))
            .unwrap_or(RawPid::new(0))
    }

    fn same_pid_object(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.pid, &other.pid) && Arc::ptr_eq(&self.view_pid_ns, &other.view_pid_ns)
    }
}

/// /proc/[pid] 目录的 DirOps 实现
#[derive(Debug)]
pub struct PidDirOps {
    target: ProcPidTarget,
}

impl PidDirOps {
    pub fn new_inode(target: ProcPidTarget, parent: Weak<dyn IndexNode>) -> Arc<dyn IndexNode> {
        ProcDirBuilder::new(Self { target }, InodeMode::from_bits_truncate(0o555))
            .parent(parent)
            .volatile()
            .build()
            .unwrap()
    }

    /// The task this directory names, for the entries that only exist when it
    /// does (`fd`/`fdinfo`, which Linux creates with `proc_pid_make_inode()` on
    /// the same `get_proc_task(inode)` their readers use).
    fn get_process(&self) -> Option<Arc<ProcessControlBlock>> {
        self.target.task()
    }

    pub(super) fn is_current_target(&self) -> bool {
        // Cache-validity check: the same tid number must still resolve to the
        // same `Arc<Pid>`. It has to use the same rule as `lookup_child()`,
        // otherwise a directory resolved by a non-leader tid would never match
        // its cached entry and would be rebuilt on every lookup.
        ProcPidTarget::from_pid_in_ns(self.target.view_pid_ns().clone(), self.target.vpid())
            .map(|target| self.target.same_pid_object(&target))
            .unwrap_or(false)
    }

    #[expect(clippy::type_complexity)]
    const STATIC_ENTRIES: &'static [(
        &'static str,
        fn(&PidDirOps, Weak<dyn IndexNode>) -> Arc<dyn IndexNode>,
    )] = &[
        ("cmdline", |ops, parent| {
            CmdlineFileOps::new_inode(ops.target.clone(), parent)
        }),
        ("cgroup", |ops, parent| {
            CgroupFileOps::new_inode(ops.target.clone(), parent)
        }),
        ("maps", |ops, parent| {
            MapsFileOps::new_inode(ops.target.clone(), parent)
        }),
        ("mem", |ops, parent| {
            MemFileOps::new_inode(ops.target.clone(), parent)
        }),
        ("limits", |ops, parent| {
            LimitsFile::new_inode(ops.target.clone(), parent)
        }),
        ("mountinfo", |ops, parent| {
            MountProcFileOps::new_inode(ops.target.clone(), ProcMountRenderKind::MountInfo, parent)
        }),
        ("mounts", |ops, parent| {
            MountProcFileOps::new_inode(ops.target.clone(), ProcMountRenderKind::Mounts, parent)
        }),
        ("mountstats", |ops, parent| {
            MountProcFileOps::new_inode(ops.target.clone(), ProcMountRenderKind::MountStats, parent)
        }),
        ("oom_score", |ops, parent| {
            OomScoreFileOps::new_inode(ops.target.clone(), parent)
        }),
        ("oom_score_adj", |ops, parent| {
            OomScoreAdjFileOps::new_inode(ops.target.clone(), parent)
        }),
        ("net", |ops, parent| {
            crate::filesystem::procfs::net::NetDirOps::for_task(ops.target.clone(), parent)
        }),
        ("ns", |ops, parent| {
            NsDirOps::new_inode(ops.target.clone(), parent)
        }),
        ("stat", |ops, parent| {
            StatFileOps::new_inode(ops.target.clone(), stat::StatScope::ThreadGroup, parent)
        }),
        ("statm", |ops, parent| {
            StatmFileOps::new_inode(ops.target.clone(), parent)
        }),
        ("status", |ops, parent| {
            StatusFileOps::new_inode(ops.target.clone(), parent)
        }),
        ("uid_map", |ops, parent| {
            IdMapFileOps::new_uid_inode(ops.target.clone(), parent)
        }),
        ("gid_map", |ops, parent| {
            IdMapFileOps::new_gid_inode(ops.target.clone(), parent)
        }),
        ("setgroups", |ops, parent| {
            SetgroupsFileOps::new_inode(ops.target.clone(), parent)
        }),
        ("task", |ops, parent| {
            TaskDirOps::new_inode(ops.target.clone(), parent)
        }),
        ("exe", |ops, parent| {
            ExeSymOps::new_inode(ops.target.clone(), parent)
        }),
        ("fd", |ops, parent| {
            if ops.get_process().is_some() {
                FdDirOps::new_inode(ops.target.clone(), parent)
            } else {
                use crate::filesystem::procfs::template::ProcDirBuilder;

                #[derive(Debug)]
                struct EmptyDirOps;
                impl DirOps for EmptyDirOps {
                    fn lookup_child(
                        &self,
                        _dir: &ProcDir<Self>,
                        _name: &str,
                    ) -> Result<Arc<dyn IndexNode>, SystemError> {
                        Err(SystemError::ENOENT)
                    }

                    fn populate_children(&self, _dir: &ProcDir<Self>) {}
                }

                ProcDirBuilder::new(EmptyDirOps, InodeMode::from_bits_truncate(0o500))
                    .parent(parent)
                    .build()
                    .unwrap()
            }
        }),
        ("fdinfo", |ops, parent| {
            if ops.get_process().is_some() {
                FdInfoDirOps::new_inode(ops.target.clone(), parent)
            } else {
                use crate::filesystem::procfs::template::ProcDirBuilder;

                #[derive(Debug)]
                struct EmptyDirOps;
                impl DirOps for EmptyDirOps {
                    fn lookup_child(
                        &self,
                        _dir: &ProcDir<Self>,
                        _name: &str,
                    ) -> Result<Arc<dyn IndexNode>, SystemError> {
                        Err(SystemError::ENOENT)
                    }

                    fn populate_children(&self, _dir: &ProcDir<Self>) {}
                }

                ProcDirBuilder::new(EmptyDirOps, InodeMode::from_bits_truncate(0o500))
                    .parent(parent)
                    .build()
                    .unwrap()
            }
        }),
        ("comm", |ops, parent| {
            comm::CommFileOps::new_inode(ops.target.clone(), parent, false)
        }),
    ];
}

impl DirOps for PidDirOps {
    fn check_dac_permission(
        &self,
        metadata: &Metadata,
        mask: PermissionMask,
    ) -> Result<(), SystemError> {
        // Check the original PID before walking even a cached child. The
        // directory itself can still be stat'ed after the task is reaped.
        self.get_process().ok_or(SystemError::ESRCH)?;
        crate::process::ProcessManager::current_cred().inode_permission(metadata, mask.bits())
    }

    fn before_read_dir(&self) -> Result<(), SystemError> {
        self.get_process().map(|_| ()).ok_or(SystemError::ENOENT)
    }

    fn owner(&self) -> Option<(usize, usize)> {
        self.target.directory_owner_uid_gid()
    }

    fn lookup_child(
        &self,
        dir: &ProcDir<Self>,
        name: &str,
    ) -> Result<Arc<dyn IndexNode>, SystemError> {
        let mut cached_children = dir.cached_children().write();

        if let Some(child) =
            lookup_child_from_table(name, &mut cached_children, Self::STATIC_ENTRIES, |f| {
                (f)(self, dir.self_ref_weak().clone())
            })
        {
            return Ok(child);
        }

        Err(SystemError::ENOENT)
    }

    fn populate_children(&self, dir: &ProcDir<Self>) {
        let mut cached_children = dir.cached_children().write();
        populate_children_from_table(&mut cached_children, Self::STATIC_ENTRIES, |f| {
            (f)(self, dir.self_ref_weak().clone())
        });
    }
}
