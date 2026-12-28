//! Mint the protocol principal, execute once, burn the same principal,
//! then record the profit in its original base denomination.

use std::collections::BTreeMap;

use anyhow::{Context as _, Result, ensure};
use osmosis_state::{Changes, OrderedStore, Store};

use super::{STORE, Selection};
use crate::bank;
use crate::codec::{Coin, amount, decode};
use crate::fees::Int;
use crate::pools::Kind;
use crate::replay::{read, swaps, twap::Prices};
use prost::Message as _;

pub(super) fn execute(
    store: &impl OrderedStore,
    changes: &mut Changes,
    time: ctypes::Time,
    prices: &mut BTreeMap<u64, Prices>,
    trade: &Selection,
) -> Result<()> {
    let module = bank::module(STORE);
    let exempt: Vec<String> = serde_json::from_slice(&read(
        store,
        "params",
        b"poolmanager/ReducedTakerFeeByWhitelist",
    )?)?;
    ensure!(
        exempt
            .iter()
            .any(|raw| bank::address(raw).is_ok_and(|addr| addr == module)),
        "protocol account is not exempt from taker fees"
    );
    let base = &trade.hops.last().context("empty selected route")?.token_out;
    ensure!(
        trade.hops.len() == trade.quotes.len(),
        "protocol quote count mismatch"
    );
    bank::mint(store, changes, &module, base, &trade.input)?;
    let mut token = base;
    let mut quantity = &trade.input;
    for (hop, quote) in trade.hops.iter().zip(&trade.quotes) {
        ensure!(
            &quote.input().gross == quantity && quote.input().fee.is_zero(),
            "invalid protocol quote"
        );
        let mut writes = Changes::default();
        let price = swaps::apply_hop(
            &changes.overlay(store),
            &mut writes,
            swaps::Trader {
                account: &module,
                time,
            },
            token,
            hop,
            quote,
            Kind::ExactIn,
        )
        .with_context(|| format!("executing protocol hop in pool {}", hop.pool_id))?;
        prices.insert(hop.pool_id, price);
        changes.extend(writes);
        token = &hop.token_out;
        quantity = quote.output();
    }
    ensure!(
        quantity.checked_sub(&trade.input)? == trade.profit && trade.profit.is_positive(),
        "protocol settlement profit mismatch"
    );
    bank::burn(store, changes, &module, base, &trade.input)?;
    let route = trade
        .hops
        .iter()
        .map(|h| h.pool_id.to_string())
        .collect::<Vec<_>>()
        .join("|");
    record(store, changes, &route, base, &trade.profit)
}

fn record(
    store: &impl Store,
    changes: &mut Changes,
    route: &str,
    denom: &str,
    profit: &Int,
) -> Result<()> {
    for key in [vec![4, 4], format!("\x06\x06{route}").into_bytes()] {
        let total = changes
            .get(store, STORE, &key)?
            .as_deref()
            .map(amount)
            .transpose()?
            .unwrap_or_else(Int::zero);
        changes.set(STORE, key, total.checked_add(&Int::one())?.marshal());
    }
    for key in [
        format!("\x05\x05{denom}").into_bytes(),
        format!("\x07\x07{route}{denom}").into_bytes(),
    ] {
        let total = match changes.get(store, STORE, &key)? {
            Some(raw) => {
                let coin: Coin = decode(&raw)?;
                ensure!(coin.denom == denom, "protocol profit denomination mismatch");
                amount(&coin.amount)?
            }
            None => Int::zero(),
        };
        let coin = Coin {
            denom: denom.to_owned(),
            amount: total.checked_add(profit)?.marshal(),
        };
        changes.set(STORE, key, coin.encode_to_vec());
    }
    Ok(())
}
