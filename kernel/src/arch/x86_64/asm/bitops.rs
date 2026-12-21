#![allow(dead_code)]

/// Returns the index of the least significant zero bit, or 64 if all bits are set.
#[inline]
pub fn ffz(x: u64) -> i32 {
    // The baseline x86-64 target does not guarantee POPCNT.
    (!x).trailing_zeros() as i32
}
