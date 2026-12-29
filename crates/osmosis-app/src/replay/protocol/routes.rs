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

pub(super) fn pair_key(base: &str, other: &str) -> Vec<u8> {
    format!("\x02\x02{base}|{other}").into_bytes()
}

pub(in crate::replay) fn lookup(
    store: &impl Store,
    base: &str,
    other: &str,
) -> Result<Option<u64>> {
    let Some(value) = store.get(STORE, &pair_key(base, other))? else {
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

    pub(super) fn bases(store: &impl Store) -> Result<Vec<(String, Int)>> {
        let raw = read(store, STORE, &[19])?;
        ensure!(raw.len() <= MAX_CONFIG_BYTES, "oversized base denoms");
        let entries = decode::<Bases>(&raw)?.entries;
        ensure!(entries.len() <= MAX_BASES, "too many base denoms");
        let mut bases = Vec::with_capacity(entries.len());
        for entry in entries {
            validate_denom(&entry.denom)?;
            bases.push((entry.denom, step(&entry.amount)?));
        }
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
        let bases = Self::bases(store)?;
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pools::Concentrated;
    use crate::replay::protocol::initial_pool;
    use osmosis_state::Changes;

    struct Empty;

    impl Store for Empty {
        fn get(&self, _: &str, _: &[u8]) -> Result<Option<Vec<u8>>> {
            Ok(None)
        }
    }

    fn balances(state: &mut Changes, pool: &Concentrated, values: [u64; 2]) -> Result<()> {
        let raw = crate::bank::address(&pool.address)?;
        for (denom, amount) in [&pool.token0, &pool.token1].into_iter().zip(values) {
            let mut key = crate::bank::prefix(&raw)?;
            key.extend_from_slice(denom.as_bytes());
            if amount == 0 {
                state.remove("bank", key);
            } else {
                state.set("bank", key, amount.to_string().into_bytes());
            }
        }
        Ok(())
    }

    #[test]
    fn initial_pair_index_uses_post_transfer_products_and_keeps_ties() -> Result<()> {
        let mut state = Changes::default();
        let bases = Bases {
            entries: ["uatom", "uosmo"]
                .map(|denom| Coin {
                    denom: denom.into(),
                    amount: b"1".to_vec(),
                })
                .to_vec(),
        };
        state.set(STORE, vec![19], bases.encode_to_vec());
        let old = Concentrated {
            id: 17,
            address: "osmo1xzphwrc9aahmq7smwaggukwx5w2w8mmtqf5mk0ky0v6hh75paxsszfnlu5".into(),
            token0: "uatom".into(),
            token1: "uosmo".into(),
            current_sqrt_price: format!("1{}", "0".repeat(36)),
            current_tick_liquidity: "0".into(),
            spread_factor: "50000000000000001".into(),
            ..Default::default()
        };
        assert_eq!(
            initial_pool(&state.overlay(&Empty), &old)?.iter().count(),
            0
        );
        let new = Concentrated {
            id: 18,
            address: "osmo147h5x9pcj7lm0cttlaefx6sqq5vdfnmwfcqxkmjd7exqm9gc7grqhr75m0".into(),
            spread_factor: "50000000000000000".into(),
            ..old.clone()
        };
        // Both directions have a base denom. Empty pairs need no balance comparison.
        let first = initial_pool(&state.overlay(&Empty), &new)?;
        assert_eq!(first.iter().count(), 2);
        assert_eq!(lookup(&first.overlay(&Empty), "uosmo", "uatom")?, Some(18));
        assert_eq!(lookup(&first.overlay(&Empty), "uatom", "uosmo")?, Some(18));

        state.set(
            STORE,
            pair_key("uosmo", "uatom"),
            old.id.to_be_bytes().to_vec(),
        );
        state.set(
            STORE,
            pair_key("uatom", "uosmo"),
            new.id.to_be_bytes().to_vec(),
        );
        assert!(initial_pool(&state.overlay(&Empty), &new).is_err());
        for pool in [&old, &new] {
            state.set("poolmanager", pools::route_key(pool.id), vec![8, 2]);
            state.set(
                "concentratedliquidity",
                pools::concentrated_key(pool.id),
                pool.encode_to_vec(),
            );
        }
        balances(&mut state, &old, [4, 6])?;
        for values in [[0, 30], [1, 23], [3, 8]] {
            balances(&mut state, &new, values)?;
            assert_eq!(
                initial_pool(&state.overlay(&Empty), &new)?.iter().count(),
                0
            );
        }
        balances(&mut state, &new, [5, 5])?;
        let changed = initial_pool(&state.overlay(&Empty), &new)?;
        assert_eq!(changed.iter().count(), 1);
        assert_eq!(
            lookup(&changed.overlay(&Empty), "uosmo", "uatom")?,
            Some(18)
        );
        Ok(())
    }
}
