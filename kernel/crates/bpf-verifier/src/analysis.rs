//! Register and stack propagation for forward programs and counted leaf loops.
//! This layer does not authorize execution or resolve host resources.

mod memory;
mod range;
mod stack;
pub(crate) mod trace;
use crate::flow::{self, imm, off, Slot};
use crate::{alu, check_slot, decode_ld_dw_imm_layout, LdDwImm, INSN_SIZE, LD_DW_IMM_OPC};
use alloc::collections::VecDeque;
use core::mem::size_of;
use range::Bounds;
use stack::Stack;
use trace::Branch;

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
    /// Pending states shifted by sorted insertion, excluding reallocations.
    pub moved_states: usize,
    /// Peak requested buffer capacity, counting both buffers during growth.
    pub peak_heap_bytes: usize,
    /// Deepest stack access on any feasible path, rounded up to eight bytes.
    pub stack_depth: usize,
    /// Highest exclusive end of an accessed context field.
    pub max_ctx_offset: usize,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Reg {
    Uninit,
    Context,
    ContextAddr(u32),
    SocketContext,
    Map(u32),
    // Separate signs keep the entire u32 relocation range without widening Reg.
    MapValue { index: u32, offset: u32 },
    BeforeMapValue { index: u32, offset: i32 },
    NullableMap { index: u32, origin: u32 },
    NullableRing { origin: u32, size: u32 },
    Ring { origin: u32, size: u32 },
    Frame(i16),
    Scalar(Option<u64>),
    Bounded(Bounds),
}

const MAX_VAR_OFF: u64 = 1 << 29;

impl Reg {
    fn upper_bound(self) -> Option<u32> {
        self.bounds().map(|b| b.max)
    }

    fn scalar(self) -> Result<Option<u64>, ErrorKind> {
        match self {
            Self::Scalar(n) => Ok(n),
            Self::Bounded(_) => Ok(None),
            _ => Err(ErrorKind::AccessDenied),
        }
    }
}

struct Budget {
    limit: usize,
    live: usize,
    skipped_states: usize,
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
    reservation: Option<u32>,
}

impl State {
    fn initial(context: Reg) -> Self {
        let mut regs = [Reg::Uninit; 11];
        regs[1] = context;
        regs[10] = Reg::Frame(0);
        Self {
            regs,
            stack: Stack::new(),
            reservation: None,
        }
    }

    // A helper can consume either a map value or stack bytes. Joining
    // these addresses loses the association with the initialized stack.
    fn different_buffers(&self, other: &Self, edge: Branch) -> bool {
        self.regs.iter().zip(&other.regs).any(|(a, b)| {
            matches!(
                (a, edge.value(*b)),
                (Reg::Frame(_), Reg::MapValue { .. }) | (Reg::MapValue { .. }, Reg::Frame(_))
            )
        })
    }

    fn join(&mut self, other: &Self, edge: Branch) -> Result<(), ErrorKind> {
        if self.reservation != edge.reservation(other.reservation) {
            // This forward pass cannot represent conditional ownership.
            return Err(ErrorKind::Unsupported);
        }
        self.stack.join(&other.stack, edge);
        for (dst, src) in self.regs.iter_mut().zip(&other.regs) {
            let src = edge.value(*src);
            if *dst != src {
                *dst = if dst.scalar().is_ok() && src.scalar().is_ok() {
                    match (dst.bounds(), src.bounds()) {
                        (Some(a), Some(b)) => a.union(b).reg(),
                        _ => Reg::Scalar(None),
                    }
                } else {
                    Reg::Uninit
                };
            }
        }
        Ok(())
    }

    fn try_fork(&self, budget: &mut Budget) -> Result<Self, ErrorKind> {
        Ok(Self {
            regs: self.regs,
            stack: self.stack.try_fork(budget)?,
            reservation: self.reservation,
        })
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

    #[inline]
    fn arithmetic(&mut self, slot: &Slot, tracing: bool) -> Result<(), ErrorKind> {
        let code = slot[0];
        let dst = usize::from(slot[1] & 15);
        let rhs = self.source(slot)?;
        if matches!(code, 0xb7 | 0xbf) && off(slot) == 0 {
            return self.write(dst, rhs);
        }
        self.evaluate_alu(slot, tracing, rhs)
    }

    fn evaluate_alu(&mut self, slot: &Slot, tracing: bool, rhs: Reg) -> Result<(), ErrorKind> {
        let code = slot[0];
        let dst = usize::from(slot[1] & 15);
        let lhs = if code & 0xf0 == 0xb0 {
            Reg::Scalar(None)
        } else {
            let lhs = self.read(dst)?;
            if matches!(code, 0x07 | 0x0f | 0x17 | 0x1f) && off(slot) == 0 {
                let subtract = code & 0xf0 == 0x10;
                let (ptr, delta) = if !subtract && matches!(lhs, Reg::Scalar(_)) {
                    (rhs, lhs)
                } else {
                    (lhs, rhs)
                };
                match ptr {
                    Reg::Context if tracing && !subtract => {
                        let offset = delta.scalar()?.ok_or(ErrorKind::AccessDenied)?;
                        if offset >= MAX_VAR_OFF {
                            return Err(ErrorKind::InvalidEncoding);
                        }
                        return self.write(dst, Reg::ContextAddr(offset as u32));
                    }
                    Reg::Frame(frame) if !subtract => {
                        return self.write(dst, Reg::add_frame(frame, delta.scalar()?)?);
                    }
                    Reg::MapValue { .. } | Reg::BeforeMapValue { .. } if tracing => {
                        return self.write(dst, ptr.adjust_map(delta.scalar()?, subtract)?);
                    }
                    _ => {}
                }
            }
            lhs
        };
        let result = alu::eval(code, off(slot), lhs.scalar()?, rhs.scalar()?)?;
        // Linux check_alu_op uses DST_OP for NEG and END, dropping the
        // constant even when the source value was known.
        let value = if matches!(code & 0xf0, 0x80 | 0xd0) {
            Reg::Scalar(None)
        } else if result.is_some() {
            Reg::Scalar(result)
        } else {
            lhs.arithmetic_bounds(code, rhs)
        };
        self.write(dst, value)
    }
}

/// Keep compatible states together, greatest PC first. Forward traversal
/// consumes the last element, so taking a pending state never shifts entries.
#[derive(Default)]
struct Pending(VecDeque<(usize, State)>);

// Count work independently of the live memory limit. Inserting near either
// end stays cheap, while interleaved targets otherwise cost quadratic copies.
const MAX_MOVED_STATES: usize = 1_000_000;

impl Pending {
    fn compatible<'a>(
        candidates: impl Iterator<Item = &'a (usize, State)>,
        state: &State,
        edge: Branch,
        separate_buffers: bool,
        budget: &mut Budget,
    ) -> Result<Option<usize>, ErrorKind> {
        for (offset, (_, incoming)) in candidates.enumerate() {
            if !separate_buffers || !incoming.different_buffers(state, edge) {
                return Ok(Some(offset));
            }
            // Bound equal-target scans even if every buffer choice differs.
            if budget.skipped_states == MAX_MOVED_STATES {
                return Err(ErrorKind::Budget);
            }
            budget.skipped_states += 1;
        }
        Ok(None)
    }

    // Coalesce equal targets before reserving storage or copying any spills.
    fn prepare(
        &mut self,
        pc: usize,
        state: &State,
        edge: Branch,
        separate_buffers: bool,
        budget: &mut Budget,
    ) -> Result<Option<usize>, ErrorKind> {
        let pos = self.0.partition_point(|(key, _)| *key > pc);
        let candidates = self.0.range(pos..).take_while(|(target, _)| *target == pc);
        if let Some(offset) = Self::compatible(candidates, state, edge, separate_buffers, budget)? {
            self.0[pos + offset].1.join(state, edge)?;
            return Ok(None);
        }
        let moved = pos.min(self.0.len() - pos);
        if moved > MAX_MOVED_STATES - budget.stats.moved_states {
            return Err(ErrorKind::Budget);
        }
        let capacity = self.0.capacity();
        if capacity == self.0.len() {
            let additional = capacity.max(1);
            budget.grow::<(usize, State)>(capacity, additional)?;
            self.0
                .try_reserve_exact(additional)
                .map_err(|_| ErrorKind::Allocation)?;
        }
        Ok(Some(pos))
    }

    fn insert(&mut self, pos: usize, pc: usize, state: State, suspended: usize, stats: &mut Stats) {
        stats.moved_states += pos.min(self.0.len() - pos);
        self.0.insert(pos, (pc, state));
        stats.peak_pending = stats.peak_pending.max(self.0.len() + suspended);
    }
}

// The tracing backend supports leaf calls without a separate stack frame.
// Save only the caller's preserved registers. The active State keeps its
// stack so pointers passed in R1-R5 still address the caller's spills.
struct Caller {
    resume: usize,
    preserved: [Reg; 4],
}

impl Caller {
    fn suspend(state: &mut State, resume: usize) -> Self {
        let preserved = core::array::from_fn(|i| state.regs[6 + i]);
        state.regs[0] = Reg::Uninit;
        state.regs[6..].fill(Reg::Uninit);
        Self { resume, preserved }
    }

    fn restore(self, state: &mut State) -> usize {
        state.regs[1..=5].fill(Reg::Uninit);
        state.regs[6..=9].copy_from_slice(&self.preserved);
        state.regs[10] = Reg::Frame(0);
        self.resume
    }
}

enum Step {
    Next,
    Call(usize),
    Jump(usize),
    Fork {
        pending: usize,
        edge: Branch,
        next: usize,
    },
    Exit,
}

impl State {
    fn step(
        &mut self,
        slots: &[Slot],
        pc: usize,
        program: &Program<'_>,
        in_leaf: bool,
        budget: &mut Budget,
    ) -> Result<Step, ErrorKind> {
        let s = &slots[pc];
        let code = s[0];
        let dst = usize::from(s[1] & 15);
        match code {
            LD_DW_IMM_OPC => {
                // Linux check_ld_imm checks the first offset only on visited paths.
                if off(s) != 0 {
                    return Err(ErrorKind::InvalidEncoding);
                }
                let low = imm(s) as u32;
                let high = imm(&slots[pc + 1]) as u32;
                let value = match s[1] >> 4 {
                    0 => Reg::Scalar(Some(u64::from(low) | (u64::from(high) << 32))),
                    crate::BPF_PSEUDO_MAP_FD => Reg::Map(low),
                    crate::BPF_PSEUDO_MAP_VALUE => Reg::MapValue {
                        index: low,
                        offset: high,
                    },
                    _ => return Err(ErrorKind::Unsupported),
                };
                self.write(dst, value)?;
            }
            0x95 => {
                if s[1] != 0 || imm(s) != 0 {
                    return Err(ErrorKind::InvalidEncoding);
                }
                if self.reservation.is_some() {
                    // Linux check_reference_leak reports EINVAL at exit.
                    return Err(ErrorKind::InvalidEncoding);
                }
                if in_leaf && matches!(self.regs[0], Reg::Frame(_)) {
                    return Err(ErrorKind::InvalidEncoding);
                }
                // Linux prepare_func_exit passes non-stack R0 types to the caller.
                // Only the program exit requires a readable scalar.
                if !in_leaf {
                    self.read(0)?.scalar()?;
                }
                return Ok(Step::Exit);
            }
            0x85 if s[1] == 0x10 => {
                if self.reservation.is_some() {
                    return Err(ErrorKind::Unsupported);
                }
                return Ok(Step::Call(flow::call_target(pc, s)?));
            }
            0x85 => {
                let trace = program.trace()?;
                if s[1] != 0 || off(s) != 0 {
                    return Err(ErrorKind::InvalidEncoding);
                }
                self.call(trace, imm(s) as u32, pc, budget)?;
            }
            _ if matches!(code & 7, 1..=3) => self.memory(s, program, budget)?,
            _ if matches!(code & 7, 4 | 7) => {
                self.arithmetic(s, matches!(program, Program::Trace(_)))?
            }
            _ if matches!(code & 7, 5 | 6) => {
                let take = if matches!(code, 0x05 | 0x06) {
                    if s[1] != 0 || (code == 5 && imm(s) != 0) || (code == 6 && off(s) != 0) {
                        return Err(ErrorKind::InvalidEncoding);
                    }
                    Some(true)
                } else {
                    let lhs = self.read(dst)?;
                    let rhs = self.source(s)?;
                    if matches!(code, 0x15 | 0x55 | 0x1d | 0x5d)
                        && rhs == Reg::Scalar(Some(0))
                        && matches!(lhs, Reg::NullableMap { .. } | Reg::NullableRing { .. })
                    {
                        let edge = if code & 0xf0 == 0x10 {
                            Branch::Null(lhs)
                        } else {
                            Branch::Present(lhs)
                        };
                        return Ok(Step::Fork {
                            pending: flow::target(pc, s)?,
                            edge,
                            next: pc + 1,
                        });
                    }
                    if in_leaf && code == 0x2d && off(s) < 0 {
                        // The structural pass proved a unit stride. Unroll
                        // with an exact counter and join every possible exit.
                        let max = lhs.upper_bound().ok_or(ErrorKind::Unsupported)?;
                        let counter = rhs.scalar()?.ok_or(ErrorKind::Unsupported)?;
                        if counter >= u64::from(max) {
                            return Ok(Step::Next);
                        }
                        let next = (pc + 1).wrapping_add_signed(off(s) as isize);
                        return Ok(if lhs.scalar()?.is_some() {
                            Step::Jump(next)
                        } else {
                            Step::Fork {
                                pending: pc + 1,
                                edge: Branch::Plain,
                                next,
                            }
                        });
                    }
                    alu::compare(code, lhs.scalar()?, rhs.scalar()?)?
                };
                return Ok(match take {
                    Some(false) => Step::Next,
                    Some(true) => Step::Jump(flow::target(pc, s)?),
                    None => Step::Fork {
                        pending: flow::target(pc, s)?,
                        edge: Branch::Plain,
                        next: pc + 1,
                    },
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
    analyze(bytes, Program::Scalar, heap_limit).map_err(|(error, _)| error)
}

/// Program-side permissions and byte size of one value.
#[derive(Clone, Copy, Debug)]
pub struct MapInfo {
    pub value_size: u32,
    pub readable: bool,
    pub writable: bool,
}

/// Borrow immutable metadata from the maps held by the loader.
pub trait MapEnvironment {
    fn map(&self, index: u32) -> Option<MapInfo>;
}

/// Analyze a socket filter after the loader has resolved descriptors to indices
/// and restricted direct values to single-element arrays. Statistics count
/// semantic instructions, including a failing instruction, even on error.
pub fn analyze_socket(
    bytes: &[u8],
    env: &dyn MapEnvironment,
    heap_limit: usize,
) -> Result<Stats, (VerifyError, Stats)> {
    analyze(bytes, Program::Socket(env), heap_limit)
}

enum Program<'a> {
    Scalar,
    Socket(&'a dyn MapEnvironment),
    Trace(trace::Trace<'a>),
}

impl Program<'_> {
    fn trace(&self) -> Result<&trace::Trace<'_>, ErrorKind> {
        match self {
            Self::Trace(trace) => Ok(trace),
            _ => Err(ErrorKind::Unsupported),
        }
    }

    fn map(&self, index: u32) -> Result<MapInfo, ErrorKind> {
        match self {
            Self::Trace(trace) => trace.map(index),
            Self::Socket(env) => env.map(index).ok_or(ErrorKind::InvalidEncoding),
            Self::Scalar => Err(ErrorKind::Unsupported),
        }
    }

    fn check_pair(&self, bytes: &[u8], pc: usize) -> Result<(), ErrorKind> {
        let pair = match self {
            Self::Scalar => crate::decode_ld_dw_imm(bytes, pc),
            Self::Socket(_) | Self::Trace(_) => decode_ld_dw_imm_layout(bytes, pc),
        }
        .map_err(|_| ErrorKind::InvalidEncoding)?;
        match pair {
            LdDwImm::Imm64 => Ok(()),
            LdDwImm::MapFd { fd } => match self {
                Self::Trace(trace) => trace.map_kind(fd).map(|_| ()),
                _ => self.map(fd).map(|_| ()),
            },
            LdDwImm::MapValue { fd, offset } => {
                if let Self::Trace(trace) = self {
                    if trace.map_kind(fd)?.0 != trace::MapKind::Array {
                        return Err(ErrorKind::InvalidEncoding);
                    }
                }
                if offset >= self.map(fd)?.value_size {
                    return Err(ErrorKind::InvalidEncoding);
                }
                Ok(())
            }
        }
    }
}

fn analyze(
    bytes: &[u8],
    program: Program<'_>,
    heap_limit: usize,
) -> Result<Stats, (VerifyError, Stats)> {
    let mut budget = Budget {
        limit: heap_limit,
        live: 0,
        skipped_states: 0,
        stats: Stats::default(),
    };
    match run(bytes, program, &mut budget) {
        Ok(()) => Ok(budget.stats),
        Err(error) => Err((error, budget.stats)),
    }
}

fn run(bytes: &[u8], program: Program<'_>, budget: &mut Budget) -> Result<(), VerifyError> {
    let (slots, rest) = bytes.as_chunks::<INSN_SIZE>();
    if slots.is_empty() || !rest.is_empty() {
        return Err(VerifyError {
            pc: slots.len(),
            kind: ErrorKind::InvalidEncoding,
        });
    }
    let mut pc = 0;
    let mut has_calls = false;
    // An exit preceded only by fall-through instructions has exactly one
    // path. Prove this while decoding, including all wide continuations.
    let mut linear = slots[slots.len() - 1][0] == 0x95;
    while pc < slots.len() {
        let invalid = |_| VerifyError {
            pc,
            kind: ErrorKind::InvalidEncoding,
        };
        if check_slot(bytes, pc).map_err(invalid)? {
            program
                .check_pair(bytes, pc)
                .map_err(|kind| VerifyError { pc, kind })?;
            pc += 2;
        } else {
            if matches!(slots[pc][0] & 7, 5 | 6) {
                linear &= pc + 1 == slots.len();
                has_calls |= slots[pc][0] == 0x85 && slots[pc][1] >> 4 == 1;
            }
            pc += 1;
        }
    }
    if !linear {
        flow::check(
            slots,
            budget.limit,
            &mut budget.stats.peak_heap_bytes,
            matches!(program, Program::Trace(_)),
            has_calls,
        )?;
    }
    let mut pending = Pending::default();
    let mut suspended = Pending::default();
    let mut caller: Option<Caller> = None;
    let mut current = State::initial(match program {
        Program::Scalar | Program::Trace(_) => Reg::Context,
        Program::Socket(_) => Reg::SocketContext,
    });
    pc = 0;
    loop {
        let fail = |kind| VerifyError { pc, kind };
        // Keep distinct buffer sources on separate paths in the tracing
        // entry point. Leaves have no helpers and must join at return.
        let separate_buffers = caller.is_none() && matches!(program, Program::Trace(_));
        // Fallthrough and leaf returns can also pass a pending alternative.
        // Reuse its slot so paths rejoin as soon as their buffers agree.
        if pending.0.back().is_some_and(|(target, _)| *target < pc) {
            let (target, state) = pending.0.pop_back().unwrap();
            if let Some(pos) = pending
                .prepare(pc, &current, Branch::Plain, separate_buffers, budget)
                .map_err(fail)?
            {
                pending.insert(pos, pc, current, suspended.0.len(), &mut budget.stats);
            } else {
                current.stack.release(budget);
            }
            current = state;
            pc = target;
            continue;
        }
        if pending.0.back().is_some_and(|(target, _)| *target == pc) {
            let candidates = pending
                .0
                .iter()
                .rev()
                .take_while(|(target, _)| *target == pc);
            if let Some(offset) = Pending::compatible(
                candidates,
                &current,
                Branch::Plain,
                separate_buffers,
                budget,
            )
            .map_err(fail)?
            {
                // Both positions have the same PC, preserving queue order.
                let index = pending.0.len() - 1 - offset;
                let (_, incoming) = pending.0.swap_remove_back(index).unwrap();
                current.join(&incoming, Branch::Plain).map_err(fail)?;
                incoming.stack.release(budget);
            }
        }
        // All leaf exits join at a synthetic target past the final slot.
        // The structural pass disallows nested calls and ordinary jumps here.
        if pc == slots.len() {
            let frame = caller
                .take()
                .ok_or_else(|| fail(ErrorKind::InvalidTarget))?;
            pc = frame.restore(&mut current);
            core::mem::swap(&mut pending, &mut suspended);
            continue;
        }
        // A shared leaf can be visited more than once per program.
        if budget.stats.processed >= 1_000_000 {
            return Err(fail(ErrorKind::Budget));
        }
        budget.stats.processed += 1;
        let step = match current
            .step(slots, pc, &program, caller.is_some(), budget)
            .map_err(fail)?
        {
            Step::Exit if caller.is_some() => Step::Jump(slots.len()),
            step => step,
        };
        match step {
            Step::Call(to) => {
                caller = Some(Caller::suspend(&mut current, pc + 1));
                core::mem::swap(&mut pending, &mut suspended);
                pc = to;
            }
            Step::Next => pc += if slots[pc][0] == LD_DW_IMM_OPC { 2 } else { 1 },
            Step::Fork {
                pending: to,
                edge,
                next,
            } => {
                // Project the taken value before prepare so duplicate targets
                // see the same bounds as newly allocated states. A counted
                // back edge queues the loop exit instead of the taken path.
                let mut fallthrough = None;
                if matches!(edge, Branch::Plain) && next == pc + 1 {
                    let slot = &slots[pc];
                    let dst = usize::from(slot[1] & 15);
                    if let Reg::Scalar(Some(rhs)) = current.source(slot).map_err(fail)? {
                        let (taken, other) = current.regs[dst].split(slot[0], rhs);
                        current.regs[dst] = taken;
                        fallthrough = Some((dst, other));
                    }
                }
                if let Some(pos) = pending
                    .prepare(to, &current, edge, separate_buffers, budget)
                    .map_err(fail)?
                {
                    let mut fork = current.try_fork(budget).map_err(fail)?;
                    fork.refine(edge);
                    pending.insert(pos, to, fork, suspended.0.len(), &mut budget.stats);
                }
                current.refine(edge.opposite());
                if let Some((dst, other)) = fallthrough {
                    current.regs[dst] = other;
                }
                pc = next;
            }
            Step::Jump(to) => pc = to,
            Step::Exit => {
                let Some((target, state)) = pending.0.pop_back() else {
                    break;
                };
                current.stack.release(budget);
                current = state;
                pc = target;
            }
        }
    }
    // Linux rounds every frame up to at least 32 bytes, even a leaf
    // without local storage. The caller may access deeper slots after CALL.
    if has_calls && budget.stats.stack_depth > stack::STACK_SIZE as usize - 32 {
        return Err(VerifyError {
            pc,
            kind: ErrorKind::AccessDenied,
        });
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    const EXIT: Slot = [0x95, 0, 0, 0, 0, 0, 0, 0];
    const ZERO: Slot = [0xb7, 0, 0, 0, 0, 0, 0, 0];

    impl<const N: usize> MapEnvironment for [MapInfo; N] {
        fn map(&self, index: u32) -> Option<MapInfo> {
            self.get(index as usize).copied()
        }
    }

    const MAP: MapInfo = MapInfo {
        value_size: 32,
        readable: true,
        writable: true,
    };

    #[test]
    fn socket_global_data_probe() {
        // Aya 0.13.1 is_bpf_global_data_supported, with the fd resolved to index zero.
        let program = [
            [LD_DW_IMM_OPC, 0x21, 0, 0, 0, 0, 0, 0],
            [0, 0, 0, 0, 16, 0, 0, 0],
            [0x7a, 1, 0, 0, 42, 0, 0, 0],
            ZERO,
            EXIT,
        ];
        let stats = analyze_socket(program.as_flattened(), &[MAP], 0).unwrap();
        assert_eq!(stats.processed, 4);
        assert_eq!(stats.peak_heap_bytes, 0);
    }

    #[test]
    fn direct_access_combines_signed_displacement_with_the_value_offset() {
        let mut program = [
            [LD_DW_IMM_OPC, 0x21, 0, 0, 0, 0, 0, 0],
            [0, 0, 0, 0, 16, 0, 0, 0],
            [0x79, 0x10, 0xf0, 0xff, 0, 0, 0, 0], // R0 = *(u64 *)(R1 - 16)
            [0x7b, 1, 8, 0, 0, 0, 0, 0],          // *(u64 *)(R1 + 8) = R0
            EXIT,
        ];
        let denied_at = |p: &[Slot], map, pc| {
            let (error, _) = analyze_socket(p.as_flattened(), &[map], 0).unwrap_err();
            assert_eq!(
                error,
                VerifyError {
                    pc,
                    kind: ErrorKind::AccessDenied
                }
            );
        };
        analyze_socket(program.as_flattened(), &[MAP], 0).unwrap();
        let write_only = MapInfo {
            readable: false,
            ..MAP
        };
        let read_only = MapInfo {
            writable: false,
            ..MAP
        };
        denied_at(&program, write_only, 2);
        denied_at(&program, read_only, 3);
        program[2][2] = 0xef; // Start one byte before the value.
        denied_at(&program, MAP, 2);
        program[2][2] = 0xf0;
        program[3][2] = 9; // End one byte past the value.
        denied_at(&program, MAP, 3);
        program[3] = [0x7b, 0x11, 0, 0, 0, 0, 0, 0]; // Store a pointer.
        denied_at(&program, MAP, 3);
    }

    #[test]
    fn socket_checks_map_indices_before_visited_operands() {
        for source in [crate::BPF_PSEUDO_MAP_FD, crate::BPF_PSEUDO_MAP_VALUE] {
            let mut pair = [LD_DW_IMM_OPC, source << 4, 0, 0, 1, 0, 0, 0];
            let load = [pair, [0; 8], ZERO, EXIT];
            let (error, stats) = analyze_socket(load.as_flattened(), &[MAP], 0).unwrap_err();
            assert_eq!(error.kind, ErrorKind::InvalidEncoding);
            assert_eq!(stats.processed, 0);
            assert_eq!(
                analyze_socket(load.as_flattened(), &[MAP; 2], 0)
                    .unwrap()
                    .processed,
                3
            );
            let (error, stats) =
                analyze_socket([pair, [0; 8], EXIT].as_flattened(), &[MAP; 2], 0).unwrap_err();
            assert_eq!(
                error,
                VerifyError {
                    pc: 2,
                    kind: ErrorKind::AccessDenied
                }
            );
            assert_eq!(stats.processed, 2);
            pair[2] = 1;
            let (error, stats) =
                analyze_socket([pair, [0; 8], ZERO, EXIT].as_flattened(), &[MAP; 2], 0)
                    .unwrap_err();
            assert_eq!(error.kind, ErrorKind::InvalidEncoding);
            assert_eq!(stats.processed, 1);
            let skip = [0x15, 0, 2, 0, 0, 0, 0, 0];
            let dead = [ZERO, skip, pair, [0; 8], EXIT];
            assert_eq!(
                analyze_socket(dead.as_flattened(), &[MAP; 2], 1)
                    .unwrap()
                    .processed,
                3
            );
        }
    }

    #[test]
    fn movement_budget_only_counts_shifted_states() {
        let mut budget = Budget {
            limit: usize::MAX,
            live: 0,
            skipped_states: 0,
            stats: Stats {
                moved_states: MAX_MOVED_STATES - 1,
                ..Stats::default()
            },
        };
        let mut pending = Pending::default();
        for pc in [8, 2, 5] {
            let state = State::initial(Reg::Context);
            let pos = pending
                .prepare(pc, &state, Branch::Plain, false, &mut budget)
                .unwrap()
                .unwrap();
            pending.insert(pos, pc, state, 0, &mut budget.stats);
        }
        assert_eq!(budget.stats.moved_states, MAX_MOVED_STATES);
        let state = State::initial(Reg::Context);
        assert_eq!(
            pending.prepare(5, &state, Branch::Plain, false, &mut budget),
            Ok(None)
        );
        assert_eq!(
            pending.prepare(3, &state, Branch::Plain, false, &mut budget),
            Err(ErrorKind::Budget)
        );
    }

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
    fn mov_immediate_extends_to_the_instruction_width() {
        // Only MOV64 sign-extends -1 to match the 64-bit comparison.
        let mut program = [
            [0xb7, 0, 0, 0, 0xff, 0xff, 0xff, 0xff],
            [0x15, 0, 1, 0, 0xff, 0xff, 0xff, 0xff],
            ZERO,
            EXIT,
        ];
        let steps = |p: &[Slot]| analyze_scalar(p.as_flattened(), 1024).unwrap().processed;
        assert_eq!(steps(&program), 3);
        program[0][0] = 0xb4;
        assert_eq!(steps(&program), 4);
    }

    #[test]
    fn both_predecessors_must_initialize_a_register() {
        let mut state = State::initial(Reg::Context);
        let mut other = State::initial(Reg::Context);
        state.write(0, Reg::Scalar(Some(0))).unwrap();
        other.write(0, Reg::Scalar(Some(1))).unwrap();
        other.write(2, Reg::Scalar(Some(2))).unwrap();
        state.join(&other, Branch::Plain).unwrap();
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
            (&[wide, [0; 8]][..], ErrorKind::InvalidTarget),
            (&[wide, [0; 8], EXIT, EXIT][..], ErrorKind::Unreachable),
        ] {
            assert_eq!(
                analyze_scalar(prog.as_flattened(), 1024).unwrap_err().kind,
                kind
            );
        }
        let unreachable = [jump, ZERO, EXIT];
        let (error, stats) = analyze_socket(unreachable.as_flattened(), &[], 1).unwrap_err();
        assert_eq!(error.kind, ErrorKind::Unreachable);
        assert_eq!(stats.processed, 0);
        assert_eq!(stats.peak_heap_bytes, 1);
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
