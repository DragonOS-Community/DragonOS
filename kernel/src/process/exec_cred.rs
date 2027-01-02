//! Prepare one immutable identity for the incoming image before de_thread.
use alloc::sync::Arc;
use system_error::SystemError;

use super::{
    cred::{CAPFlags, Cred, Kgid, Kuid, SecureBits},
    namespace::user_namespace::{make_kuid, map_id_up},
    ProcessControlBlock, ProcessManager,
};
use crate::filesystem::{
    fs::ExecFsGuard,
    vfs::{
        file::File,
        mount::MountFSInode,
        permission::{check_inode_permission, PermissionMask},
        InodeMode,
    },
};

pub(super) struct ExecCredentials {
    pub next: Arc<Cred>,
    pub secure: bool,
    pub old_ids_differ: bool,
    pub retire: Option<crate::rcu::PreparedRcuArcRetire<Cred>>,
}

impl core::fmt::Debug for ExecCredentials {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("ExecCredentials")
            .field("secure", &self.secure)
            .field("changed", &self.retire.is_some())
            .finish()
    }
}

/// Count task attachments, not temporary Arc observers. Once reserved, the
/// set of sharers can only shrink until de_thread releases the guard.
fn reserve_private_fs(task: &Arc<ProcessControlBlock>) -> Option<ExecFsGuard> {
    let fs = task.fs_struct();
    let (guard, users) = fs.reserve_exec()?;
    if users == 1 {
        return Some(guard);
    }
    let leader = ProcessManager::thread_group_leader_of(task);
    let shares = |peer: &ProcessControlBlock| {
        peer.try_fs_struct()
            .is_some_and(|other| Arc::ptr_eq(&other, &fs))
    };
    let mut members = usize::from(shares(&leader));
    for weak in leader.threads_read_irqsave().group_tasks() {
        if let Some(peer) = weak.upgrade() {
            if !Arc::ptr_eq(&peer, &leader) && shares(&peer) {
                members += 1;
            }
        }
    }
    (members == users).then_some(guard)
}

impl ExecCredentials {
    pub fn prepare(
        task: &Arc<ProcessControlBlock>,
        file: &File,
    ) -> Result<(Self, Option<ExecFsGuard>), SystemError> {
        let old = task.objective_cred();
        if !(old.cap_inheritable & old.cap_permitted).contains(old.cap_ambient) {
            return Err(SystemError::EPERM);
        }
        let ns = &old.user_ns;
        let no_new_privs = task.no_new_privs() != 0;
        let (mut euid, mut egid) = (old.euid, old.egid);
        let inode = file.inode();
        let mount = (inode.as_ref() as &dyn core::any::Any).downcast_ref::<MountFSInode>();
        let mut file_caps = None;
        if let Some(mount) = mount.filter(|mount| mount.may_suid(ns)) {
            if !no_new_privs {
                let meta = inode.metadata()?;
                if meta
                    .mode
                    .intersects(InodeMode::S_ISUID | InodeMode::S_ISGID)
                {
                    let mapped = {
                        let inner = ns.inner.lock();
                        map_id_up(&inner.uid_map, meta.uid as u32).is_some()
                            && map_id_up(&inner.gid_map, meta.gid as u32).is_some()
                    };
                    if mapped
                        && check_inode_permission(&inode, &meta, PermissionMask::MAY_EXEC).is_ok()
                    {
                        if meta.mode.contains(InodeMode::S_ISUID) {
                            euid = Kuid::new(meta.uid);
                        }
                        if meta.mode.contains(InodeMode::S_ISGID | InodeMode::S_IXGRP) {
                            egid = Kgid::new(meta.gid);
                        }
                    }
                }
            }
            file_caps = mount.exec_file_caps(ns)?;
        }

        let mut permitted = CAPFlags::empty();
        let mut make_effective = false;
        if let Some(caps) = file_caps.as_ref() {
            permitted = (old.cap_bset & caps.permitted) | (old.cap_inheritable & caps.inheritable);
            if caps.effective && !permitted.contains(caps.permitted) {
                return Err(SystemError::EPERM);
            }
            make_effective = caps.effective;
        }
        let root = make_kuid(ns, 0).ok();
        let real_root = root == Some(old.uid);
        let effective_root = root == Some(euid);
        // Linux handle_privileged_root: explicit file capabilities take
        // precedence for a setuid-root executable started by a non-root user.
        let setuid_root_with_caps = file_caps.is_some() && !real_root && effective_root;
        if !old.securebits.contains(SecureBits::SECBIT_NOROOT) && !setuid_root_with_caps {
            if real_root || effective_root {
                permitted = old.cap_bset | old.cap_inheritable;
            }
            make_effective |= effective_root;
        }

        let setid = euid != old.uid || egid != old.gid;
        let mut guard = None;
        if setid || !old.cap_permitted.contains(permitted) {
            if !no_new_privs && task.exec_ptracer_capable(ns) {
                guard = reserve_private_fs(task);
            }
            if guard.is_none() {
                permitted &= old.cap_permitted;
                if no_new_privs || !old.has_capability(CAPFlags::CAP_SETUID) {
                    euid = old.uid;
                    egid = old.gid;
                }
            }
        }
        let ambient = if setid || file_caps.is_some() {
            CAPFlags::empty()
        } else {
            old.cap_ambient
        };
        permitted |= ambient;
        let effective = if make_effective { permitted } else { ambient };
        let secure = setid || (!real_root && (make_effective || !ambient.contains(permitted)));

        let changed = old.keepcaps()
            || old.thread_keyring.is_some()
            || old.process_keyring.is_some()
            || old.cap_permitted != permitted
            || old.cap_effective != effective
            || old.cap_ambient != ambient
            || old.euid != euid
            || old.suid != euid
            || old.fsuid != euid
            || old.egid != egid
            || old.sgid != egid
            || old.fsgid != egid;
        let old_ids_differ = old.uid != old.euid || old.gid != old.egid;
        let (next, retire) = if changed {
            // Cred::clone would copy supplementary groups infallibly. Both
            // this copy and the RCU callback must fail before de_thread.
            let mut groups = alloc::vec::Vec::new();
            groups
                .try_reserve_exact(old.groups.len())
                .map_err(|_| SystemError::ENOMEM)?;
            groups.extend_from_slice(&old.groups);
            let next = Cred::try_new_arc(Cred {
                uid: old.uid,
                gid: old.gid,
                euid,
                egid,
                suid: euid,
                sgid: egid,
                fsuid: euid,
                fsgid: egid,
                groups,
                cap_permitted: permitted,
                cap_effective: effective,
                cap_ambient: ambient,
                cap_inheritable: old.cap_inheritable,
                cap_bset: old.cap_bset,
                securebits: old.securebits & !SecureBits::SECBIT_KEEP_CAPS,
                user_ns: old.user_ns.clone(),
                thread_keyring: None,
                process_keyring: None,
                session_keyring: old.session_keyring.clone(),
                request_key_auth: old.request_key_auth.clone(),
                jit_keyring: old.jit_keyring,
            })?;
            let retire =
                crate::rcu::PreparedRcuArcRetire::prepare().map_err(|_| SystemError::ENOMEM)?;
            (next, Some(retire))
        } else {
            (old, None)
        };
        Ok((
            Self {
                next,
                secure,
                old_ids_differ,
                retire,
            },
            guard,
        ))
    }
}
