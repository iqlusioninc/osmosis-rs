//! EndBlock for v33 x/poolmanager. The agreement snapshots are rewritten
//! on schedule, even when their bytes are identical to the previous value.

use std::collections::BTreeMap;

use anyhow::{Context as _, Result, ensure};
use cosmos_sdk_math::LegacyDec;
use osmosis_state::{Changes, OrderedStore, Store};
use prost::Message;
use serde::Deserialize;

use crate::codec::{amount, decode};
use crate::fees::validate_denom;
use crate::wasm::Runtime;

const STORE: &str = "poolmanager";
const MAX_POOLS: usize = 16;
const MAX_ASSETS: usize = 256;
const MAX_BYTES: usize = 64 << 10;

#[derive(Clone, Message)]
struct Registered {
    #[prost(string, tag = "1")]
    contract: String,
    #[prost(message, repeated, tag = "2")]
    agreements: Vec<Agreement>,
}

#[derive(Clone, Message)]
struct Agreement {
    #[prost(string, tag = "1")]
    denom: String,
    #[prost(bytes, tag = "2")]
    skim: Vec<u8>,
    #[prost(string, tag = "3")]
    address: String,
}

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

// v33 sorts by numeric pool ID after iterating the decimal-keyed prefix.
fn registered(store: &impl OrderedStore) -> Result<BTreeMap<u64, (Vec<u8>, Registered)>> {
    let mut pools = BTreeMap::new();
    let mut seek = vec![0x0c];
    for _ in 0..=MAX_POOLS {
        let Some(row) = store.first_in_range(STORE, &seek, &[0x0d], false)? else {
            return Ok(pools);
        };
        ensure!(pools.len() < MAX_POOLS, "too many registered alloy pools");
        ensure!(row.key >= seek && row.key.len() <= 192, "invalid alloy key");
        let key = row.key.strip_prefix(b"\x0c|").context("alloy prefix")?;
        let (id, denom) = std::str::from_utf8(key)?
            .split_once('|')
            .context("alloy denom")?;
        let number: u64 = id.parse()?;
        ensure!(
            number > 0 && number.to_string() == id,
            "invalid alloy pool ID"
        );
        validate_denom(denom)?;
        ensure!(
            row.value.len() <= MAX_BYTES,
            "oversized registered alloy pool"
        );
        let pool: Registered = decode(&row.value)?;
        ensure!(
            denom.starts_with(&format!("factory/{}/alloyed/", pool.contract)),
            "alloy contract mismatch"
        );
        seek.clone_from(&row.key);
        seek.push(0);
        ensure!(
            pools.insert(number, (row.key, pool)).is_none(),
            "duplicate registered pool ID"
        );
    }
    anyhow::bail!("alloy pool scan incomplete")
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
        let Some(raw) = store.get(STORE, format!("\x0b|{}", coin.denom).as_bytes())? else {
            continue;
        };
        ensure!(raw.len() <= 512, "oversized taker fee agreement");
        let agreement: Agreement = decode(&raw)?;
        ensure!(
            agreement.denom == coin.denom,
            "wrong taker fee denomination"
        );
        selected.push((agreement, normalized));
    }
    if total.is_zero() {
        // The Go keeper skips pools with no liquidity.
        return Ok(None);
    }
    let mut adjusted = Vec::with_capacity(selected.len());
    for (mut agreement, normalized) in selected {
        ensure!(agreement.skim.len() <= 19, "oversized skim fraction");
        let skim = LegacyDec::unmarshal(&agreement.skim)?;
        ensure!(
            skim.marshal() == agreement.skim && !skim.is_negative() && skim <= LegacyDec::one(),
            "invalid skim fraction"
        );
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
