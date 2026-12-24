//! Direct memory operations. Pointer identity determines the access rules.

use super::{imm, off, stack, Bounds, Budget, ErrorKind, MapInfo, Program, Reg, Slot, State};

enum Access {
    Stack(stack::Access),
    Scalar,
}

impl Access {
    fn new(
        base: Reg,
        insn: &Slot,
        program: &Program<'_>,
        budget: &mut Budget,
    ) -> Result<Self, ErrorKind> {
        let width = [4, 2, 1, 8][usize::from((insn[0] >> 3) & 3)];
        let write = insn[0] & 7 != crate::BPF_LDX;
        let offset = i32::from(off(insn));
        match base {
            Reg::Frame(frame) => {
                stack::Access::new(frame, off(insn), width, budget).map(Self::Stack)
            }
            Reg::SocketContext => {
                socket_access(offset, width, write)?;
                Ok(Self::Scalar)
            }
            Reg::Context => {
                let trace = program.trace()?;
                if write {
                    return Err(ErrorKind::AccessDenied);
                }
                trace.context_access(offset, width, &mut budget.stats)?;
                Ok(Self::Scalar)
            }
            Reg::MapValue { .. } | Reg::BeforeMapValue { .. } => {
                let (index, base) = base.map_value()?;
                program
                    .map(index)?
                    .value_access(base, offset, width as u32, write)?;
                Ok(Self::Scalar)
            }
            Reg::Ring { size, .. } => {
                if !write {
                    return Err(ErrorKind::Unsupported);
                }
                if offset < 0 || (offset + width) as u32 > size {
                    return Err(ErrorKind::AccessDenied);
                }
                Ok(Self::Scalar)
            }
            Reg::Map(_) => Err(ErrorKind::Unsupported),
            _ => Err(ErrorKind::AccessDenied),
        }
    }
}

impl Reg {
    pub(super) fn adjust_map(self, delta: Option<u64>, subtract: bool) -> Result<Self, ErrorKind> {
        // Linux check_reg_sane_offset bounds the operands and the new fixed
        // offset. Check the actual access only after adding its displacement.
        let (index, base) = self.map_value()?;
        let delta = delta.ok_or(ErrorKind::Unsupported)? as i64;
        if base.unsigned_abs() >= super::MAX_VAR_OFF || delta.unsigned_abs() >= super::MAX_VAR_OFF {
            return Err(ErrorKind::InvalidEncoding);
        }
        let offset = if subtract { base - delta } else { base + delta };
        if offset.unsigned_abs() >= super::MAX_VAR_OFF {
            return Err(ErrorKind::InvalidEncoding);
        }
        Ok(if offset < 0 {
            Self::BeforeMapValue {
                index,
                offset: offset as i32,
            }
        } else {
            Self::MapValue {
                index,
                offset: offset as u32,
            }
        })
    }

    pub(super) fn map_value(self) -> Result<(u32, i64), ErrorKind> {
        match self {
            Reg::MapValue { index, offset } => Ok((index, i64::from(offset))),
            Reg::BeforeMapValue { index, offset } => Ok((index, i64::from(offset))),
            _ => Err(ErrorKind::AccessDenied),
        }
    }
}

impl MapInfo {
    // Linux check_map_access_type and __check_mem_access.
    pub(super) fn value_access(
        self,
        base: i64,
        displacement: i32,
        size: u32,
        write: bool,
    ) -> Result<(), ErrorKind> {
        let offset = base + i64::from(displacement);
        if offset < 0
            || offset + i64::from(size) > i64::from(self.value_size)
            || (write && !self.writable)
            || (!write && !self.readable)
        {
            return Err(ErrorKind::AccessDenied);
        }
        Ok(())
    }
}

// Linux 6.6 __sk_buff offsets, sk_filter_is_valid_access and bpf_skb_is_valid_access.
// Only cb[5] accepts writes or wide scalar accesses. Never treat sk as a scalar.
fn socket_access(offset: i32, width: i32, write: bool) -> Result<(), ErrorKind> {
    if offset % width != 0 {
        return Err(ErrorKind::AccessDenied);
    }
    match offset {
        48..68 if offset + width <= 68 => Ok(()), // cb
        0..48 | 68..72 | 84..88 | 164..168 | 176..180 if !write && width <= 4 => {
            // len through tc_index, hash, napi_id, gso_segs and gso_size.
            Ok(())
        }
        168 if !write && width == 8 => Err(ErrorKind::Unsupported), // sk
        _ => Err(ErrorKind::AccessDenied),
    }
}

impl State {
    pub(super) fn memory(
        &mut self,
        insn: &Slot,
        program: &Program<'_>,
        budget: &mut Budget,
    ) -> Result<(), ErrorKind> {
        let src = usize::from(insn[1] >> 4);
        let dst = usize::from(insn[1] & 15);
        match insn[0] & 7 {
            crate::BPF_LDX => {
                let base = self.read(src)?;
                let dest = Self::destination(&mut self.regs, dst)?;
                let value = match Access::new(base, insn, program, budget)? {
                    Access::Stack(access) => self.stack.load(access)?,
                    Access::Scalar => Reg::Scalar(None),
                };
                // An unsigned narrow load zero-extends even when a partial
                // stack write discarded the original register identity.
                *dest = match (value, insn[0]) {
                    (Reg::Scalar(None), 0x71) => Bounds::through(u8::MAX.into()).reg(),
                    (Reg::Scalar(None), 0x69) => Bounds::through(u16::MAX.into()).reg(),
                    (Reg::Scalar(None), 0x61) => Bounds::through(u32::MAX).reg(),
                    _ => value,
                };
                Ok(())
            }
            2 | 3 if insn[0] & crate::BPF_MODE_MASK == crate::BPF_MEM => {
                let value = match insn[0] & 7 {
                    2 if src == 0 => Reg::Scalar(Some(imm(insn) as u64)),
                    3 if imm(insn) == 0 => self.read(src)?,
                    _ => return Err(ErrorKind::InvalidEncoding),
                };
                match Access::new(self.read(dst)?, insn, program, budget)? {
                    Access::Stack(access) => self.stack.store(access, value, budget),
                    Access::Scalar => value.scalar().map(|_| ()),
                }
            }
            _ => Err(ErrorKind::Unsupported),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{analyze_scalar, analyze_socket};

    #[test]
    fn socket_context_separates_control_buffer_and_scalar_fields() {
        let exit = [0x95, 0, 0, 0, 0, 0, 0, 0];
        let len = [0x61, 0x10, 0, 0, 0, 0, 0, 0];
        let save = [0x7b, 1, 48, 0, 0, 0, 0, 0];
        let load = [0x79, 0x10, 48, 0, 0, 0, 0, 0];
        let prog = [len, save, load, exit];
        let stats = analyze_socket(prog.as_flattened(), &[], 0).unwrap();
        assert_eq!(stats.stack_depth, 0);
        assert_eq!(
            analyze_scalar(prog.as_flattened(), 0).unwrap_err().kind,
            ErrorKind::Unsupported
        );
        assert_eq!(socket_access(0, 4, true), Err(ErrorKind::AccessDenied));
        assert_eq!(socket_access(64, 8, false), Err(ErrorKind::AccessDenied));
        assert_eq!(socket_access(76, 4, false), Err(ErrorKind::AccessDenied));
        assert_eq!(socket_access(168, 8, false), Err(ErrorKind::Unsupported));
    }
}
