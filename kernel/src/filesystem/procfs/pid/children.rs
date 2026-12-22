//! /proc/<pid>/task/<tid>/children: the named thread's natural children.

use alloc::sync::{Arc, Weak};
use system_error::SystemError;

use crate::{
    filesystem::{
        procfs::{
            pid::ProcPidTarget,
            template::{
                configure_readonly_seq_file, Builder, FileOps, ProcFileBuilder, ProcfsSeekKind,
            },
            utils::{proc_seq_operation, ProcfsSeqOperation},
        },
        vfs::{FilePrivateData, IndexNode, InodeMode, OpenFileBehavior},
    },
    libs::mutex::MutexGuard,
    process::RawPid,
};

#[derive(Debug)]
pub struct ChildrenFileOps {
    target: ProcPidTarget,
}

impl ChildrenFileOps {
    pub fn new_inode(target: ProcPidTarget, parent: Weak<dyn IndexNode>) -> Arc<dyn IndexNode> {
        ProcFileBuilder::new(Self { target }, InodeMode::S_IRUGO)
            .parent(parent)
            .build()
            .unwrap()
    }
}

impl FileOps for ChildrenFileOps {
    const SEEK_KIND: ProcfsSeekKind = ProcfsSeekKind::Seq;

    fn configure_open_file(&self, _data: &FilePrivateData, behavior: &mut OpenFileBehavior) {
        configure_readonly_seq_file(behavior);
    }

    fn supports_read_iter_flags(&self) -> bool {
        false
    }

    fn seq_operation(
        &self,
        operation: ProcfsSeqOperation<'_>,
        data: &mut MutexGuard<FilePrivateData>,
    ) -> Result<usize, SystemError> {
        // Linux 6.6 fs/proc/array.c uses a seq iterator, not a per-read string.
        // Keep records buffered across short reads and support rewind/seek.
        proc_seq_operation(operation, data, |cursor, _budget, out| {
            let Some(parent) = self.target.task() else {
                // get_children_pid() returns NULL once the named task is gone.
                return Ok(None);
            };
            // The opaque seq cursor packs two indices, each bounded by the
            // PID space. Only byte positions are exposed to userspace.
            let pos = cursor.unwrap_or_default();
            let mut position = (pos >> 32, pos & u32::MAX as usize);
            let mut ids = [RawPid::new(0); 32];
            loop {
                let (count, next) =
                    parent.child_pids_range(self.target.view_pid_ns(), position, &mut ids);
                // Empty slices mean EOF to proc_seq_operation. Skip windows
                // owned by other threads, releasing the lock between scans.
                if count == 0 {
                    let Some(resume) = next else { return Ok(None) };
                    position = resume;
                    continue;
                }
                // A decimal PID and the trailing space fit in eleven bytes.
                out.try_reserve(count * 11)
                    .map_err(|_| SystemError::ENOMEM)?;
                for id in &ids[..count] {
                    append_pid(out, id.data());
                }
                return Ok(next.map(|(member, slot)| (member << 32) | slot));
            }
        })
    }
}

fn append_pid(out: &mut alloc::vec::Vec<u8>, mut nr: usize) {
    let mut digits = [b' '; 11];
    let mut start = digits.len() - 1;
    loop {
        start -= 1;
        digits[start] = b'0' + (nr % 10) as u8;
        nr /= 10;
        if nr == 0 {
            break;
        }
    }
    out.extend_from_slice(&digits[start..]);
}
