//! Position withdrawals from pools that stay initialized. The caller
//! authenticates either the direct signer or the grantee before dispatch.
use anyhow::{Result, ensure};
use ctypes::Time;
use osmosis_state::{Changes, OrderedStore};
use prost::Message;

use super::{Range, STORE, accumulators, add_full_range, balances, decimal, load, pool_record};
use crate::fees;

pub(in crate::replay) const WITHDRAW: &str =
    "/osmosis.concentratedliquidity.v1beta1.MsgWithdrawPosition";

#[derive(Clone, Message)]
pub(in crate::replay) struct Withdraw {
    #[prost(uint64, tag = "1")]
    id: u64,
    #[prost(string, tag = "2")]
    pub(in crate::replay) sender: String,
    #[prost(bytes, tag = "3")]
    liquidity: Vec<u8>,
}

#[derive(Clone, Message)]
struct Response {
    #[prost(bytes, tag = "1")]
    amount0: Vec<u8>,
    #[prost(bytes, tag = "2")]
    amount1: Vec<u8>,
}

pub(in crate::replay) fn legacy(bytes: &[u8]) -> Result<serde_json::Value> {
    let msg: Withdraw = super::decode(bytes)?;
    Ok(serde_json::json!({
        "type": "osmosis/cl-withdraw-position",
        "value": {
            "position_id": msg.id.to_string(),
            "sender": msg.sender,
            // v33's aminojson handler sees a protobuf string with a Go
            // customtype. It signs the scaled integer from the wire.
            "liquidity_amount": decimal(&msg.liquidity)?.as_scaled().to_string(),
        }
    }))
}

pub(in crate::replay) fn apply(
    store: &impl OrderedStore,
    now: Time,
    signer: &str,
    msg: &Withdraw,
    changes: &mut Changes,
) -> Result<Vec<u8>> {
    ensure!(msg.sender == signer, "withdrawal signer mismatch");
    let owner = balances::address(signer)?;
    let (position, prior) = load(store, signer, &owner, msg.id, now)?;
    let shares = decimal(&msg.liquidity)?;
    ensure!(shares.is_positive(), "nonpositive withdrawal");
    let total = decimal(&position.liquidity)?;
    ensure!(shares <= total, "withdrawal exceeds position shares");
    let left = total.checked_sub(&shares)?;
    let retained = if left.is_zero() {
        super::require_other_position(store, &position)?;
        None
    } else {
        Some(super::Position {
            liquidity: left.marshal(),
            ..position.clone()
        })
    };
    let (pool_key, mut pool) = pool_record(store, &position)?;
    let range = Range::for_exit(&pool, position.lower, position.upper)?;
    let principal = range.withdraw(&shares)?;
    let active = (position.lower..position.upper).contains(&pool.current_tick);
    let liquidity = decimal(pool.current_tick_liquidity.as_bytes())?;
    ensure!(
        !active || liquidity >= shares,
        "position exceeds active liquidity"
    );
    let mut pending = Changes::default();
    accumulators::withdraw(
        store,
        &mut pending,
        &pool,
        now,
        &position,
        retained.as_ref(),
    )?;
    let address = balances::address(&pool.address)?;
    for (denom, value) in [&pool.token0, &pool.token1].into_iter().zip(&principal) {
        fees::validate_denom(denom)?;
        if !value.is_zero() {
            super::check_payout(store, denom)?;
        }
        balances::transfer(store, &mut pending, &address, &owner, denom, value)?;
    }
    // v33 only subtracts positive deltas from the token totals. Both
    // deltas are nonpositive on withdrawal. Active liquidity is separate.
    if active {
        pool.current_tick_liquidity = liquidity.checked_sub(&shares)?.as_scaled().to_string();
    }
    pool.last_liquidity_update = now.to_proto().encode_to_vec();
    pending.set(STORE, pool_key, pool.encode_to_vec());
    if range.full {
        add_full_range(store, &mut pending, position.pool, &left)?;
    }
    if let Some(remaining) = retained {
        prior.insert(&mut pending, &remaining);
    } else {
        prior.remove(&mut pending);
    }
    changes.extend(pending);
    Ok(Response {
        amount0: principal[0].marshal(),
        amount1: principal[1].marshal(),
    }
    .encode_to_vec())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::replay::{
        Any, Responses, decode, recorded::Recording, run_messages, tx::Authenticated,
    };
    use osmosis_state::Store;
    use osmosis_verify::chain::{Config, Follower};
    use osmosis_verify::state::State;

    #[test]
    fn direct_exit_checks_signer_lock_and_shares_before_paying() -> Result<()> {
        let rpc = Recording(serde_json::from_str(include_str!(
            "../../../../../osmosis-verify/tests/fixtures/position-exit-79258473.json"
        ))?);
        let hash = hex::decode("2A5CB138C3E3CD0DA5803EA9072848E56146C92FA9509D152A39B53249C6979A")?;
        let mut follower = Follower::for_replay(&rpc, 79_258_473, &hash, Config::default())?;
        let verified = follower.advance(&rpc, Time::from_unix(1_798_383_660, 0))?;
        let header = &verified.block().header;
        let store = State::new(&rpc, &verified);
        let owner = "osmo1y2x6q7x762e2mpqhe26cr889mkl633mh3p9dg0";
        let other = "osmo13zmr33tfjq2z2hjxj23pruj2es85tcy5tqm4uy";
        let msg = Withdraw {
            id: 15_545_153,
            sender: owner.into(),
            liquidity: b"199645509594559299129470850801410".to_vec(),
        };
        let mut changes = Changes::default();
        let wrong = apply(&store, header.time, other, &msg, &mut changes);
        assert!(wrong.is_err_and(|err| err.to_string().contains("signer mismatch")));
        let mut forged = msg.clone();
        forged.sender = other.into();
        let wrong = apply(&store, header.time, other, &forged, &mut changes);
        assert!(wrong.is_err_and(|err| err.to_string().contains("does not own")));
        let mut excessive = msg.clone();
        excessive.liquidity = b"199645509594559299129470850801411".to_vec();
        let over = apply(&store, header.time, owner, &excessive, &mut changes);
        assert!(over.is_err_and(|err| err.to_string().contains("exceeds position shares")));
        let mut partial = msg.clone();
        partial.liquidity = b"1".to_vec();
        let mut reduced = Changes::default();
        let part: Response = decode(&apply(&store, header.time, owner, &partial, &mut reduced)?)?;
        assert_eq!(part.amount0, b"0");
        assert_eq!(part.amount1, b"0");
        let kept = super::super::owned(&reduced.overlay(&store), owner, msg.id)?;
        assert_eq!(kept.liquidity, b"199645509594559299129470850801409");
        let mut lock = Changes::default();
        lock.set(
            STORE,
            b"\x0d15545153".to_vec(),
            17u64.to_be_bytes().to_vec(),
        );
        lock.set(STORE, b"\x1017".to_vec(), msg.id.to_be_bytes().to_vec());
        let period = [b"\x02\xff".as_slice(), &17u64.to_be_bytes()].concat();
        // An existing period lock with no end time is still active.
        lock.set("lockup", period.clone(), vec![8, 17]);
        let locked = apply(
            &lock.overlay(&store),
            header.time,
            owner,
            &msg,
            &mut changes,
        );
        assert!(locked.is_err_and(|err| err.to_string().contains("locked position")));
        assert_eq!(changes.iter().count(), 0);
        // The retired lock is absent, but its two position indexes
        // remain until the successful withdrawal.
        lock.remove("lockup", period);
        let unlocked = lock.overlay(&store);
        let mut exit = Changes::default();
        let result: Response = decode(&apply(&unlocked, header.time, owner, &msg, &mut exit)?)?;
        assert_eq!(result.amount0, b"1005753739");
        for key in [b"\x0d15545153".as_slice(), b"\x1017"] {
            assert!(exit.get(&unlocked, STORE, key)?.is_none());
        }
        // Invoke the native route with the same child message as the on-chain
        // grant. The separate signed test verifies the actual delegated path.
        let tx = Authenticated {
            sender: owner.into(),
            address: balances::address(owner)?,
            messages: vec![Any {
                type_url: WITHDRAW.into(),
                value: msg.encode_to_vec(),
            }],
            gas_wanted: 1_000_000,
        };
        let delivery = run_messages(
            &store,
            header,
            &tx,
            #[cfg(feature = "wasm-runtime")]
            None,
            #[cfg(feature = "wasm-runtime")]
            0,
        )?;
        let responses: Responses = decode(&delivery.receipt.data)?;
        assert_eq!(responses.responses.len(), 1);
        let result: Response = decode(&responses.responses[0].value)?;
        assert_eq!(result.amount0, b"1005753739");
        assert_eq!(result.amount1, b"0");
        assert!(
            delivery
                .changes
                .overlay(&store)
                .get(STORE, b"\x0815545153")?
                .is_none()
        );
        Ok(())
    }
}
