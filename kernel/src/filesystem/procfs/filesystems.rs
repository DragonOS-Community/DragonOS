//! /proc/filesystems - 内核支持的文件系统列表
//!
//! 对齐 Linux `fs/filesystems.c` (`filesystems_proc_show`)：
//! 列出所有已注册的可挂载文件系统，不依赖块设备的标记为 `nodev\t<name>`，
//! 依赖块设备的标记为 `\t<name>`。

use alloc::{
    fmt::Write,
    string::String,
    sync::{Arc, Weak},
    vec::Vec,
};
use system_error::SystemError;

use crate::{
    filesystem::{
        procfs::{
            template::{configure_seq_file, Builder, FileOps, ProcFileBuilder, ProcfsSeekKind},
            utils::{proc_snapshot_operation, ProcfsSeqOperation},
        },
        vfs::{FilePrivateData, IndexNode, InodeMode, OpenFileBehavior, FSMAKER},
    },
    libs::mutex::MutexGuard,
};

/// /proc/filesystems 文件的 FileOps 实现
#[derive(Debug)]
pub struct FilesystemsFileOps;

impl FilesystemsFileOps {
    pub fn new_inode(parent: Weak<dyn IndexNode>) -> Arc<dyn IndexNode> {
        ProcFileBuilder::new(Self, InodeMode::S_IRUGO) // 0444 - 所有用户可读
            .parent(parent)
            .build()
            .unwrap()
    }

    fn generate_filesystems_content() -> Vec<u8> {
        let mut entries: Vec<(&'static str, bool)> = FSMAKER
            .iter()
            .map(|maker| (maker.name(), maker.requires_dev()))
            .collect();
        // Deterministic ordering across linkme distributed_slice builds.
        entries.sort_unstable_by_key(|(name, _)| *name);

        let mut content = String::new();
        for (name, requires_dev) in entries {
            let prefix = if requires_dev { "" } else { "nodev" };
            let _ = writeln!(content, "{}\t{}", prefix, name);
        }
        content.into_bytes()
    }
}

impl FileOps for FilesystemsFileOps {
    fn configure_open_file(&self, _data: &FilePrivateData, behavior: &mut OpenFileBehavior) {
        configure_seq_file(behavior);
    }

    const SEEK_KIND: ProcfsSeekKind = ProcfsSeekKind::Seq;

    fn seq_operation(
        &self,
        operation: ProcfsSeqOperation<'_>,
        data: &mut MutexGuard<FilePrivateData>,
    ) -> Result<usize, SystemError> {
        proc_snapshot_operation(operation, data, || Ok(Self::generate_filesystems_content()))
    }
}
