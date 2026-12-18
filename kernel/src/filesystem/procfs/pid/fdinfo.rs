//! /proc/[pid]/fdinfo - 进程文件描述符信息目录
//!
//! 这个目录包含了进程打开的所有文件描述符的详细信息

use crate::filesystem::procfs::template::configure_readonly_seq_file;
use crate::filesystem::vfs::OpenFileBehavior;
use crate::filesystem::{
    procfs::{
        pid::ProcPidTarget,
        template::{Builder, DirOps, FileOps, ProcDir, ProcDirBuilder, ProcFile, ProcFileBuilder},
    },
    vfs::{FilePrivateData, IndexNode, InodeMode},
};
use crate::libs::mutex::MutexGuard;
use alloc::sync::{Arc, Weak};
use system_error::SystemError;

/// /proc/[pid]/fdinfo 目录的 DirOps 实现
#[derive(Debug)]
pub struct FdInfoDirOps {
    target: ProcPidTarget,
}

impl FdInfoDirOps {
    pub fn new_inode(target: ProcPidTarget, parent: Weak<dyn IndexNode>) -> Arc<dyn IndexNode> {
        ProcDirBuilder::new(Self { target }, InodeMode::from_bits_truncate(0o555))
            .parent(parent)
            .volatile()
            .build()
            .unwrap()
    }
}

impl DirOps for FdInfoDirOps {
    fn lookup_child(
        &self,
        dir: &ProcDir<Self>,
        name: &str,
    ) -> Result<Arc<dyn IndexNode>, SystemError> {
        super::fd::lookup_fd_child(&self.target, dir, name, FdInfoFileOps::new_inode)
    }

    fn populate_children(&self, dir: &ProcDir<Self>) {
        super::fd::refresh_fd_children(&self.target, dir, |fd, parent| {
            FdInfoFileOps::new_inode(self.target.clone(), fd, parent)
        });
    }

    fn validate_child(&self, child: &dyn IndexNode) -> bool {
        child
            .downcast_ref::<ProcFile<FdInfoFileOps>>()
            .is_some_and(|file| file.ops().is_current())
    }
}

/// /proc/[pid]/fdinfo/[fd] 文件的 FileOps 实现
#[derive(Debug)]
pub struct FdInfoFileOps {
    target: ProcPidTarget,
    fd: i32,
}

impl FdInfoFileOps {
    pub fn new_inode(
        target: ProcPidTarget,
        fd: i32,
        parent: Weak<dyn IndexNode>,
    ) -> Arc<dyn IndexNode> {
        ProcFileBuilder::new(Self { target, fd }, InodeMode::S_IRUGO)
            .parent(parent)
            .build()
            .unwrap()
    }

    fn is_current(&self) -> bool {
        super::fd::fd_is_installed(&self.target, self.fd)
    }
}

impl FileOps for FdInfoFileOps {
    fn configure_open_file(&self, _data: &FilePrivateData, behavior: &mut OpenFileBehavior) {
        configure_readonly_seq_file(behavior);
    }

    fn supports_read_iter_flags(&self) -> bool {
        false
    }

    fn open(
        &self,
        _data: &mut MutexGuard<FilePrivateData>,
        _flags: &crate::filesystem::vfs::file::FileFlags,
    ) -> Result<(), SystemError> {
        if self.is_current() {
            Ok(())
        } else {
            Err(SystemError::ENOENT)
        }
    }

    const SEEK_KIND: crate::filesystem::procfs::template::ProcfsSeekKind =
        crate::filesystem::procfs::template::ProcfsSeekKind::Seq;

    fn seq_operation(
        &self,
        operation: crate::filesystem::procfs::utils::ProcfsSeqOperation<'_>,
        data: &mut MutexGuard<FilePrivateData>,
    ) -> Result<usize, SystemError> {
        crate::filesystem::procfs::utils::proc_snapshot_operation(operation, data, || {
            if self.is_current() {
                // Existing fdinfo output is empty; preserve its independent
                // limitation while using the real single_open seek lifecycle.
                Ok(alloc::vec::Vec::new())
            } else {
                Err(SystemError::ENOENT)
            }
        })
    }
}
