use super::ProcPidTarget;
use crate::{
    filesystem::{
        procfs::{
            template::{
                configure_seq_file, Builder, FileOps, ProcFileBuilder, ProcWriteCallback,
                ProcfsSeekKind,
            },
            utils::{proc_snapshot_operation, ProcfsSeqOperation},
        },
        vfs::{
            permission::PermissionMask, FilePrivateData, IndexNode, InodeMode, OpenFileBehavior,
            PrimaryWriteResult, PrimaryWriteSource,
        },
    },
    libs::mutex::MutexGuard,
    process::{ProcessControlBlock, ProcessManager, TASK_COMM_LEN},
};
use alloc::{
    sync::{Arc, Weak},
    vec::Vec,
};
use system_error::SystemError;

#[derive(Debug)]
pub(super) struct CommFileOps {
    target: ProcPidTarget,
    in_task_dir: bool,
}

impl CommFileOps {
    pub(super) fn new_inode(
        target: ProcPidTarget,
        parent: Weak<dyn IndexNode>,
        in_task_dir: bool,
    ) -> Arc<dyn IndexNode> {
        ProcFileBuilder::new(
            Self {
                target,
                in_task_dir,
            },
            InodeMode::from_bits_truncate(0o644),
        )
        .parent(parent)
        .build()
        .unwrap()
    }

    fn same_group(task: &ProcessControlBlock) -> bool {
        Arc::ptr_eq(
            &task.process_signal(),
            &ProcessManager::current_pcb().process_signal(),
        )
    }

    fn write_comm(
        &self,
        offset: usize,
        len: usize,
        buf: &[u8],
        _data: MutexGuard<FilePrivateData>,
    ) -> Result<PrimaryWriteResult, SystemError> {
        let task = self.target.task().ok_or(SystemError::ESRCH)?;
        if !Self::same_group(&task) {
            return Err(SystemError::EINVAL);
        }
        task.basic_mut().set_comm(&buf[..buf.len().min(len)]);
        Ok(PrimaryWriteResult {
            written_len: len,
            next_position: Some(offset),
        })
    }
}

impl FileOps for CommFileOps {
    const SEEK_KIND: ProcfsSeekKind = ProcfsSeekKind::Seq;

    fn configure_open_file(&self, _data: &FilePrivateData, behavior: &mut OpenFileBehavior) {
        configure_seq_file(behavior);
    }

    fn supports_read_iter_flags(&self) -> bool {
        false
    }

    fn owner(&self) -> Option<(usize, usize)> {
        self.target.named_task_owner_uid_gid()
    }

    fn allows_dac_access(&self, mask: PermissionMask) -> Result<bool, SystemError> {
        if !self.in_task_dir {
            return Ok(false);
        }
        let task = self.target.task().ok_or(SystemError::ESRCH)?;
        Ok(!mask.contains(PermissionMask::MAY_EXEC) && Self::same_group(&task))
    }

    fn seq_operation(
        &self,
        operation: ProcfsSeqOperation<'_>,
        data: &mut MutexGuard<FilePrivateData>,
    ) -> Result<usize, SystemError> {
        proc_snapshot_operation(operation, data, || {
            let task = self.target.task().ok_or(SystemError::ESRCH)?;
            // proc_task_name() permits longer diagnostic names for kernel threads.
            let limit = if task.is_kthread() {
                63
            } else {
                TASK_COMM_LEN - 1
            };
            let mut record = Vec::new();
            record
                .try_reserve_exact(limit + 1)
                .map_err(|_| SystemError::ENOMEM)?;
            {
                let basic = task.basic();
                let name = basic.name_bytes();
                record.extend_from_slice(&name[..limit.min(name.len())]);
            }
            record.push(b'\n');
            Ok(record)
        })
    }

    fn write_primary(
        &self,
        offset: usize,
        len: usize,
        source: PrimaryWriteSource<'_, '_>,
        data: MutexGuard<FilePrivateData>,
    ) -> Result<PrimaryWriteResult, crate::mm::allocation::MemoryAllocationError> {
        // Linux copies at most the comm prefix but reports the entire input length.
        let mut storage = [0u8; TASK_COMM_LEN - 1];
        let count = len.min(storage.len());
        let prefix = match source {
            PrimaryWriteSource::Kernel(bytes) => bytes.get(..count).ok_or(SystemError::ENOBUFS)?,
            PrimaryWriteSource::User(reader, _) => {
                if reader.read_from_user(0, &mut storage[..count])? != count {
                    return Err(SystemError::EFAULT.into());
                }
                &storage[..count]
            }
        };
        self.write_comm(offset, len, prefix, data)
            .map_err(Into::into)
    }

    fn write_callback(&self) -> Option<ProcWriteCallback<Self>> {
        Some(Self::write_comm)
    }
}
