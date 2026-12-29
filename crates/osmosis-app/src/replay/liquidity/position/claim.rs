//! Spread rewards and uptime incentives share a signer, a bounded list
//! of positions and an atomic cache. Each claim observes the previous one.

use std::collections::BTreeMap;

use anyhow::{Result, ensure};
use ctypes::Time;
use osmosis_state::{Changes, OrderedStore};
use prost::Message;

use super::{accumulators, balances, decode, owned, tx};
use crate::fees::Int;
use crate::replay::{Any, Coin};

pub(in crate::replay) const SPREAD: &str =
    "/osmosis.concentratedliquidity.v1beta1.MsgCollectSpreadRewards";
pub(in crate::replay) const INCENTIVES: &str =
    "/osmosis.concentratedliquidity.v1beta1.MsgCollectIncentives";
const MAX_CLAIMS: usize = 64;

#[derive(Clone, Message)]
struct Claim {
    #[prost(uint64, repeated, tag = "1")]
    position_ids: Vec<u64>,
    #[prost(string, tag = "2")]
    sender: String,
}

// Spread claims leave field two empty, so it is omitted on the wire.
#[derive(Clone, Message)]
struct Response {
    #[prost(message, repeated, tag = "1")]
    collected: Vec<Coin>,
    #[prost(message, repeated, tag = "2")]
    forfeited: Vec<Coin>,
}

fn message(entry: &Any) -> Result<Claim> {
    let msg: Claim = decode(&entry.value)?;
    ensure!(
        (1..=MAX_CLAIMS).contains(&msg.position_ids.len()),
        "unsupported reward claim count"
    );
    Ok(msg)
}

pub(in crate::replay) fn legacy(entry: &Any) -> Result<serde_json::Value> {
    let msg = message(entry)?;
    let name = match entry.type_url.as_str() {
        SPREAD => "osmosis/cl-col-sp-rewards",
        INCENTIVES => "osmosis/cl-collect-incentives",
        _ => anyhow::bail!("unknown reward claim"),
    };
    let ids: Vec<_> = msg.position_ids.iter().map(u64::to_string).collect();
    Ok(serde_json::json!({
        "type":name,
        "value":{"position_ids":ids,"sender":msg.sender},
    }))
}

#[derive(Default)]
struct Totals(BTreeMap<String, Int>);

impl Totals {
    fn add(&mut self, denom: String, amount: &Int) -> Result<()> {
        let total = self.0.entry(denom).or_insert_with(Int::zero);
        *total = total.checked_add(amount)?;
        Ok(())
    }

    fn coins(self) -> Vec<Coin> {
        self.0
            .into_iter()
            .map(|(denom, amount)| Coin {
                denom,
                amount: amount.marshal(),
            })
            .collect()
    }
}

pub(in crate::replay) fn apply(
    store: &impl OrderedStore,
    now: Time,
    signer: &tx::Authenticated,
    entry: &Any,
    changes: &mut Changes,
) -> Result<Vec<u8>> {
    let msg = message(entry)?;
    ensure!(msg.sender == signer.sender, "reward claim signer mismatch");
    let mut collected = Totals::default();
    let mut forfeited = Totals::default();
    let mut pending = Changes::default();
    for id in msg.position_ids {
        let state = pending.overlay(store);
        let mut writes = Changes::default();
        let pos = owned(&state, &signer.sender, id)?;
        let (from, rewards) = match entry.type_url.as_str() {
            SPREAD => {
                let pool = crate::pools::concentrated(&state, pos.pool)?;
                let rewards = accumulators::collect(&state, &mut writes, &pos, &pool)?;
                (pool.spread_rewards_address, rewards)
            }
            INCENTIVES => {
                let (key, mut pool) = super::pool_record(&state, &pos)?;
                let prior = pool.last_liquidity_update.clone();
                let result = accumulators::incentives_for_position(
                    &state,
                    &mut writes,
                    &pos,
                    &mut pool,
                    now,
                )?;
                if pool.last_liquidity_update != prior {
                    writes.set(super::STORE, key, pool.encode_to_vec());
                }
                for (denom, amount) in result.forfeited {
                    forfeited.add(denom, &amount)?;
                }
                (pool.incentives_address, result.collected)
            }
            _ => anyhow::bail!("unknown reward claim"),
        };
        let from = balances::address(&from)?;
        for (denom, amount) in rewards {
            super::check_payout(&state, &denom)?;
            balances::transfer(&state, &mut writes, &from, &signer.address, &denom, &amount)?;
            collected.add(denom, &amount)?;
        }
        pending.extend(writes);
    }
    changes.extend(pending);
    Ok(Response {
        collected: collected.coins(),
        forfeited: forfeited.coins(),
    }
    .encode_to_vec())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::replay::recorded::Recording;
    use osmosis_verify::chain::{Config, Follower};
    use osmosis_verify::state::State;

    #[test]
    fn claiming_twice_at_the_uptime_boundary_never_returns_the_owners_forfeiture() -> Result<()> {
        let rpc = Recording(serde_json::from_str(include_str!(
            "../../../../../osmosis-verify/tests/fixtures/incentives-79270375.json"
        ))?);
        let hash = hex::decode("F2B9BA34086E846DC24A761A8D184F0165C5DE380B96C3F05AB6349905D60838")?;
        let mut follower = Follower::new(&rpc, 79_270_375, &hash, Config::default())?;
        let block = follower.advance(&rpc, Time::from_unix(1_798_394_000, 0))?;
        let parent = State::new(&rpc, &block);
        let header = &block.block().header;
        let mut fees = Changes::default();
        let signer = tx::authenticate(&parent, header, &block.block().data.txs[1].0, 2, &mut fees)?;
        let mut entry = signer.messages[1].clone();
        let mut claim = message(&entry)?;
        let id = claim.position_ids[0];
        let mut pos = owned(&parent, &signer.sender, id)?;
        let now = header.time;

        // Move just the join time. The same accumulated amount vests at
        // one hour and goes to the other LPs one nanosecond earlier.
        for delay in [0, 1] {
            let mut input = Changes::default();
            let joined = Time::from_unix(now.seconds - 3600, now.nanos + delay);
            pos.joined = joined.to_proto().encode_to_vec();
            input.set(
                super::super::STORE,
                format!("\x08{id}").into_bytes(),
                pos.encode_to_vec(),
            );
            let admitted = fees.overlay(&parent);
            let state = input.overlay(&admitted);
            let mut writes = Changes::default();
            claim.position_ids = vec![id, id];
            entry.value = claim.encode_to_vec();
            let response: Response = decode(&apply(&state, now, &signer, &entry, &mut writes)?)?;
            let (paid, empty) = if delay == 0 {
                (response.collected, response.forfeited)
            } else {
                assert!(writes.iter().all(|(store, _, _)| store != "bank"));
                (response.forfeited, response.collected)
            };
            assert!(empty.is_empty());
            assert_eq!(paid.len(), 1);
            assert_eq!(paid[0].denom, "uosmo");
            assert_eq!(paid[0].amount, b"225482");
        }
        // A later missing position also rolls back a valid first payout.
        let mut blocked = Changes::default();
        blocked.remove(super::super::STORE, b"\x081".to_vec());
        claim.position_ids = vec![id, 1];
        entry.value = claim.encode_to_vec();
        let mut writes = Changes::default();
        let state = fees.overlay(&parent);
        assert!(apply(&blocked.overlay(&state), now, &signer, &entry, &mut writes).is_err());
        assert_eq!(writes.iter().count(), 0);
        Ok(())
    }
}
