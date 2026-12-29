//! Daily v33 gauge updates run on the state produced by earlier epoch hooks.
mod groups;
mod index;
mod locked;
mod no_lock;

use anyhow::{Context as _, Result, ensure};
use cosmos_sdk_coins::CoinTotals;
use cosmos_sdk_store::inclusive_end;
use cosmos_sdk_types::time::{duration_from_proto, go_duration_string, validate_timestamp};
use ctypes::Time;
use osmosis_state::{Changes, OrderedStore, Store};
use prost::Message;
use prost_types::{Duration, Timestamp};

use crate::codec::{Coin, amount, decode};
use crate::fees::Int;
use crate::replay::{read, send, swaps};

const STORE: &str = "incentives";
const POOLS: &str = "poolincentives";
const BY_DURATION: i32 = 0;
const NO_LOCK: i32 = 2;
const GROUP: i32 = 3;
const MAX_COINS: usize = 128;

#[derive(Clone, Message)]
struct Condition {
    #[prost(int32, tag = "1")]
    kind: i32,
    #[prost(string, tag = "2")]
    denom: String,
    #[prost(message, required, tag = "3")]
    duration: Duration,
    #[prost(message, required, tag = "4")]
    timestamp: Timestamp,
}

#[derive(Clone, Message)]
struct Gauge {
    #[prost(uint64, tag = "1")]
    id: u64,
    #[prost(bool, tag = "2")]
    perpetual: bool,
    #[prost(message, required, tag = "3")]
    to: Condition,
    #[prost(message, repeated, tag = "4")]
    coins: Vec<Coin>,
    #[prost(message, required, tag = "5")]
    start: Timestamp,
    #[prost(uint64, tag = "6")]
    epochs: u64,
    #[prost(uint64, tag = "7")]
    filled: u64,
    #[prost(message, repeated, tag = "8")]
    distributed: Vec<Coin>,
}

fn duration(value: &Duration) -> Result<i64> {
    Ok(duration_from_proto(value.seconds, value.nanos)?)
}

fn gauge_key(id: u64) -> Vec<u8> {
    [&[3, 7][..], &id.to_be_bytes()].concat()
}

impl Gauge {
    fn synthetic(&self) -> bool {
        self.to.denom.contains("/superbonding") || self.to.denom.contains("/superunbonding")
    }
    fn periods(&self) -> Result<Int> {
        let count = if self.perpetual {
            1
        } else {
            self.epochs
                .checked_sub(self.filled)
                .context("expired incentive gauge")?
        };
        ensure!(count > 0, "empty incentive schedule");
        Ok(Int::from_u64(count))
    }
    fn load(store: &impl Store, id: u64) -> Result<Self> {
        let raw = read(store, STORE, &gauge_key(id))?;
        ensure!(raw.len() <= 256 * 1024, "oversized incentive gauge");
        let gauge: Self = decode(&raw)?;
        ensure!(gauge.id == id && id > 0, "incentive gauge ID mismatch");
        ensure!(
            gauge.coins.len() <= MAX_COINS && gauge.distributed.len() <= MAX_COINS,
            "too many gauge denominations"
        );
        validate_timestamp(gauge.start.seconds, gauge.start.nanos)
            .context("invalid gauge start")?;
        Ok(gauge)
    }

    fn active(&self, time: Time) -> bool {
        let start = Time::from_unix(self.start.seconds, self.start.nanos);
        time >= start && (self.perpetual || self.filled < self.epochs)
    }

    fn remaining(&self) -> Result<Vec<(String, Int)>> {
        let mut totals = CoinTotals::default();
        for (coins, sub) in [(&self.coins, false), (&self.distributed, true)] {
            if coins.is_empty() {
                continue;
            }
            for (denom, value) in send::payment(coins)? {
                let delta = if sub {
                    Int::zero().checked_sub(&value)?
                } else {
                    value
                };
                totals.add(denom.to_owned(), delta)?;
            }
        }
        let remaining: Vec<_> = totals.into_iter().collect();
        ensure!(
            remaining.iter().all(|(_, n)| n.is_positive()),
            "gauge overspent"
        );
        Ok(remaining)
    }

    fn pool_id(&self, store: &impl Store, ns: i64) -> Result<u64> {
        let key = format!(
            "pool-incentives-pool-id/{}/{}",
            self.id,
            go_duration_string(i128::from(ns))
        );
        swaps::read_u64(store, POOLS, key.as_bytes())
    }

    fn finish(mut self, paid: CoinTotals, changes: &mut Changes) -> Result<()> {
        let mut amounts = paid;
        for coin in self.distributed {
            amounts.add(coin.denom, amount(&coin.amount)?)?;
        }
        self.distributed = amounts
            .into_iter()
            .map(|(denom, n)| Coin {
                denom,
                amount: n.marshal(),
            })
            .collect();
        self.filled = self
            .filled
            .checked_add(1)
            .context("gauge epoch counter overflow")?;
        changes.set(STORE, gauge_key(self.id), self.encode_to_vec());
        Ok(())
    }
}

pub(super) fn run(store: &impl OrderedStore, changes: &mut Changes, time: Time) -> Result<()> {
    let identifier: String = super::parameter(store, b"incentives/DistrEpochIdentifier")?;
    if identifier != "day" {
        return Ok(());
    }
    let day: super::Info = decode(&read(store, "epochs", b"\x01day")?)?;
    let period = duration(&day.duration)?;
    ensure!(period >= 1_000_000, "invalid incentive time period");
    groups::apply(store, changes, time, period)?;
    index::activate(store, time, changes)?;
    let mut distribution = Changes::default();
    let prior = changes.overlay(store);
    let mut payments = locked::Payments::new(&prior)?;
    index::active(&prior, |gauge| {
        ensure!(gauge.active(time), "inactive incentive gauge {}", gauge.id);
        ensure!(
            gauge.perpetual || gauge.periods()? > Int::from_u64(1),
            "expiring gauge {}",
            gauge.id
        );
        match gauge.to.kind {
            NO_LOCK => no_lock::distribute(&prior, &mut distribution, gauge, time, period),
            BY_DURATION => payments.distribute(&prior, &mut distribution, gauge),
            GROUP => Ok(()),
            other => anyhow::bail!("unsupported lock query type {other}"),
        }
    })?;
    payments.send(&prior, &mut distribution)?;
    changes.extend(distribution);
    Ok(())
}
