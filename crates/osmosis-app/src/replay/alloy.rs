//! EndBlock for v33 x/poolmanager. The agreement snapshots are rewritten
//! on schedule, even when their bytes are identical to the previous value.

use std::collections::BTreeMap;

use anyhow::{Context as _, Result, ensure};
use cosmos_sdk_math::LegacyDec;
use osmosis_state::{Changes, OrderedStore, Store};
use prost::Message;
use serde::Deserialize;

use crate::codec::amount;
use crate::fees::validate_denom;
use crate::wasm::Runtime;

#[cfg(test)]
use super::fee_shares::Registered;
use super::fee_shares::{Agreement, MAX_ASSETS, MAX_BYTES, STORE, registered};

#[derive(Deserialize)]
struct Liquidity {
    total_pool_liquidity: Vec<Coin>,
}

#[derive(Deserialize)]
struct Coin {
    denom: String,
    amount: String,
}

#[derive(Deserialize)]
struct Configs {
    asset_configs: Vec<Asset>,
}

#[derive(Deserialize)]
struct Asset {
    denom: String,
    normalization_factor: String,
}

// Every token in the pool contributes to total liquidity, including
// tokens with no agreement. Round at each LegacyDec operation as in Go.
fn composition(
    store: &impl Store,
    liquidity: &[u8],
    configs: &[u8],
) -> Result<Option<Vec<Agreement>>> {
    ensure!(
        liquidity.len() <= MAX_BYTES && configs.len() <= MAX_BYTES,
        "oversized alloy query response"
    );
    let assets = serde_json::from_slice::<Configs>(configs)?.asset_configs;
    let coins = serde_json::from_slice::<Liquidity>(liquidity)?.total_pool_liquidity;
    ensure!(
        assets.len() <= MAX_ASSETS && coins.len() <= MAX_ASSETS,
        "too many alloy assets"
    );
    let mut factors = BTreeMap::new();
    for asset in assets {
        validate_denom(&asset.denom)?;
        ensure!(
            asset.normalization_factor.len() <= 96,
            "oversized normalization factor"
        );
        let factor = LegacyDec::from_str_go(&asset.normalization_factor)?;
        ensure!(factor.is_positive(), "invalid normalization factor");
        ensure!(
            factors.insert(asset.denom, factor).is_none(),
            "duplicate alloy asset"
        );
    }
    let mut total = LegacyDec::zero();
    let mut selected = Vec::new();
    for coin in coins {
        let factor = factors
            .get(&coin.denom)
            .context("missing normalization factor")?;
        let units = amount(coin.amount.as_bytes())?;
        let normalized = LegacyDec::from_int(&units).checked_quo(factor)?;
        total = total.checked_add(&normalized)?;
        let Some(agreement) = Agreement::load(store, &coin.denom)? else {
            continue;
        };
        selected.push((agreement, normalized));
    }
    if total.is_zero() {
        // The Go keeper skips pools with no liquidity.
        return Ok(None);
    }
    let mut adjusted = Vec::with_capacity(selected.len());
    for (mut agreement, normalized) in selected {
        let skim = agreement.fraction()?;
        agreement.skim = normalized
            .checked_quo(&total)?
            .checked_mul(&skim)?
            .marshal();
        adjusted.push(agreement);
    }
    Ok(Some(adjusted))
}

pub(super) fn update(store: &impl OrderedStore, vm: &mut Runtime<'_>) -> Result<Changes> {
    refresh(store, |contract, msg| vm.query(store, None, contract, msg))
}

fn refresh(
    store: &impl OrderedStore,
    mut query: impl FnMut(&str, &[u8]) -> Result<Vec<u8>>,
) -> Result<Changes> {
    let mut changes = Changes::default();
    for (id, (key, mut pool)) in registered(store)? {
        let liquidity = query(&pool.contract, br#"{"get_total_pool_liquidity":{}}"#)
            .with_context(|| format!("reading alloy pool {id} liquidity"))?;
        let configs = query(&pool.contract, br#"{"list_asset_configs":{}}"#)
            .with_context(|| format!("reading alloy pool {id} factors"))?;
        if let Some(agreements) = composition(store, &liquidity, &configs)? {
            pool.agreements = agreements;
            changes.set(STORE, key, pool.encode_to_vec());
        }
    }
    Ok(changes)
}

#[cfg(test)]
mod tests;
