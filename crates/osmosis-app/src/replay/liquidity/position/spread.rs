//! MsgCollectSpreadRewards for existing concentrated liquidity positions.

use std::collections::BTreeMap;

use anyhow::{Result, ensure};
use cosmos_sdk_store::tokenfactory;
use osmosis_state::{Changes, OrderedStore, Store};
use prost::Message;

use super::{accumulators, balances, decode, owned, tx};
use crate::fees::Int;
use crate::replay::Coin;

pub(in crate::replay) const COLLECT: &str =
    "/osmosis.concentratedliquidity.v1beta1.MsgCollectSpreadRewards";
// Each position needs both ticks and its accumulator, even for a zero payout.
const MAX_CLAIMS: usize = 64;

#[derive(Clone, Message)]
struct Claim {
    #[prost(uint64, repeated, tag = "1")]
    position_ids: Vec<u64>,
    #[prost(string, tag = "2")]
    sender: String,
}

#[derive(Clone, Message)]
struct Response {
    #[prost(message, repeated, tag = "1")]
    rewards: Vec<Coin>,
}

fn message(bytes: &[u8]) -> Result<Claim> {
    let msg: Claim = decode(bytes)?;
    ensure!(
        (1..=MAX_CLAIMS).contains(&msg.position_ids.len()),
        "unsupported spread claim count"
    );
    Ok(msg)
}

pub(in crate::replay) fn legacy(bytes: &[u8]) -> Result<serde_json::Value> {
    let msg = message(bytes)?;
    let ids: Vec<_> = msg.position_ids.iter().map(u64::to_string).collect();
    Ok(serde_json::json!({
        "type":"osmosis/cl-col-sp-rewards",
        "value":{"position_ids":ids,"sender":msg.sender},
    }))
}

fn claim(
    state: &impl Store,
    signer: &tx::Authenticated,
    id: u64,
    totals: &mut BTreeMap<String, Int>,
) -> Result<Changes> {
    let pos = owned(state, signer, id)?;
    let pool = crate::pools::concentrated(state, pos.pool)?;
    let mut writes = Changes::default();
    let rewards = accumulators::collect(state, &mut writes, &pos, &pool)?;
    let from = balances::address(&pool.spread_rewards_address)?;
    for (denom, amount) in rewards {
        if denom.starts_with("factory/") {
            let key = tokenfactory::before_send_hook_key(&denom);
            ensure!(
                state.get(tokenfactory::STORE, &key)?.is_none(),
                "spread payout hook unsupported"
            );
        }
        balances::transfer(state, &mut writes, &from, &signer.address, &denom, &amount)?;
        let total = totals.entry(denom).or_insert_with(Int::zero);
        *total = total.checked_add(&amount)?;
    }
    Ok(writes)
}

pub(in crate::replay) fn apply(
    store: &impl OrderedStore,
    signer: &tx::Authenticated,
    bytes: &[u8],
    changes: &mut Changes,
) -> Result<Vec<u8>> {
    let msg = message(bytes)?;
    ensure!(msg.sender == signer.sender, "spread claim signer mismatch");
    let mut totals = BTreeMap::new();
    let mut pending = Changes::default();
    for id in msg.position_ids {
        // In v33 a later position sees all earlier dust and transfers.
        let writes = claim(&pending.overlay(store), signer, id, &mut totals)?;
        pending.extend(writes);
    }
    let rewards = totals
        .into_iter()
        .map(|(denom, amount)| Coin {
            denom,
            amount: amount.marshal(),
        })
        .collect();
    changes.extend(pending);
    Ok(Response { rewards }.encode_to_vec())
}
