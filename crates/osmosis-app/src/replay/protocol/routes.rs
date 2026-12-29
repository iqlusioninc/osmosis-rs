//! v33 route order is significant. Hot routes come first, then a three-
//! and a two-pool route for each base denomination in the stored order.

use anyhow::{Context as _, Result, bail, ensure};
use osmosis_state::Store;
use prost::Message;

use super::{STORE, Swap};
use crate::codec::{Coin, amount, decode};
use crate::fees::{Int, validate_denom};
use crate::pools::{self, Hop};
use crate::replay::read;

const MAX_BASES: usize = 32;
const MAX_HOT: usize = 64;
const MAX_CONFIG_BYTES: usize = 128 << 10;

#[derive(Clone, Message)]
struct Weight {
    #[prost(uint64, tag = "1")]
    weight: u64,
}

#[derive(Clone, Message)]
struct Concentrated {
    #[prost(uint64, tag = "1")]
    weight: u64,
    #[prost(uint64, tag = "2")]
    ticks: u64,
}

#[derive(Clone, Message)]
struct Weights {
    #[prost(message, required, tag = "1")]
    stable: Weight,
    #[prost(message, required, tag = "2")]
    balancer: Weight,
    #[prost(message, required, tag = "3")]
    concentrated: Concentrated,
    #[prost(bytes, required, tag = "4")]
    wasm: Vec<u8>,
}

#[derive(Clone, Message)]
struct Bases {
    // BaseDenom { denom, step_size } has the same wire shape as Coin.
    #[prost(message, repeated, tag = "1")]
    entries: Vec<Coin>,
}

#[derive(Clone, Message)]
struct Pair {
    #[prost(message, repeated, tag = "1")]
    routes: Vec<Hot>,
    #[prost(string, tag = "2")]
    input: String,
    #[prost(string, tag = "3")]
    output: String,
}

#[derive(Clone, Message)]
struct Hot {
    #[prost(message, repeated, tag = "1")]
    trades: Vec<Swap>,
    #[prost(bytes, tag = "2")]
    step: Vec<u8>,
}

pub(super) struct Config {
    weights: Weights,
    bases: Vec<(String, Int)>,
}

pub(super) struct Route {
    pub hops: Vec<Hop>,
    pub step: Int,
    pub points: u64,
}

fn step(bytes: &[u8]) -> Result<Int> {
    let n = amount(bytes)?;
    ensure!(n.is_positive(), "zero protocol step");
    Ok(n)
}

pub(in crate::replay) fn lookup(
    store: &impl Store,
    base: &str,
    other: &str,
) -> Result<Option<u64>> {
    let key = format!("\x02\x02{base}|{other}");
    let Some(value) = store.get(STORE, key.as_bytes())? else {
        return Ok(None);
    };
    let id = u64::from_be_bytes(value.as_slice().try_into()?);
    ensure!(id > 0, "zero liquidity pool ID");
    Ok(Some(id))
}

fn hop(pool_id: u64, output: &str) -> Hop {
    Hop {
        pool_id,
        token_out: output.to_owned(),
    }
}

impl Config {
    pub(super) fn daily_bases(self) -> Result<Vec<String>> {
        ensure!(
            self.weights.wasm.is_empty(),
            "weighted protocol contract pools unsupported"
        );
        let mut bases = self
            .bases
            .into_iter()
            .map(|(denom, _)| denom)
            .collect::<Vec<_>>();
        bases.sort_unstable();
        ensure!(
            bases.windows(2).all(|p| p[0] != p[1]),
            "duplicate protocol base"
        );
        Ok(bases)
    }

    pub(super) fn load(store: &impl Store) -> Result<Self> {
        let raw = read(store, STORE, &[15, 15])?;
        ensure!(raw.len() <= MAX_CONFIG_BYTES, "oversized pool weights");
        let weights: Weights = decode(&raw)?;
        ensure!(
            (1..=10).contains(&weights.concentrated.ticks),
            "invalid protocol tick cap"
        );
        let raw = read(store, STORE, &[19])?;
        ensure!(raw.len() <= MAX_CONFIG_BYTES, "oversized base denoms");
        let entries = decode::<Bases>(&raw)?.entries;
        ensure!(entries.len() <= MAX_BASES, "too many base denoms");
        let mut bases = Vec::with_capacity(entries.len());
        for entry in entries {
            validate_denom(&entry.denom)?;
            bases.push((entry.denom, step(&entry.amount)?));
        }
        Ok(Self { weights, bases })
    }

    pub(super) fn max_ticks(&self) -> u64 {
        self.weights.concentrated.ticks
    }

    fn candidate(
        &self,
        store: &impl Store,
        routes: &mut Vec<Route>,
        hops: Vec<Hop>,
        step: &Int,
    ) -> Result<()> {
        let mut points = 0u64;
        for hop in &hops {
            let weight = match pools::protocol_type(store, hop.pool_id)? {
                0 => self.weights.balancer.weight,
                1 => self.weights.stable.weight,
                2 => self.weights.concentrated.weight,
                // v33 omits routes with an unweighted contract pool.
                3 if self.weights.wasm.is_empty() => return Ok(()),
                3 => bail!("weighted protocol contract pool unsupported"),
                other => bail!("unknown protocol pool type {other}"),
            };
            ensure!(weight > 0, "zero protocol pool weight");
            points = points
                .checked_add(weight)
                .context("route points overflow")?;
        }
        routes.push(Route {
            hops,
            step: step.clone(),
            points,
        });
        Ok(())
    }

    pub(super) fn routes(&self, store: &impl Store, swap: &Swap) -> Result<Vec<Route>> {
        let (input, output) = (swap.input.as_str(), swap.output.as_str());
        let mut routes = Vec::new();
        let key = format!("\x01\x01{input}|{output}");
        if let Some(raw) = store.get(STORE, key.as_bytes())? {
            ensure!(raw.len() <= MAX_CONFIG_BYTES, "oversized hot routes");
            let pair: Pair = decode(&raw)?;
            ensure!(
                pair.input == input && pair.output == output,
                "hot route pair mismatch"
            );
            ensure!(pair.routes.len() <= MAX_HOT, "too many hot routes");
            for hot in pair.routes {
                let steps = step(&hot.step)?;
                let hops = hot.resolve(swap)?;
                self.candidate(store, &mut routes, hops, &steps)?;
            }
        }
        for (base, steps) in &self.bases {
            let entry = lookup(store, base, output)?;
            let exit = lookup(store, base, input)?;
            if let (Some(a), Some(b)) = (entry, exit) {
                let hops = vec![hop(a, output), hop(swap.pool, input), hop(b, base)];
                self.candidate(store, &mut routes, hops, steps)?;
            }
            if base == output
                && let Some(b) = exit.filter(|&p| p != swap.pool)
            {
                self.candidate(
                    store,
                    &mut routes,
                    vec![hop(swap.pool, input), hop(b, base)],
                    steps,
                )?;
            } else if base == input
                && let Some(a) = entry.filter(|&p| p != swap.pool)
            {
                self.candidate(
                    store,
                    &mut routes,
                    vec![hop(a, output), hop(swap.pool, base)],
                    steps,
                )?;
            }
        }
        Ok(routes)
    }
}

impl Hot {
    fn resolve(self, swap: &Swap) -> Result<Vec<Hop>> {
        ensure!(
            (2..=pools::MAX_HOPS).contains(&self.trades.len()),
            "bad hot route length"
        );
        let mut input = self.trades.last().context("empty route")?.output.as_str();
        let mut hops = Vec::with_capacity(self.trades.len());
        for trade in &self.trades {
            ensure!(trade.input == input, "disconnected hot route");
            validate_denom(&trade.output)?;
            let id = if trade.pool == 0 {
                ensure!(
                    trade.input == swap.output && trade.output == swap.input,
                    "wrong hot route placeholder"
                );
                swap.pool
            } else {
                trade.pool
            };
            hops.push(hop(id, &trade.output));
            input = &trade.output;
        }
        Ok(hops)
    }
}
