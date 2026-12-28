//! Accrue the remaining incentives to the block time using v33's
//! active liquidity, including the truncation before per-share scaling.

use anyhow::{Result, bail, ensure};
use celestia_proto::cosmos::base::v1beta1::DecCoin as RawCoin;
use cosmos_sdk_coins::{self as coins, DecCoin};
use prost::Message;

use super::{
    Changes, Concentrated, Int, LegacyDec, OrderedStore, STORE, Time, age, decimal, decode, fees,
    time,
};

pub(super) const UPTIMES: usize = 6;
const MAX_RECORDS: usize = 64;

#[derive(Clone, Message)]
struct Record {
    #[prost(message, required, tag = "1")]
    remaining: RawCoin,
    #[prost(bytes, tag = "2")]
    rate: Vec<u8>,
    #[prost(bytes, tag = "3")]
    start: Vec<u8>,
}

fn bucket(prefix: &str, key: &[u8]) -> Result<usize> {
    let suffix = std::str::from_utf8(&key[prefix.len()..])?;
    let mut fields = suffix.split('|');
    let index: usize = fields.next().unwrap_or_default().parse()?;
    let id: u64 = fields.next().unwrap_or_default().parse()?;
    ensure!(
        index < UPTIMES && id > 0 && suffix == format!("{index}|{id}|"),
        "invalid incentive key"
    );
    Ok(index)
}

impl Record {
    fn accrue(&mut self, elapsed: &LegacyDec, active: &LegacyDec, scale: &Int) -> Result<DecCoin> {
        let denom = &self.remaining.denom;
        fees::validate_denom(denom)?;
        let start = decimal(self.remaining.amount.as_bytes())?;
        let rate = decimal(&self.rate)?;
        ensure!(
            start.is_positive() && rate.is_positive(),
            "invalid incentive"
        );
        let emission = elapsed.checked_mul_truncate(&rate)?.min(start.clone());
        let per_share = emission
            .checked_mul_int(scale)?
            .checked_quo_truncate(active)?;
        self.remaining.amount = start.checked_sub(&emission)?.as_scaled().to_string();
        Ok(DecCoin::new(denom, per_share))
    }
}

pub(super) fn accrue(
    store: &impl OrderedStore,
    changes: &mut Changes,
    pool: &Concentrated,
    now: Time,
    scale: &Int,
) -> Result<[Vec<DecCoin>; UPTIMES]> {
    let mut credited: [Vec<DecCoin>; UPTIMES] = Default::default();
    let nanos = age(now, time(&pool.last_liquidity_update)?)?;
    let active = decimal(pool.current_tick_liquidity.as_bytes())?;
    if nanos == 0 {
        return Ok(credited);
    }
    let elapsed = LegacyDec::from_bigint_with_prec(&nanos.into(), 9)?;
    let prefix = format!("\x04|{}|", pool.id);
    let mut cursor = prefix.as_bytes().to_vec();
    // A gap proof supplies the first record and authenticates the end
    // of this prefix. v33's keys always end with a pipe.
    for _ in 0..=MAX_RECORDS {
        let Some(row) = store.neighbors(STORE, &cursor)?.right else {
            return Ok(credited);
        };
        if !row.key.starts_with(prefix.as_bytes()) {
            return Ok(credited);
        }
        ensure!(
            row.key.len() <= 64 && row.key > cursor,
            "invalid incentive order"
        );
        let index = bucket(&prefix, &row.key)?;
        let mut record: Record = decode(&row.value)?;
        if active >= LegacyDec::one() && time(&record.start)? < now {
            let growth = record.accrue(&elapsed, &active, scale)?;
            if !growth.amount.is_zero() {
                credited[index] = coins::add(&credited[index], &[growth])?;
            }
        }
        if record.remaining.amount == "0" {
            changes.remove(STORE, row.key.clone());
        } else {
            changes.set(STORE, row.key.clone(), record.encode_to_vec());
        }
        cursor = row.key;
        cursor.push(0);
    }
    bail!("too many pool incentives")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn elapsed_time_is_fractional_and_emissions_stop_at_zero() -> Result<()> {
        let mut record = Record {
            remaining: RawCoin {
                denom: "uosmo".into(),
                amount: "1500000000000000000".into(),
            },
            rate: LegacyDec::one().marshal(),
            ..Default::default()
        };
        let scale = Int::from_u64(10);
        let half = LegacyDec::unmarshal(b"500000000000000000")?;
        let growth = record.accrue(&half, &LegacyDec::one(), &scale)?;
        assert_eq!(growth.amount, LegacyDec::from_int(&Int::from_u64(5)));
        let two = LegacyDec::from_int(&Int::from_u64(2));
        assert_eq!(record.accrue(&two, &two, &scale)?, growth);
        assert_eq!(record.remaining.amount, "0");
        Ok(())
    }
}
