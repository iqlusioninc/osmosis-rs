//! v33 concentrated liquidity accounting. Swap steps earn spread on the
//! liquidity before each tick. Uptime uses the pool before the entire swap.

mod incentives;
pub(super) use incentives::Emission;
pub(super) mod position;
#[cfg(test)]
mod tests;

use anyhow::{Result, ensure};
use celestia_proto::cosmos::base::v1beta1::DecCoin as RawCoin;
use cosmos_sdk_coins::{self as coins, DecCoin};
use ctypes::Time;
use osmosis_state::{Changes, OrderedStore, Store};
use prost::Message;

use super::{decode, read, swaps};
use crate::concentrated::{Quote, tick_key};
use crate::fees::{self, Int, LegacyDec};
use crate::pools::Concentrated;
pub(super) use incentives::UPTIMES;

const STORE: &str = "concentratedliquidity";
const MAX_DENOMS: usize = 128;

#[derive(Clone, Message)]
struct Accumulator {
    #[prost(message, repeated, tag = "1")]
    value: Vec<RawCoin>,
    #[prost(bytes, tag = "2")]
    shares: Vec<u8>,
}

#[derive(Clone, Message)]
struct Tick {
    #[prost(bytes, tag = "1")]
    gross: Vec<u8>,
    #[prost(bytes, tag = "2")]
    net: Vec<u8>,
    #[prost(message, repeated, tag = "3")]
    spread: Vec<RawCoin>,
    #[prost(message, required, tag = "4")]
    uptimes: Trackers,
}

#[derive(Clone, Message)]
struct Trackers {
    #[prost(message, repeated, tag = "1")]
    values: Vec<Tracker>,
}

#[derive(Clone, Message)]
struct Tracker {
    #[prost(message, repeated, tag = "1")]
    value: Vec<RawCoin>,
}

fn parse(raw: &[RawCoin]) -> Result<Vec<DecCoin>> {
    ensure!(
        raw.len() <= MAX_DENOMS,
        "too many accumulator denominations"
    );
    let mut previous = "";
    raw.iter()
        .map(|coin| {
            fees::validate_next(previous, &coin.denom)?;
            previous = &coin.denom;
            Ok(DecCoin::new(&coin.denom, decimal(coin.amount.as_bytes())?))
        })
        .collect()
}

fn encode(amounts: &[DecCoin]) -> Vec<RawCoin> {
    amounts
        .iter()
        .map(|coin| RawCoin {
            denom: coin.denom.clone(),
            amount: coin.amount.as_scaled().to_string(),
        })
        .collect()
}

fn decimal(encoded: &[u8]) -> Result<LegacyDec> {
    let value = LegacyDec::unmarshal(encoded)?;
    ensure!(value.marshal() == encoded, "noncanonical liquidity decimal");
    Ok(value)
}

fn time(encoded: &[u8]) -> Result<Time> {
    Ok(Time::from_proto(Some(&decode(encoded)?))?)
}

fn age(now: Time, then: Time) -> Result<i64> {
    let seconds = i128::from(now.seconds) - i128::from(then.seconds);
    let nanos = seconds * 1_000_000_000 + i128::from(now.nanos) - i128::from(then.nanos);
    ensure!(nanos >= 0, "future liquidity timestamp");
    Ok(nanos.try_into()?)
}

// The incentive and spread accumulators migrated different sets of
// older pools. Above each cutoff, all pools use the larger scale.
#[derive(Clone, Copy)]
enum Growth {
    Uptime,
    Spread,
}

impl Growth {
    fn scale(self, store: &impl Store, id: u64) -> Result<Int> {
        let (cutoff, migrated): (u8, &[u64]) = match self {
            Self::Uptime => (
                0x15,
                &[1213, 1260, 1275, 1276, 1281, 1292, 1297, 1298, 1423, 1431],
            ),
            Self::Spread => (0x16, &[1134, 1260, 1261, 1264, 1281, 1423, 1477]),
        };
        if id > swaps::read_u64(store, STORE, &[cutoff])? || migrated.contains(&id) {
            Ok("1000000000000000000000000000".parse()?)
        } else {
            Ok(Int::from_u64(1))
        }
    }
}

type Uptimes = [Vec<DecCoin>; UPTIMES];

pub(super) fn uptime_key(pool: u64, index: usize) -> Vec<u8> {
    format!("accum||acc||\x0c/{pool}/{index}").into_bytes()
}

fn advance_uptimes(
    store: &impl OrderedStore,
    changes: &mut Changes,
    pool: &mut Concentrated,
    now: Time,
) -> Result<Uptimes> {
    let elapsed = age(now, time(&pool.last_liquidity_update)?)?;
    let credit =
        elapsed > 0 && decimal(pool.current_tick_liquidity.as_bytes())? >= LegacyDec::one();
    let emitted = if elapsed > 0 {
        let scale = Growth::Uptime.scale(store, pool.id)?;
        let growth = incentives::accrue(store, changes, pool, now, &scale)?;
        pool.last_liquidity_update = now.to_proto().encode_to_vec();
        growth
    } else {
        Uptimes::default()
    };

    let mut current = Uptimes::default();
    for (i, value) in current.iter_mut().enumerate() {
        let key = uptime_key(pool.id, i);
        let mut record: Accumulator = decode(&read(store, STORE, &key)?)?;
        *value = coins::add(&parse(&record.value)?, &emitted[i])?;
        // AddToAccumulator writes even when no incentives were emitted.
        // An unchanged leaf still contributes its new version to IAVL.
        if credit {
            record.value = encode(value);
            changes.set(STORE, key, record.encode_to_vec());
        }
    }
    Ok(current)
}

fn opposite(outside: &mut Vec<RawCoin>, global: &[DecCoin]) -> Result<()> {
    let (growth, negative) = coins::safe_sub(global, &parse(outside)?)?;
    ensure!(!negative, "tick growth exceeds global rewards");
    *outside = encode(&growth);
    Ok(())
}

fn cross(
    store: &impl Store,
    changes: &mut Changes,
    pool: u64,
    index: i64,
    spread: &[DecCoin],
    uptimes: &Uptimes,
) -> Result<()> {
    let key = tick_key(pool, index);
    let mut tick: Tick = decode(&read(store, STORE, &key)?)?;
    ensure!(tick.uptimes.values.len() == UPTIMES, "wrong uptime count");
    opposite(&mut tick.spread, spread)?;
    for (tracker, global) in tick.uptimes.values.iter_mut().zip(uptimes) {
        opposite(&mut tracker.value, global)?;
    }
    changes.set(STORE, key.to_vec(), tick.encode_to_vec());
    Ok(())
}

// crossTick emits the updated tick before the pool transfers. The keeper
// formats spread growth as sdk.DecCoins and uptime growth as gogo text.
#[cfg(feature = "wasm-runtime")]
pub(super) fn crossing_event(
    store: &impl Store,
    pool: u64,
    index: i64,
) -> Result<(String, String)> {
    use std::fmt::Write as _;

    let tick: Tick = decode(&read(store, STORE, &tick_key(pool, index))?)?;
    ensure!(tick.uptimes.values.len() == UPTIMES, "wrong uptime count");
    let spread = parse(&tick.spread)?
        .iter()
        .map(ToString::to_string)
        .collect::<Vec<_>>()
        .join(",");
    let mut uptime = String::new();
    for tracker in &tick.uptimes.values {
        uptime.push_str("list:<");
        for coin in parse(&tracker.value)? {
            // SDK denominations are validated ASCII without quotes or
            // backslashes. LegacyDec marshals to a scaled integer here.
            write!(
                uptime,
                "uptime_growth_outside:<denom:\"{}\" amount:\"{}\" > ",
                coin.denom,
                coin.amount.as_scaled()
            )?;
        }
        uptime.push_str("> ");
    }
    Ok((spread, uptime))
}

fn spread_per_share(amount: &LegacyDec, active: &LegacyDec, scale: &Int) -> Result<LegacyDec> {
    if active.is_zero() {
        return Ok(LegacyDec::zero());
    }
    Ok(amount
        .checked_mul_int(scale)?
        .checked_quo_truncate(active)?)
}

pub(super) fn apply(
    store: &impl OrderedStore,
    changes: &mut Changes,
    pool: &mut Concentrated,
    now: Time,
    denom: &str,
    quote: &Quote,
) -> Result<()> {
    let key = format!("accum||acc||\x0b/{}", pool.id).into_bytes();
    let mut record: Accumulator = decode(&read(store, STORE, &key)?)?;
    let mut spread = parse(&record.value)?;
    let scale = if quote.spread.is_zero() {
        Int::from_u64(1)
    } else {
        Growth::Spread.scale(store, pool.id)?
    };
    // Only the first crossing can have elapsed time, even on a route
    // with several crossings or a later visit in the same block.
    let mut uptimes = None;
    for step in &quote.charges {
        let growth = spread_per_share(&step.spread, &step.liquidity, &scale)?;
        if !growth.is_zero() {
            spread = coins::add(&spread, &[DecCoin::new(denom, growth)])?;
        }
        if let Some(index) = step.crossed {
            let globals = match &uptimes {
                Some(values) => values,
                None => uptimes.insert(advance_uptimes(store, changes, pool, now)?),
            };
            cross(store, changes, pool.id, index, &spread, globals)?;
        }
    }
    record.value = encode(&spread);
    // v33 adds the result unconditionally, including a zero spread.
    changes.set(STORE, key, record.encode_to_vec());
    pool.current_tick = quote.tick;
    pool.current_sqrt_price = quote.sqrt_price.to_string();
    pool.current_tick_liquidity = quote.liquidity.as_scaled().to_string();
    Ok(())
}

#[cfg(test)]
mod spread_tests;

#[cfg(test)]
mod incentive_tests;
