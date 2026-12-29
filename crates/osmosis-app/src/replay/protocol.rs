//! The v33 ProtoRev post-handler runs after all successful user messages.
//! Searches see previous protocol trades in the same transaction. They
//! never append their own swaps to the list being processed.

mod routes;
mod settle;
#[cfg(test)]
mod tests;

use std::collections::BTreeMap;

use anyhow::{Context as _, Result, ensure};
use osmosis_state::{Changes, OrderedStore};
use prost::Message;

use super::{read, swaps::read_u64, twap::Prices};
use crate::fees::{Int, QuoteFees};
use crate::pools::{self, Estimate, Hop, Kind};
use crate::protorev::{self, Search};
use routes::Config;
use routes::lookup;

pub(super) fn pair(
    store: &impl osmosis_state::Store,
    first: &str,
    second: &str,
) -> Result<Option<u64>> {
    match lookup(store, first, second)? {
        Some(id) => Ok(Some(id)),
        None => lookup(store, second, first),
    }
}

const STORE: &str = "protorev";
const OSMO: &str = "uosmo";
// Client limits on the number of independent price searches and pools
// in one post-handler. Unsupported transactions stop the entire replay.
const MAX_ROUTES: usize = 256;
const MAX_SWAPS: usize = 128;
// Daily conversion has its own work bound. Keep the individual transaction
// limit unchanged and share the keeper's search budget across both lists.
pub(super) const MAX_EPOCH_SWAPS: usize = 4096;

#[derive(Clone, Message)]
pub(super) struct Swap {
    #[prost(uint64, tag = "1")]
    pub pool: u64,
    #[prost(string, tag = "2")]
    pub input: String,
    #[prost(string, tag = "3")]
    pub output: String,
}

struct Selection {
    hops: Vec<Hop>,
    quotes: Vec<Estimate>,
    input: Int,
    profit: Int,
}

struct Budget {
    spent: u64,
    remaining: u64,
    attempts: usize,
}

impl Budget {
    fn charge(&mut self, points: u64) -> Result<()> {
        self.remaining = self
            .remaining
            .checked_sub(points)
            .context("protocol points exceeded")?;
        self.spent = self
            .spent
            .checked_add(points)
            .context("protocol points overflow")?;
        Ok(())
    }
}

fn comparison_value(store: &impl OrderedStore, base: &str, profit: &Int) -> Result<Option<Int>> {
    if base == OSMO {
        return Ok(Some(profit.clone()));
    }
    let Some(pool_id) = routes::lookup(store, OSMO, base)? else {
        return Ok(None);
    };
    let hop = Hop {
        pool_id,
        token_out: OSMO.to_owned(),
    };
    let quote = match pools::route_with_fee(
        store,
        base,
        &[hop],
        profit,
        Kind::ExactIn,
        QuoteFees::Protocol,
    ) {
        Err(error) if error.is::<crate::pools::NoQuote>() => return Ok(None),
        result => result?,
    };
    Ok(quote.first().map(|q| q.output().clone()))
}

fn best_route(
    store: &impl OrderedStore,
    config: &Config,
    swap: &Swap,
    budget: &mut Budget,
) -> Result<Option<Selection>> {
    let mut best = None;
    let mut highest = Int::zero();
    for route in config.routes(store, swap)? {
        if route.points > budget.remaining {
            continue;
        }
        budget.attempts += 1;
        ensure!(
            budget.attempts <= MAX_ROUTES,
            "protocol search limit exceeded"
        );
        let result = protorev::search(store, &route.hops, &route.step, config.max_ticks())
            .with_context(|| format!("pricing protocol route through pool {}", swap.pool))?;
        // The first, one-step probe is free. A profitable probe consumes
        // points even if the bounded search does not select a trade.
        if matches!(result, Search::Unprofitable) {
            continue;
        }
        budget.charge(route.points)?;
        let Search::Trade {
            input,
            profit,
            quotes,
        } = result
        else {
            continue;
        };
        let base = &route.hops.last().context("empty route")?.token_out;
        let Some(value) = comparison_value(store, base, &profit)? else {
            continue;
        };
        // Ties retain the first route, including configured hot routes.
        if value > highest {
            highest = value;
            best = Some(Selection {
                hops: route.hops,
                quotes,
                input,
                profit,
            });
        }
    }
    Ok(best)
}

/// AfterInitialPoolPositionCreated runs after the bank transfer. The
/// first pool claims an empty pair. An incumbent wins ties and stays
/// indexed if either balance product cannot be compared.
pub(super) fn initial_pool(
    store: &impl osmosis_state::Store,
    pool: &pools::Concentrated,
) -> Result<Changes> {
    let mut updates = Changes::default();
    let spread = crate::fees::LegacyDec::unmarshal(pool.spread_factor.as_bytes())?;
    if !pools::within_pair_cap(&spread)? {
        return Ok(updates);
    }
    let bases = Config::bases(store)?;
    for (base, other) in [(&pool.token0, &pool.token1), (&pool.token1, &pool.token0)] {
        if !bases.iter().any(|(denom, _)| denom == base) {
            continue;
        }
        if let Some(stored) = lookup(store, base, other)? {
            if stored == pool.id {
                continue;
            }
            let Some(new) = pools::comparable(store, pool.id)? else {
                continue;
            };
            let Some(old) = pools::comparable(store, stored)? else {
                continue;
            };
            if new <= old {
                continue;
            }
        }
        updates.set(
            STORE,
            routes::pair_key(base, other),
            pool.id.to_be_bytes().to_vec(),
        );
    }
    Ok(updates)
}

pub(super) fn daily_bases(store: &impl osmosis_state::Store) -> Result<Vec<String>> {
    Config::load(store)?.daily_bases()
}

pub(super) fn run(
    store: &impl OrderedStore,
    header: &ctypes::Header,
    epoch: &[Swap],
    swaps: &[Swap],
    prices: &mut BTreeMap<u64, Prices>,
) -> Result<Changes> {
    let mut changes = Changes::default();
    let enabled: bool =
        serde_json::from_slice(&read(store, "params", b"protorev/EnableProtoRevModule")?)?;
    if !enabled {
        return Ok(changes);
    }
    let last = read_u64(store, STORE, &[14, 14])?;
    let height = u64::try_from(header.height)?;
    ensure!(last <= height, "invalid ProtoRev height");
    if last != height {
        changes.set(STORE, vec![13, 13], 0u64.to_be_bytes().to_vec());
        changes.set(STORE, vec![14, 14], height.to_be_bytes().to_vec());
    }
    ensure!(epoch.len() <= MAX_EPOCH_SWAPS, "too many epoch swap hooks");
    ensure!(swaps.len() <= MAX_SWAPS, "too many protocol swap hooks");
    let spent = if last == height {
        read_u64(store, STORE, &[13, 13])?
    } else {
        0
    };
    let block = read_u64(store, STORE, &[12, 12])?;
    let tx = read_u64(store, STORE, &[11, 11])?;
    let remaining = tx.min(block.saturating_sub(spent));
    if remaining == 0 {
        return Ok(changes);
    }
    let mut budget = Budget {
        spent,
        remaining,
        attempts: 0,
    };
    let config = Config::load(store)?;
    let mut updated = BTreeMap::new();
    for swap in epoch.iter().chain(swaps) {
        if budget.remaining == 0 {
            break;
        }
        let Some(trade) = best_route(&changes.overlay(store), &config, swap, &mut budget)? else {
            continue;
        };
        settle::execute(store, &mut changes, header.time, &mut updated, &trade)?;
    }
    if budget.spent != spent {
        changes.set(STORE, vec![13, 13], budget.spent.to_be_bytes().to_vec());
    }
    prices.extend(updated);
    Ok(changes)
}
