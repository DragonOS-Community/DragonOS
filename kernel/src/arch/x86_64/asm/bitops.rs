#![allow(dead_code)]

/// @brief ffz - 寻找u64中的第一个0所在的位（从第0位开始寻找）
/// 如果x中没有0，返回64。
///
/// @param x 目标u64
/// @return i32 bit-number(0..63) of the first (least significant) zero bit, or 64 if there is none.
#[inline]
pub fn ffz(x: u64) -> i32 {
    // Not `_popcnt64`: the kernel target does not enable the popcnt feature, so
    // calling it is undefined behavior on CPUs without POPCNT.
    (!x).trailing_zeros() as i32
}
