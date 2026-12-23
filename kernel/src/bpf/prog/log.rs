//! Linux 6.6 BPF_PROG_LOAD diagnostics. Keep the trace in the caller's
//! buffer, never in the published program or a log_size-sized allocation.

use super::super::sys_bpf::{write_attr_u32, BPF_ATTR_SIZE_6_6};
use super::super::Result;
use crate::include::bindings::linux_bpf::{bpf_attr, bpf_attr__bindgen_ty_4};
use crate::syscall::user_access::{UserBufferReader, UserBufferWriter};
use crate::time::deadline::now_ns;
use core::fmt::{self, Write};
use core::mem::offset_of;
use system_error::SystemError;

const LEVEL1: u32 = 1;
const LEVEL2: u32 = 2;
const STATS: u32 = 4;
const FIXED: u32 = 8;

#[derive(Debug, Default)]
pub(super) struct VerifierLog {
    level: u32,
    base: usize,
    size: usize,
    // Logical text position excludes the trailing NUL. The high-water
    // mark survives the successful level-one trace reset.
    pos: usize,
    peak: usize,
    fault: bool,
    processed: usize,
    stack_depth: Option<usize>,
    pc: usize,
}

impl VerifierLog {
    pub(super) fn verify<T>(
        attr: &bpf_attr,
        user_attr: *mut u8,
        size: usize,
        verify: impl FnOnce(&mut Self) -> Result<T>,
    ) -> Result<T> {
        let args = unsafe { &attr.__bindgen_anon_3 };
        let level = args.log_level;
        if (args.log_buf == 0) != (args.log_size == 0)
            || (args.log_size != 0 && level == 0)
            || level & !(LEVEL1 | LEVEL2 | STATS | FIXED) != 0
            || args.log_size > u32::MAX >> 2
        {
            return Err(SystemError::EINVAL);
        }
        let mut log = Self {
            level,
            base: args.log_buf as usize,
            size: args.log_size as usize,
            ..Self::default()
        };
        let start = if level & STATS != 0 { now_ns() } else { 0 };
        let result = verify(&mut log);
        let mut needed = 0;
        if level != 0 {
            log.finish(result.as_ref().err(), start, args.insn_cnt);
            needed = log.peak.max(log.pos).saturating_add(1);
        }

        // Even a failed verification must report the required length. A
        // failed copy takes precedence over truncation and verifier errors.
        if size >= BPF_ATTR_SIZE_6_6 {
            write_attr_u32(
                user_attr,
                offset_of!(bpf_attr__bindgen_ty_4, log_true_size),
                needed.min(u32::MAX as usize) as u32,
            )?;
        }
        if log.fault {
            return Err(SystemError::EFAULT);
        }
        if log.size != 0 && needed > log.size {
            return Err(SystemError::ENOSPC);
        }
        result
    }

    #[inline]
    pub(super) fn instruction(&mut self, pc: usize, code: u8) {
        if self.level == 0 {
            return;
        }
        self.processed += 1;
        self.pc = pc;
        // Never print a relocated immediate or an internal map address.
        if self.level & (LEVEL1 | LEVEL2) != 0 {
            let _ = writeln!(self, "{pc}: ({code:02x})");
        }
    }

    pub(super) fn analysis(&mut self, stats: &bpf_verifier::Stats) {
        self.processed = stats.processed;
        self.stack_depth = Some(stats.stack_depth);
    }

    pub(super) fn diagnostic(&mut self, pc: usize, reason: fmt::Arguments<'_>) {
        if self.level != 0 {
            self.pc = pc;
            let _ = writeln!(self, "{pc}: {reason}");
        }
    }

    fn finish(&mut self, error: Option<&SystemError>, start: u64, slots: u32) {
        if let Some(error) = error {
            let pc = self.pc;
            let _ = writeln!(self, "{pc}: verification failed: {error:?}");
        } else if self.level & LEVEL2 == 0 {
            self.peak = self.pos;
            self.pos = 0;
        }
        if self.level & STATS != 0 {
            let elapsed = now_ns().saturating_sub(start) / 1000;
            let _ = writeln!(self, "verification time {elapsed} usec");
            if let Some(depth) = self.stack_depth {
                let _ = writeln!(self, "stack depth {depth}");
            }
        }
        let processed = self.processed;
        let _ = writeln!(
            self,
            "processed {processed} insns ({slots} instruction slots) during verification"
        );
        if self.size != 0 && !self.fault {
            self.fault = self.terminate().is_err();
        }
    }

    fn store(&self, offset: usize, bytes: &[u8]) -> Result<()> {
        let address = self.base.checked_add(offset).ok_or(SystemError::EFAULT)?;
        UserBufferWriter::new(address as *mut u8, bytes.len(), true)?
            .copy_to_user_protected(bytes, 0)?;
        Ok(())
    }

    fn load(&self, offset: usize, bytes: &mut [u8]) -> Result<()> {
        let address = self.base.checked_add(offset).ok_or(SystemError::EFAULT)?;
        UserBufferReader::new(address as *const u8, bytes.len(), true)?
            .copy_from_user_protected(bytes, 0)?;
        Ok(())
    }

    fn append(&self, bytes: &[u8]) -> Result<()> {
        // Reserve one byte for the terminator in both modes.
        let capacity = self.size - 1;
        if self.level & FIXED != 0 {
            if self.pos < capacity {
                self.store(self.pos, &bytes[..bytes.len().min(capacity - self.pos)])?;
            }
        } else {
            let n = bytes.len().min(capacity);
            let tail = &bytes[bytes.len() - n..];
            let at = (self.pos + bytes.len() - n) % capacity;
            let first = n.min(capacity - at);
            self.store(at, &tail[..first])?;
            if first < n {
                self.store(0, &tail[first..])?;
            }
        }
        Ok(())
    }

    fn terminate(&self) -> Result<()> {
        let capacity = self.size - 1;
        if self.level & FIXED == 0 && capacity != 0 && self.pos > capacity {
            let shift = self.pos % capacity;
            if shift != 0 {
                // Rotate the ring left using bounded scratch space.
                self.reverse(0, shift)?;
                self.reverse(shift, capacity)?;
                self.reverse(0, capacity)?;
            }
        }
        self.store(self.pos.min(capacity), &[0])
    }

    fn reverse(&self, mut start: usize, mut end: usize) -> Result<()> {
        let mut left = [0u8; 128];
        let mut right = [0u8; 128];
        while end - start > 1 {
            let n = left.len().min((end - start) / 2);
            end -= n;
            self.load(start, &mut left[..n])?;
            self.load(end, &mut right[..n])?;
            left[..n].reverse();
            right[..n].reverse();
            self.store(start, &right[..n])?;
            self.store(end, &left[..n])?;
            start += n;
        }
        Ok(())
    }
}

impl Write for VerifierLog {
    fn write_str(&mut self, text: &str) -> fmt::Result {
        if self.size > 1 && !self.fault && !text.is_empty() {
            self.fault = self.append(text.as_bytes()).is_err();
        }
        // Continue measuring even after the first failed user copy.
        self.pos += text.len();
        Ok(())
    }
}
