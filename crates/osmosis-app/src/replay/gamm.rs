//! GAMM liquidity changes update TWAP. A join or exit that settles
//! in one asset registers each other denomination with ProtoRev.

use super::{Any, Coin, amount, balances, decode, protocol, send, swaps, twap, tx};
use crate::pools::{LiquidityChange, settle_liquidity};
use anyhow::{Result, ensure};
use osmosis_state::{Changes, OrderedStore};
use prost::Message;
use serde_json::{Value, json};

mod exit;

pub(super) const EXIT_SWAP: &str = "/osmosis.gamm.v1beta1.MsgExitSwapShareAmountIn";
pub(super) const EXIT: &str = "/osmosis.gamm.v1beta1.MsgExitPool";
pub(super) const JOIN_EXACT_IN: &str = "/osmosis.gamm.v1beta1.MsgJoinSwapExternAmountIn";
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

#[derive(Clone, Message)]
struct SingleJoin {
    #[prost(string, tag = "1")]
    sender: String,
    #[prost(uint64, tag = "2")]
    pool: u64,
    #[prost(message, required, tag = "3")]
    token_in: Coin,
    #[prost(bytes, tag = "4")]
    share_out_min_amount: Vec<u8>,
}

fn parse(message: &Any) -> Result<(LiquidityChange, PoolMessage)> {
    let action = match message.type_url.as_str() {
        JOIN => LiquidityChange::Join,
        EXIT => LiquidityChange::Exit,
        JOIN_EXACT_IN => {
            let msg: SingleJoin = decode(&message.value)?;
            return Ok((
                LiquidityChange::JoinExactIn,
                PoolMessage {
                    sender: msg.sender,
                    pool: msg.pool,
                    shares: msg.share_out_min_amount,
                    limits: vec![msg.token_in],
                },
            ));
        }
        _ => anyhow::bail!("unexpected GAMM liquidity action"),
    };
    Ok((action, decode(&message.value)?))
}

pub(super) fn legacy(message: &Any) -> Result<Value> {
    if message.type_url == EXIT_SWAP {
        return decode::<exit::ExitSwap>(&message.value)?.legacy();
    }
    let (action, msg) = parse(message)?;
    let (kind, shares, limits) = match action {
        LiquidityChange::Join => (
            "osmosis/gamm/join-pool",
            "share_out_amount",
            "token_in_maxs",
        ),
        LiquidityChange::JoinExactIn => (
            "osmosis/gamm/join-swap-extern-amount-in",
            "share_out_min_amount",
            "token_in",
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
    if action == LiquidityChange::JoinExactIn {
        let input = &msg.limits[0];
        fields[limits] =
            json!({"denom": input.denom, "amount": amount(&input.amount)?.to_string()});
    } else if !msg.limits.is_empty() {
        fields[limits] = Value::Array(tx::amino::coins(&msg.limits)?);
    }
    Ok(json!({"type":kind,"value":fields}))
}

pub(super) fn apply(
    store: &impl OrderedStore,
    tx: &tx::Authenticated,
    message: &Any,
    changes: &mut Changes,
    touched: &mut swaps::Activity,
) -> Result<Vec<u8>> {
    let (action, msg, convert) = if message.type_url == EXIT_SWAP {
        let (msg, minimum) = decode::<exit::ExitSwap>(&message.value)?.split()?;
        (LiquidityChange::Exit, msg, Some(minimum))
    } else {
        let (action, msg) = parse(message)?;
        (action, msg, None)
    };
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
        LiquidityChange::Join | LiquidityChange::JoinExactIn => (&tx.address, &account),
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
            action != LiquidityChange::Exit,
        )?;
    }
    let denom = format!("gamm/pool/{}", msg.pool);
    let issuer = balances::module("gamm");
    let shares = &settled.shares;
    // Publish both the proportional exit and the subsequent swaps only
    // after the final minimum check. Failed exits must leave no hooks.
    let mut activity = swaps::Activity::default();
    // v33 AfterExitPool checks the number of nonzero payouts. Even a
    // proportional exit can pay one asset after the others round down.
    if let [coin] = settled.coins.as_slice() {
        for denom in settled.pool.denoms() {
            if denom == coin.denom {
                continue;
            }
            let (input, output) = if action == LiquidityChange::Exit {
                (denom, coin.denom.as_str())
            } else {
                (coin.denom.as_str(), denom)
            };
            activity.swaps.push(protocol::Swap {
                pool: msg.pool,
                input: input.to_owned(),
                output: output.to_owned(),
            });
        }
    }
    activity
        .prices
        .insert(msg.pool, twap::Prices::Gamm(settled.pool));
    let response = match action {
        LiquidityChange::Join | LiquidityChange::JoinExactIn => {
            balances::mint(store, &mut staged, &issuer, &denom, shares)?;
            balances::transfer(store, &mut staged, &issuer, &tx.address, &denom, shares)?;
            let inputs = if action == LiquidityChange::JoinExactIn {
                // MsgJoinSwapExternAmountInResponse contains only field 1.
                Vec::new()
            } else {
                settled.coins
            };
            Joined {
                shares: shares.marshal(),
                inputs,
            }
            .encode_to_vec()
        }
        LiquidityChange::Exit => {
            balances::transfer(store, &mut staged, &tx.address, &issuer, &denom, shares)?;
            balances::burn(store, &mut staged, &issuer, &denom, shares)?;
            if let Some(minimum) = convert {
                exit::convert(
                    store,
                    &mut staged,
                    &tx.address,
                    msg.pool,
                    &settled.coins,
                    minimum,
                    &mut activity,
                )?
            } else {
                Exited {
                    outputs: settled.coins,
                }
                .encode_to_vec()
            }
        }
    };
    touched.swaps.extend(activity.swaps);
    touched.prices.extend(activity.prices);
    changes.extend(staged);
    Ok(response)
}

#[cfg(test)]
mod tests;

#[cfg(test)]
mod exit_tests;
