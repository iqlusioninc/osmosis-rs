//! Shared fixed-point scales and half-to-even rounding for Osmosis v33.

use num_bigint::BigUint;
use num_integer::Integer as _;
use std::sync::LazyLock;

pub(crate) static DEC: LazyLock<BigUint> = LazyLock::new(|| BigUint::from(10u8).pow(18));
pub(crate) static BIG: LazyLock<BigUint> = LazyLock::new(|| &*DEC * &*DEC);

// For signed values, round the magnitude before restoring the sign.
pub(crate) fn round_even(value: BigUint, scale: &BigUint) -> BigUint {
    let (mut q, rem) = value.div_rem(scale);
    let twice = rem << 1usize;
    if &twice > scale || (&twice == scale && q.is_odd()) {
        q += 1u8;
    }
    q
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn ties_go_to_the_even_integer() {
        for (input, expected) in [(14u8, 1u8), (15, 2), (16, 2), (24, 2), (25, 2), (26, 3)] {
            assert_eq!(
                round_even(input.into(), &10u8.into()),
                BigUint::from(expected)
            );
        }
    }
}
