//! Forward control flow. Structural reachability is independent of the
//! register values used for branch pruning during abstract execution.

use super::{ErrorKind, VerifyError, INSN_SIZE, LD_DW_IMM_OPC};
use alloc::vec::Vec;

pub(super) type Slot = [u8; INSN_SIZE];

pub(super) fn imm(slot: &Slot) -> i32 {
    i32::from_le_bytes([slot[4], slot[5], slot[6], slot[7]])
}

pub(super) fn off(slot: &Slot) -> i16 {
    i16::from_le_bytes([slot[2], slot[3]])
}

pub(super) fn target(pc: usize, slot: &Slot) -> Result<usize, ErrorKind> {
    let delta = if slot[0] == 0x06 {
        imm(slot)
    } else {
        i32::from(off(slot))
    };
    let to = (pc + 1)
        .checked_add_signed(delta as isize)
        .ok_or(ErrorKind::InvalidTarget)?;
    if to <= pc {
        return Err(ErrorKind::Unsupported);
    }
    Ok(to)
}

/// One bit per input slot only for programs with branch targets. The bitmap
/// is dropped before any register snapshots are allocated.
pub(super) fn check(slots: &[Slot], budget: usize, peak: &mut usize) -> Result<(), VerifyError> {
    let mut incoming = Vec::<u8>::new();
    let mut falls_through = true;
    let mut pc = 0;
    while pc < slots.len() {
        let slot = &slots[pc];
        let code = slot[0];
        let fail = |kind| VerifyError { pc, kind };
        if !falls_through && (incoming.is_empty() || incoming[pc / 8] & (1 << (pc % 8)) == 0) {
            return Err(fail(ErrorKind::Unreachable));
        }
        falls_through = true;
        if matches!(code & 7, 5 | 6) {
            match code & 0xf0 {
                0x90 => falls_through = false,
                0x80 => {
                    if slot[1] >> 4 != 0 {
                        return Err(fail(ErrorKind::Unsupported));
                    }
                }
                op => {
                    let to = target(pc, slot).map_err(fail)?;
                    // A valid continuation slot has opcode zero, never a
                    // standalone opcode in the instruction table.
                    if slots.get(to).is_none_or(|s| s[0] == 0) {
                        return Err(fail(ErrorKind::InvalidTarget));
                    }
                    if incoming.is_empty() {
                        let bytes = slots.len().div_ceil(8);
                        if bytes > budget {
                            return Err(fail(ErrorKind::Budget));
                        }
                        incoming
                            .try_reserve_exact(bytes)
                            .map_err(|_| fail(ErrorKind::Allocation))?;
                        *peak = incoming.capacity();
                        incoming.resize(bytes, 0);
                    }
                    incoming[to / 8] |= 1 << (to % 8);
                    falls_through = op != 0;
                }
            }
        }
        let width = if code == LD_DW_IMM_OPC { 2 } else { 1 };
        if pc + width > slots.len() || (falls_through && pc + width == slots.len()) {
            return Err(fail(ErrorKind::InvalidTarget));
        }
        pc += width;
    }
    Ok(())
}
