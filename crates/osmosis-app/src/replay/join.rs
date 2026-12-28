//! Proportional deposits into a GAMM pool. These update TWAP without
//! initiating a trade or generating a ProtoRev swap.

use super::{Coin, amount, balances, decode, send, swaps, twap, tx};
use crate::pools::join_gamm;
use anyhow::{Result, ensure};
use osmosis_state::{Changes, Store};
use prost::Message;
use serde_json::{Value, json};

pub(super) const JOIN: &str = "/osmosis.gamm.v1beta1.MsgJoinPool";

#[derive(Clone, Message)]
struct JoinPool {
    #[prost(string, tag = "1")]
    sender: String,
    #[prost(uint64, tag = "2")]
    pool: u64,
    #[prost(bytes, tag = "3")]
    shares: Vec<u8>,
    #[prost(message, repeated, tag = "4")]
    limits: Vec<Coin>,
}

#[derive(Clone, Message)]
struct Joined {
    #[prost(bytes, tag = "1")]
    shares: Vec<u8>,
    #[prost(message, repeated, tag = "2")]
    inputs: Vec<Coin>,
}

pub(super) fn legacy(bytes: &[u8]) -> Result<Value> {
    let msg: JoinPool = decode(bytes)?;
    let mut fields = json!({
        "sender": msg.sender,
        "share_out_amount": amount(&msg.shares)?.to_string(),
    });
    if msg.pool != 0 {
        fields["pool_id"] = json!(msg.pool.to_string());
    }
    if !msg.limits.is_empty() {
        fields["token_in_maxs"] = Value::Array(tx::amino::coins(&msg.limits)?);
    }
    Ok(json!({"type":"osmosis/gamm/join-pool","value":fields}))
}

pub(super) fn apply(
    store: &impl Store,
    tx: &tx::Authenticated,
    bytes: &[u8],
    changes: &mut Changes,
    touched: &mut swaps::Activity,
) -> Result<Vec<u8>> {
    let msg: JoinPool = decode(bytes)?;
    ensure!(msg.sender == tx.sender, "GAMM join signer mismatch");
    let mut staged = Changes::default();
    let join = join_gamm(
        store,
        &mut staged,
        msg.pool,
        &amount(&msg.shares)?,
        &msg.limits,
    )?;
    let account = balances::address(join.pool.address())?;
    for coin in &join.inputs {
        if coin.denom.starts_with("factory/") {
            send::check_hook_for(store, &coin.denom)?;
        }
        let value = amount(&coin.amount)?;
        balances::transfer(
            store,
            &mut staged,
            &tx.address,
            &account,
            &coin.denom,
            &value,
        )?;
        swaps::update_liquidity(store, &mut staged, "gamm", &coin.denom, &value, true)?;
    }
    let denom = format!("gamm/pool/{}", msg.pool);
    let issuer = balances::module("gamm");
    balances::mint(store, &mut staged, &issuer, &denom, &join.shares)?;
    balances::transfer(
        store,
        &mut staged,
        &issuer,
        &tx.address,
        &denom,
        &join.shares,
    )?;
    touched
        .prices
        .insert(msg.pool, twap::Prices::Gamm(join.pool));
    changes.extend(staged);
    Ok(Joined {
        shares: join.shares.marshal(),
        inputs: join.inputs,
    }
    .encode_to_vec())
}

#[cfg(test)]
mod tests;
