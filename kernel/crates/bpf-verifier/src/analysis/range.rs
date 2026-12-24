//! Inclusive bounds for scalars known to be zero-extended. Exact values,
//! including sign-extended immediates, use the full-width constant path.
use super::Reg;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Bounds {
    pub min: u32,
    pub max: u32,
}

impl Bounds {
    pub fn through(max: u32) -> Self {
        Self { min: 0, max }
    }

    pub fn union(self, other: Self) -> Self {
        Self {
            min: self.min.min(other.min),
            max: self.max.max(other.max),
        }
    }

    pub fn reg(self) -> Reg {
        if self.min == self.max {
            Reg::Scalar(Some(u64::from(self.min)))
        } else {
            Reg::Bounded(self)
        }
    }
}

impl Reg {
    pub(super) fn bounds(self) -> Option<Bounds> {
        match self {
            Self::Scalar(Some(value)) => {
                let n = u32::try_from(value).ok()?;
                Some(Bounds { min: n, max: n })
            }
            Self::Bounded(bounds) => Some(bounds),
            _ => None,
        }
    }

    // Return the taken and fallthrough values. Restrict the compared register
    // only. Equal scalar bounds do not imply that two registers are aliases.
    pub(super) fn split(self, code: u8, rhs: u64) -> (Self, Self) {
        let unchanged = (self, self);
        let word = code & 7 == 6;
        let known = self.bounds();
        if word && known.is_none() {
            // JMP32 leaves the upper half unconstrained.
            return unchanged;
        }
        let rhs = if word { u64::from(rhs as u32) } else { rhs };
        let op = code >> 4;
        let min = known.map_or(0, |b| u64::from(b.min));
        let max = known.map_or(u64::MAX, |b| u64::from(b.max));
        if op == 1 || op == 5 {
            if !(min..=max).contains(&rhs) {
                return unchanged;
            }
            let exact = Self::Scalar(Some(rhs));
            return if op == 1 {
                (exact, self)
            } else {
                (self, exact)
            };
        }
        if matches!(op, 6 | 7 | 12 | 13) {
            // The unsigned order is also the signed order within a sign region.
            let sign = if word { 1 << 31 } else { 1 << 63 };
            if ((min ^ max) | (min ^ rhs)) & sign != 0 {
                return unchanged;
            }
        }
        // Split at the first value of the upper interval. Keep both paths
        // unchanged when the comparison cannot divide the input interval.
        let (cut, upper_taken) = match op {
            2 | 6 => (rhs.saturating_add(1), true),
            3 | 7 => (rhs, true),
            10 | 12 => (rhs, false),
            11 | 13 => (rhs.saturating_add(1), false),
            _ => return unchanged,
        };
        if cut <= min || cut > max || cut - 1 > u64::from(u32::MAX) {
            return unchanged;
        }
        let lower = Bounds {
            min: min as u32,
            max: (cut - 1) as u32,
        }
        .reg();
        let upper = known.map_or(self, |b| {
            Bounds {
                min: cut as u32,
                max: b.max,
            }
            .reg()
        });
        if upper_taken {
            (upper, lower)
        } else {
            (lower, upper)
        }
    }

    // Called after the encoding and scalar operands have been checked.
    pub(super) fn arithmetic_bounds(self, code: u8, rhs: Self) -> Self {
        let word = code & 7 == 4;
        let op = code & 0xf0;
        let unknown = Self::Scalar(None);
        let full = Bounds::through(u32::MAX);
        let fallback = if word && matches!(op, 0x00 | 0x10 | 0x20 | 0x40..=0x70 | 0xa0..=0xc0) {
            full.reg()
        } else {
            unknown
        };
        let narrow = |reg: Reg| match reg {
            Reg::Scalar(Some(n)) if word => Reg::Scalar(Some(u64::from(n as u32))).bounds(),
            _ => reg.bounds().or_else(|| word.then_some(full)),
        };
        let lhs = narrow(self);
        let operand = narrow(rhs);
        match (op, lhs, operand) {
            (0xb0, _, Some(b)) => return b.reg(),
            (0x00, Some(a), Some(b)) if a.max.checked_add(b.max).is_some() => {
                return Bounds {
                    min: a.min + b.min,
                    max: a.max + b.max,
                }
                .reg()
            }
            (0x10, Some(a), Some(b)) if a.min >= b.max => {
                return Bounds {
                    min: a.min - b.max,
                    max: a.max - b.min,
                }
                .reg()
            }
            (0x50, Some(a), Some(b)) => return Bounds::through(a.max.min(b.max)).reg(),
            (0x50, Some(a), None) | (0x50, None, Some(a)) => return Bounds::through(a.max).reg(),
            _ => {}
        }
        let Self::Scalar(Some(n)) = rhs else {
            return fallback;
        };
        let shift = (n & if word { 31 } else { 63 }) as u32;
        let Some(a) = lhs else {
            return match code & 0xf0 {
                0x70 if shift >= 32 => Bounds::through((u64::MAX >> shift) as u32).reg(),
                _ => unknown,
            };
        };
        let result = match code & 0xf0 {
            0x60 if shift < 32 && a.max <= u32::MAX >> shift => Bounds {
                min: a.min << shift,
                max: a.max << shift,
            },
            0x70 => Bounds {
                min: (u64::from(a.min) >> shift) as u32,
                max: (u64::from(a.max) >> shift) as u32,
            },
            _ => return fallback,
        };
        result.reg()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::alu;

    #[test]
    fn comparison_edges_contain_all_concrete_values() {
        for (min, max) in [(0, 6), (0x7fff_fffd, 0x8000_0003), (u32::MAX - 6, u32::MAX)] {
            let input = Bounds { min, max }.reg();
            for op in [1, 2, 3, 5, 6, 7, 10, 11, 12, 13] {
                for class in [5, 6] {
                    let code = op << 4 | class;
                    for rhs in [0, 3, min as u64, max as u64, u64::MAX] {
                        let (taken, other) = input.split(code, rhs);
                        for value in min..=max {
                            let branch = alu::compare(code, Some(value as u64), Some(rhs))
                                .unwrap()
                                .unwrap();
                            let edge = if branch { taken } else { other };
                            let bounds = edge.bounds().unwrap();
                            assert!((bounds.min..=bounds.max).contains(&value));
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn comparisons_refine_both_edges_without_assuming_clean_upper_bits() {
        let input = Bounds::through(9).reg();
        let upper = Bounds { min: 5, max: 9 }.reg();
        let lower = Bounds::through(4).reg();
        for class in [5, 6, 13, 14] {
            for op in [2, 6] {
                assert_eq!(input.split(op << 4 | class, 4), (upper, lower));
            }
            for op in [10, 12] {
                assert_eq!(input.split(op << 4 | class, 5), (lower, upper));
            }
        }
        let unknown = Reg::Scalar(None);
        assert_eq!(unknown.split(0x26, 4), (unknown, unknown));
        assert_eq!(unknown.split(0x25, 4), (unknown, lower));
        assert_eq!(input.split(0x15, 9), (Reg::Scalar(Some(9)), input));
        assert_eq!(input.split(0x55, 9), (input, Reg::Scalar(Some(9))));
    }

    #[test]
    fn arithmetic_contains_concrete_results_across_widths() {
        for (min, max) in [(0, 7), (0x7fff_fffe, 0x8000_0001), (u32::MAX - 3, u32::MAX)] {
            let lhs = Bounds { min, max }.reg();
            for opcode in [0x04, 0x07, 0x14, 0x17, 0x54, 0x57, 0x64, 0x67, 0x74, 0x77] {
                for rhs in [0, 1, 7, 31] {
                    let inferred = lhs.arithmetic_bounds(opcode, Reg::Scalar(Some(rhs)));
                    for input in min..=max {
                        let result = alu::eval(opcode, 0, Some(input as u64), Some(rhs))
                            .unwrap()
                            .unwrap();
                        if let Some(bounds) = inferred.bounds() {
                            assert!(
                                (u64::from(bounds.min)..=u64::from(bounds.max)).contains(&result)
                            );
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn masks_shifts_and_additions_keep_useful_bounds() {
        let unknown = Reg::Scalar(None);
        let constant = |value| Reg::Scalar(Some(value));
        let masked = unknown.arithmetic_bounds(0x57, constant(255));
        assert_eq!(masked, Bounds::through(255).reg());
        let shifted = masked.arithmetic_bounds(0x67, constant(2));
        assert_eq!(shifted, Bounds::through(1020).reg());
        let offset = shifted.arithmetic_bounds(0x07, constant(4));
        assert_eq!(offset, Bounds { min: 4, max: 1024 }.reg());
        assert_eq!(offset.arithmetic_bounds(0x17, constant(5)), unknown);
        assert_eq!(
            unknown.arithmetic_bounds(0x77, constant(60)),
            Bounds::through(15).reg()
        );
        assert_eq!(
            unknown.arithmetic_bounds(0xbc, unknown),
            Bounds::through(u32::MAX).reg()
        );
    }
}
