//! Borrowed platform contracts for tracing programs. The loader resolves
//! descriptors before analysis and retains the same maps until program drop.

use super::{
    analyze, Budget, ErrorKind, MapEnvironment, MapInfo, Program, Reg, State, Stats, VerifyError,
};
use ErrorKind::{AccessDenied, Unsupported};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TraceContext {
    Kprobe { size: usize },
    Tracepoint,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MapKind {
    Array,
    PerCpuArray,
    Hash,
    PerfEventArray,
    RingBuf,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Helper {
    MapLookup,
    MapUpdate,
    MapDelete,
    KtimeGetNs,
    GetCurrentPidTgid,
    GetCurrentUidGid,
    GetCurrentComm,
    PerfEventOutput,
    /// Legacy probe read with a source proven to lie inside the event.
    ProbeRead,
    ProbeReadUser,
    ProbeReadUserStr,
    RingBufOutput,
    RingBufReserve,
    RingBufSubmit,
    RingBufDiscard,
}

/// Immutable metadata for this load. Only expose helpers registered for this
/// program type and map implementations whose value lifetime is guaranteed.
pub trait TraceEnvironment: MapEnvironment {
    /// Return the supported map kind and key size in bytes.
    fn map_kind(&self, index: u32) -> Option<(MapKind, u32)>;
    fn helper(&self, id: u32) -> Option<Helper>;
}

pub(super) struct Trace<'a> {
    context: TraceContext,
    gpl: bool,
    env: &'a dyn TraceEnvironment,
}

/// The loader must validate direct values against single-element arrays
/// before passing resolved indices. For tracepoints the caller must check
/// max_ctx_offset against the fixed record size of each event at attachment.
pub fn analyze_trace(
    bytes: &[u8],
    context: TraceContext,
    gpl_compatible: bool,
    env: &dyn TraceEnvironment,
    heap_limit: usize,
) -> Result<Stats, (VerifyError, Stats)> {
    analyze(
        bytes,
        Program::Trace(Trace {
            context,
            gpl: gpl_compatible,
            env,
        }),
        heap_limit,
    )
}

impl Trace<'_> {
    pub(super) fn map(&self, index: u32) -> Result<MapInfo, ErrorKind> {
        self.env.map(index).ok_or(Unsupported)
    }

    pub(super) fn context_access(
        &self,
        offset: i32,
        width: i32,
        stats: &mut Stats,
    ) -> Result<(), ErrorKind> {
        if offset % width != 0 {
            return Err(AccessDenied);
        }
        self.context_range(
            u32::try_from(offset).map_err(|_| AccessDenied)?,
            width as u32,
            stats,
        )
    }

    fn context_range(&self, offset: u32, size: u32, stats: &mut Stats) -> Result<(), ErrorKind> {
        // Linux tp_prog_is_valid_access reserves the leading pointer and
        // bounds the record by PERF_MAX_TRACE_SIZE.
        let (first, end) = match self.context {
            TraceContext::Kprobe { size } => (0, size),
            TraceContext::Tracepoint => (size_of::<usize>(), 8192),
        };
        let limit = offset.checked_add(size).ok_or(AccessDenied)? as usize;
        if (offset as usize) < first || limit > end {
            return Err(AccessDenied);
        }
        stats.max_ctx_offset = stats.max_ctx_offset.max(limit);
        Ok(())
    }

    pub(super) fn map_kind(&self, index: u32) -> Result<(MapKind, u32), ErrorKind> {
        self.env.map_kind(index).ok_or(Unsupported)
    }
}

impl State {
    // Linux 6.6 reg_set_min_max bounds the fallthrough of JGT64.
    // JEQ only refines the taken branch, even at the upper endpoint.
    pub(super) fn refine_fallthrough(&mut self, slot: &super::Slot) {
        if slot[0] != 0x25 {
            return;
        }
        let Ok(limit) = u32::try_from(super::imm(slot)) else {
            return;
        };
        let dst = &mut self.regs[usize::from(slot[1] & 15)];
        match dst {
            Reg::Scalar(None) => *dst = Reg::Bounded(limit),
            Reg::Bounded(max) => *max = (*max).min(limit),
            _ => {}
        }
    }

    fn map_arg(
        &self,
        trace: &Trace<'_>,
        arg: usize,
        allowed: &[MapKind],
    ) -> Result<(u32, u32, MapInfo), ErrorKind> {
        let Reg::Map(index) = self.read(arg)? else {
            return Err(AccessDenied);
        };
        let (actual, key_size) = trace.map_kind(index)?;
        if !allowed.contains(&actual) {
            // Linux check_map_func_compatibility reports EINVAL.
            return Err(ErrorKind::InvalidEncoding);
        }
        Ok((index, key_size, trace.map(index)?))
    }

    fn size_arg(&self, arg: usize) -> Result<u32, ErrorKind> {
        let size = self.read(arg)?.scalar()?.ok_or(AccessDenied)?;
        u32::try_from(size).map_err(|_| AccessDenied)
    }

    pub(super) fn call(
        &mut self,
        trace: &Trace<'_>,
        id: u32,
        pc: usize,
        budget: &mut Budget,
    ) -> Result<(), ErrorKind> {
        use Helper::*;
        let helper = trace.env.helper(id).ok_or(Unsupported)?;
        if matches!(
            helper,
            PerfEventOutput | ProbeRead | ProbeReadUser | ProbeReadUserStr
        ) && !trace.gpl
        {
            return Err(ErrorKind::InvalidEncoding);
        }
        // Forward-only control flow visits each call site once.
        let origin = u32::try_from(pc).map_err(|_| ErrorKind::Budget)?;
        let scalar = Reg::Scalar(None);
        let result = match helper {
            MapLookup | MapUpdate | MapDelete => {
                let (index, key_size, map) = self.map_arg(
                    trace,
                    1,
                    &[MapKind::Array, MapKind::PerCpuArray, MapKind::Hash],
                )?;
                self.buffer(trace, 2, key_size, Buffer::Read, budget)?;
                if helper == MapLookup {
                    Reg::NullableMap { index, origin }
                } else {
                    if !map.writable {
                        return Err(AccessDenied);
                    }
                    if helper == MapUpdate {
                        self.buffer(trace, 3, map.value_size, Buffer::Read, budget)?;
                        self.read(4)?.scalar()?;
                    }
                    scalar
                }
            }
            KtimeGetNs | GetCurrentPidTgid | GetCurrentUidGid => scalar,
            ProbeRead => {
                // The backend copies bytes directly. Only accept a bounded
                // context source, never an arbitrary numeric address.
                let size = self.size_arg(2)?;
                let offset = match self.read(3)? {
                    Reg::Context => 0,
                    Reg::ContextAddr(offset) => offset,
                    _ => return Err(AccessDenied),
                };
                trace.context_range(offset, size, &mut budget.stats)?;
                self.buffer(trace, 1, size, Buffer::Write, budget)?;
                scalar
            }
            GetCurrentComm | ProbeReadUser | ProbeReadUserStr => {
                let size = self.size_arg(2)?;
                if helper == GetCurrentComm {
                    if size == 0 {
                        return Err(AccessDenied);
                    }
                } else {
                    self.read(3)?.scalar()?;
                }
                let mode = if helper == ProbeReadUserStr {
                    Buffer::String
                } else {
                    Buffer::Write
                };
                self.buffer(trace, 1, size, mode, budget)?;
                scalar
            }
            PerfEventOutput => {
                if self.read(1)? != Reg::Context {
                    return Err(AccessDenied);
                }
                let (_, _, map) = self.map_arg(trace, 2, &[MapKind::PerfEventArray])?;
                if !map.readable {
                    return Err(AccessDenied);
                }
                self.read(3)?.scalar()?;
                self.output_buffer(trace, 4, budget)?;
                scalar
            }
            RingBufOutput | RingBufReserve => {
                let (_, _, map) = self.map_arg(trace, 1, &[MapKind::RingBuf])?;
                if !map.writable {
                    return Err(AccessDenied);
                }
                if helper == RingBufOutput {
                    self.output_buffer(trace, 2, budget)?;
                    self.read(4)?.scalar()?;
                    scalar
                } else {
                    if self.reservation.is_some() {
                        return Err(Unsupported);
                    }
                    let size = self.size_arg(2)?;
                    self.read(3)?.scalar()?;
                    self.reservation = Some(origin);
                    Reg::NullableRing { origin, size }
                }
            }
            RingBufSubmit | RingBufDiscard => {
                let data = self.read(1)?;
                let Reg::Ring { origin, .. } = data else {
                    return Err(AccessDenied);
                };
                if self.reservation != Some(origin) {
                    return Err(AccessDenied);
                }
                self.read(2)?.scalar()?;
                self.reservation = None;
                self.replace(data, Reg::Uninit);
                Reg::Uninit
            }
        };
        self.regs[1..=5].fill(Reg::Uninit);
        self.regs[0] = result;
        Ok(())
    }

    // Linux check_mem_size_reg validates the full possible read. An upper
    // bound alone cannot establish how much a writer initializes.
    fn output_buffer(
        &mut self,
        trace: &Trace<'_>,
        arg: usize,
        budget: &mut Budget,
    ) -> Result<(), ErrorKind> {
        const BPF_MAX_VAR_SIZ: u32 = 1 << 29;
        let size = self
            .read(arg + 1)?
            .upper_bound()
            .filter(|&n| n < BPF_MAX_VAR_SIZ)
            .ok_or(AccessDenied)?;
        self.buffer(trace, arg, size, Buffer::Read, budget)
    }

    fn buffer(
        &mut self,
        trace: &Trace<'_>,
        arg: usize,
        size: u32,
        mode: Buffer,
        budget: &mut Budget,
    ) -> Result<(), ErrorKind> {
        match self.read(arg)? {
            Reg::Frame(frame) => self.stack.buffer(frame, size, mode, budget),
            value => {
                let (index, base) = value.map_value()?;
                trace
                    .map(index)?
                    .value_access(base, 0, size, mode != Buffer::Read)
            }
        }
    }

    fn replace(&mut self, from: Reg, to: Reg) {
        for reg in &mut self.regs {
            if *reg == from {
                *reg = to;
            }
        }
        self.stack.replace(from, to);
    }

    pub(super) fn refine(&mut self, edge: Branch) {
        let (Branch::Null(from) | Branch::Present(from)) = edge else {
            return;
        };
        self.reservation = edge.reservation(self.reservation);
        self.replace(from, edge.value(from));
    }
}

// A duplicate target joins through this projection directly. Only a genuinely
// new pending target needs its own allocation for spilled registers.
#[derive(Clone, Copy)]
pub(super) enum Branch {
    Plain,
    Null(Reg),
    Present(Reg),
}

impl Branch {
    pub(super) fn opposite(self) -> Self {
        match self {
            Self::Plain => Self::Plain,
            Self::Null(r) => Self::Present(r),
            Self::Present(r) => Self::Null(r),
        }
    }

    pub(super) fn reservation(self, origin: Option<u32>) -> Option<u32> {
        match self {
            Self::Null(Reg::NullableRing { .. }) => None,
            _ => origin,
        }
    }

    pub(super) fn value(self, reg: Reg) -> Reg {
        match self {
            Self::Null(from) if from == reg => Reg::Scalar(Some(0)),
            Self::Present(from) if from == reg => match reg {
                // Only nullable aliases need the lookup identity.
                Reg::NullableMap { index, .. } => Reg::MapValue { index, offset: 0 },
                Reg::NullableRing { origin, size } => Reg::Ring { origin, size },
                _ => reg,
            },
            _ => reg,
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Buffer {
    Read,
    Write,
    String,
}

#[cfg(test)]
#[path = "trace_tests.rs"]
mod tests;
