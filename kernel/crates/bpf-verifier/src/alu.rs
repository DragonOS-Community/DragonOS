//! Constant folding for scalar operations. An unknown scalar is initialized,
//! but does not supply a value for pruning a branch.

use super::ErrorKind;
use ErrorKind::{InvalidEncoding, Unsupported};

const ALU: u8 = 0x04;
const ALU64: u8 = 0x07;
const JMP: u8 = 0x05;
const JMP32: u8 = 0x06;
const X: u8 = 0x08;

const ADD: u8 = 0x00;
const SUB: u8 = 0x10;
const MUL: u8 = 0x20;
const DIV: u8 = 0x30;
const OR: u8 = 0x40;
const AND: u8 = 0x50;
const LSH: u8 = 0x60;
const RSH: u8 = 0x70;
const NEG: u8 = 0x80;
const MOD: u8 = 0x90;
const XOR: u8 = 0xa0;
const MOV: u8 = 0xb0;
const ARSH: u8 = 0xc0;
const END: u8 = 0xd0;

fn unsigned(value: u64, word: bool) -> u64 {
    if word {
        value as u32 as u64
    } else {
        value
    }
}

fn signed(value: u64, word: bool) -> i64 {
    if word {
        value as i32 as i64
    } else {
        value as i64
    }
}

/// The source bit selects the byte order for END. Its width always comes
/// from the immediate, even for a conversion to big endian.
fn endian(code: u8, lhs: Option<u64>, width: Option<u64>) -> Result<Option<u64>, ErrorKind> {
    if !matches!(width, Some(16 | 32 | 64)) {
        return Err(InvalidEncoding);
    }
    if code & 7 == ALU64 {
        // The pinned backend does not implement unconditional byte swaps.
        return Err(if code & X == 0 {
            Unsupported
        } else {
            InvalidEncoding
        });
    }
    let big = code & X != 0;
    Ok(lhs.map(|value| match width {
        Some(16) => {
            let v = value as u16;
            u64::from(if big { v.swap_bytes() } else { v })
        }
        Some(32) => {
            let v = value as u32;
            u64::from(if big { v.swap_bytes() } else { v })
        }
        _ if big => value.swap_bytes(),
        _ => value,
    }))
}

/// The caller checks register fields and sign-extends immediate operands.
/// MOV overwrites the destination without reading its old value.
pub(super) fn eval(
    code: u8,
    off: i16,
    lhs: Option<u64>,
    rhs: Option<u64>,
) -> Result<Option<u64>, ErrorKind> {
    let word = match code & 7 {
        ALU => true,
        ALU64 => false,
        _ => return Err(InvalidEncoding),
    };
    let op = code & 0xf0;
    let reg = code & X != 0;
    if off != 0 {
        // Linux 6.6 uses off for MOVSX and signed division/remainder.
        // Neither extension is implemented by the pinned rbpf backend.
        return Err(match op {
            MOV if reg && (matches!(off, 8 | 16) || (!word && off == 32)) => Unsupported,
            DIV | MOD if off == 1 && (reg || rhs != Some(0)) => Unsupported,
            _ => InvalidEncoding,
        });
    }
    let bits = if word { 32 } else { 64 };
    match op {
        END => return endian(code, lhs, rhs),
        MOV => return Ok(rhs.map(|v| unsigned(v, word))),
        NEG if reg || rhs != Some(0) => return Err(InvalidEncoding),
        NEG => return Ok(lhs.map(|v| unsigned(v.wrapping_neg(), word))),
        DIV | MOD if !reg && rhs == Some(0) => return Err(InvalidEncoding),
        LSH | RSH | ARSH if !reg && rhs.is_some_and(|n| n >= bits) => return Err(InvalidEncoding),
        _ if op > END => return Err(InvalidEncoding),
        _ => {}
    }

    let Some((a, b)) = lhs.zip(rhs) else {
        return Ok(None);
    };
    let a = unsigned(a, word);
    let b = unsigned(b, word);
    let shift = b & (bits - 1);
    let value = match op {
        ADD => a.wrapping_add(b),
        SUB => a.wrapping_sub(b),
        MUL => a.wrapping_mul(b),
        // Linux do_misc_fixups handles zero register divisors at runtime.
        DIV => a.checked_div(b).unwrap_or(0),
        MOD => a.checked_rem(b).unwrap_or(a),
        OR => a | b,
        AND => a & b,
        XOR => a ^ b,
        LSH => a << shift,
        RSH => a >> shift,
        ARSH => (signed(a, word) >> shift) as u64,
        _ => return Err(InvalidEncoding),
    };
    Ok(Some(unsigned(value, word)))
}

pub(super) fn compare(
    code: u8,
    lhs: Option<u64>,
    rhs: Option<u64>,
) -> Result<Option<bool>, ErrorKind> {
    let word = match code & 7 {
        JMP => false,
        JMP32 => true,
        _ => return Err(InvalidEncoding),
    };
    let op = code & 0xf0;
    let Some((a, b)) = lhs.zip(rhs) else {
        return match op {
            0x10..=0x70 | 0xa0..=0xd0 => Ok(None),
            _ => Err(InvalidEncoding),
        };
    };
    let a = unsigned(a, word);
    let b = unsigned(b, word);
    Ok(Some(match op {
        0x10 => a == b,
        0x20 => a > b,
        0x30 => a >= b,
        0x40 => a & b != 0,
        0x50 => a != b,
        0x60 => signed(a, word) > signed(b, word),
        0x70 => signed(a, word) >= signed(b, word),
        0xa0 => a < b,
        0xb0 => a <= b,
        0xc0 => signed(a, word) < signed(b, word),
        0xd0 => signed(a, word) <= signed(b, word),
        _ => return Err(InvalidEncoding),
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn alu32_wraps_and_clears_the_upper_half() {
        let max = u64::from(u32::MAX);
        assert_eq!(eval(ALU | MOV, 0, None, Some(u64::MAX)), Ok(Some(max)));
        assert_eq!(eval(ALU | SUB, 0, Some(0), Some(1)), Ok(Some(max)));
        assert_eq!(eval(ALU | ARSH, 0, Some(1 << 31), Some(31)), Ok(Some(max)));
        assert_eq!(
            eval(ALU64 | NEG, 0, Some(1 << 63), Some(0)),
            Ok(Some(1 << 63))
        );
    }

    #[test]
    fn register_shifts_and_divisors_differ_from_immediates() {
        assert_eq!(eval(ALU | LSH, 0, None, Some(32)), Err(InvalidEncoding));
        assert_eq!(eval(ALU | LSH | X, 0, Some(1), Some(33)), Ok(Some(2)));
        assert_eq!(eval(ALU64 | DIV, 0, None, Some(0)), Err(InvalidEncoding));
        assert_eq!(eval(ALU64 | DIV | X, 0, Some(7), Some(0)), Ok(Some(0)));
        assert_eq!(
            eval(ALU | MOD | X, 0, Some((1 << 32) + 7), Some(0)),
            Ok(Some(7))
        );
    }

    #[test]
    fn validate_encoding_even_with_unknown_values() {
        assert_eq!(eval(ALU | MOV | X, 8, None, None), Err(Unsupported));
        assert_eq!(eval(ALU | MOV | X, 32, None, None), Err(InvalidEncoding));
        assert_eq!(eval(ALU64 | MOD | X, 1, None, None), Err(Unsupported));
        assert_eq!(eval(ALU | END, 0, None, Some(8)), Err(InvalidEncoding));
        assert_eq!(
            eval(ALU | END, 0, Some(0x123456), Some(16)),
            Ok(Some(0x3456))
        );
        assert_eq!(eval(ALU | END | X, 0, Some(1), Some(64)), Ok(Some(1 << 56)));
    }

    #[test]
    fn comparisons_use_the_selected_width_and_signedness() {
        let bit = Some(1 << 31);
        assert_eq!(compare(JMP32 | 0xc0, bit, Some(0)), Ok(Some(true)));
        assert_eq!(compare(JMP | 0xc0, bit, Some(0)), Ok(Some(false)));
        assert_eq!(compare(JMP32 | 0xa0, bit, Some(0)), Ok(Some(false)));
        assert_eq!(
            compare(JMP32 | 0x10, Some(1 << 32), Some(0)),
            Ok(Some(true))
        );
        assert_eq!(compare(JMP | 0x10 | X, None, Some(0)), Ok(None));
    }
}
