use super::super::Result;
use crate::bpf::map::map_by_fd;
use crate::bpf::prog::instructions::{self, LdDwImm};
use crate::bpf::prog::util::VerifierLogLevel;
use crate::bpf::prog::BpfProg;
use crate::filesystem::vfs::fdtable::FileDescriptorTable;
use alloc::sync::Arc;
use system_error::SystemError;

/// Linux rejects a direct value offset that cannot be encoded in the immediate
/// pair (`BPF_MAX_VAR_OFF`).
const BPF_MAX_VAR_OFF: u32 = 1 << 29;

/// The BPF program verifier.
///
/// See https://docs.kernel.org/bpf/verifier.html
#[derive(Debug)]
pub struct BpfProgVerifier<'a> {
    prog: BpfProg,
    _log_level: VerifierLogLevel,
    _log_buf: &'a mut [u8],
}

impl<'a> BpfProgVerifier<'a> {
    pub fn new(prog: BpfProg, log_level: VerifierLogLevel, log_buf: &'a mut [u8]) -> Self {
        Self {
            prog,
            _log_level: log_level,
            _log_buf: log_buf,
        }
    }

    /// Validate in source order and replace map descriptors with indices into
    /// the private program's held maps. Reuse the low immediate instead of
    /// allocating per-slot bookkeeping for potentially sparse references.
    fn resolve_maps(&mut self, fd_table: &Arc<FileDescriptorTable>) -> Result<()> {
        let count = self.prog.insns().len() / instructions::INSN_SIZE;
        let mut index = 0;
        while index < count {
            if !instructions::check_slot(self.prog.insns(), index)? {
                index += 1;
                continue;
            }

            let (fd, offset) = match instructions::decode_ld_dw_imm(self.prog.insns(), index)? {
                LdDwImm::Imm64 => {
                    index += 2;
                    continue;
                }
                LdDwImm::MapFd { fd } => (fd, None),
                LdDwImm::MapValue { fd, offset } => (fd, Some(offset)),
            };
            // Descriptor errors take precedence over invalid offsets.
            let map = map_by_fd(fd_table, fd as i32)?;
            if let Some(offset) = offset {
                if offset >= BPF_MAX_VAR_OFF {
                    return Err(SystemError::EINVAL);
                }
                map.check_direct_value_offset(offset)?;
            }
            let id = self.prog.hold_map(map)?;
            instructions::set_map_index(self.prog.insns_mut(), index, id);
            index += 2;
        }
        Ok(())
    }

    /// Materialize backend addresses only after analysis. No fd lookup or
    /// auxiliary allocation is needed, and map-free programs skip this pass.
    fn relocate_maps(&mut self) -> Result<()> {
        if self.prog.maps.is_empty() {
            return Ok(());
        }
        let mut index = 0;
        while index < self.prog.instruction_count() as usize {
            if self.prog.insns()[index * instructions::INSN_SIZE] != rbpf::ebpf::LD_DW_IMM {
                index += 1;
                continue;
            }
            let addr = match instructions::decode_ld_dw_imm(self.prog.insns(), index)? {
                LdDwImm::Imm64 => {
                    index += 2;
                    continue;
                }
                LdDwImm::MapFd { fd: id } => Arc::as_ptr(&self.prog.maps[id as usize]) as u64,
                LdDwImm::MapValue { fd: id, offset } => {
                    self.prog.maps[id as usize].direct_value_ptr(offset)? as u64
                }
            };
            instructions::write_imm64(self.prog.insns_mut(), index, addr);
            index += 2;
        }
        Ok(())
    }

    pub fn verify(mut self, fd_table: &Arc<FileDescriptorTable>) -> Result<BpfProg> {
        self.resolve_maps(fd_table)?;
        self.relocate_maps()?;
        Ok(self.prog)
    }
}
