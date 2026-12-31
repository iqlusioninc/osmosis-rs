//! Update the recent and historical price records for every pair in a changed pool.

use anyhow::{Context as _, Result, ensure};
use ctypes::{Header, Time};
use num_bigint::{BigInt, BigUint};
use num_traits::{One as _, Zero as _};
use osmosis_state::{Changes, Store};
use prost::Message;

use crate::fees::LegacyDec;
use crate::fixed::{BIG, DEC, Precision};
use crate::pools::{Concentrated, Gamm};

use super::{begin::timestamp, decode, read};
mod pruning;
pub(super) use pruning::end_block as prune;
pub(super) use pruning::schedule;

#[derive(Clone, Message)]
struct Record {
    #[prost(uint64, tag = "1")]
    id: u64,
    #[prost(string, tag = "2")]
    denom0: String,
    #[prost(string, tag = "3")]
    denom1: String,
    #[prost(int64, tag = "4")]
    height: i64,
    #[prost(message, required, tag = "5")]
    time: prost_types::Timestamp,
    #[prost(bytes, tag = "6")]
    price0: Vec<u8>,
    #[prost(bytes, tag = "7")]
    price1: Vec<u8>,
    #[prost(bytes, tag = "8")]
    arithmetic0: Vec<u8>,
    #[prost(bytes, tag = "9")]
    arithmetic1: Vec<u8>,
    #[prost(bytes, tag = "10")]
    geometric: Vec<u8>,
    #[prost(bytes, tag = "11")]
    last_error_time: Vec<u8>,
}

// osmomath.BigDec.LogBase2. Normalize into [1, 2), then emit one
// fractional bit per squaring. Every right shift drops its low bit.
fn log2(value: &LegacyDec) -> Result<LegacyDec> {
    ensure!(
        !value.is_negative() && !value.is_zero(),
        "expected positive TWAP price"
    );
    let mut x = value.as_scaled().magnitude() * &*DEC;
    let two = &*BIG << 1usize;
    let mut exponent = 0i64;
    // LegacyDec is bounded to 256 whole bits and 18 decimal places.
    for _ in 0..=256 {
        if x < *BIG {
            x <<= 1usize;
            exponent -= 1;
        } else if x >= two {
            x >>= 1usize;
            exponent += 1;
        } else {
            break;
        }
    }
    ensure!(x >= *BIG && x < two, "TWAP price out of range");
    let mut fraction = BigUint::zero();
    let mut bit = &*BIG >> 1usize;
    for _ in 0..300 {
        if bit.is_zero() {
            break;
        }
        x = Precision::Double.round_unsigned(&(&x * &x));
        if x >= two {
            x >>= 1usize;
            fraction += &bit;
        }
        bit >>= 1usize;
    }
    let result = BigInt::from(exponent) * BigInt::from(BIG.clone()) + BigInt::from(fraction);
    Ok(LegacyDec::from_bigint_with_prec(
        &(result / BigInt::from(DEC.clone())),
        18,
    )?)
}

// Pool.SpotPrice squares a 36-place price, then truncates either the
// product or its reciprocal to SDK precision. The reciprocal follows
// BigDec.Quo's extra guard digits before rounding.
pub(super) fn spots(sqrt: &BigUint) -> Result<(LegacyDec, LegacyDec)> {
    let squared = Precision::Double.round_unsigned(&(sqrt * sqrt));
    ensure!(squared >= BigUint::one(), "zero spot price");
    let inverse = Precision::Double.quotient_unsigned(&BIG, &squared)?;
    let sdk = |value: BigUint| LegacyDec::from_bigint_with_prec(&BigInt::from(value / &*DEC), 18);
    Ok((sdk(inverse)?, sdk(squared)?))
}

fn accumulate(previous: &[u8], value: &LegacyDec, ms: i64) -> Result<Vec<u8>> {
    let delta = value.checked_mul_int64(ms)?;
    Ok(LegacyDec::unmarshal(previous)?
        .checked_add(&delta)?
        .marshal())
}

// Each changed pool contributes its last prices in this block. A
// GAMM pool can have up to eight assets. Retain its final reserves
// and compute the full set of pairs only once during EndBlock.
pub(super) enum Prices {
    Gamm(Gamm),
    Concentrated(Pair),
}

impl Prices {
    pub(super) fn concentrated(pool: &Concentrated) -> Result<Self> {
        Ok(Self::Concentrated(Pair::concentrated(pool)?))
    }

    pub(super) fn osmo_spot(&self, denom: &str) -> Result<LegacyDec> {
        match self {
            Self::Gamm(pool) => pool.spot("uosmo", denom),
            Self::Concentrated(pair) => pair.osmo_spot(denom),
        }
    }
}

/// The price of each denomination in terms of the other, ordered by the
/// TWAP keeper's canonical denomination pair.
pub(super) struct Pair {
    id: u64,
    denom0: String,
    denom1: String,
    price0: LegacyDec,
    price1: LegacyDec,
    price_error: bool,
}

impl Pair {
    fn new(
        id: u64,
        a: &str,
        b: &str,
        first: LegacyDec,
        second: LegacyDec,
        price_error: bool,
    ) -> Result<Self> {
        ensure!(a != b, "repeated TWAP denomination");
        ensure!(
            price_error || (first.is_positive() && second.is_positive()),
            "zero spot price"
        );
        let (a, b, price0, price1) = if a < b {
            (a, b, first, second)
        } else {
            (b, a, second, first)
        };
        Ok(Self {
            id,
            denom0: a.to_owned(),
            denom1: b.to_owned(),
            price0,
            price1,
            price_error,
        })
    }

    fn concentrated(pool: &Concentrated) -> Result<Self> {
        let raw = &pool.current_sqrt_price;
        ensure!(
            (1..=96).contains(&raw.len()) && raw.bytes().all(|d| d.is_ascii_digit()),
            "invalid CL price"
        );
        // v33 Pool.SpotPrice truncates to SDK precision before the
        // keeper checks [10^-12, 10^38]. TWAP replaces only the failed
        // direction with zero, retaining the other spot and its accrual.
        let (first, second) = spots(&raw.parse()?)?;
        let min = BigUint::from(1_000_000u64);
        let max = &*DEC * 10u128.pow(38);
        let bounded = |price: LegacyDec| {
            let scaled = price.as_scaled().magnitude();
            if scaled < &min || scaled > &max {
                LegacyDec::zero()
            } else {
                price
            }
        };
        let first = bounded(first);
        let second = bounded(second);
        let error = first.is_zero() || second.is_zero();
        Self::new(pool.id, &pool.token0, &pool.token1, first, second, error)
    }

    fn osmo_spot(&self, denom: &str) -> Result<LegacyDec> {
        if self.denom0 == "uosmo" && self.denom1 == denom {
            return Ok(self.price0.clone());
        }
        ensure!(
            self.denom1 == "uosmo" && self.denom0 == denom,
            "volume reference pair mismatch"
        );
        Ok(self.price1.clone())
    }
}

pub(super) fn update(
    store: &impl Store,
    changes: &mut Changes,
    header: &Header,
    prices: Prices,
) -> Result<()> {
    match prices {
        Prices::Concentrated(pair) => update_pair(store, changes, header, pair),
        Prices::Gamm(pool) => {
            let denoms = pool.denoms();
            for (i, &a) in denoms.iter().enumerate() {
                for &b in &denoms[i + 1..] {
                    // Go rounds the two directions independently. Even
                    // pairs untouched by the trade accrue elapsed time.
                    let first = pool.observe(a, b)?;
                    let second = pool.observe(b, a)?;
                    let pair = Pair::new(
                        pool.id(),
                        a,
                        b,
                        first.price,
                        second.price,
                        first.error.is_some() || second.error.is_some(),
                    )?;
                    update_pair(store, changes, header, pair)?;
                }
            }
            Ok(())
        }
    }
}

fn update_pair(
    store: &impl Store,
    changes: &mut Changes,
    header: &Header,
    prices: Pair,
) -> Result<()> {
    let Pair {
        id,
        denom0: a,
        denom1: b,
        price0,
        price1,
        price_error,
    } = prices;
    let recent = format!("recent_twap|{id:020}|{a}|{b}").into_bytes();
    let mut record: Record = decode(&read(store, "twap", &recent)?)?;
    ensure!(
        record.id == id && record.denom0 == a && record.denom1 == b,
        "TWAP record mismatch"
    );
    ensure!(record.height < header.height, "stale TWAP update");
    let last = Time::from_unix(record.time.seconds, record.time.nanos);
    let ms = |t: Time| t.unix_nanos().div_euclid(1_000_000);
    let delta = i64::try_from(ms(header.time) - ms(last)).context("invalid TWAP interval")?;
    ensure!(delta >= 0 && header.time > last, "nonincreasing TWAP time");
    let p0 = LegacyDec::unmarshal(&record.price0)?;
    let p1 = LegacyDec::unmarshal(&record.price1)?;
    record.arithmetic0 = accumulate(&record.arithmetic0, &p0, delta)?;
    record.arithmetic1 = accumulate(&record.arithmetic1, &p1, delta)?;
    // v33 advances both arithmetic totals even for a zero previous
    // price. Its logarithm is undefined, so the geometric total stays put.
    if !p0.is_zero() {
        record.geometric = accumulate(&record.geometric, &log2(&p0)?, delta)?;
    }
    record.price0 = price0.marshal();
    record.price1 = price1.marshal();
    record.height = header.height;
    record.time = prost_types::Timestamp {
        seconds: header.time.seconds,
        nanos: header.time.nanos,
    };
    // getSpotPrices carries the original error time across a recovery.
    // Only the new observations can replace it at this block.
    if price_error {
        record.last_error_time = record.time.encode_to_vec();
    }
    let history = format!(
        "historical_pool_index|{id}|{a}|{b}|{}",
        timestamp(header.time)?
    );
    let value = record.encode_to_vec();
    changes.set("twap", recent, value.clone());
    changes.set("twap", history.into_bytes(), value);
    Ok(())
}

#[cfg(feature = "wasm-runtime")]
mod query;
#[cfg(feature = "wasm-runtime")]
pub(crate) use query::arithmetic_to_now;

#[cfg(test)]
mod balancer;
#[cfg(test)]
mod stableswap;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn concentrated_bounds_apply_per_direction_after_sdk_truncation() -> Result<()> {
        let pair = |sqrt: BigUint| {
            Pair::concentrated(&Concentrated {
                id: 1,
                token0: "a".into(),
                token1: "b".into(),
                current_sqrt_price: sqrt.to_string(),
                ..Default::default()
            })
        };
        let million = 1_000_000u64;
        let floor = &*BIG / million;
        let at = pair(floor.clone())?;
        assert!(!at.price_error);
        assert_eq!(at.price1.marshal(), b"1000000");
        // Squaring rounds at 36 places before truncating to 18.
        assert!(!pair(&floor - 1u8)?.price_error);
        let below = pair(floor - million)?;
        assert!(below.price_error);
        assert!(below.price1.is_zero());
        assert!(below.price0.is_positive());
        let inverse = pair(&*BIG * (million + 1))?;
        assert!(inverse.price_error);
        assert!(inverse.price0.is_zero());
        assert!(inverse.price1.is_positive());
        let ceiling = &*BIG * 10u64.pow(19);
        let at = pair(ceiling.clone())?;
        assert!(at.price_error);
        assert!(at.price0.is_zero());
        assert_eq!(
            at.price1.marshal(),
            format!("1{}", "0".repeat(56)).as_bytes()
        );
        // One BigDec unit above the sqrt boundary survives the truncation.
        let above = pair(ceiling + 1u8)?;
        assert!(above.price_error);
        assert!(above.price0.is_zero());
        assert!(above.price1.is_zero());
        Ok(())
    }

    #[test]
    fn osmomath_logarithm_and_spot_price() -> Result<()> {
        assert!(log2(&LegacyDec::zero()).is_err());
        assert!(log2(&LegacyDec::one())?.is_zero());
        assert_eq!(log2(&"0.5".parse()?)?.to_string(), "-1.000000000000000000");
        assert_eq!(
            log2(&"70.245373499276960076".parse()?)?.to_string(),
            "6.134331304570432157"
        );
        assert!(spots(&BigUint::from(0u8)).is_err());
        let (inverse, price) = spots(&(&*BIG * 3u8))?;
        assert_eq!(price.to_string(), "9.000000000000000000");
        assert_eq!(inverse.to_string(), "0.111111111111111111");
        let sqrt = "119142629502508398963464742638562255".parse()?;
        let (p0, p1) = spots(&sqrt)?;
        assert_eq!(p0.to_string(), "70.447508531702309027");
        assert_eq!(p1.to_string(), "0.014194966164771984");
        Ok(())
    }
}
