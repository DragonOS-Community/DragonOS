use super::Result;
use crate::debug::kprobe::args::KprobeInfo;
use crate::debug::kprobe::{register_kprobe, unregister_kprobe, LockKprobe};
use crate::filesystem::page_cache::PageCache;
use crate::filesystem::vfs::{FilePrivateData, FileSystem, IndexNode};
use crate::libs::mutex::MutexGuard;
use crate::perf::util::PerfProbeArgs;
use crate::perf::PerfEventOps;
use alloc::string::String;
use alloc::sync::Arc;
use alloc::vec::Vec;
use core::any::Any;
use core::fmt::Debug;
use system_error::SystemError;
#[cfg(feature = "ebpf")]
use {
    super::MemoryAllocationError,
    crate::arch::interrupt::TrapFrame,
    crate::arch::kprobe::KProbeContext,
    crate::bpf::prog::BpfProg,
    crate::filesystem::vfs::file::File,
    crate::libs::casting::DowncastArc,
    crate::perf::BasicPerfEbpfCallBack,
    alloc::boxed::Box,
    kprobe::{CallBackFunc, ProbeArgs},
};
#[derive(Debug)]
pub struct KprobePerfEvent {
    _args: PerfProbeArgs,
    kprobe: LockKprobe,
}

impl Drop for KprobePerfEvent {
    fn drop(&mut self) {
        unregister_kprobe(self.kprobe.clone());
    }
}

#[cfg(feature = "ebpf")]
impl KprobePerfEvent {
    pub fn do_set_bpf_prog(&self, prog_file: Arc<File>) -> Result<(), MemoryAllocationError> {
        let file = prog_file
            .inode()
            .downcast_arc::<BpfProg>()
            .ok_or(SystemError::EINVAL)?;
        let callback = Box::try_new(KprobePerfCallBack(BasicPerfEbpfCallBack::new(file)?))
            .map_err(|_| MemoryAllocationError::Physical)?;

        // update callback for kprobe
        self.kprobe.write().update_event_callback(callback);
        Ok(())
    }
}

#[cfg(feature = "ebpf")]
pub struct KprobePerfCallBack(BasicPerfEbpfCallBack);

#[cfg(feature = "ebpf")]
impl CallBackFunc for KprobePerfCallBack {
    fn call(&self, trap_frame: &dyn ProbeArgs) {
        let trap_frame = trap_frame.as_any().downcast_ref::<TrapFrame>().unwrap();
        let pt_regs = KProbeContext::from(trap_frame);
        let probe_context = unsafe {
            core::slice::from_raw_parts_mut(
                &pt_regs as *const KProbeContext as *mut u8,
                size_of::<KProbeContext>(),
            )
        };
        self.0.call(probe_context);
    }
}

impl IndexNode for KprobePerfEvent {
    fn read_at(
        &self,
        _offset: usize,
        _len: usize,
        _buf: &mut [u8],
        _data: MutexGuard<FilePrivateData>,
    ) -> core::result::Result<usize, crate::mm::allocation::MemoryAllocationError> {
        panic!("read_at not implemented for PerfEvent")
    }

    fn write_at(
        &self,
        _offset: usize,
        _len: usize,
        _buf: &[u8],
        _data: MutexGuard<FilePrivateData>,
    ) -> core::result::Result<usize, crate::mm::allocation::MemoryAllocationError> {
        panic!("write_at not implemented for PerfEvent")
    }

    fn fs(&self) -> Arc<dyn FileSystem> {
        panic!("fs not implemented for PerfEvent");
    }

    fn as_any_ref(&self) -> &dyn Any {
        self
    }

    fn list(&self) -> Result<Vec<String>> {
        Err(SystemError::ENOSYS)
    }

    fn page_cache(&self) -> Option<Arc<PageCache>> {
        None
    }

    fn absolute_path(&self) -> core::result::Result<String, SystemError> {
        Ok(String::from("kprobe_perf_event"))
    }
}

impl PerfEventOps for KprobePerfEvent {
    #[cfg(feature = "ebpf")]
    fn set_bpf_prog(&self, bpf_prog: Arc<File>) -> Result<(), MemoryAllocationError> {
        self.do_set_bpf_prog(bpf_prog)
    }
    fn enable(&self) -> Result<()> {
        self.kprobe.write().enable();
        Ok(())
    }
    fn disable(&self) -> Result<()> {
        self.kprobe.write().disable();
        Ok(())
    }

    fn readable(&self) -> bool {
        false
    }
}

pub fn perf_event_open_kprobe(args: PerfProbeArgs) -> Result<KprobePerfEvent> {
    let symbol = args.name.clone();
    log::info!("create kprobe for symbol: {symbol}");
    let kprobe_info = KprobeInfo {
        pre_handler: |_| {},
        post_handler: |_| {},
        fault_handler: None,
        event_callback: None,
        symbol: Some(symbol),
        addr: None,
        offset: 0,
        enable: false,
    };
    let kprobe = register_kprobe(kprobe_info)?;
    Ok(KprobePerfEvent {
        _args: args,
        kprobe,
    })
}
