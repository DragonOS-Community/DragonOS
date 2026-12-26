use alloc::{string::String, string::ToString};

use system_error::SystemError;

use crate::{
    debug::sysfs::debugfs_kobj,
    driver::base::kobject::KObject,
    filesystem::{
        kernfs::callback::{KernCallbackData, KernFSCallback, KernFilePrivateData},
        vfs::{InodeMode, PollStatus},
    },
};

#[derive(Debug)]
struct PageCacheReport(fn() -> Result<String, SystemError>);

fn writeback_report() -> Result<String, SystemError> {
    use crate::filesystem::{
        page_cache::DOMAIN_WRITEBACK_WINDOW,
        vfs::{mount::list_unique_mounted_superblocks, writeback},
    };
    use core::fmt::Write;

    let (background, limit) = writeback::thresholds();
    let mut report = alloc::format!(
        "background_pages={background} limit_pages={limit} throttle_events={}\n",
        writeback::throttle_count()
    );
    for (id, mount) in list_unique_mounted_superblocks().into_iter().enumerate() {
        let fs = mount.inner_filesystem();
        if let Some((dirty, writing)) = fs
            .page_cache_writeback_domain()
            .and_then(|domain| domain.writeback_counts())
        {
            writeln!(report, "domain={id} fs={} dirty_pages={dirty} writeback_pages={writing} slots={DOMAIN_WRITEBACK_WINDOW}", fs.name())
                .map_err(|_| SystemError::EIO)?;
        }
    }
    Ok(report)
}

impl KernFSCallback for PageCacheReport {
    fn open(&self, mut data: KernCallbackData) -> Result<(), SystemError> {
        let report = (self.0)()?;
        data.file_private_data_mut()
            .replace(KernFilePrivateData::DebugTextSnapshot(report));
        Ok(())
    }

    fn read(
        &self,
        data: KernCallbackData,
        buf: &mut [u8],
        offset: usize,
    ) -> Result<usize, SystemError> {
        let report: &String = match data.file_private_data() {
            Some(KernFilePrivateData::DebugTextSnapshot(report)) => report,
            _ => return Err(SystemError::EINVAL),
        };
        let bytes = report.as_bytes();
        if offset >= bytes.len() {
            return Ok(0);
        }
        let len = buf.len().min(bytes.len() - offset);
        buf[..len].copy_from_slice(&bytes[offset..offset + len]);
        Ok(len)
    }

    fn write(
        &self,
        _data: KernCallbackData,
        _buf: &[u8],
        _offset: usize,
    ) -> Result<usize, SystemError> {
        Err(SystemError::EPERM)
    }

    fn poll(&self, _data: KernCallbackData) -> Result<PollStatus, SystemError> {
        Ok(PollStatus::READ)
    }
}

pub fn init_debugfs_page_cache() -> Result<(), SystemError> {
    let debugfs = debugfs_kobj();
    let root = debugfs.inode().ok_or(SystemError::ENOENT)?;
    let page_cache = root.add_dir(
        "page_cache".to_string(),
        InodeMode::from_bits_truncate(0o555),
        None,
        None,
    )?;
    page_cache.add_file(
        "completion_domain_selftest".to_string(),
        InodeMode::S_IRUSR,
        Some(4096),
        None,
        Some(&PageCacheReport(
            crate::filesystem::page_cache::run_completion_domain_debug_selftest,
        )),
    )?;
    page_cache.add_file(
        "accounting_selftest".to_string(),
        InodeMode::S_IRUSR,
        Some(4096),
        None,
        Some(&PageCacheReport(
            crate::filesystem::page_cache::run_accounting_debug_selftest,
        )),
    )?;
    page_cache.add_file(
        "writeback".to_string(),
        InodeMode::S_IRUSR,
        Some(4096),
        None,
        Some(&PageCacheReport(writeback_report)),
    )?;
    Ok(())
}
