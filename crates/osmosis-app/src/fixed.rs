//! The same scales and rounding points as SDK LegacyDec and Osmosis BigDec.

pub(crate) use cosmos_sdk_math::{DOUBLE_SCALE as BIG, LEGACY_SCALE as DEC, Precision};

#[cfg(test)]
mod tests {
    use super::*;
    use num_bigint::BigUint;

    #[test]
    fn ties_go_to_the_even_integer() {
        for (precision, places) in [(Precision::Legacy, 18), (Precision::Double, 36)] {
            let tenth = BigUint::from(10u8).pow(places - 1);
            for (input, expected) in [(14u8, 1u8), (15, 2), (16, 2), (24, 2), (25, 2), (26, 3)] {
                assert_eq!(
                    precision.round_unsigned(&(&tenth * input)),
                    BigUint::from(expected)
                );
            }
        }
    }
}
