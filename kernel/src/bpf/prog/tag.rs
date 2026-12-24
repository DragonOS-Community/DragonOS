//! Linux-compatible 64-bit BPF program tag.
//!
//! Linux stores the first eight bytes of SHA-1 over the verified instruction
//! stream, with unstable map-immediate values cleared before hashing.

use rbpf::ebpf;

use crate::libs::sha1;

// As in bpf_prog_calc_tag, mask both immediates of a map reference.
// The continuation can be the first slot of the next block.
fn normalize_maps(block: &mut [u8], continuation: &mut bool) {
    for slot in block.chunks_exact_mut(8) {
        let high = *continuation && slot[..4] == [0; 4];
        *continuation =
            !*continuation && slot[0] == ebpf::LD_DW_IMM && matches!(slot[1] >> 4, 1 | 2);
        if high || *continuation {
            slot[4..].fill(0);
        }
    }
}

pub(super) fn tag(bytes: &[u8]) -> [u8; 8] {
    let mut state = sha1::INITIAL_STATE;
    let mut continuation = false;
    let (blocks, tail) = bytes.as_chunks::<64>();
    for input in blocks {
        let mut block = *input;
        normalize_maps(&mut block, &mut continuation);
        sha1::compress(&mut state, &block);
    }

    let mut block = [0u8; 64];
    block[..tail.len()].copy_from_slice(tail);
    normalize_maps(&mut block[..tail.len()], &mut continuation);
    block[tail.len()] = 0x80;
    if tail.len() >= 56 {
        sha1::compress(&mut state, &block);
        block.fill(0);
    }
    block[56..].copy_from_slice(&(bytes.len() as u64).wrapping_mul(8).to_be_bytes());
    sha1::compress(&mut state, &block);

    let mut result = [0u8; 8];
    result[..4].copy_from_slice(&state[0].to_be_bytes());
    result[4..].copy_from_slice(&state[1].to_be_bytes());
    result
}

#[cfg(test)]
mod tests {
    use super::tag;

    #[test]
    fn sha1_prefix_vectors() {
        assert_eq!(tag(b""), [0xda, 0x39, 0xa3, 0xee, 0x5e, 0x6b, 0x4b, 0x0d]);
        assert_eq!(
            tag(b"abc"),
            [0xa9, 0x99, 0x3e, 0x36, 0x47, 0x06, 0x81, 0x6a]
        );
    }

    #[test]
    fn map_relocation_does_not_change_tag() {
        let mut first = [0u8; 16];
        first[0] = rbpf::ebpf::LD_DW_IMM;
        first[1] = 1 << 4; // BPF_PSEUDO_MAP_FD
        first[4..8].copy_from_slice(&5u32.to_le_bytes());
        let mut second = first;
        second[4..8].copy_from_slice(&23u32.to_le_bytes());
        second[12..16].copy_from_slice(&41u32.to_le_bytes());
        assert_eq!(tag(&first), tag(&second));
    }

    #[test]
    fn map_value_pair_straddles_blocks() {
        let mut bytes = [0u8; 72];
        bytes[52] = 3;
        bytes[56] = rbpf::ebpf::LD_DW_IMM;
        bytes[57] = 0x21; // BPF_PSEUDO_MAP_VALUE, destination R1.
        bytes[60] = 5;
        bytes[68] = 8;
        assert_eq!(
            tag(&bytes),
            [0x56, 0xbf, 0x82, 0x22, 0x81, 0xff, 0x61, 0x17]
        );
        assert_eq!(
            tag(&bytes[..56]),
            [0x7c, 0x3d, 0x62, 0x59, 0x8e, 0xd9, 0x78, 0x21]
        );
    }
}
