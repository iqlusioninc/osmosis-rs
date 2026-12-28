//! v33 Stableswap reserve solver. All intermediates are in 10^-36 units.
//! The shifted polynomial and one-sided relative tolerance match osmomath.

use anyhow::{Context as _, Result, bail, ensure};
use num_bigint::BigInt;
use num_integer::Integer as _;
use num_traits::{Signed as _, Zero as _};

use super::{Kind, NoQuote, Stableswap};
use crate::fees::{Int, LegacyDec};
use crate::fixed::{BIG, DEC, Precision};
use crate::pools::positive;

fn unit() -> BigInt {
    BigInt::from(BIG.clone())
}

fn mul(x: &BigInt, y: &BigInt) -> BigInt {
    Precision::Double.round(&(x * y))
}

// BigDec.Quo computes an extra 36 digits before banker's rounding.
fn quotient(x: &BigInt, y: &BigInt) -> Result<BigInt> {
    ensure!(
        !x.is_negative() && y.is_positive(),
        "invalid Stableswap ratio"
    );
    Ok(Precision::Double.quotient(x, y)?)
}

fn invariant(x: &BigInt, y: &BigInt, rest: &BigInt) -> BigInt {
    let sum = mul(x, x) + mul(y, y) + rest;
    mul(&mul(x, &sum), y)
}

struct Polynomial {
    original: BigInt,
    linear: BigInt,
    quadratic: BigInt,
    target: BigInt,
}

impl Polynomial {
    fn evaluate(&self, reserve: &BigInt) -> BigInt {
        let out = &self.original - reserve;
        let high = mul(&(&self.quadratic - &out), &out);
        mul(&(high + &self.linear), &out)
    }

    fn search(&self, mut low: BigInt, mut high: BigInt) -> Result<BigInt> {
        let tolerance = BigInt::from(10u8).pow(24); // 10^-12 at 36 places
        for _ in 0..256 {
            let mid = (&low + &high) >> 1usize;
            let actual = self.evaluate(&mid);
            if actual < self.target {
                low = mid;
                continue;
            }
            let diff = &actual - &self.target;
            let scale = self.target.abs().min(actual.abs());
            if diff.is_zero() || (!scale.is_zero() && quotient(&diff, &scale)? <= tolerance) {
                return Ok(mid);
            }
            high = mid;
        }
        bail!("Stableswap reserve search did not converge")
    }
}

fn solve(x: &BigInt, y: &BigInt, rest: &BigInt, delta: &BigInt) -> Result<BigInt> {
    ensure!(
        x.is_positive() && y.is_positive() && !rest.is_negative(),
        "invalid Stableswap reserves"
    );
    ensure!(delta.abs() < *y, NoQuote::StableswapReserve);
    let after = y + delta;
    let original = invariant(x, y, rest);
    let ratio = quotient(&invariant(x, &after, rest), &original)?;
    ensure!(ratio.is_positive(), "zero Stableswap invariant ratio");
    let low = if ratio > unit() {
        BigInt::zero()
    } else {
        x.clone()
    };
    let high = if ratio < unit() {
        quotient(x, &ratio)?.div_ceil(&unit()) * unit()
    } else {
        x.clone()
    };
    let common = rest + mul(&after, &after);
    let target = quotient(&original, &after)? - mul(&(mul(x, x) + &common), x);
    let quadratic = x * 3u8;
    let linear = -(mul(&quadratic, x) + common);
    let polynomial = Polynomial {
        original: x.clone(),
        linear,
        quadratic,
        target,
    };
    let out = x - polynomial.search(low, high)?;
    ensure!(out.abs() < *x, "result exceeds Stableswap reserve");
    Ok(out)
}

struct Reserve {
    balance: BigInt,
    factor: BigInt,
}

fn reserves(pool: &Stableswap, input: &str, output: &str) -> Result<(Reserve, Reserve, BigInt)> {
    ensure!(
        pool.pool_liquidity.len() == pool.scaling_factors.len(),
        "Stableswap scaling factor count"
    );
    ensure!(
        (2..=8).contains(&pool.pool_liquidity.len()),
        "invalid Stableswap asset count"
    );
    let mut from = None;
    let mut to = None;
    let mut rest = BigInt::zero();
    for (coin, &factor) in pool.pool_liquidity.iter().zip(&pool.scaling_factors) {
        let factor = BigInt::from(i64::try_from(factor)?);
        ensure!(factor.is_positive(), "invalid Stableswap scaling factor");
        let balance = positive(&coin.amount)?.as_bigint() * unit() / &factor;
        ensure!(
            balance.is_positive() && balance <= BigInt::from(10u8).pow(70),
            "invalid scaled reserve"
        );
        if coin.denom == input {
            ensure!(
                from.replace(Reserve { balance, factor }).is_none(),
                "duplicate Stableswap input"
            );
        } else if coin.denom == output {
            ensure!(
                to.replace(Reserve { balance, factor }).is_none(),
                "duplicate Stableswap output"
            );
        } else {
            rest += mul(&balance, &balance);
        }
    }
    let from = from.context("missing Stableswap input")?;
    let to = to.context("missing Stableswap output")?;
    Ok((from, to, rest))
}

impl Stableswap {
    // v33 approximates the spot price with a fee-free trade of one
    // base unit. Keep the fractional output until BigDec.Dec truncates it.
    pub(crate) fn spot(&self, quote: &str, base: &str) -> Result<LegacyDec> {
        let (from, to, rest) = reserves(self, base, quote)?;
        let principal = unit() / from.factor;
        let out = solve(&to.balance, &from.balance, &rest, &principal)?;
        Ok(LegacyDec::from_scaled(
            out * to.factor / BigInt::from(DEC.clone()),
        )?)
    }
}

pub(super) fn calculate(
    pool: &Stableswap,
    input: &str,
    output: &str,
    amount: &Int,
    kind: Kind,
    retain: &LegacyDec,
) -> Result<Int> {
    let (from, to, rest) = reserves(pool, input, output)?;
    let budget = amount.as_bigint() * unit();
    let retain = retain.as_scaled() * BigInt::from(DEC.clone());
    ensure!(retain.is_positive(), "invalid Stableswap spread");
    let result = match kind {
        Kind::ExactIn => {
            let principal = mul(&(budget / from.factor), &retain);
            let out = solve(&to.balance, &from.balance, &rest, &principal)?;
            out * to.factor / unit()
        }
        Kind::ExactOut => {
            let requested = budget.div_ceil(&to.factor);
            let principal = -solve(&from.balance, &to.balance, &rest, &(-requested))?;
            let before_fee = (principal * unit()).div_ceil(&retain);
            // Scale back, truncate to an SDK decimal, then ceil.
            let decimals = BigInt::from(DEC.clone());
            let sdk = before_fee * from.factor / &decimals;
            sdk.div_ceil(&decimals)
        }
    };
    if kind == Kind::ExactIn && result.is_zero() {
        return Err(NoQuote::ZeroOutput.into());
    }
    ensure!(result.is_positive(), "swap rounds to zero");
    Ok(Int::from_bigint(result)?)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reserve_boundary_and_invalid_denominators() {
        assert!(solve(&unit(), &unit(), &BigInt::zero(), &unit()).is_err());
        assert!(solve(&unit(), &unit(), &BigInt::zero(), &-unit()).is_err());
        assert!(quotient(&unit(), &BigInt::zero()).is_err());
    }
}
