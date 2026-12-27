//! Exact-input trades across native two-token pools. Each hop sees all
//! preceding writes and sends the actual integer output to the next hop.

use std::collections::{BTreeMap, BTreeSet};

use anyhow::{Context as _, Result, bail, ensure};
use ctypes::Header;
use osmosis_state::{Changes, OrderedStore, Store};
use prost::Message;

use super::{Any, Coin, amount, balances, decode, read, twap::Prices, tx::Authenticated};
use crate::concentrated::Quote;
use crate::fees::{Int, LegacyDec};
use crate::pools::{self, Estimate, Kind};

const CL: &str = "concentratedliquidity";
const GAMM: &str = "gamm";
pub(super) const GAMM_EXACT_IN: &str = "/osmosis.gamm.v1beta1.MsgSwapExactAmountIn";
pub(super) const EXACT_IN: &str = "/osmosis.poolmanager.v1beta1.MsgSwapExactAmountIn";
pub(super) const SPLIT_IN: &str = "/osmosis.poolmanager.v1beta1.MsgSplitRouteSwapExactAmountIn";

#[derive(Clone, Message)]
struct Route {
    #[prost(uint64, tag = "1")]
    pool_id: u64,
    #[prost(string, tag = "2")]
    token_out: String,
}

#[derive(Clone, Message)]
struct ExactIn {
    #[prost(string, tag = "1")]
    sender: String,
    #[prost(message, repeated, tag = "2")]
    routes: Vec<Route>,
    #[prost(message, required, tag = "3")]
    token_in: Coin,
    #[prost(bytes, tag = "4")]
    minimum_output: Vec<u8>,
}

#[derive(Clone, Message)]
struct Path {
    #[prost(message, repeated, tag = "1")]
    pools: Vec<Route>,
    #[prost(bytes, tag = "2")]
    input_amount: Vec<u8>,
}

#[derive(Clone, Message)]
struct SplitIn {
    #[prost(string, tag = "1")]
    sender: String,
    #[prost(message, repeated, tag = "2")]
    paths: Vec<Path>,
    #[prost(string, tag = "3")]
    input_denom: String,
    #[prost(bytes, tag = "4")]
    minimum_output: Vec<u8>,
}

impl SplitIn {
    fn from_message(message: &Any) -> Result<Self> {
        let trade = match message.type_url.as_str() {
            SPLIT_IN => decode(&message.value)?,
            EXACT_IN | GAMM_EXACT_IN => {
                let msg: ExactIn = decode(&message.value)?;
                Self {
                    sender: msg.sender,
                    paths: vec![Path {
                        pools: msg.routes,
                        input_amount: msg.token_in.amount,
                    }],
                    input_denom: msg.token_in.denom,
                    minimum_output: msg.minimum_output,
                }
            }
            _ => bail!("unsupported swap message"),
        };
        trade.validate()?;
        Ok(trade)
    }

    fn validate(&self) -> Result<()> {
        let last = self
            .paths
            .first()
            .and_then(|p| p.pools.last())
            .context("empty swap path")?;
        let mut seen = BTreeSet::new();
        for path in &self.paths {
            ensure!(
                path.pools
                    .last()
                    .is_some_and(|p| p.token_out == last.token_out),
                "inconsistent split output"
            );
            ensure!(
                amount(&path.input_amount)?.is_positive(),
                "nonpositive split input"
            );
            for route in &path.pools {
                ensure!(
                    route.pool_id != 0 && seen.insert(route.pool_id),
                    "invalid or repeated pool ID"
                );
                ensure!(
                    seen.len() <= pools::MAX_HOPS,
                    "swap exceeds replay hop limit"
                );
            }
        }
        Ok(())
    }
}

pub(super) fn apply(
    store: &impl OrderedStore,
    header: &Header,
    tx: &Authenticated,
    message: &Any,
    changes: &mut Changes,
    touched: &mut BTreeMap<u64, Prices>,
) -> Result<Vec<u8>> {
    let trade = SplitIn::from_message(message)?;
    ensure!(trade.sender == tx.sender, "swap signer mismatch");
    let exempt: Vec<String> = serde_json::from_slice(&read(
        store,
        "params",
        b"poolmanager/ReducedTakerFeeByWhitelist",
    )?)?;
    ensure!(
        !exempt.contains(&tx.sender),
        "reduced-fee sender unsupported"
    );
    let mut total = Int::zero();
    for path in &trade.paths {
        let mut gross = amount(&path.input_amount)?;
        let mut input = trade.input_denom.as_str();
        for hop in &path.pools {
            let mut step = Changes::default();
            let (output, prices) = apply_hop(
                &changes.overlay(store),
                &mut step,
                &tx.address,
                input,
                hop,
                &gross,
            )
            .with_context(|| format!("executing swap in pool {}", hop.pool_id))?;
            touched.insert(prices.id, prices);
            changes.extend(step);
            gross = output;
            input = &hop.token_out;
        }
        total = total.checked_add(&gross)?;
    }
    // SplitRouteExactAmountIn checks the combined output, not each path.
    ensure!(
        total >= amount(&trade.minimum_output)?,
        "minimum output not met"
    );
    update_protorev(store, changes, header.height)?;
    Ok(total.marshal().encode_to_vec())
}

fn apply_hop(
    store: &impl OrderedStore,
    changes: &mut Changes,
    sender: &[u8],
    input: &str,
    hop: &Route,
    gross: &Int,
) -> Result<(Int, Prices)> {
    let id = hop.pool_id;
    let output = hop.token_out.as_str();
    let quote = pools::quote(store, id, input, output, gross, Kind::ExactIn)?;
    let net = &quote.input().net;
    let collector = balances::module("taker_fee_collector");
    balances::transfer(
        store,
        changes,
        sender,
        &collector,
        input,
        &quote.input().fee,
    )?;
    let (module, address, prices) = match &quote {
        Estimate::Balancer(result) => {
            let pool = pools::update_balancer(store, changes, id, input, output, result)?;
            let address = balances::address(&pool.address)?;
            balances::transfer(store, changes, sender, &address, input, net)?;
            let prices = Prices::new(
                id,
                input,
                output,
                pool.input_per_output,
                pool.output_per_input,
            )?;
            (GAMM, address, prices)
        }
        Estimate::Concentrated(result) => {
            ensure!(
                result.ticks_crossed == 0,
                "tick-crossing writes unsupported"
            );
            let mut pool = pools::concentrated(store, id)?;
            let key = format!("\x03{id}").into_bytes();
            ensure!(
                pool.encode_to_vec() == read(store, CL, &key)?,
                "unsupported pool fields"
            );
            let address = balances::address(&pool.address)?;
            let rewards = balances::address(&pool.spread_rewards_address)?;
            let spread = result.spread.ceil()?.truncate_int();
            let principal = net.checked_sub(&spread)?;
            balances::transfer(store, changes, sender, &address, input, &principal)?;
            balances::transfer(store, changes, sender, &rewards, input, &spread)?;
            update_spread(store, changes, id, input, result)?;
            pool.current_tick = result.tick;
            pool.current_sqrt_price = result.sqrt_price.to_string();
            pool.current_tick_liquidity = result.liquidity.as_scaled().to_string();
            changes.set(CL, key, pool.encode_to_vec());
            (CL, address, Prices::concentrated(&pool)?)
        }
        Estimate::Stableswap(_) => bail!("Stableswap execution unsupported"),
    };
    balances::transfer(store, changes, &address, sender, output, quote.output())?;
    update_liquidity(store, changes, module, input, net, true)?;
    update_liquidity(store, changes, module, output, quote.output(), false)?;
    update_volume(store, changes, &prices, input, gross)?;
    Ok((quote.output().clone(), prices))
}

fn update_liquidity(
    store: &impl Store,
    changes: &mut Changes,
    module: &str,
    denom: &str,
    value: &Int,
    add: bool,
) -> Result<()> {
    let prefix = if module == CL { 0x13 } else { 0x03 };
    let key = [&[prefix][..], denom.as_bytes()].concat();
    let before = amount(&read(store, module, &key)?)?;
    let after = if add {
        before.checked_add(value)?
    } else {
        before.checked_sub(value)?
    };
    ensure!(!after.is_negative(), "negative total liquidity");
    changes.set(module, key, after.marshal());
    Ok(())
}

#[derive(Clone, Message)]
struct Accumulator {
    #[prost(message, repeated, tag = "1")]
    coins: Vec<Coin>,
    #[prost(bytes, tag = "2")]
    shares: Vec<u8>,
}

fn read_u64(store: &impl Store, name: &str, key: &[u8]) -> Result<u64> {
    let value = read(store, name, key)?;
    Ok(u64::from_be_bytes(value.as_slice().try_into()?))
}

fn update_spread(
    store: &impl Store,
    changes: &mut Changes,
    id: u64,
    denom: &str,
    quote: &Quote,
) -> Result<()> {
    if quote.spread.is_zero() {
        return Ok(());
    }
    // v25 migrated these seven pools before changing the default.
    const MIGRATED: [u64; 7] = [1134, 1260, 1261, 1264, 1281, 1423, 1477];
    let threshold = read_u64(store, CL, &[0x16])?;
    let scaled = if id > threshold || MIGRATED.contains(&id) {
        quote
            .spread
            .checked_mul_int(&"1000000000000000000000000000".parse()?)?
    } else {
        quote.spread.clone()
    };
    let per_share = scaled.checked_quo_truncate(&quote.liquidity)?;
    let key = format!("accum||acc||\x0b/{id}").into_bytes();
    let mut record: Accumulator = decode(&read(store, CL, &key)?)?;
    ensure!(
        record.coins.windows(2).all(|c| c[0].denom < c[1].denom),
        "unsorted spread coins"
    );
    match record
        .coins
        .binary_search_by(|c| c.denom.as_str().cmp(denom))
    {
        Ok(index) => {
            let coin = &mut record.coins[index];
            let before = LegacyDec::unmarshal(&coin.amount)?;
            coin.amount = before.checked_add(&per_share)?.marshal();
        }
        Err(index) if !per_share.is_zero() => {
            record.coins.insert(
                index,
                Coin {
                    denom: denom.to_owned(),
                    amount: per_share.marshal(),
                },
            );
        }
        Err(_) => {}
    }
    changes.set(CL, key, record.encode_to_vec());
    Ok(())
}

#[derive(Clone, Message)]
struct Volume {
    #[prost(message, repeated, tag = "1")]
    coins: Vec<Coin>,
}

fn update_volume(
    store: &impl Store,
    changes: &mut Changes,
    prices: &Prices,
    denom: &str,
    gross: &Int,
) -> Result<()> {
    let id = prices.id;
    // The keeper values the gross input at the post-trade spot price.
    let generated = if denom == "uosmo" {
        gross.clone()
    } else {
        let route = format!("\x02\x02uosmo|{denom}");
        let Some(pair) = store.get("protorev", route.as_bytes())? else {
            return Ok(());
        };
        let reference = u64::from_be_bytes(pair.as_slice().try_into()?);
        let price = if reference == id {
            prices.osmo_spot(denom)?
        } else if let Some(price) = pools::balancer_spot(store, reference, "uosmo", denom)? {
            price
        } else {
            Prices::concentrated(&pools::concentrated(store, reference)?)?.osmo_spot(denom)?
        };
        price.checked_mul_int(gross)?.truncate_int()
    };
    let key = format!("\x03|{id}|").into_bytes();
    let mut volume: Volume = decode(&read(store, "poolmanager", &key)?)?;
    let current = volume
        .coins
        .iter_mut()
        .find(|c| c.denom == "uosmo")
        .context("missing OSMO volume")?;
    current.amount = amount(&current.amount)?.checked_add(&generated)?.marshal();
    changes.set("poolmanager", key, volume.encode_to_vec());
    Ok(())
}

fn update_protorev(store: &impl Store, changes: &mut Changes, height: i64) -> Result<()> {
    let enabled: bool =
        serde_json::from_slice(&read(store, "params", b"protorev/EnableProtoRevModule")?)?;
    if enabled {
        // Only the first swap in a block resets the points counter.
        let last = read_u64(store, "protorev", &[14, 14])?;
        let height = u64::try_from(height)?;
        if last == height {
            return Ok(());
        }
        ensure!(last < height, "invalid ProtoRev height");
        changes.set("protorev", vec![13, 13], 0u64.to_be_bytes().to_vec());
        changes.set("protorev", vec![14, 14], height.to_be_bytes().to_vec());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hop(id: u64, output: &str) -> Route {
        Route {
            pool_id: id,
            token_out: output.to_owned(),
        }
    }

    #[test]
    fn split_paths_must_be_nonempty_and_agree_on_output() -> Result<()> {
        let mut trade = SplitIn {
            sender: String::new(),
            paths: vec![],
            input_denom: "uion".into(),
            minimum_output: b"1".to_vec(),
        };
        assert!(trade.validate().is_err());
        trade.paths.push(Path {
            pools: vec![hop(2, "uosmo"), hop(1, "uatom")],
            input_amount: b"15".to_vec(),
        });
        trade.validate()?;
        trade.paths.push(Path {
            pools: vec![hop(6, "uosmo")],
            input_amount: b"1".to_vec(),
        });
        assert!(trade.validate().is_err());
        trade.paths[1].pools = vec![hop(6, "uatom")];
        trade.validate()?;
        trade.paths[1].pools = vec![hop(1, "uatom")];
        assert!(trade.validate().is_err());
        trade.paths[1].pools.clear();
        assert!(trade.validate().is_err());
        trade.paths[1].pools = vec![hop(6, "uatom")];
        trade.paths[1].input_amount = b"0".to_vec();
        assert!(trade.validate().is_err());
        Ok(())
    }
}
