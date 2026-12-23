use super::super::Result;
use super::log::VerifierLog;
use crate::bpf::map::map_by_fd;
use crate::bpf::prog::instructions::{self, LdDwImm};
use crate::bpf::prog::BpfProg;
use crate::filesystem::vfs::fdtable::FileDescriptorTable;
use crate::include::bindings::linux_bpf::bpf_prog_type;
use alloc::sync::Arc;
use bpf_verifier::{analyze_socket, ErrorKind};
use system_error::SystemError;

/// Linux rejects a direct value offset that cannot be encoded in the immediate
/// pair (`BPF_MAX_VAR_OFF`).
const BPF_MAX_VAR_OFF: u32 = 1 << 29;

// Enough for a one-bit-per-slot CFG at the maximum program length. The
// branch queue and stack spills reuse this budget after CFG validation.
const ANALYSIS_HEAP_LIMIT: usize = 128 * 1024;

impl bpf_verifier::MapEnvironment for BpfProg {
    fn map(&self, index: u32) -> Option<bpf_verifier::MapInfo> {
        self.maps.get(index as usize).map(|map| map.verifier_info())
    }
}

/// The BPF program verifier.
///
/// See https://docs.kernel.org/bpf/verifier.html
#[derive(Debug)]
pub struct BpfProgVerifier<'a> {
    prog: BpfProg,
    log: &'a mut VerifierLog,
}

impl<'a> BpfProgVerifier<'a> {
    pub(super) fn new(prog: BpfProg, log: &'a mut VerifierLog) -> Self {
        Self { prog, log }
    }

    /// Validate in source order and replace map descriptors with indices into
    /// the private program's held maps. Reuse the low immediate instead of
    /// allocating per-slot bookkeeping for potentially sparse references.
    fn resolve_maps(&mut self, fd_table: &Arc<FileDescriptorTable>, socket: bool) -> Result<()> {
        // Socket programs check first-slot operands after resolving all fds.
        let decode = if socket {
            instructions::decode_layout
        } else {
            instructions::decode_ld_dw_imm
        };
        let count = self.prog.insns().len() / instructions::INSN_SIZE;
        let mut index = 0;
        while index < count {
            let opcode = self.prog.insns()[index * instructions::INSN_SIZE];
            self.log.instruction(index, opcode);
            if !instructions::check_slot(self.prog.insns(), index).inspect_err(|_| {
                if opcode & rbpf::ebpf::BPF_CLS_MASK == rbpf::ebpf::BPF_LDX {
                    self.log
                        .diagnostic(index, format_args!("BPF_LDX uses reserved fields"));
                } else {
                    self.log
                        .diagnostic(index, format_args!("unknown opcode {opcode:02x}"));
                }
            })? {
                index += 1;
                continue;
            }

            let (fd, offset) = match decode(self.prog.insns(), index)? {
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
            let addr = match instructions::decode_layout(self.prog.insns(), index)? {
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
        let socket = self.prog.prog_type() == bpf_prog_type::BPF_PROG_TYPE_SOCKET_FILTER;
        self.resolve_maps(fd_table, socket).inspect_err(|_| {
            // Descriptor and layout failures precede semantic processing.
            if socket {
                self.log.analysis(&Default::default());
            }
        })?;
        if socket {
            let stats = analyze_socket(self.prog.insns(), &self.prog, ANALYSIS_HEAP_LIMIT)
                .map_err(|(err, stats)| {
                    self.log.analysis(&stats);
                    self.log.diagnostic(err.pc, format_args!("{:?}", err.kind));
                    match err.kind {
                        ErrorKind::Allocation => SystemError::ENOMEM,
                        ErrorKind::Budget => SystemError::E2BIG,
                        ErrorKind::AccessDenied => SystemError::EACCES,
                        ErrorKind::InvalidEncoding
                        | ErrorKind::InvalidTarget
                        | ErrorKind::Unreachable
                        | ErrorKind::Unsupported => SystemError::EINVAL,
                    }
                })?;
            self.log.analysis(&stats);
            self.prog.verified_insns = stats.processed as u32;
        }
        self.relocate_maps()?;
        Ok(self.prog)
    }
}
