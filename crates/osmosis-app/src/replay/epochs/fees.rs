//! Daily v33 fee conversion, tracked payouts and staking reward smoothing.
mod routes;
mod split;

use super::parameter;
use anyhow::{Context as _, Result, ensure};
use celestia_proto::cosmos::base::v1beta1::IntProto;
use cosmos_sdk_store::{inclusive_end, prefix_end};
use ctypes::Time;
use osmosis_state::{Changes, OrderedStore, Store};

use crate::bank;
use crate::codec::{amount, decode};
use crate::fees::{Int, validate_denom};
use crate::replay::{fee_shares, read, send, swaps};
use routes::Router;

const BASE: &str = "uosmo";
const COLLECTOR: &str = "taker_fee_collector";
const BUFFER: &str = "taker_fee_staking_rewards_buffer";
const NON_NATIVE: &str = "non_native_fee_collector";
const MANAGER: &str = "poolmanager";
const MAX_COINS: usize = 4_096;

pub(super) fn balance(store: &impl Store, owner: &[u8], denom: &str) -> Result<Int> {
    let key = [bank::prefix(owner)?.as_slice(), denom.as_bytes()].concat();
    Ok(store
        .get("bank", &key)?
        .as_deref()
        .map(bank::stored_amount)
        .transpose()?
        .unwrap_or_else(Int::zero))
}

fn balances(store: &impl OrderedStore, owner: &[u8]) -> Result<Vec<(String, Int)>> {
    let prefix = bank::prefix(owner)?;
    let end = prefix_end(&prefix).context("invalid bank prefix")?;
    let mut next = prefix.clone();
    let mut coins = Vec::new();
    for _ in 0..=MAX_COINS {
        let Some(row) = store.first_in_range("bank", &next, &end, false)? else {
            return Ok(coins);
        };
        ensure!(
            coins.len() < MAX_COINS && row.key >= next,
            "invalid fee balance range"
        );
        let denom = std::str::from_utf8(
            row.key
                .strip_prefix(prefix.as_slice())
                .context("wrong balance prefix")?,
        )?;
        validate_denom(denom)?;
        let n = bank::stored_amount(&row.value)?;
        ensure!(!n.is_negative(), "negative fee balance");
        coins.push((denom.to_owned(), n));
        next = inclusive_end(&row.key);
    }
    anyhow::bail!("too many fee balances")
}

pub(super) fn pay(
    store: &impl Store,
    changes: &mut Changes,
    from: &[u8],
    to: &[u8],
    denom: &str,
    value: &Int,
) -> Result<()> {
    if !value.is_zero() {
        send::check_hook_for(store, denom)?;
        bank::transfer(store, changes, from, to, denom, value)?;
    }
    Ok(())
}

// Pay the skim address before splitting the remaining taker fees. A removed
// agreement leaves its old accumulators in place.
fn clear_shares(store: &impl OrderedStore, changes: &mut Changes) -> Result<()> {
    let mut next = vec![10];
    let collector = bank::module(COLLECTOR);
    for _ in 0..MAX_COINS {
        let Some(row) = store.first_in_range(MANAGER, &next, &[11], false)? else {
            return Ok(());
        };
        ensure!(row.key >= next, "unordered share accumulators");
        next = inclusive_end(&row.key);
        let raw = row
            .key
            .strip_prefix(b"\x0a|")
            .context("invalid fee share prefix")?;
        let (asset, denom) = std::str::from_utf8(raw)?
            .split_once('|')
            .context("invalid fee share key")?;
        validate_denom(asset)?;
        validate_denom(denom)?;
        if let Some(agreement) = fee_shares::Agreement::load(store, asset)? {
            let earned: IntProto = decode(&row.value)?;
            let recipient = bank::address(&agreement.address)?;
            pay(
                store,
                changes,
                &collector,
                &recipient,
                denom,
                &amount(earned.int.as_bytes())?,
            )?;
            changes.remove(MANAGER, row.key);
        }
    }
    anyhow::bail!("too many fee share accumulators")
}

pub(super) fn run(
    store: &impl OrderedStore,
    changes: &mut Changes,
    time: Time,
    activity: &mut swaps::Activity,
) -> Result<()> {
    ensure!(
        read(store, "txfees", b"base_denom")? == BASE.as_bytes(),
        "unsupported base fee token"
    );
    let router = Router::load(store, time)?;
    let other = bank::module(NON_NATIVE);
    let buffer = bank::module(BUFFER);
    router.convert(store, changes, activity, &other, BASE)?;
    let all = balance(&changes.overlay(store), &other, BASE)?;
    pay(store, changes, &other, &buffer, BASE, &all)?;
    clear_shares(store, changes)?;
    split::distribute(store, changes, activity, &router)?;

    let factor: String = parameter(store, b"poolmanager/DailyStakingRewardsSmoothingFactor")?;
    let days = factor.parse::<u32>()?;
    if days != 0 {
        let saved = balance(&changes.overlay(store), &buffer, BASE)?;
        let payout = saved.checked_quo_raw(i64::from(days))?;
        pay(
            store,
            changes,
            &buffer,
            &bank::module("fee_collector"),
            BASE,
            &payout,
        )?;
    }
    Ok(())
}
