//! Proportional GAMM deposits and exits. These update TWAP without
//! initiating a trade or generating a ProtoRev swap.

use super::{Any, Coin, amount, balances, decode, send, swaps, twap, tx};
use crate::pools::{LiquidityChange, settle_liquidity};
use anyhow::{Result, ensure};
use osmosis_state::{Changes, Store};
use prost::Message;
use serde_json::{Value, json};

pub(super) const EXIT: &str = "/osmosis.gamm.v1beta1.MsgExitPool";
pub(super) const JOIN: &str = "/osmosis.gamm.v1beta1.MsgJoinPool";

#[derive(Clone, Message)]
struct PoolMessage {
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

#[derive(Clone, Message)]
struct Exited {
    #[prost(message, repeated, tag = "1")]
    outputs: Vec<Coin>,
}

fn action(message: &Any) -> Result<LiquidityChange> {
    match message.type_url.as_str() {
        JOIN => Ok(LiquidityChange::Join),
        EXIT => Ok(LiquidityChange::Exit),
        _ => anyhow::bail!("unexpected GAMM liquidity action"),
    }
}

pub(super) fn legacy(message: &Any) -> Result<Value> {
    let msg: PoolMessage = decode(&message.value)?;
    let (kind, shares, limits) = match action(message)? {
        LiquidityChange::Join => (
            "osmosis/gamm/join-pool",
            "share_out_amount",
            "token_in_maxs",
        ),
        LiquidityChange::Exit => (
            "osmosis/gamm/exit-pool",
            "share_in_amount",
            "token_out_mins",
        ),
    };
    let mut fields = json!({"sender": msg.sender});
    fields[shares] = json!(amount(&msg.shares)?.to_string());
    if msg.pool != 0 {
        fields["pool_id"] = json!(msg.pool.to_string());
    }
    if !msg.limits.is_empty() {
        fields[limits] = Value::Array(tx::amino::coins(&msg.limits)?);
    }
    Ok(json!({"type":kind,"value":fields}))
}

pub(super) fn apply(
    store: &impl Store,
    tx: &tx::Authenticated,
    message: &Any,
    changes: &mut Changes,
    touched: &mut swaps::Activity,
) -> Result<Vec<u8>> {
    let action = action(message)?;
    let msg: PoolMessage = decode(&message.value)?;
    ensure!(msg.sender == tx.sender, "GAMM signer mismatch");
    let mut staged = Changes::default();
    let settled = settle_liquidity(
        store,
        &mut staged,
        msg.pool,
        action,
        &amount(&msg.shares)?,
        &msg.limits,
    )?;
    let account = balances::address(settled.pool.address())?;
    let (from, to) = match action {
        LiquidityChange::Join => (&tx.address, &account),
        LiquidityChange::Exit => (&account, &tx.address),
    };
    for coin in &settled.coins {
        if coin.denom.starts_with("factory/") {
            send::check_hook_for(store, &coin.denom)?;
        }
        let value = amount(&coin.amount)?;
        balances::transfer(store, &mut staged, from, to, &coin.denom, &value)?;
        swaps::update_liquidity(
            store,
            &mut staged,
            "gamm",
            &coin.denom,
            &value,
            action == LiquidityChange::Join,
        )?;
    }
    let denom = format!("gamm/pool/{}", msg.pool);
    let issuer = balances::module("gamm");
    let shares = &settled.shares;
    let response = match action {
        LiquidityChange::Join => {
            balances::mint(store, &mut staged, &issuer, &denom, shares)?;
            balances::transfer(store, &mut staged, &issuer, &tx.address, &denom, shares)?;
            Joined {
                shares: shares.marshal(),
                inputs: settled.coins,
            }
            .encode_to_vec()
        }
        LiquidityChange::Exit => {
            balances::transfer(store, &mut staged, &tx.address, &issuer, &denom, shares)?;
            balances::burn(store, &mut staged, &issuer, &denom, shares)?;
            Exited {
                outputs: settled.coins,
            }
            .encode_to_vec()
        }
    };
    touched
        .prices
        .insert(msg.pool, twap::Prices::Gamm(settled.pool));
    changes.extend(staged);
    Ok(response)
}

#[cfg(test)]
mod tests;
