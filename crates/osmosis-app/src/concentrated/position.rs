//! Position exits use the same signed deltas as swaps. Withdrawal
//! rounds down to whole coins. Depositing rounds each input up.

use anyhow::{Result, ensure};
use num_bigint::BigUint;
use num_traits::Zero as _;

use super::{Concentrated, Direction, Int, LegacyDec, decimal, math, unsigned};
use crate::fixed::{BIG, DEC, Precision};

pub(crate) struct Range {
    lower: BigUint,
    price: BigUint,
    upper: BigUint,
    pub(crate) full: bool,
}

fn whole(value: BigUint) -> Result<Int> {
    Ok(Int::from_bigint(value.into())?)
}

// osmomath.BigDec.QuoMut applies half-even at 36 places. The subsequent
// conversion to an SDK decimal truncates the lower 18 places.
fn quotient(value: BigUint, difference: BigUint) -> Result<BigUint> {
    Ok(Precision::Double.quotient_unsigned(&value, &difference)? / &*DEC)
}

/// The first position prices the pool from the desired amounts, before
/// either side is rounded for transfer. Go computes the square root at
/// 18 places, promotes it to BigDec, then rounds only the tick to spacing.
pub(crate) fn initialize(pool: &mut Concentrated, desired: &[Int; 2]) -> Result<()> {
    ensure!(
        desired.iter().all(Int::is_positive),
        "initial position needs both assets"
    );
    let spacing = i64::try_from(pool.tick_spacing)?;
    ensure!(spacing > 0, "invalid initial tick spacing");
    let spot = desired[1]
        .to_legacy_dec()
        .checked_quo(&desired[0].to_legacy_dec())?;
    let root = math::sqrt_ceil(spot.as_scaled().magnitude() * &*DEC) * &*DEC;
    let tick = math::tick_at(&root)?;
    let rounded = tick - tick.rem_euclid(spacing);
    ensure!(
        rounded >= math::MIN_TICK,
        "initial tick below supported range"
    );
    pool.current_tick = rounded;
    pool.current_sqrt_price = root.to_string();
    Ok(())
}

impl Range {
    pub(crate) fn for_deposit(pool: &Concentrated, lo: i64, hi: i64) -> Result<Self> {
        let range = Self::for_exit(pool, lo, hi)?;
        // Go sizes the deposit by price, but selects the coins to
        // transfer by tick. Only clamp when the two agree.
        if !(lo..hi).contains(&pool.current_tick) {
            let current = unsigned(&pool.current_sqrt_price, "sqrt price")?;
            ensure!(!current.is_zero(), "pool has no price");
            if pool.current_tick < lo {
                ensure!(current <= range.lower, "price above lower tick");
            } else {
                ensure!(current >= range.upper, "price below upper tick");
            }
        }
        Ok(range)
    }

    pub(crate) fn for_exit(pool: &Concentrated, lo: i64, hi: i64) -> Result<Self> {
        let spacing = i64::try_from(pool.tick_spacing)?;
        ensure!(
            spacing > 0 && lo % spacing == 0 && hi % spacing == 0,
            "invalid position spacing"
        );
        ensure!(
            lo >= math::MIN_TICK && lo < hi && hi <= math::MAX_TICK,
            "unsupported position range"
        );
        let lower = math::tick_sqrt(lo)?;
        let upper = math::tick_sqrt(hi)?;
        // CalcActualAmounts uses the entire range for a one-sided
        // withdrawal. Tick membership, including the lower boundary,
        // decides whether to use the actual pool price.
        let price = if pool.current_tick < lo {
            lower.clone()
        } else if pool.current_tick >= hi {
            upper.clone()
        } else {
            let current = unsigned(&pool.current_sqrt_price, "sqrt price")?;
            ensure!(
                lower <= current && current <= upper,
                "inconsistent pool price"
            );
            current
        };
        ensure!(
            math::tick_at(&lower)? == lo && math::tick_at(&upper)? == hi,
            "noncanonical position boundary"
        );
        Ok(Self {
            lower,
            price,
            upper,
            full: lo == math::MIN_TICK && hi == math::MAX_TICK,
        })
    }

    pub(crate) fn withdraw(&self, shares: &LegacyDec) -> Result<[Int; 2]> {
        ensure!(shares.is_positive(), "nonpositive position liquidity");
        let liquidity = shares.as_scaled().magnitude();
        let (_, first) = math::deltas(Direction::Increasing, &self.price, &self.upper, liquidity);
        let (_, second) = math::deltas(Direction::Decreasing, &self.lower, &self.price, liquidity);
        Ok([whole(first / &*BIG)?, whole(second / &*BIG)?])
    }

    pub(crate) fn deposit(&self, desired: &[Int; 2]) -> Result<(LegacyDec, [Int; 2])> {
        ensure!(!desired.iter().any(Int::is_negative), "negative deposit");
        // GetLiquidityFromAmounts picks just one formula at either
        // endpoint. Evaluating the other one would divide by zero.
        let first = || {
            let product = Precision::Double.round_unsigned(&(&self.price * &self.upper));
            quotient(
                desired[0].as_bigint().magnitude() * product,
                &self.upper - &self.price,
            )
        };
        let second = || {
            quotient(
                desired[1].as_bigint().magnitude() * &*BIG,
                &self.price - &self.lower,
            )
        };
        let liquidity = if self.price == self.lower {
            first()?
        } else if self.price == self.upper {
            second()?
        } else {
            first()?.min(second()?)
        };
        ensure!(!liquidity.is_zero(), "zero deposit liquidity");
        let (first, _) = math::deltas(Direction::Decreasing, &self.price, &self.upper, &liquidity);
        let (second, _) = math::deltas(Direction::Increasing, &self.lower, &self.price, &liquidity);
        // v33 CreatePosition uses desired to size liquidity. It checks
        // minimums and transfers the rounded deltas, which can be one
        // unit higher. The bank checks the full debit against the balance.
        let paid = [whole(first / &*DEC)?, whole(second / &*DEC)?];
        Ok((decimal(&liquidity)?, paid))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn first_deposit_rounds_the_tick_down_but_keeps_the_price() -> Result<()> {
        let mut pool = Concentrated {
            tick_spacing: 100,
            current_sqrt_price: "0".into(),
            ..Default::default()
        };
        let desired = [1_072_000_000, 220_000].map(Int::from_u64);
        for provided in [[1, 0], [0, 1], [0, 0]] {
            assert!(initialize(&mut pool, &provided.map(Int::from_u64)).is_err());
            assert_eq!(pool.current_sqrt_price, "0");
        }
        pool.tick_spacing = 0;
        assert!(initialize(&mut pool, &desired).is_err());
        pool.tick_spacing = 100;
        initialize(&mut pool, &desired)?;
        assert_eq!(pool.current_tick, -34_947_800);
        assert_eq!(
            pool.current_sqrt_price,
            "14325637179442142000000000000000000"
        );
        let raw_tick = math::tick_at(&pool.current_sqrt_price.parse()?)?;
        assert!(raw_tick > pool.current_tick);
        assert!(raw_tick < pool.current_tick + 100);
        Ok(())
    }

    #[test]
    fn pool_1267_rounds_token_zero_up_past_the_liquidity_input() -> Result<()> {
        // Parent at 79,262,574 and MsgCreatePosition response from the
        // following block. The actual transfer is one unit above desired.
        let pool = Concentrated {
            current_sqrt_price: "346776908365335088639706729339107".into(),
            current_tick: -62_797_458,
            tick_spacing: 100,
            ..Default::default()
        };
        let range = Range::for_deposit(&pool, -67_588_400, -60_336_100)?;
        let desired = [5_402_844_348_461_419, 500_740_198].map(Int::from_u64);
        let (liquidity, paid) = range.deposit(&desired)?;
        assert_eq!(liquidity.marshal(), b"4386745517620350557585588745221");
        assert_eq!(paid[0], Int::from_u64(5_402_844_348_461_420));
        assert_eq!(paid[1], desired[1]);
        Ok(())
    }

    #[test]
    fn withdrawing_and_reopening_at_the_recorded_tick() -> Result<()> {
        let mut pool = Concentrated {
            current_sqrt_price: "255113652659542574775690748652278719".into(),
            current_tick: -12_491_703,
            tick_spacing: 100,
            ..Default::default()
        };
        let active = Range::for_deposit(&pool, -13_385_500, -12_379_300)?;
        let old = LegacyDec::unmarshal(b"3612168796549168337304469727")?;
        assert_eq!(
            active.withdraw(&old)?,
            [120_706_664, 65_612_485].map(Int::from_u64)
        );
        let (liquidity, paid) = active.deposit(&[123_301_859, 67_023_154].map(Int::from_u64))?;
        assert_eq!(liquidity.marshal(), b"3689830452018659650916124081");
        assert_eq!(paid, [123_301_859, 67_023_154].map(Int::from_u64));
        let (_, limited) = active.deposit(&[1_000, 100_000].map(Int::from_u64))?;
        assert_eq!(limited[0], Int::from_u64(1_000));
        assert!(limited[1] < Int::from_u64(1_000));
        assert!(active.deposit(&[1, 0].map(Int::from_u64)).is_err());
        assert!(Range::for_deposit(&pool, -13_385_501, -12_379_300).is_err());
        pool.current_tick = -12_379_300;
        assert!(Range::for_deposit(&pool, -13_385_500, -12_379_300).is_err());
        Ok(())
    }

    #[test]
    fn exits_use_one_asset_beyond_each_boundary() -> Result<()> {
        let shares = LegacyDec::unmarshal(b"199645509594559299129470850801410")?;
        let mut pool = Concentrated {
            current_tick: -52_652,
            tick_spacing: 100,
            ..Default::default()
        };
        let below = Range::for_exit(&pool, -50_000, -49_900)?;
        assert_eq!(
            below.withdraw(&shares)?,
            [1_005_753_739, 0].map(Int::from_u64)
        );
        let (coin0, paid) = below.deposit(&[1, 1].map(Int::from_u64))?;
        assert_eq!(paid, [1, 0].map(Int::from_u64));
        assert!(below.deposit(&[0, 1].map(Int::from_u64)).is_err());
        pool.current_tick = -50_000;
        pool.current_sqrt_price = math::tick_sqrt(-50_000)?.to_string();
        let at_lower = Range::for_exit(&pool, -50_000, -49_900)?;
        assert_eq!(at_lower.withdraw(&shares)?, below.withdraw(&shares)?);
        assert_eq!(at_lower.deposit(&paid)?.0, coin0);
        pool.current_tick = -49_900;
        let above = Range::for_exit(&pool, -50_000, -49_900)?;
        let [first, second] = above.withdraw(&shares)?;
        assert!(first.is_zero());
        assert!(second.is_positive());
        let (coin1, paid) = above.deposit(&[1, 1].map(Int::from_u64))?;
        assert_eq!(paid, [0, 1].map(Int::from_u64));
        assert!(above.deposit(&[1, 0].map(Int::from_u64)).is_err());
        assert_eq!(above.deposit(&paid)?.0, coin1);
        assert!(Range::for_exit(&pool, -49_900, -49_900).is_err());
        Ok(())
    }

    #[test]
    fn deposit_below_pool_1922_range_uses_token_zero_only() -> Result<()> {
        let pool = Concentrated {
            current_tick: -34_393_601,
            current_sqrt_price: math::tick_sqrt(-34_393_601)?.to_string(),
            tick_spacing: 100,
            ..Default::default()
        };
        let range = Range::for_deposit(&pool, -34_393_600, -28_022_800)?;
        let desired = [374_146_077_888, 213_608_942].map(Int::from_u64);
        let (liquidity, paid) = range.deposit(&desired)?;
        assert_eq!(liquidity.marshal(), b"13097810852526534688326749990");
        assert_eq!(paid, [374_146_077_888, 0].map(Int::from_u64));
        assert_eq!(range.deposit(&paid)?.0, liquidity);
        Ok(())
    }
}
