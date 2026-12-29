//! The same scales and rounding points as SDK LegacyDec and Osmosis BigDec.

use anyhow::{Result, ensure};
use cosmos_sdk_math::{Int, LegacyDec};

pub(crate) use cosmos_sdk_math::{DOUBLE_SCALE as BIG, LEGACY_SCALE as DEC, Precision};

/// `osmomath.SigFigRound` shifts values below 0.1 before rounding.
/// Pool prices use eight places and validator preferences use two.
pub(crate) fn sig_fig_round(mut value: LegacyDec, places: u32) -> Result<LegacyDec> {
    ensure!(
        !value.is_negative(),
        "negative value for significant digit rounding"
    );
    if value.is_zero() {
        return Ok(value);
    }
    let scale = 10_i64
        .checked_pow(places)
        .ok_or_else(|| anyhow::anyhow!("rounding scale overflow"))?;
    let mut factor = Int::from(scale);
    let tenth = LegacyDec::new_with_prec(1, 1)?;
    // Eighteen fractional digits bound the number of leading zeros.
    for _ in 0..18 {
        if value >= tenth {
            break;
        }
        value = value.checked_mul_int64(10)?;
        factor = factor.checked_mul_raw(10)?;
    }
    let rounded = value.checked_mul_int64(scale)?.round_int()?;
    Ok(rounded.to_legacy_dec().checked_quo_int(&factor)?)
}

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
