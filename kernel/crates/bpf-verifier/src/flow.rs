//! Control flow and leaf function boundaries. Structural reachability is independent of the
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
    forward_target(pc, delta)
}

pub(super) fn call_target(pc: usize, slot: &Slot) -> Result<usize, ErrorKind> {
    forward_target(pc, imm(slot))
}

fn forward_target(pc: usize, delta: i32) -> Result<usize, ErrorKind> {
    let to = (pc + 1)
        .checked_add_signed(delta as isize)
        .ok_or(ErrorKind::InvalidTarget)?;
    if to <= pc {
        return Err(ErrorKind::Unsupported);
    }
    Ok(to)
}

// A straight-line leaf body may repeat if its final ADD64 increments
// the counter and no other instruction changes the counter or bound.
// Accepted bodies are disjoint, so this structural scan stays linear.
fn check_repeat(slots: &[Slot], start: usize, pc: usize) -> Result<(), ErrorKind> {
    let jump = &slots[pc];
    let bound = jump[1] & 15;
    let counter = jump[1] >> 4;
    let to = (pc + 1)
        .checked_add_signed(off(jump) as isize)
        .ok_or(ErrorKind::InvalidTarget)?;
    if to < start || to >= pc || slots[to][0] == 0 {
        return Err(ErrorKind::InvalidTarget);
    }
    if bound == counter || slots[pc - 1] != [0x07, counter, 0, 0, 1, 0, 0, 0] {
        return Err(ErrorKind::Unsupported);
    }
    for slot in &slots[to..pc - 1] {
        let dst = slot[1] & 15;
        match slot[0] & 7 {
            2 | 3 if slot[0] & 0xe0 == 0x60 => {}
            1 | 4 | 7 if dst != counter && dst != bound => {}
            _ => return Err(ErrorKind::Unsupported),
        }
    }
    Ok(())
}

// Linux BPF_MAX_SUBPROGS includes the main program at PC zero.
const MAX_LEAVES: usize = 255;

fn leaf_entries(slots: &[Slot], budget: usize, peak: &mut usize) -> Result<Vec<u32>, VerifyError> {
    let mut entries = Vec::new();
    for (pc, slot) in slots.iter().enumerate() {
        if slot[0] != 0x85 || slot[1] >> 4 != 1 {
            continue;
        }
        let fail = |kind| VerifyError { pc, kind };
        if slot[1] != 0x10 || off(slot) != 0 {
            return Err(fail(ErrorKind::InvalidEncoding));
        }
        let to = call_target(pc, slot).map_err(fail)?;
        if slots.get(to).is_none_or(|s| s[0] == 0) {
            return Err(fail(ErrorKind::InvalidTarget));
        }
        let to = u32::try_from(to).map_err(|_| fail(ErrorKind::InvalidTarget))?;
        let Err(pos) = entries.binary_search(&to) else {
            continue;
        };
        let cap = entries.capacity();
        if entries.len() == cap {
            // Both buffers may be live during growth.
            let next = (cap * 2).clamp(1, MAX_LEAVES);
            let bytes = (cap + next) * size_of::<u32>();
            if cap == MAX_LEAVES || bytes > budget {
                return Err(fail(ErrorKind::Budget));
            }
            entries
                .try_reserve_exact(next - cap)
                .map_err(|_| fail(ErrorKind::Allocation))?;
            *peak = (*peak).max(bytes);
        }
        entries.insert(pos, to);
    }
    Ok(entries)
}

/// One bit per input slot only for programs with branch targets. The bitmap
/// is dropped before any register snapshots are allocated.
pub(super) fn check(
    slots: &[Slot],
    budget: usize,
    peak: &mut usize,
    tracing: bool,
    has_calls: bool,
) -> Result<(), VerifyError> {
    let entries = if tracing && has_calls {
        leaf_entries(slots, budget, peak)?
    } else {
        Vec::new()
    };
    let table_bytes = entries.capacity() * size_of::<u32>();
    let mut ends = entries.iter().map(|&pc| pc as usize);
    let mut end = ends.next().unwrap_or(slots.len());
    let mut in_leaf = false;
    let mut start = 0;
    let mut incoming = Vec::<u8>::new();
    let mut falls_through = true;
    let mut pc = 0;
    while pc < slots.len() {
        if pc == end {
            in_leaf = true;
            start = pc;
            end = ends.next().unwrap_or(slots.len());
            falls_through = true;
        }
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
                    let src = slot[1] >> 4;
                    if in_leaf || !(src == 0 || (src == 1 && !entries.is_empty())) {
                        return Err(fail(ErrorKind::Unsupported));
                    }
                }
                0x20 if in_leaf && code == 0x2d && off(slot) < 0 => {
                    check_repeat(slots, start, pc).map_err(fail)?;
                }
                op => {
                    let to = target(pc, slot).map_err(fail)?;
                    // A valid continuation slot has opcode zero, never a
                    // standalone opcode in the instruction table.
                    if to >= end || slots[to][0] == 0 {
                        return Err(fail(ErrorKind::InvalidTarget));
                    }
                    if incoming.is_empty() {
                        let bytes = slots.len().div_ceil(8);
                        if table_bytes + bytes > budget {
                            return Err(fail(ErrorKind::Budget));
                        }
                        incoming
                            .try_reserve_exact(bytes)
                            .map_err(|_| fail(ErrorKind::Allocation))?;
                        *peak = (*peak).max(table_bytes + incoming.capacity());
                        incoming.resize(bytes, 0);
                    }
                    incoming[to / 8] |= 1 << (to % 8);
                    falls_through = op != 0;
                }
            }
        }
        let width = if code == LD_DW_IMM_OPC { 2 } else { 1 };
        if pc + width > end || (falls_through && pc + width == end) {
            return Err(fail(ErrorKind::InvalidTarget));
        }
        pc += width;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    const EXIT: Slot = [0x95, 0, 0, 0, 0, 0, 0, 0];
    const WIDE: Slot = [0x18, 0, 0, 0, 0, 0, 0, 0];
    const CALL: Slot = [0x85, 0x10, 0, 0, 1, 0, 0, 0];

    #[test]
    fn leaf_boundaries_report_the_source_slot() {
        use ErrorKind::*;
        let jump = [5, 0, 1, 0, 0, 0, 0, 0];
        let mut past_wide = CALL;
        past_wide[4] = 2;
        let mut reserved = CALL;
        reserved[2] = 1;
        for (slots, pc, kind) in [
            (&[CALL, EXIT][..], 0, InvalidTarget),
            (&[CALL, WIDE, [0; 8], EXIT][..], 0, InvalidTarget),
            (&[past_wide, WIDE, [0; 8], EXIT][..], 1, InvalidTarget),
            (&[reserved, EXIT, EXIT][..], 0, InvalidEncoding),
            (&[CALL, jump, EXIT, EXIT][..], 1, InvalidTarget),
            (&[CALL, EXIT, CALL, EXIT, EXIT][..], 2, Unsupported),
            (
                &[CALL, EXIT, [0x85, 0, 0, 0, 5, 0, 0, 0], EXIT][..],
                2,
                Unsupported,
            ),
        ] {
            assert_eq!(
                check(slots, 64, &mut 0, true, true),
                Err(VerifyError { pc, kind })
            );
        }
    }

    #[test]
    fn leaf_entries_share_the_branch_bitmap_budget() {
        // Both calls target slot 4. The single entry stays live with the bitmap.
        let mut first = CALL;
        first[4] = 3;
        let branch = [0x15, 0, 1, 0, 0, 0, 0, 0];
        let slots = [first, branch, CALL, EXIT, EXIT];
        let mut peak = 0;
        check(&slots, 5, &mut peak, true, true).unwrap();
        assert_eq!(peak, 5);
        assert_eq!(
            check(&slots, 4, &mut 0, true, true),
            Err(VerifyError {
                pc: 1,
                kind: ErrorKind::Budget
            })
        );
    }
}
