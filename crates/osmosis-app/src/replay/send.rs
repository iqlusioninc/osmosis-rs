//! Osmosis native sends between existing base accounts.

pub(super) mod multi;

use anyhow::{Result, ensure};
use osmosis_state::{Changes, Store};
use prost::Message;

use super::{Coin, amount, balances, decode, tx};

pub(super) const MSG_SEND: &str = "/cosmos.bank.v1beta1.MsgSend";

#[derive(Clone, Message)]
pub(super) struct Send {
    #[prost(string, tag = "1")]
    pub(super) from: String,
    #[prost(string, tag = "2")]
    pub(super) to: String,
    #[prost(message, repeated, tag = "3")]
    pub(super) coins: Vec<Coin>,
}

/// Reuse the SDK balance/index updates used by swaps. Limit this path to
/// uosmo so factory hooks and custom transfer rules cannot be overlooked.
pub(super) fn apply(
    store: &impl Store,
    sender: &tx::Authenticated,
    bytes: &[u8],
    changes: &mut Changes,
) -> Result<Vec<u8>> {
    let msg: Send = decode(bytes)?;
    ensure!(msg.from == sender.sender, "bank send signer mismatch");
    ensure!(
        msg.coins.len() == 1 && msg.coins[0].denom == "uosmo",
        "expected a single uosmo send"
    );
    let value = amount(&msg.coins[0].amount)?;
    ensure!(value.is_positive(), "nonpositive send amount");
    let recipient = balances::address(&msg.to)?;
    tx::existing_recipient(store, &recipient)?;
    balances::transfer(store, changes, &sender.address, &recipient, "uosmo", &value)?;
    // MsgSendResponse has no fields.
    Ok(Vec::new())
}
