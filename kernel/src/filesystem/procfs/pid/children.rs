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
            utils::{proc_seq_operation_with_cursor, ProcfsSeqOperation, SeqCursor},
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
        proc_seq_operation_with_cursor(operation, data, |cursor, _budget, out| {
            let Some(parent) = self.target.task() else {
                // get_children_pid() returns NULL once the named task is gone.
                return Ok(None);
            };
            let (mut position, mut previous) = match cursor {
                None => (0, None),
                Some(SeqCursor::Child { position, previous }) => (*position, previous.upgrade()),
                Some(SeqCursor::Index(_)) => return Err(SystemError::EINVAL),
            };
            let mut ids = [RawPid::new(0); 32];
            loop {
                let (count, next) = parent.child_pids_range(
                    self.target.view_pid_ns(),
                    position,
                    previous.as_deref(),
                    &mut ids,
                );
                // Only a full physical window can have a successor.
                position += ids.len() as u32;
                // Empty slices mean EOF to proc_seq_operation. Skip windows
                // owned by other threads, releasing the lock between scans.
                if count == 0 {
                    let Some(anchor) = next else { return Ok(None) };
                    previous = Some(anchor);
                    continue;
                }
                // A decimal PID and the trailing space fit in eleven bytes.
                out.try_reserve(count * 11)
                    .map_err(|_| SystemError::ENOMEM)?;
                for id in &ids[..count] {
                    append_pid(out, id.data());
                }
                return Ok(next.map(|anchor| SeqCursor::Child {
                    position,
                    previous: Arc::downgrade(&anchor),
                }));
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
