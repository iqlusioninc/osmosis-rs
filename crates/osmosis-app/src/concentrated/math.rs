//! One concentrated-liquidity swap step, following v33's swapstrategy.
//!
//! Sqrt prices and intermediate deltas are scaled by 10^36. Liquidity,
//! specified amounts, spread and returned step amounts use 10^18.
//! The rounding points in the Go operations are significant.

use std::sync::LazyLock;

use anyhow::{Result, ensure};
use num_bigint::BigUint;
use num_integer::Integer as _;
use num_traits::Zero as _;

use super::{Direction, Kind};

pub(super) static DEC: LazyLock<BigUint> = LazyLock::new(|| BigUint::from(10u8).pow(18));
static BIG: LazyLock<BigUint> = LazyLock::new(|| &*DEC * &*DEC);

pub(super) const MIN_TICK: i64 = -108_000_000;
pub(super) const MAX_TICK: i64 = 342_000_000;
const MIN_EXTENDED_TICK: i64 = -270_000_000;
const TICKS_PER_DECADE: i64 = 9_000_000;

/// The spot price in 36-place atomics. Go's signed division rounds toward zero.
fn tick_price(tick: i64) -> Result<BigUint> {
    ensure!(
        (MIN_EXTENDED_TICK..=MAX_TICK).contains(&tick),
        "out-of-range tick {tick}"
    );
    if tick == MIN_EXTENDED_TICK {
        return Ok(BigUint::from(1_000_000u64));
    }
    let decade = tick / TICKS_PER_DECADE;
    let offset = tick % TICKS_PER_DECADE;
    let (base, exponent) = if tick < 0 {
        (10_000_000, 29 + decade)
    } else {
        (1_000_000, 30 + decade)
    };
    Ok(BigUint::from(u64::try_from(base + offset)?)
        * BigUint::from(10u8).pow(u32::try_from(exponent)?))
}

pub(super) fn tick_sqrt(tick: i64) -> Result<BigUint> {
    let mut square = tick_price(tick)?;
    // Preserve the original SDK decimal rounding in the launch range.
    if tick < MIN_TICK {
        square *= &*BIG;
    }
    let mut root = square.sqrt();
    if &root * &root < square {
        root += 1u8;
    }
    if tick >= MIN_TICK {
        root *= &*DEC;
    }
    Ok(root)
}

/// Largest tick whose rounded-up sqrt price is at most the given price.
/// Comparing squares avoids repeated square roots and floating point.
pub(super) fn tick_at(sqrt: &BigUint) -> Result<i64> {
    ensure!(
        *sqrt >= tick_sqrt(MIN_TICK)? && *sqrt <= tick_sqrt(MAX_TICK)?,
        "sqrt price out of range"
    );
    let units = sqrt / &*DEC;
    let square = &units * &units;
    let (mut lo, mut hi) = (MIN_TICK, MAX_TICK + 1);
    while hi - lo > 1 {
        let mid = lo + (hi - lo) / 2;
        if tick_price(mid)? <= square {
            lo = mid;
        } else {
            hi = mid;
        }
    }
    Ok(lo)
}

fn round_even(value: BigUint, scale: &BigUint) -> BigUint {
    let (mut q, rem) = value.div_rem(scale);
    let twice = rem << 1usize;
    if &twice > scale || (&twice == scale && q.is_odd()) {
        q += 1u8;
    }
    q
}

/// Input is rounded up to a whole token. Output retains 36 decimal
/// places until the strategy converts it to an SDK decimal.
fn deltas(
    direction: Direction,
    start: &BigUint,
    end: &BigUint,
    liquidity: &BigUint,
) -> (BigUint, BigUint) {
    let (low, high) = if start < end {
        (start, end)
    } else {
        (end, start)
    };
    let product = (high - low) * liquidity;
    match direction {
        Direction::Decreasing => {
            let scaled = product.div_ceil(&DEC);
            let per_high = (scaled * &*BIG).div_ceil(high);
            let input = per_high.div_ceil(low) * &*DEC;
            (input, product / &*DEC)
        }
        Direction::Increasing => {
            let input = round_even(product.clone(), &DEC).div_ceil(&BIG) * &*DEC;
            let output = ((product / &*DEC) * &*BIG / high) * &*BIG / low;
            (input, output)
        }
    }
}

#[derive(Debug)]
pub(super) struct Step {
    pub price: BigUint,
    pub input: BigUint,
    pub output: BigUint,
    pub spread: BigUint,
}

pub(super) struct Bucket<'a> {
    pub direction: Direction,
    pub liquidity: &'a BigUint,
    pub price: &'a BigUint,
    pub target: &'a BigUint,
    pub spread: &'a BigUint,
}

impl Bucket<'_> {
    /// Compute the next price for a partial fill. Amount uses 36 places.
    fn partial(&self, kind: Kind, amount: &BigUint) -> Result<BigUint> {
        let l = self.liquidity;
        let p = self.price;
        ensure!(!l.is_zero(), "cannot partially fill a zero-liquidity range");
        if amount.is_zero() {
            return Ok(p.clone());
        }
        let price = match (self.direction, kind) {
            (Direction::Decreasing, Kind::ExactIn) => {
                let denominator = l * &*DEC + amount * p / &*BIG;
                ((l * p).div_ceil(&DEC) * &*BIG).div_ceil(&denominator)
            }
            (Direction::Increasing, Kind::ExactIn) => p + amount * &*DEC / l,
            (Direction::Decreasing, Kind::ExactOut) => {
                let diff = (amount * &*DEC).div_ceil(l);
                ensure!(p > &diff, "insufficient token1 liquidity");
                p - diff
            }
            (Direction::Increasing, Kind::ExactOut) => {
                let product = (amount * p).div_ceil(&BIG);
                let total = l * &*DEC;
                ensure!(total > product, "insufficient token0 liquidity");
                ((l * p).div_ceil(&DEC) * &*BIG).div_ceil(&(total - product))
            }
        };
        Ok(price)
    }

    pub fn swap(&self, kind: Kind, remaining: &BigUint) -> Result<Step> {
        ensure!(
            !self.price.is_zero() && !self.target.is_zero(),
            "zero sqrt price"
        );
        ensure!(self.spread < &*DEC, "invalid spread factor");
        let retain = &*DEC - self.spread;
        let (mut input, mut output) =
            deltas(self.direction, self.price, self.target, self.liquidity);
        let (available, required) = match kind {
            Kind::ExactIn => (remaining * &retain, &input * &*DEC),
            Kind::ExactOut => (remaining * &*DEC, output.clone()),
        };
        let mut price = if available >= required {
            self.target.clone()
        } else {
            self.partial(kind, &available)?
        };
        let reached = &price == self.target;
        if !reached {
            (input, output) = deltas(self.direction, self.price, &price, self.liquidity);
            // v33 retries the step with whole input when a fraction left
            // after crossing a tick would round the charge above the budget.
            if kind == Kind::ExactIn && &input > remaining && !self.spread.is_zero() {
                let whole = remaining / &*DEC * &*DEC;
                price = self.partial(kind, &(whole * &retain))?;
                (input, output) = deltas(self.direction, self.price, &price, self.liquidity);
            }
        }
        let valid = match self.direction {
            Direction::Decreasing => self.target <= &price && &price <= self.price,
            Direction::Increasing => self.price <= &price && &price <= self.target,
        };
        ensure!(valid, "computed price left the active range");
        let mut output = output / &*DEC;
        if kind == Kind::ExactOut && &output > remaining {
            output.clone_from(remaining);
        }
        let spread = if self.spread.is_zero() {
            BigUint::zero()
        } else if reached || kind == Kind::ExactOut {
            let ratio = (self.spread * &*DEC).div_ceil(&retain);
            (&input * ratio).div_ceil(&DEC)
        } else {
            ensure!(&input <= remaining, "input exceeded budget");
            remaining - &input
        };
        ensure!(
            &price != self.price || (input.is_zero() && output.is_zero()),
            "amounts consumed without price movement"
        );
        Ok(Step {
            price,
            input,
            output,
            spread,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tick_boundary_is_inclusive() -> Result<()> {
        assert_eq!(tick_sqrt(0)?, *BIG);
        for tick in [
            MIN_TICK,
            -99_000_000,
            -17_576_419,
            -9_000_001,
            -9_000_000,
            -1,
            0,
            1,
            9_000_000,
            MAX_TICK,
        ] {
            let price = tick_sqrt(tick)?;
            assert_eq!(tick_at(&price)?, tick);
            if tick > MIN_TICK {
                assert_eq!(tick_at(&(price - 1u8))?, tick - 1);
            }
        }
        assert!(tick_sqrt(MAX_TICK + 1).is_err());
        assert!(tick_at(&BigUint::zero()).is_err());
        Ok(())
    }
}
