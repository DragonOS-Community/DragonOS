//! Convert verifier diagnostics to Linux errno and patch the private program.

use bpf_verifier::DecodeError;
pub(super) use bpf_verifier::{LdDwImm, INSN_SIZE};
use system_error::SystemError;

fn errno(error: DecodeError) -> SystemError {
    match error {
        DecodeError::MissingFdArray { .. } => SystemError::EPROTO,
        DecodeError::Truncated { .. }
        | DecodeError::InvalidOpcode { .. }
        | DecodeError::ReservedField { .. }
        | DecodeError::UnsupportedPseudo { .. } => SystemError::EINVAL,
    }
}

pub(super) fn check_slot(insns: &[u8], index: usize) -> Result<bool, SystemError> {
    bpf_verifier::check_slot(insns, index).map_err(errno)
}

pub(super) fn decode_layout(insns: &[u8], index: usize) -> Result<LdDwImm, SystemError> {
    bpf_verifier::decode_ld_dw_imm_layout(insns, index).map_err(errno)
}

pub(super) fn decode_ld_dw_imm(insns: &[u8], index: usize) -> Result<LdDwImm, SystemError> {
    bpf_verifier::decode_ld_dw_imm(insns, index).map_err(errno)
}

/// Keep the original pseudo type and direct-value offset for analysis.
/// The program owns the map at this index, even if the user closes the fd.
pub(super) fn set_map_index(insns: &mut [u8], index: usize, map: usize) {
    let start = index * INSN_SIZE + 4;
    insns[start..start + 4].copy_from_slice(&(map as u32).to_le_bytes());
}

/// Store a 64-bit address in the immediate fields of two consecutive slots.
///
/// The caller must have validated the slots with [`decode_ld_dw_imm`].
pub(super) fn write_imm64(insns: &mut [u8], index: usize, value: u64) {
    // The backend consumes an ordinary immediate, with the original dst.
    insns[index * INSN_SIZE + 1] &= 0x0f;
    let low = (value as u32).to_le_bytes();
    let high = ((value >> 32) as u32).to_le_bytes();
    insns[index * INSN_SIZE + 4..(index + 1) * INSN_SIZE].copy_from_slice(&low);
    insns[(index + 1) * INSN_SIZE + 4..(index + 2) * INSN_SIZE].copy_from_slice(&high);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn write_imm64_round_trips_through_the_second_slot() {
        let mut bytes = [0; 2 * INSN_SIZE];
        bytes[0] = rbpf::ebpf::LD_DW_IMM;
        let value = 0xffff_8888_1234_5678u64;
        write_imm64(&mut bytes, 0, value);
        assert_eq!(
            u32::from_le_bytes(bytes[4..8].try_into().unwrap()),
            value as u32
        );
        assert_eq!(
            u32::from_le_bytes(bytes[INSN_SIZE + 4..].try_into().unwrap()),
            (value >> 32) as u32
        );
    }
}
