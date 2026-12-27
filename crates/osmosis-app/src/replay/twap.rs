//! Update the recent and historical price records for a two-token CL pool.

use anyhow::{Context as _, Result, ensure};
use ctypes::{Header, Time};
use num_bigint::{BigInt, BigUint};
use num_traits::{One as _, Zero as _};
use osmosis_state::{Changes, Store};
use prost::Message;

use crate::fees::LegacyDec;
use crate::fixed::{BIG, DEC, round_even};
use crate::pools::Concentrated;

use super::{begin::timestamp, decode, read};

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
        x = round_even(&x * &x, &BIG);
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
    let squared = round_even(sqrt * sqrt, &BIG);
    ensure!(squared >= BigUint::one(), "zero spot price");
    let inverse = round_even(&*BIG * &*BIG * &*BIG / &squared, &BIG);
    let sdk = |value: BigUint| LegacyDec::from_bigint_with_prec(&BigInt::from(value / &*DEC), 18);
    Ok((sdk(inverse)?, sdk(squared)?))
}

fn accumulate(previous: &[u8], value: &LegacyDec, ms: i64) -> Result<Vec<u8>> {
    let delta = value.checked_mul_int64(ms)?;
    Ok(LegacyDec::unmarshal(previous)?
        .checked_add(&delta)?
        .marshal())
}

pub(super) fn update(
    store: &impl Store,
    changes: &mut Changes,
    header: &Header,
    pool: &Concentrated,
    sqrt: &BigUint,
) -> Result<()> {
    let (a, b) = if pool.token0 < pool.token1 {
        (&pool.token0, &pool.token1)
    } else {
        (&pool.token1, &pool.token0)
    };
    let recent = format!("recent_twap|{:020}|{a}|{b}", pool.id).into_bytes();
    let mut record: Record = decode(&read(store, "twap", &recent)?)?;
    ensure!(
        record.id == pool.id && record.denom0 == *a && record.denom1 == *b,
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
    record.geometric = accumulate(&record.geometric, &log2(&p0)?, delta)?;
    let (mut p0, mut p1) = spots(sqrt)?;
    if a != &pool.token0 {
        std::mem::swap(&mut p0, &mut p1);
    }
    ensure!(!p0.is_zero() && !p1.is_zero(), "invalid CL spot prices");
    record.price0 = p0.marshal();
    record.price1 = p1.marshal();
    record.height = header.height;
    record.time = prost_types::Timestamp {
        seconds: header.time.seconds,
        nanos: header.time.nanos,
    };
    let history = format!(
        "historical_pool_index|{}|{a}|{b}|{}",
        pool.id,
        timestamp(header.time)?
    );
    let value = record.encode_to_vec();
    changes.set("twap", recent, value.clone());
    changes.set("twap", history.into_bytes(), value);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn osmomath_logarithm_and_spot_price() -> Result<()> {
        assert!(log2(&LegacyDec::zero()).is_err());
        assert!(log2(&LegacyDec::one())?.is_zero());
        assert_eq!(log2(&"0.5".parse()?)?.to_string(), "-1.000000000000000000");
        assert_eq!(
            log2(&"70.245373499276960076".parse()?)?.to_string(),
            "6.134331304570432157"
        );
        let sqrt = "119142629502508398963464742638562255".parse()?;
        let (p0, p1) = spots(&sqrt)?;
        assert_eq!(p0.to_string(), "70.447508531702309027");
        assert_eq!(p1.to_string(), "0.014194966164771984");
        Ok(())
    }
}
