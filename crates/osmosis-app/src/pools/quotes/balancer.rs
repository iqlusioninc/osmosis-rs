//! Balancer weighted constant-product math as used by Osmosis v33.

use super::{Balancer, Kind, NoQuote};
use crate::fees::{Int, LegacyDec as Dec};
use anyhow::{Context as _, Result, bail, ensure};

const MAX_TERMS: i64 = 150_000;

// osmomath.Pow splits the exponent before expanding (1 + x)^fraction.
// The SDK decimal rounding after each operation affects the final coin.
fn pow(base: &Dec, exponent: &Dec) -> Result<Dec> {
    ensure!(
        base.is_positive() && base < &Dec::from_int(&Int::from_u64(2)),
        "power base outside (0, 2)"
    );
    ensure!(!exponent.is_negative(), "negative weight ratio");
    let integer = exponent.truncate_int();
    let fraction = exponent.checked_sub(&integer.to_legacy_dec())?;
    let whole = base.checked_power(integer.to_u64().context("weight ratio too large")?)?;
    if fraction.is_zero() {
        return Ok(whole);
    }
    let fractional = if fraction == Dec::new_with_prec(5, 1)? {
        base.approx_sqrt()?
    } else {
        series(base, &fraction)?
    };
    Ok(whole.checked_mul(&fractional)?)
}

fn series(base: &Dec, fraction: &Dec) -> Result<Dec> {
    let threshold = Dec::new_with_prec(1, 8)?;
    let offset = base.checked_sub(&Dec::one())?;
    let x = offset.abs();
    let mut sum = Dec::one();
    let mut term = Dec::one();
    let mut negative = false;
    for n in 1..=MAX_TERMS {
        let coefficient = fraction.checked_sub(&Int::from_i64(n - 1).to_legacy_dec())?;
        term = term
            .checked_mul(&coefficient.abs())?
            .checked_mul(&x)?
            .checked_quo(&Int::from_i64(n).to_legacy_dec())?;
        if term.is_zero() {
            return Ok(sum);
        }
        negative ^= offset.is_negative() ^ coefficient.is_negative();
        sum = if negative {
            sum.checked_sub(&term)?
        } else {
            sum.checked_add(&term)?
        };
        if n < MAX_TERMS && term < threshold {
            return Ok(sum);
        }
    }
    bail!("Balancer power approximation did not converge")
}

impl Balancer {
    /// Matching calcSingleAssetJoin requires rounding each decimal step.
    /// Only the portion implicitly traded into the other assets pays spread.
    pub(in crate::pools) fn single_join_shares(
        &self,
        denom: &str,
        input: &Int,
        total: &Int,
    ) -> Result<Int> {
        let (reserve, weight) = self.asset(denom)?;
        let total_weight = crate::pools::positive(&self.total_weight)?.to_legacy_dec();
        let normalized = weight.checked_quo(&total_weight)?;
        // Settlement reads the stored SDK integer representation before
        // query normalization so unrelated pool fields round-trip verbatim.
        let raw = self.pool_params.swap_fee.as_bytes();
        let spread = Dec::unmarshal(raw)?;
        ensure!(
            spread.marshal() == raw && !spread.is_negative() && spread < Dec::one(),
            "invalid pool spread"
        );
        let fee = Dec::one().checked_sub(&normalized)?.checked_mul(&spread)?;
        let net = input
            .to_legacy_dec()
            .checked_mul(&Dec::one().checked_sub(&fee)?)?;
        let ratio = reserve.checked_add(&net)?.checked_quo(&reserve)?;
        let growth = pow(&ratio, &normalized)?.checked_sub(&Dec::one())?;
        Ok(growth.checked_mul(&total.to_legacy_dec())?.truncate_int())
    }
}

pub(super) fn calculate(
    pool: &Balancer,
    input: &str,
    output: &str,
    amount: &Int,
    kind: Kind,
    retain: &Dec,
) -> Result<Int> {
    let (x, wx) = pool.asset(input)?;
    let (y, wy) = pool.asset(output)?;
    let fixed = amount.to_legacy_dec();
    let result = match kind {
        Kind::ExactIn => {
            let after = x.checked_add(&fixed.checked_mul(retain)?)?;
            let ratio = pow(&x.checked_quo(&after)?, &wx.checked_quo(&wy)?)?;
            Dec::one()
                .checked_sub(&ratio)?
                .checked_mul(&y)?
                .truncate_int()
        }
        Kind::ExactOut => {
            let after = y.checked_sub(&fixed)?;
            ensure!(after.is_positive(), "insufficient Balancer reserves");
            let ratio = pow(&y.checked_quo(&after)?, &wy.checked_quo(&wx)?)?;
            ratio
                .checked_sub(&Dec::one())?
                .checked_mul(&x)?
                .checked_quo(retain)?
                .ceil()?
                .truncate_int()
        }
    };
    if kind == Kind::ExactIn && result.is_zero() {
        return Err(NoQuote::ZeroOutput.into());
    }
    ensure!(result.is_positive(), "swap rounds to zero");
    Ok(result)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn integral_fractional_and_square_root_paths() -> Result<()> {
        assert_eq!(pow(&"1.25".parse()?, &"2".parse()?)?, "1.5625".parse()?);
        assert_eq!(pow(&"0.25".parse()?, &"0.5".parse()?)?, "0.5".parse()?);
        assert_eq!(pow(&Dec::one(), &"1.33333".parse()?)?, Dec::one());
        assert!(pow(&Dec::zero(), &Dec::one()).is_err());
        assert!(pow(&"2".parse()?, &Dec::one()).is_err());
        Ok(())
    }
}
