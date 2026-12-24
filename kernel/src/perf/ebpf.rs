use super::{MemoryAllocationError, Result};
#[cfg(target_arch = "x86_64")]
use crate::arch::MMArch;
use crate::bpf::helper::BPF_HELPER_FUN_SET;
use crate::bpf::prog::BpfProg;
use crate::filesystem::vfs::file::File;
use crate::include::bindings::linux_bpf::bpf_prog_type::{
    BPF_PROG_TYPE_KPROBE, BPF_PROG_TYPE_TRACEPOINT,
};
use crate::libs::casting::DowncastArc;
#[cfg(all(target_arch = "x86_64", not(feature = "pvm")))]
use crate::mm::allocator::page_frame::{
    allocate_page_frames, deallocate_page_frames, PageFrameCount, PhysPageFrame,
};
#[cfg(target_arch = "x86_64")]
use crate::mm::{MemoryManagementArch, VirtAddr};
use alloc::sync::Arc;
use rbpf::EbpfVmRaw;
use system_error::SystemError;

#[cfg(target_arch = "x86_64")]
struct JitMemory {
    address: VirtAddr,
    len: usize,
    #[cfg(feature = "pvm")]
    allocation: crate::mm::vmalloc::VmAllocation,
    #[cfg(not(feature = "pvm"))]
    frame: PhysPageFrame,
}

#[cfg(target_arch = "x86_64")]
impl JitMemory {
    fn new(program_len: usize) -> Result<Self, MemoryAllocationError> {
        const BPF_INSN_SIZE: usize = 8;
        // The pinned emitter expands each slot to less than 128 bytes.
        // Allow separately for the fixed entry and exit sequences.
        const MAX_JIT_BYTES_PER_INSN: usize = 128;
        const MAX_JIT_FIXED_BYTES: usize = 128;

        if program_len == 0 || !program_len.is_multiple_of(BPF_INSN_SIZE) {
            return Err(SystemError::EINVAL.into());
        }
        let len = (program_len / BPF_INSN_SIZE)
            .checked_mul(MAX_JIT_BYTES_PER_INSN)
            .and_then(|bytes| bytes.checked_add(MAX_JIT_FIXED_BYTES))
            .and_then(|bytes| bytes.checked_next_multiple_of(MMArch::PAGE_SIZE))
            .ok_or(SystemError::E2BIG)?;

        #[cfg(feature = "pvm")]
        {
            let layout = core::alloc::Layout::from_size_align(len, MMArch::PAGE_SIZE)
                .map_err(|_| SystemError::E2BIG)?;
            let allocation = crate::mm::vmalloc::VmAllocation::try_new_jit(layout)?;
            Ok(Self {
                address: allocation.address(),
                len,
                allocation,
            })
        }
        #[cfg(not(feature = "pvm"))]
        {
            let requested = PageFrameCount::new(len / MMArch::PAGE_SIZE);
            let (paddr, page_count) = unsafe { allocate_page_frames(requested) }
                .ok_or(MemoryAllocationError::Physical)?;
            let frame = PhysPageFrame::new(paddr);
            let Some(address) = (unsafe { MMArch::phys_2_virt(paddr) }) else {
                unsafe { deallocate_page_frames(frame, page_count) };
                return Err(SystemError::ENOMEM.into());
            };
            Ok(Self {
                address,
                len: page_count.bytes(),
                frame,
            })
        }
    }
}

#[cfg(all(target_arch = "x86_64", not(feature = "pvm")))]
impl Drop for JitMemory {
    fn drop(&mut self) {
        let count = PageFrameCount::new(self.len / MMArch::PAGE_SIZE);
        unsafe { deallocate_page_frames(self.frame, count) };
    }
}

pub struct BasicPerfEbpfCallBack {
    // Field order drops the VM before either storage object it borrows.
    vm: EbpfVmRaw<'static>,
    #[cfg(target_arch = "x86_64")]
    _jit: JitMemory,
    _program: Arc<BpfProg>,
    uses_hash: bool,
}

unsafe impl Send for BasicPerfEbpfCallBack {}
unsafe impl Sync for BasicPerfEbpfCallBack {}

pub(super) enum TraceEventKind {
    Kprobe,
    #[cfg(target_arch = "x86_64")]
    Uprobe,
    Tracepoint {
        record_size: usize,
    },
}

impl BasicPerfEbpfCallBack {
    pub(super) fn new(file: &File, event: TraceEventKind) -> Result<Self, MemoryAllocationError> {
        let program = file
            .inode()
            .downcast_arc::<BpfProg>()
            .ok_or(SystemError::EINVAL)?;
        // Match Linux __perf_event_set_bpf_prog before allocating JIT memory.
        // DragonOS does not yet support sleepable uprobe callbacks.
        let (expected, sleep_error) = match event {
            TraceEventKind::Kprobe => (BPF_PROG_TYPE_KPROBE, SystemError::EINVAL),
            #[cfg(target_arch = "x86_64")]
            TraceEventKind::Uprobe => (BPF_PROG_TYPE_KPROBE, SystemError::EOPNOTSUPP_OR_ENOTSUP),
            TraceEventKind::Tracepoint { .. } => (BPF_PROG_TYPE_TRACEPOINT, SystemError::EINVAL),
        };
        if program.prog_type() != expected {
            return Err(SystemError::EINVAL.into());
        }
        if let TraceEventKind::Tracepoint { record_size } = event {
            if program.max_ctx_offset() > record_size {
                return Err(SystemError::EACCES.into());
            }
        }
        if program.is_sleepable() {
            return Err(sleep_error.into());
        }

        #[cfg(target_arch = "x86_64")]
        let jit = JitMemory::new(program.insns().len())?;
        // The backing storage stays at a stable address and outlives vm, also
        // when initialization returns early (locals drop in reverse order).
        let insns = program.insns();
        let insns = unsafe { core::slice::from_raw_parts(insns.as_ptr(), insns.len()) };
        let mut vm = EbpfVmRaw::new(Some(insns)).map_err(|error| {
            log::error!("create perf BPF VM failed: {error:?}");
            SystemError::EINVAL
        })?;
        for (id, helper) in BPF_HELPER_FUN_SET.get() {
            vm.register_helper(*id, *helper)
                .map_err(|_| SystemError::EINVAL)?;
        }

        #[cfg(target_arch = "x86_64")]
        {
            let memory = unsafe { core::slice::from_raw_parts_mut(jit.address.as_ptr(), jit.len) };
            vm.set_jit_exec_memory(memory)
                .and_then(|_| vm.jit_compile())
                .map_err(|error| {
                    log::error!("compile perf BPF program failed: {error:?}");
                    SystemError::EINVAL
                })?;
            #[cfg(feature = "pvm")]
            unsafe {
                jit.allocation.seal_jit()?;
            }
        }
        #[cfg(not(target_arch = "x86_64"))]
        vm.register_allowed_memory(0..u64::MAX);

        Ok(Self {
            vm,
            #[cfg(target_arch = "x86_64")]
            _jit: jit,
            uses_hash: program.uses_hash(),
            _program: program,
        })
    }

    pub fn call_with_result(&self, entry: &mut [u8]) -> Option<u64> {
        // A HASH lookup borrows bytes beyond the map lock. Keep them live
        // through this non-sleepable execution on either backend.
        let guard = self.uses_hash.then(crate::rcu::rcu_read_lock);
        let res = if cfg!(target_arch = "x86_64") {
            unsafe { self.vm.execute_program_jit(entry) }
        } else {
            self.vm.execute_program(entry)
        };
        drop(guard);
        match res {
            Ok(value) => Some(value),
            Err(err) => {
                log::error!("perf BPF callback error: {:?}", err);
                None
            }
        }
    }

    pub fn call(&self, entry: &mut [u8]) {
        let _ = self.call_with_result(entry);
    }
}
