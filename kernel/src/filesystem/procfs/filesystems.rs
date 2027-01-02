//! List registered filesystems in registration order, as in Linux filesystems_proc_show.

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

#[derive(Debug)]
pub struct FilesystemsFileOps;

impl FilesystemsFileOps {
    pub fn new_inode(parent: Weak<dyn IndexNode>) -> Arc<dyn IndexNode> {
        ProcFileBuilder::new(Self, InodeMode::S_IRUGO)
            .parent(parent)
            .build()
            .unwrap()
    }

    fn render() -> Result<Vec<u8>, SystemError> {
        let mut content = String::new();
        for maker in FSMAKER.iter() {
            let prefix = if maker.requires_dev() { "" } else { "nodev" };
            let name = maker.name();
            content
                .try_reserve(prefix.len() + name.len() + 2)
                .map_err(|_| SystemError::ENOMEM)?;
            writeln!(content, "{prefix}\t{name}").map_err(|_| SystemError::EIO)?;
        }
        Ok(content.into_bytes())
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
        proc_snapshot_operation(operation, data, Self::render)
    }
}
