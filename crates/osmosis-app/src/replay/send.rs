//! Osmosis native sends to base accounts.

#[cfg(test)]
mod accounts;
pub(super) mod multi;

use anyhow::{Result, ensure};
use celestia_proto::cosmos::bank::v1beta1::Params;
use cosmos_sdk_coins::bank::{SendStep, first_disabled, send_coins};
use cosmos_sdk_store::{bank, tokenfactory};
use osmosis_state::{Changes, Store};
use prost::Message;

use super::{Coin, amount, balances, decode, read, tx};

pub(super) const MSG_SEND: &str = "/cosmos.bank.v1beta1.MsgSend";

const DENOM: &str = "uosmo";

// One bank policy for both native send messages. A present false
// BoolValue has an empty encoding and must override a true default.
fn enabled(store: &impl Store) -> Result<bool> {
    enabled_for(store, [DENOM])
}

fn enabled_for<'a>(
    mut store: &impl Store,
    denoms: impl IntoIterator<Item = &'a str>,
) -> Result<bool> {
    let disabled = first_disabled(
        &mut store,
        denoms,
        |s| {
            Ok::<_, anyhow::Error>(
                decode::<Params>(&read(*s, "bank", bank::PARAMS)?)?.default_send_enabled,
            )
        },
        |s, denom| {
            let key = bank::denom_key(bank::SEND_ENABLED, denom.as_bytes());
            s.get("bank", &key)?.as_deref().map(decode).transpose()
        },
    )?;
    Ok(disabled.is_none())
}

fn check_hook(store: &impl Store) -> Result<()> {
    check_hook_for(store, DENOM)
}

pub(super) fn check_hook_for(store: &impl Store, denom: &str) -> Result<()> {
    let key = tokenfactory::before_send_hook_key(denom);
    ensure!(
        store.get(tokenfactory::STORE, &key)?.is_none(),
        "bank before-send hook unsupported"
    );
    Ok(())
}

#[cfg(feature = "wasm")]
pub(super) fn check_contract_denoms<'a>(
    store: &impl Store,
    denoms: impl Iterator<Item = &'a str> + Clone,
) -> Result<()> {
    ensure!(
        enabled_for(store, denoms.clone())?,
        "contract bank sends disabled"
    );
    for denom in denoms {
        check_hook_for(store, denom)?;
    }
    Ok(())
}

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
    pay(store, &sender.address, &msg, changes)
}

impl Send {
    pub(super) fn native_amount(&self) -> Result<cosmos_sdk_math::Int> {
        ensure!(
            self.coins.len() == 1 && self.coins[0].denom == DENOM,
            "expected a single uosmo send"
        );
        let value = amount(&self.coins[0].amount)?;
        ensure!(value.is_positive(), "nonpositive send amount");
        Ok(value)
    }
}

/// Apply the bank policy once the caller has established the sender's authority.
pub(super) fn pay(
    store: &impl Store,
    owner: &[u8],
    msg: &Send,
    changes: &mut Changes,
) -> Result<Vec<u8>> {
    let value = msg.native_amount()?;
    let recipient = balances::address(&msg.to)?;
    ensure!(enabled(store)?, "uosmo sends disabled");
    // The account check follows both balance writes. Publish the
    // payment only after every step succeeds, including self-sends.
    let mut writes = Changes::default();
    send_coins(crate::SDK_VERSION, |step| -> Result<()> {
        match step {
            SendStep::BlockBeforeSend => check_hook(store)?,
            SendStep::Debit => {
                balances::adjust(store, &mut writes, owner, DENOM, &value.neg())?;
            }
            SendStep::Credit => {
                balances::adjust(store, &mut writes, &recipient, DENOM, &value)?;
            }
            SendStep::EnsureAccount => tx::ensure_recipient(store, &mut writes, &recipient)?,
            // No contract is registered for either hook. Messages are
            // already validated and authentication checks sender locks.
            SendStep::TrackBeforeSend
            | SendStep::Restrict
            | SendStep::Validate
            | SendStep::Events => {}
        }
        Ok(())
    })?;
    changes.extend(writes);
    // MsgSendResponse has no fields.
    Ok(Vec::new())
}
