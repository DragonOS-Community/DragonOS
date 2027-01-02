//! Common, unmounted pseudo filesystem for anonymous file descriptors.
//!
//! The descriptor's own `IndexNode` implements its operations and owns its
//! state.  This module only supplies the shared filesystem identity and the
//! metadata/name conventions; fd installation remains with each syscall.

use alloc::{string::String, sync::Arc};
use core::any::Any;

use crate::{
    arch::MMArch,
    filesystem::vfs::{
        file::FilePrivateData, vcore::generate_inode_id, FileSystem, FileType, FsInfo, IndexNode,
        InodeMode, Magic, Metadata, SuperBlock,
    },
    libs::mutex::MutexGuard,
    mm::{
        fault::{PageFaultHandler, PageFaultMessage},
        MemoryManagementArch, VmFaultReason, VmFlags,
    },
};
use system_error::SystemError;

lazy_static::lazy_static! {
    static ref ANON_INODE_FS: Arc<AnonInodeFs> = Arc::new(AnonInodeFs);
    static ref ANON_INODE_ID: crate::filesystem::vfs::InodeId = generate_inode_id();
}

#[derive(Debug)]
pub struct AnonInodeFs;

impl AnonInodeFs {
    pub fn instance() -> Arc<dyn FileSystem> {
        ANON_INODE_FS.clone()
    }
}

impl FileSystem for AnonInodeFs {
    fn page_cache_writeback_domain(
        &self,
    ) -> Option<&Arc<crate::filesystem::page_cache::PageCacheWritebackDomain>> {
        None
    }

    // Anonymous descriptors that expose a `page_cache()` (perf rings, BPF
    // ringbuf maps) are pure page-cache backends like tmpfs: satisfy faults
    // from the generic filemap helpers. Inodes without a page cache keep the
    // default SIGBUS.
    unsafe fn fault(&self, pfm: &mut PageFaultMessage) -> VmFaultReason {
        if pfm.vm_flags().contains(VmFlags::VM_PFNMAP) {
            return PageFaultHandler::filemap_pfnmap_fault(pfm, None);
        }
        PageFaultHandler::filemap_fault(pfm)
    }
    unsafe fn page_mkwrite(&self, _pfm: &mut PageFaultMessage) -> VmFaultReason {
        // Anonymous descriptor pages (perf rings, BPF ringbuf maps) are
        // intrinsically registered unevictable pages kept as PageType::Normal
        // with no writeback domain: a shared writable mapping needs no dirty
        // accounting, so let the generic fault install the writable PTE
        // directly.
        VmFaultReason::empty()
    }

    unsafe fn map_pages(
        &self,
        pfm: &mut PageFaultMessage,
        start_pgoff: usize,
        end_pgoff: usize,
    ) -> VmFaultReason {
        // Ordinary fault-around would attach both aliases to one managed
        // rmap. The explicit driver PFN fault installs one validated PTE.
        if pfm.vm_flags().contains(VmFlags::VM_PFNMAP) {
            return VmFaultReason::empty();
        }
        PageFaultHandler::filemap_map_pages(pfm, start_pgoff, end_pgoff)
    }

    fn root_inode(&self) -> Arc<dyn IndexNode> {
        // The pseudo filesystem is never mounted.  The inert root satisfies
        // FileSystem's contract without creating a live descriptor object.
        Arc::new(AnonInodeRoot)
    }

    fn info(&self) -> FsInfo {
        FsInfo {
            blk_dev_id: 0,
            max_name_len: 255,
        }
    }

    fn as_any_ref(&self) -> &dyn Any {
        self
    }

    fn name(&self) -> &str {
        "anon_inodefs"
    }

    fn super_block(&self) -> SuperBlock {
        SuperBlock::new(Magic::ANON_INODEFS_MAGIC, MMArch::PAGE_SIZE as u64, 255)
    }
}

#[derive(Debug)]
struct AnonInodeRoot;

impl IndexNode for AnonInodeRoot {
    fn rw_hint(&self, set: Option<u8>) -> Option<u8> {
        Some(crate::filesystem::anon_inode::rw_hint(set))
    }

    fn read_at(
        &self,
        _offset: usize,
        _len: usize,
        _buf: &mut [u8],
        _data: MutexGuard<FilePrivateData>,
    ) -> Result<usize, crate::mm::allocation::MemoryAllocationError> {
        let result: core::result::Result<_, system_error::SystemError> = Err(SystemError::EINVAL);
        result.map_err(Into::into)
    }

    fn write_at(
        &self,
        _offset: usize,
        _len: usize,
        _buf: &[u8],
        _data: MutexGuard<FilePrivateData>,
    ) -> Result<usize, crate::mm::allocation::MemoryAllocationError> {
        let result: core::result::Result<_, system_error::SystemError> = Err(SystemError::EINVAL);
        result.map_err(Into::into)
    }

    fn as_any_ref(&self) -> &dyn Any {
        self
    }

    fn fs(&self) -> Arc<dyn FileSystem> {
        AnonInodeFs::instance()
    }

    fn metadata(&self) -> Result<Metadata, SystemError> {
        Ok(anon_inode_metadata(InodeMode::S_IRUSR | InodeMode::S_IWUSR))
    }

    fn stat_mode(&self, metadata: &Metadata) -> InodeMode {
        metadata.mode
    }
}

/// A descriptor has no directory entry, but still needs stable per-object
/// metadata for `fstat`.  Linux's anon_inode mode has permission bits without
/// a regular-file type bit; `file_type` remains an internal VFS classification.
pub fn anon_inode_metadata(mode: InodeMode) -> Metadata {
    Metadata {
        inode_id: *ANON_INODE_ID,
        file_type: FileType::File,
        mode,
        ..Default::default()
    }
}

pub fn anon_inode_path(name: &str) -> String {
    // Linux passes the provider's raw dentry name. Some names deliberately
    // include brackets, while inotify and BPF names do not.
    alloc::format!("anon_inode:{name}")
}

// All descriptors reporting ANON_INODE_ID share one inode, as in Linux.
pub(crate) fn rw_hint(set: Option<u8>) -> u8 {
    use core::sync::atomic::AtomicU8;
    static HINT: AtomicU8 = AtomicU8::new(0);
    crate::filesystem::vfs::atomic_rw_hint(&HINT, set)
}
