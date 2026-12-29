//! Arithmetic TWAP over a proven historical record and the most recent one.

use anyhow::{Context as _, Result, ensure};
use ctypes::Time;
use osmosis_state::OrderedStore;
use prost::Message;

use super::{Record, decode, read, timestamp};
use crate::fees::{LegacyDec, validate_denom};

#[derive(Clone, Message)]
struct Request {
    #[prost(uint64, tag = "1")]
    id: u64,
    #[prost(string, tag = "2")]
    base: String,
    #[prost(string, tag = "3")]
    quote: String,
    #[prost(message, required, tag = "4")]
    start: prost_types::Timestamp,
}

fn time(t: &prost_types::Timestamp) -> Result<Time> {
    ensure!(
        (0..1_000_000_000).contains(&t.nanos),
        "invalid TWAP nanoseconds"
    );
    ensure!(
        cosmos_sdk_types::time::validate_timestamp(t.seconds, t.nanos).is_ok(),
        "invalid TWAP timestamp"
    );
    Ok(Time::from_unix(t.seconds, t.nanos))
}

// CanonicalTimeMs truncates each timestamp before subtracting.
fn duration(later: Time, earlier: Time) -> Result<i64> {
    ensure!(later >= earlier, "negative TWAP interval");
    let ms = |t: Time| t.unix_nanos().div_euclid(1_000_000);
    i64::try_from(ms(later) - ms(earlier)).context("TWAP duration overflow")
}

impl Record {
    fn error_time(&self) -> Result<Time> {
        time(&decode(&self.last_error_time)?)
    }

    fn spot(&self, quote: &str) -> Result<LegacyDec> {
        let price = LegacyDec::unmarshal(if quote == self.denom0 {
            &self.price0
        } else {
            &self.price1
        })?;
        ensure!(price > LegacyDec::zero(), "invalid TWAP spot");
        Ok(price)
    }

    fn arithmetic(&self, quote: &str, at: Time) -> Result<LegacyDec> {
        let previous = if quote == self.denom0 {
            &self.arithmetic0
        } else {
            &self.arithmetic1
        };
        let delta = duration(at, time(&self.time)?)?;
        let accrued = self.spot(quote)?.checked_mul_int64(delta)?;
        Ok(LegacyDec::unmarshal(previous)?.checked_add(&accrued)?)
    }
}

pub(crate) fn arithmetic_to_now(
    store: &impl OrderedStore,
    now: Time,
    data: &[u8],
) -> Result<Vec<u8>> {
    ensure!(data.len() <= 320, "oversized arithmetic TWAP request");
    let Request {
        id,
        base,
        quote,
        start,
    } = decode(data)?;
    validate_denom(&base)?;
    validate_denom(&quote)?;
    ensure!(base != quote, "identical TWAP denominations");
    let start = time(&start)?;
    let elapsed = duration(now, start)?;
    let (a, b) = if base < quote {
        (&base, &quote)
    } else {
        (&quote, &base)
    };
    // The Go keeper reverse-scans below this exclusive suffix. Its
    // immediate predecessor gives the same answer with one gap proof.
    let prefix = format!("historical_pool_index|{id}|{a}|{b}|");
    let bound = format!("{prefix}{}.", timestamp(start)?);
    let previous = store
        .neighbors("twap", bound.as_bytes())?
        .left
        .context("missing TWAP history")?;
    let check = |data: &[u8]| -> Result<Record> {
        let r: Record = decode(data)?;
        ensure!(
            r.id == id && r.denom0 == *a && r.denom1 == *b,
            "TWAP record mismatch"
        );
        ensure!(
            LegacyDec::unmarshal(&r.price0)? > LegacyDec::zero(),
            "TWAP zero price"
        );
        Ok(r)
    };
    let before = check(&previous.value)?;
    let recorded = time(&before.time)?;
    ensure!(
        recorded <= start && previous.key == format!("{prefix}{}", timestamp(recorded)?).as_bytes(),
        "incorrect TWAP history key"
    );
    let recent = format!("recent_twap|{id:020}|{a}|{b}");
    let after = check(&read(store, "twap", recent.as_bytes())?)?;
    let last = time(&after.time)?;
    ensure!(recorded <= last && last <= now, "invalid latest TWAP time");
    ensure!(
        before.error_time()? < recorded && after.error_time()? < start,
        "price error in TWAP window"
    );
    let price = if start == now {
        after.spot(&quote)?
    } else {
        ensure!(
            elapsed > 0,
            "TWAP window shorter than one canonical millisecond"
        );
        let total = after
            .arithmetic(&quote, now)?
            .checked_sub(&before.arithmetic(&quote, start)?)?;
        total.checked_quo_int64(elapsed)?
    };
    Ok(serde_json::to_vec(
        &serde_json::json!({"arithmetic_twap":price.to_string()}),
    )?)
}

#[cfg(test)]
mod tests;
