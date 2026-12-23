//! Fixed-offset stack access under the strict initialization policy.

use super::{trace::Buffer, Branch, Budget, ErrorKind, Reg};
use alloc::vec::Vec;
use core::mem::size_of;

pub(super) const STACK_SIZE: i32 = 512;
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

pub(super) struct Access {
    slot: usize,
    mask: u8,
}

impl Access {
    pub(super) fn new(
        frame: i16,
        off: i16,
        width: i32,
        budget: &mut Budget,
    ) -> Result<Self, ErrorKind> {
        let offset = i32::from(frame) + i32::from(off);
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

    pub(super) fn join(&mut self, other: &Self, edge: Branch) {
        let mut zeros = other.zeros;
        let mut projected;
        let initialized = if let Branch::Null(from) = edge {
            projected = other.initialized;
            for spill in &other.spills {
                if spill.value == from {
                    projected[spill.slot] = u8::MAX;
                    zeros |= 1 << spill.slot;
                }
            }
            &projected
        } else {
            &other.initialized
        };
        for (left, right) in self.initialized.iter_mut().zip(initialized) {
            *left &= *right;
        }
        self.pointers |= other.pointers & !zeros;
        self.zeros &= zeros;
        self.spills
            .retain(|spill| other.spill(spill.slot).map(|v| edge.value(v)) == Some(spill.value));
    }

    // Refine or invalidate aliases held in whole-register spills.
    pub(super) fn replace(&mut self, from: Reg, to: Reg) {
        self.spills.retain_mut(|spill| {
            if spill.value != from {
                return true;
            }
            if to == Reg::Scalar(Some(0)) {
                let bit = 1u64 << spill.slot;
                self.pointers &= !bit;
                self.zeros |= bit;
                self.initialized[spill.slot] = u8::MAX;
                return false;
            }
            spill.value = to;
            to != Reg::Uninit
        });
    }

    // Helper buffers can cross slots and need not be naturally aligned.
    pub(super) fn buffer(
        &mut self,
        frame: i16,
        size: u32,
        mode: Buffer,
        budget: &mut Budget,
    ) -> Result<(), ErrorKind> {
        let depth = usize::from(frame.unsigned_abs());
        if size as usize > depth {
            return Err(ErrorKind::AccessDenied);
        }
        if size == 0 {
            return Ok(());
        }
        budget.stats.stack_depth = budget
            .stats
            .stack_depth
            .max(depth.next_multiple_of(SLOT_BYTES));
        let end = depth - size as usize;
        let mut distance = depth;
        while distance > end {
            let slot = (distance - 1) / SLOT_BYTES;
            let low = (slot + 1) * SLOT_BYTES - distance;
            let count = (distance - end).min(SLOT_BYTES - low);
            let mask = (((1u16 << count) - 1) << low) as u8;
            if mode == Buffer::Read {
                if self.initialized[slot] & mask != mask {
                    return Err(ErrorKind::AccessDenied);
                }
            } else {
                let bit = 1u64 << slot;
                if self.pointers & bit != 0 {
                    return Err(ErrorKind::AccessDenied);
                }
                self.zeros &= !bit;
                // A short string only guarantees the first byte was written.
                if mode == Buffer::Write {
                    self.initialized[slot] |= mask;
                } else if distance == depth {
                    self.initialized[slot] |= 1 << low;
                }
            }
            distance -= count;
        }
        if mode != Buffer::Read {
            self.spills.retain(|spill| {
                spill.slot < end / SLOT_BYTES || spill.slot > (depth - 1) / SLOT_BYTES
            });
        }
        Ok(())
    }

    fn spill(&self, slot: usize) -> Option<Reg> {
        self.spills
            .binary_search_by_key(&slot, |s| s.slot)
            .ok()
            .map(|i| self.spills[i].value)
    }

    pub(super) fn load(&self, Access { slot, mask }: Access) -> Result<Reg, ErrorKind> {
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

    pub(super) fn store(
        &mut self,
        Access { slot, mask }: Access,
        value: Reg,
        budget: &mut Budget,
    ) -> Result<(), ErrorKind> {
        let pointer = !matches!(value, Reg::Scalar(_) | Reg::Bounded(_));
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
        // Keep bounds in registers only. Spilled nonconstant scalars need no allocation.
        let save =
            mask == u8::MAX && !matches!(value, Reg::Scalar(None | Some(0)) | Reg::Bounded(_));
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
    use crate::{analysis::State, analyze_scalar, flow::Slot, VerifyError};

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
