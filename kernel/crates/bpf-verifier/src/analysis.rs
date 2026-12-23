//! Register and stack propagation for forward-only programs.
//! This layer does not authorize execution or resolve host resources.

mod stack;
use crate::flow::{self, imm, off, Slot};
use crate::{alu, check_slot, decode_ld_dw_imm, LdDwImm, INSN_SIZE, LD_DW_IMM_OPC};
use alloc::collections::VecDeque;
use core::mem::size_of;
use stack::Stack;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ErrorKind {
    InvalidEncoding,
    InvalidTarget,
    Unreachable,
    AccessDenied,
    Unsupported,
    Budget,
    Allocation,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct VerifyError {
    pub pc: usize,
    pub kind: ErrorKind,
}

#[derive(Default, Debug, Eq, PartialEq)]
pub struct Stats {
    pub processed: usize,
    pub peak_pending: usize,
    pub peak_heap_bytes: usize,
    /// Deepest stack access on any feasible path, rounded up to eight bytes.
    pub stack_depth: usize,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Reg {
    Uninit,
    Context,
    Frame(i16),
    Scalar(Option<u64>),
}

impl Reg {
    fn scalar(self) -> Result<Option<u64>, ErrorKind> {
        match self {
            Self::Scalar(n) => Ok(n),
            _ => Err(ErrorKind::AccessDenied),
        }
    }
}

struct Budget {
    limit: usize,
    live: usize,
    stats: Stats,
}

impl Budget {
    // Count both buffers until the old allocation can be released. Allocation
    // failure aborts the analysis, so no rollback is required.
    fn grow<T>(&mut self, capacity: usize, additional: usize) -> Result<(), ErrorKind> {
        let bytes = (capacity + additional) * size_of::<T>();
        if bytes > self.limit - self.live {
            return Err(ErrorKind::Budget);
        }
        self.stats.peak_heap_bytes = self.stats.peak_heap_bytes.max(self.live + bytes);
        self.live += additional * size_of::<T>();
        Ok(())
    }
}

struct State {
    regs: [Reg; 11],
    stack: Stack,
}

impl State {
    fn initial() -> Self {
        let mut regs = [Reg::Uninit; 11];
        regs[1] = Reg::Context;
        regs[10] = Reg::Frame(0);
        Self {
            regs,
            stack: Stack::new(),
        }
    }

    fn join(&mut self, other: &Self) {
        self.stack.join(&other.stack);
        for (dst, src) in self.regs.iter_mut().zip(&other.regs) {
            if dst != src {
                *dst = match (*dst, *src) {
                    (Reg::Scalar(_), Reg::Scalar(_)) => Reg::Scalar(None),
                    _ => Reg::Uninit,
                };
            }
        }
    }

    fn read(&self, reg: usize) -> Result<Reg, ErrorKind> {
        match self.regs.get(reg) {
            None => Err(ErrorKind::InvalidEncoding),
            Some(Reg::Uninit) => Err(ErrorKind::AccessDenied),
            Some(value) => Ok(*value),
        }
    }

    fn destination(regs: &mut [Reg; 11], reg: usize) -> Result<&mut Reg, ErrorKind> {
        if reg == 10 {
            return Err(ErrorKind::AccessDenied);
        }
        regs.get_mut(reg).ok_or(ErrorKind::InvalidEncoding)
    }

    fn write(&mut self, reg: usize, value: Reg) -> Result<(), ErrorKind> {
        *Self::destination(&mut self.regs, reg)? = value;
        Ok(())
    }

    fn source(&self, slot: &Slot) -> Result<Reg, ErrorKind> {
        let src = usize::from(slot[1] >> 4);
        if slot[0] & 8 != 0 && slot[0] != 0xdc {
            if imm(slot) != 0 {
                return Err(ErrorKind::InvalidEncoding);
            }
            self.read(src)
        } else if src != 0 {
            Err(ErrorKind::InvalidEncoding)
        } else {
            Ok(Reg::Scalar(Some(imm(slot) as u64)))
        }
    }

    fn arithmetic(&mut self, slot: &Slot) -> Result<(), ErrorKind> {
        let code = slot[0];
        let dst = usize::from(slot[1] & 15);
        let rhs = self.source(slot)?;
        if code == 0xbf && off(slot) == 0 {
            return self.write(dst, rhs);
        }
        let lhs = if code & 0xf0 == 0xb0 {
            None
        } else {
            let lhs = self.read(dst)?;
            if matches!(code, 0x07 | 0x0f) && off(slot) == 0 {
                match (lhs, rhs) {
                    (Reg::Frame(frame), Reg::Scalar(delta))
                    | (Reg::Scalar(delta), Reg::Frame(frame)) => {
                        return self.write(dst, Reg::add_frame(frame, delta)?);
                    }
                    _ => {}
                }
            }
            lhs.scalar()?
        };
        let result = alu::eval(code, off(slot), lhs, rhs.scalar()?)?;
        // Linux check_alu_op uses DST_OP for NEG and END, dropping the
        // constant even when the source value was known.
        let known = if matches!(code & 0xf0, 0x80 | 0xd0) {
            None
        } else {
            result
        };
        self.write(dst, Reg::Scalar(known))
    }
}

/// Keep at most one state per target, greatest PC first. Forward traversal
/// consumes the last element, so taking a pending state never shifts entries.
#[derive(Default)]
struct Pending(VecDeque<(usize, State)>);

impl Pending {
    // Coalesce equal targets before reserving storage or copying any spills.
    fn prepare(
        &mut self,
        pc: usize,
        state: &State,
        budget: &mut Budget,
    ) -> Result<Option<usize>, ErrorKind> {
        let pos = match self.0.binary_search_by(|(key, _)| pc.cmp(key)) {
            Ok(i) => {
                self.0[i].1.join(state);
                return Ok(None);
            }
            Err(i) => i,
        };
        let capacity = self.0.capacity();
        if capacity == self.0.len() {
            let additional = capacity.max(1);
            budget.grow::<(usize, State)>(capacity, additional)?;
            self.0
                .try_reserve_exact(additional)
                .map_err(|_| ErrorKind::Allocation)?;
        }
        budget.stats.peak_pending = budget.stats.peak_pending.max(self.0.len() + 1);
        Ok(Some(pos))
    }
}

enum Step {
    Next,
    Jump(usize),
    Fork(usize),
    Exit,
}

impl State {
    fn step(&mut self, slots: &[Slot], pc: usize, budget: &mut Budget) -> Result<Step, ErrorKind> {
        let s = &slots[pc];
        let code = s[0];
        let dst = usize::from(s[1] & 15);
        match code {
            LD_DW_IMM_OPC => {
                if s[1] >> 4 != 0 {
                    return Err(ErrorKind::Unsupported);
                }
                let value = u64::from(imm(s) as u32) | ((imm(&slots[pc + 1]) as u64) << 32);
                self.write(dst, Reg::Scalar(Some(value)))?;
            }
            0x95 => {
                if s[1] != 0 || imm(s) != 0 {
                    return Err(ErrorKind::InvalidEncoding);
                }
                self.read(0)?.scalar()?;
                return Ok(Step::Exit);
            }
            0x85 => return Err(ErrorKind::Unsupported),
            _ if matches!(code & 7, 1..=3) => self.memory(s, budget)?,
            _ if matches!(code & 7, 4 | 7) => self.arithmetic(s)?,
            _ if matches!(code & 7, 5 | 6) => {
                let take = if matches!(code, 0x05 | 0x06) {
                    if s[1] != 0 || (code == 5 && imm(s) != 0) || (code == 6 && off(s) != 0) {
                        return Err(ErrorKind::InvalidEncoding);
                    }
                    Some(true)
                } else {
                    alu::compare(code, self.read(dst)?.scalar()?, self.source(s)?.scalar()?)?
                };
                return Ok(match take {
                    Some(false) => Step::Next,
                    Some(true) => Step::Jump(flow::target(pc, s)?),
                    None => Step::Fork(flow::target(pc, s)?),
                });
            }
            _ => return Err(ErrorKind::Unsupported),
        }
        Ok(Step::Next)
    }
}

/// Analyze a standalone scalar program with fixed-offset stack access.
/// This always requires initialized stack bytes, even for callers that Linux
/// would grant allow_uninit_stack. Full-width scalar spills preserve constants
/// as for a BPF-capable caller. Host resources need a typed environment.
pub fn analyze_scalar(bytes: &[u8], heap_limit: usize) -> Result<Stats, VerifyError> {
    let (slots, rest) = bytes.as_chunks::<INSN_SIZE>();
    if slots.is_empty() || !rest.is_empty() {
        return Err(VerifyError {
            pc: slots.len(),
            kind: ErrorKind::InvalidEncoding,
        });
    }
    let mut pc = 0;
    while pc < slots.len() {
        let invalid = |_| VerifyError {
            pc,
            kind: ErrorKind::InvalidEncoding,
        };
        if check_slot(bytes, pc).map_err(invalid)? {
            if !matches!(
                decode_ld_dw_imm(bytes, pc).map_err(invalid)?,
                LdDwImm::Imm64
            ) {
                return Err(VerifyError {
                    pc,
                    kind: ErrorKind::Unsupported,
                });
            }
            pc += 2;
        } else {
            pc += 1;
        }
    }
    let mut budget = Budget {
        limit: heap_limit,
        live: 0,
        stats: Stats {
            peak_heap_bytes: flow::check(slots, heap_limit)?,
            ..Stats::default()
        },
    };
    let mut pending = Pending::default();
    let mut current = State::initial();
    pc = 0;
    loop {
        if pending.0.back().is_some_and(|p| p.0 == pc) {
            let (_, incoming) = pending.0.pop_back().unwrap();
            current.join(&incoming);
            incoming.stack.release(&mut budget);
        }
        budget.stats.processed += 1;
        let fail = |kind| VerifyError { pc, kind };
        let step = current.step(slots, pc, &mut budget).map_err(fail)?;
        match step {
            Step::Next => pc += if slots[pc][0] == LD_DW_IMM_OPC { 2 } else { 1 },
            Step::Fork(to) => {
                if let Some(pos) = pending.prepare(to, &current, &mut budget).map_err(fail)? {
                    let fork = State {
                        regs: current.regs,
                        stack: current.stack.try_fork(&mut budget).map_err(fail)?,
                    };
                    pending.0.insert(pos, (to, fork));
                }
                pc += 1;
            }
            Step::Jump(to) if pending.0.back().is_none_or(|p| p.0 >= to) => pc = to,
            Step::Jump(_) | Step::Exit => {
                // Consume the earlier target first, freeing its storage for
                // the later jump without growing the queue.
                let Some((target, state)) = pending.0.pop_back() else {
                    break;
                };
                if let Step::Jump(to) = step {
                    if let Some(pos) = pending.prepare(to, &current, &mut budget).map_err(fail)? {
                        pending.0.insert(pos, (to, current));
                    } else {
                        current.stack.release(&mut budget);
                    }
                } else {
                    current.stack.release(&mut budget);
                }
                current = state;
                pc = target;
            }
        }
    }
    Ok(budget.stats)
}

#[cfg(test)]
mod tests {
    use super::*;

    const EXIT: Slot = [0x95, 0, 0, 0, 0, 0, 0, 0];
    const ZERO: Slot = [0xb7, 0, 0, 0, 0, 0, 0, 0];

    #[test]
    fn straight_line_uses_no_heap() {
        let mut prog = [ZERO; 1025];
        prog[1024] = EXIT;
        let stats = analyze_scalar(prog.as_flattened(), 0).unwrap();
        assert_eq!(stats.processed, prog.len());
        assert_eq!(stats.peak_heap_bytes, 0);
    }

    #[test]
    fn constant_pruning_preserves_structural_reachability() {
        let skip = [0x15, 0, 1, 0, 0, 0, 0, 0];
        let copy = [0xbf, 0x20, 0, 0, 0, 0, 0, 0];
        let prog = [ZERO, skip, copy, EXIT];
        let stats = analyze_scalar(prog.as_flattened(), 1024).unwrap();
        assert_eq!(stats.processed, 3);
        let mut other = prog;
        other[1][4] = 1;
        assert_eq!(
            analyze_scalar(other.as_flattened(), 1024),
            Err(VerifyError {
                pc: 2,
                kind: ErrorKind::AccessDenied
            })
        );
    }

    #[test]
    fn both_predecessors_must_initialize_a_register() {
        let mut state = State::initial();
        let mut other = State::initial();
        state.write(0, Reg::Scalar(Some(0))).unwrap();
        other.write(0, Reg::Scalar(Some(1))).unwrap();
        other.write(2, Reg::Scalar(Some(2))).unwrap();
        state.join(&other);
        assert_eq!(state.read(0).unwrap().scalar(), Ok(None));
        assert!(matches!(state.read(2), Err(ErrorKind::AccessDenied)));
    }

    #[test]
    fn jumps_and_exits_use_original_slot_numbers() {
        let jump = [5, 0, 1, 0, 0, 0, 0, 0];
        let wide = [0x18, 0, 0, 0, 0, 0, 0, 0];
        for (prog, kind) in [
            (&[jump, wide, [0; 8], EXIT][..], ErrorKind::InvalidTarget),
            (&[ZERO, EXIT, EXIT][..], ErrorKind::Unreachable),
            (&[ZERO][..], ErrorKind::InvalidTarget),
        ] {
            assert_eq!(
                analyze_scalar(prog.as_flattened(), 1024).unwrap_err().kind,
                kind
            );
        }
        let diamond = [ZERO, [0x15, 0, 1, 0, 1, 0, 0, 0], jump, ZERO, EXIT];
        assert_eq!(
            analyze_scalar(diamond.as_flattened(), 1).unwrap().processed,
            4
        );
        assert_eq!(
            analyze_scalar(diamond.as_flattened(), 0).unwrap_err().kind,
            ErrorKind::Budget
        );
    }

    #[test]
    fn repeated_target_reuses_pending_state_at_budget_limit() {
        let program = [
            ZERO,
            [0x87, 0, 0, 0, 0, 0, 0, 0],
            [0x15, 0, 4, 0, 0, 0, 0, 0], // to 7
            [0x15, 0, 2, 0, 1, 0, 0, 0], // to 6
            [0x15, 0, 2, 0, 2, 0, 0, 0], // to 7 again
            ZERO,
            ZERO,
            EXIT,
        ];
        // Growing from one to two entries can briefly need both buffers.
        let peak = 3 * size_of::<(usize, State)>();
        let stats = analyze_scalar(program.as_flattened(), peak).unwrap();
        assert_eq!(stats.processed, program.len());
        assert_eq!(stats.peak_pending, 2);
        assert_eq!(stats.peak_heap_bytes, peak);
        assert_eq!(
            analyze_scalar(program.as_flattened(), peak - 1),
            Err(VerifyError {
                pc: 3,
                kind: ErrorKind::Budget
            })
        );
    }

    #[test]
    fn unknown_branch_checks_both_arms_and_joins_once() {
        let program = [
            ZERO,
            [0x87, 0, 0, 0, 0, 0, 0, 0],
            [0x15, 0, 2, 0, 0, 0, 0, 0],
            ZERO,
            [5, 0, 1, 0, 0, 0, 0, 0],
            [0xb7, 0, 0, 0, 1, 0, 0, 0],
            EXIT,
        ];
        let stats = analyze_scalar(program.as_flattened(), size_of::<(usize, State)>()).unwrap();
        assert_eq!(stats.peak_pending, 1);
        assert_eq!(stats.processed, program.len());
        assert_eq!(
            analyze_scalar(program.as_flattened(), 1).unwrap_err().kind,
            ErrorKind::Budget
        );
    }
}
