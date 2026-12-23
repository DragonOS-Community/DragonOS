//! Fixed-offset stack access under the strict initialization policy.

use super::{imm, off, Budget, ErrorKind, Reg, Slot, State};
use alloc::vec::Vec;
use core::mem::size_of;

const STACK_SIZE: i32 = 512;
const SLOT_BYTES: usize = 8;
const SLOTS: usize = STACK_SIZE as usize / SLOT_BYTES;

#[derive(Clone, Copy)]
struct Spill {
    slot: usize,
    value: Reg,
}

pub(super) struct Stack {
    // Bit i denotes an initialized scalar byte. Pointer bytes never set bits.
    initialized: [u8; SLOTS],
    // A join may lose the exact pointer but still forbid partial overwrites.
    pointers: u64,
    zeros: u64,
    spills: Vec<Spill>,
}

struct Access {
    slot: usize,
    mask: u8,
}

impl Access {
    fn new(base: Reg, insn: &Slot, budget: &mut Budget) -> Result<Self, ErrorKind> {
        let frame = match base {
            Reg::Frame(frame) => frame,
            Reg::Context => return Err(ErrorKind::Unsupported),
            _ => return Err(ErrorKind::AccessDenied),
        };
        let offset = i32::from(frame) + i32::from(off(insn));
        let width = [4, 2, 1, 8][usize::from((insn[0] >> 3) & 3)];
        if offset < -STACK_SIZE || offset + width > 0 || offset % width != 0 {
            return Err(ErrorKind::AccessDenied);
        }
        // Natural alignment ensures a single access never spans two slots.
        let distance = (-offset) as usize;
        let depth = distance.next_multiple_of(SLOT_BYTES);
        budget.stats.stack_depth = budget.stats.stack_depth.max(depth);
        Ok(Self {
            slot: depth / SLOT_BYTES - 1,
            mask: (((1u16 << width) - 1) << (depth - distance)) as u8,
        })
    }
}

impl Stack {
    pub(super) fn new() -> Self {
        Self {
            initialized: [0; SLOTS],
            pointers: 0,
            zeros: 0,
            spills: Vec::new(),
        }
    }

    pub(super) fn try_fork(&self, budget: &mut Budget) -> Result<Self, ErrorKind> {
        let mut spills = Vec::new();
        if !self.spills.is_empty() {
            budget.grow::<Spill>(0, self.spills.len())?;
            spills
                .try_reserve_exact(self.spills.len())
                .map_err(|_| ErrorKind::Allocation)?;
            spills.extend_from_slice(&self.spills);
        }
        Ok(Self { spills, ..*self })
    }

    pub(super) fn release(self, budget: &mut Budget) {
        budget.live -= self.spills.capacity() * size_of::<Spill>();
    }

    pub(super) fn join(&mut self, other: &Self) {
        for (left, right) in self.initialized.iter_mut().zip(&other.initialized) {
            *left &= *right;
        }
        self.pointers |= other.pointers;
        self.zeros &= other.zeros;
        self.spills
            .retain(|spill| other.spill(spill.slot) == Some(spill.value));
    }

    fn spill(&self, slot: usize) -> Option<Reg> {
        self.spills
            .binary_search_by_key(&slot, |s| s.slot)
            .ok()
            .map(|i| self.spills[i].value)
    }

    fn load(&self, Access { slot, mask }: Access) -> Result<Reg, ErrorKind> {
        if self.zeros & (1 << slot) != 0 {
            return Ok(Reg::Scalar(Some(0)));
        }
        if mask == u8::MAX {
            if let Some(value) = self.spill(slot) {
                return Ok(value);
            }
        }
        if self.initialized[slot] & mask != mask {
            return Err(ErrorKind::AccessDenied);
        }
        Ok(Reg::Scalar(None))
    }

    fn store(
        &mut self,
        Access { slot, mask }: Access,
        value: Reg,
        budget: &mut Budget,
    ) -> Result<(), ErrorKind> {
        let pointer = !matches!(value, Reg::Scalar(_));
        let bit = 1u64 << slot;
        if mask != u8::MAX && (pointer || self.pointers & bit != 0) {
            return Err(ErrorKind::AccessDenied);
        }
        self.pointers &= !bit;
        self.zeros &= !bit;
        if pointer {
            self.pointers |= bit;
            self.initialized[slot] = 0;
        } else {
            self.initialized[slot] |= mask;
            if mask == u8::MAX && value == Reg::Scalar(Some(0)) {
                self.zeros |= bit;
            }
        }
        // Common zero fills and unknown scalars need no spill allocation.
        let save = mask == u8::MAX && !matches!(value, Reg::Scalar(None | Some(0)));
        match self.spills.binary_search_by_key(&slot, |s| s.slot) {
            Ok(i) if save => self.spills[i].value = value,
            Ok(i) => {
                self.spills.remove(i);
            }
            Err(i) if save => {
                let cap = self.spills.capacity();
                if cap == self.spills.len() {
                    let extra = cap.max(1).min(SLOTS - cap);
                    budget.grow::<Spill>(cap, extra)?;
                    self.spills
                        .try_reserve_exact(extra)
                        .map_err(|_| ErrorKind::Allocation)?;
                }
                self.spills.insert(i, Spill { slot, value });
            }
            Err(_) => {}
        }
        Ok(())
    }
}

impl State {
    pub(super) fn memory(&mut self, insn: &Slot, budget: &mut Budget) -> Result<(), ErrorKind> {
        let src = usize::from(insn[1] >> 4);
        let dst = usize::from(insn[1] & 15);
        match insn[0] & 7 {
            crate::BPF_LDX => {
                let base = self.read(src)?;
                let dest = Self::destination(&mut self.regs, dst)?;
                let access = Access::new(base, insn, budget)?;
                *dest = self.stack.load(access)?;
                Ok(())
            }
            2 | 3 if insn[0] & crate::BPF_MODE_MASK == crate::BPF_MEM => {
                let value = match insn[0] & 7 {
                    2 if src == 0 => Reg::Scalar(Some(imm(insn) as u64)),
                    3 if imm(insn) == 0 => self.read(src)?,
                    _ => return Err(ErrorKind::InvalidEncoding),
                };
                let access = Access::new(self.read(dst)?, insn, budget)?;
                self.stack.store(access, value, budget)
            }
            _ => Err(ErrorKind::Unsupported),
        }
    }
}

impl Reg {
    pub(super) fn add_frame(frame: i16, delta: Option<u64>) -> Result<Self, ErrorKind> {
        let delta = delta.ok_or(ErrorKind::Unsupported)? as i64;
        let offset = i64::from(frame)
            .checked_add(delta)
            .ok_or(ErrorKind::AccessDenied)?;
        if !(-i64::from(STACK_SIZE)..0).contains(&offset) {
            return Err(ErrorKind::AccessDenied);
        }
        Ok(Self::Frame(offset as i16))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{analyze_scalar, VerifyError};

    const EXIT: Slot = [0x95, 0, 0, 0, 0, 0, 0, 0];
    const ZERO: Slot = [0xb7, 0, 0, 0, 0, 0, 0, 0];
    const NEG: Slot = [0x87, 0, 0, 0, 0, 0, 0, 0];
    const SPILL: Slot = [0x7b, 0x1a, 0xf8, 0xff, 0, 0, 0, 0];
    const CLEAR: Slot = [0x7a, 0xa, 0xf8, 0xff, 0, 0, 0, 0];
    const LOAD: Slot = [0x79, 0xa0, 0xf8, 0xff, 0, 0, 0, 0];
    const WORD: Slot = [0x62, 0xa, 0xfc, 0xff, 0, 0, 0, 0];

    fn denied(program: &[Slot], pc: usize) {
        assert_eq!(
            analyze_scalar(program.as_flattened(), 1024),
            Err(VerifyError {
                pc,
                kind: ErrorKind::AccessDenied
            })
        );
    }

    #[test]
    fn load_checks_registers_before_memory() {
        let mut load = LOAD;
        load[1] = 0xab;
        assert_eq!(
            analyze_scalar([load, EXIT].as_flattened(), 0)
                .unwrap_err()
                .kind,
            ErrorKind::InvalidEncoding
        );
        load[1] = 0x2b;
        denied(&[load, EXIT], 0);
    }

    #[test]
    fn stack_byte_range_and_alignment() {
        let last = [0x72, 0xa, 0, 0xfe, 0, 0, 0, 0];
        let read = [0x71, 0xa0, 0, 0xfe, 0, 0, 0, 0];
        assert_eq!(
            analyze_scalar([last, read, EXIT].as_flattened(), 0)
                .unwrap()
                .stack_depth,
            512
        );
        for offset in [-513i16, 0] {
            let mut bad = last;
            bad[2..4].copy_from_slice(&offset.to_le_bytes());
            denied(&[bad, ZERO, EXIT], 0);
        }
        let low = [0x62, 0xa, 0xf8, 0xff, 0, 0, 0, 0];
        denied(&[WORD, LOAD, EXIT], 1);
        assert_eq!(
            analyze_scalar([low, WORD, LOAD, EXIT].as_flattened(), 0)
                .unwrap()
                .stack_depth,
            8
        );
        let misaligned = [0x79, 0xa0, 0xfc, 0xff, 0, 0, 0, 0];
        denied(&[CLEAR, misaligned, EXIT], 1);
    }

    #[test]
    fn restored_frame_keeps_its_offset() {
        let copy = [0xbf, 0xa1, 0, 0, 0, 0, 0, 0];
        let add = [0x07, 1, 0, 0, 0xf0, 0xff, 0xff, 0xff];
        let sub = [0x17, 1, 0, 0, 16, 0, 0, 0];
        let restore = [0x79, 0xa2, 0xf8, 0xff, 0, 0, 0, 0];
        let write = [0x7a, 2, 0, 0, 0, 0, 0, 0];
        let read = [0x79, 0xa0, 0xf0, 0xff, 0, 0, 0, 0];
        let program = [copy, add, SPILL, restore, write, read, EXIT];
        let stats = analyze_scalar(program.as_flattened(), size_of::<Spill>()).unwrap();
        assert_eq!(stats.stack_depth, 16);
        denied(&[copy, sub, ZERO, EXIT], 1);
        denied(&[SPILL, WORD, ZERO, EXIT], 1);
        denied(&[SPILL, LOAD, EXIT], 2);
        analyze_scalar(
            [SPILL, CLEAR, LOAD, EXIT].as_flattened(),
            size_of::<Spill>(),
        )
        .unwrap();
    }

    #[test]
    fn joins_intersect_initialized_bytes_and_spill_identity() {
        let skip = [0x15, 0, 1, 0, 0, 0, 0, 0];
        denied(&[ZERO, NEG, skip, CLEAR, LOAD, EXIT], 4);
        denied(&[ZERO, NEG, SPILL, skip, CLEAR, LOAD, EXIT], 5);
        denied(&[ZERO, NEG, SPILL, skip, CLEAR, WORD, EXIT], 5);
    }

    #[test]
    fn scalar_reload_and_spill_growth() {
        let one = [0x7a, 0xa, 0xf0, 0xff, 1, 0, 0, 0];
        let load = [0x79, 0xa0, 0xf0, 0xff, 0, 0, 0, 0];
        let skip = [0x15, 0, 1, 0, 1, 0, 0, 0];
        // The full-width reload preserves the constant and skips ZERO.
        let program = [SPILL, one, load, skip, ZERO, EXIT];
        let peak = 3 * size_of::<Spill>();
        let stats = analyze_scalar(program.as_flattened(), peak).unwrap();
        assert_eq!(stats.peak_heap_bytes, peak);
        assert_eq!(stats.processed, program.len() - 1);
        assert_eq!(
            analyze_scalar(program.as_flattened(), peak - 1),
            Err(VerifyError {
                pc: 1,
                kind: ErrorKind::Budget
            })
        );
    }

    #[test]
    fn fork_charges_only_live_spills_and_reuses_targets() {
        let skip = [0x15, 0, 1, 0, 0, 0, 0, 0];
        let first = [0x15, 0, 2, 0, 1, 0, 0, 0];
        let program = [
            ZERO, NEG, SPILL, first, skip, ZERO, skip, ZERO, CLEAR, LOAD, EXIT,
        ];
        let peak = size_of::<(usize, State)>() + 2 * size_of::<Spill>();
        assert_eq!(
            analyze_scalar(program.as_flattened(), peak)
                .unwrap()
                .peak_heap_bytes,
            peak
        );
        assert_eq!(
            analyze_scalar(program.as_flattened(), peak - 1),
            Err(VerifyError {
                pc: 3,
                kind: ErrorKind::Budget
            })
        );
    }
}
