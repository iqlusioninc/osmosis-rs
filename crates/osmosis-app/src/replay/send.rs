//! Osmosis bank sends and recipient checks.

#[cfg(test)]
mod accounts;
pub(super) mod coins;
pub(super) mod multi;
mod recipients;
#[cfg(test)]
mod reference;
#[cfg(test)]
mod signed_vesting;

#[cfg(feature = "wasm")]
pub(super) use recipients::registered;
pub(super) use recipients::{blocked, module_recipient};

use anyhow::{Result, ensure};
use celestia_proto::cosmos::bank::v1beta1::Params;
use cosmos_sdk_coins::bank::{SendStep, first_disabled_for, send_coins};
use cosmos_sdk_store::{bank, tokenfactory};
use osmosis_state::{Changes, Store};
use prost::Message;

use super::{Coin, amount, balances, decode, read, tx};

pub(super) const MSG_SEND: &str = "/cosmos.bank.v1beta1.MsgSend";

#[cfg(test)]
const DENOM: &str = "uosmo";

#[derive(Debug)]
enum Rejection {
    Blocked,
    SendDisabled,
    InvalidCoins,
}

impl std::fmt::Display for Rejection {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Blocked => "module account does not accept bank transfers",
            Self::SendDisabled => "bank sends disabled",
            Self::InvalidCoins => "invalid coins",
        })
    }
}

impl std::error::Error for Rejection {}

// Recognize keeper rejections by type. A missing proof, unsupported
// contract hook or signer mismatch must still stop replay.
pub(super) fn rejection_code(error: &anyhow::Error) -> Option<u32> {
    if let Some(bank) = error.downcast_ref::<cosmos_sdk_coins::bank::MultiSendError>() {
        return bank.code();
    }
    if error.is::<balances::InsufficientBalance>() {
        return Some(5);
    }
    match error.downcast_ref::<Rejection>()? {
        Rejection::Blocked => Some(4),
        Rejection::SendDisabled => Some(5),
        Rejection::InvalidCoins => Some(10),
    }
}

// Use the same bank policy for both send messages. A present false
// BoolValue has an empty encoding and must override a true default.
pub(super) fn enabled_for<'a>(
    mut store: &impl Store,
    denoms: impl IntoIterator<Item = &'a str>,
) -> Result<bool> {
    let disabled = first_disabled_for(
        crate::SDK_VERSION,
        &mut store,
        denoms,
        |s, lookup| {
            let params: Params = decode(&read(*s, "bank", bank::PARAMS)?)?;
            #[expect(deprecated, reason = "only the v0.46 SDK reads the old override list")]
            let entries = params
                .send_enabled
                .iter()
                .map(|entry| (entry.denom.as_str(), entry.enabled));
            Ok::<_, anyhow::Error>(lookup.resolve(params.default_send_enabled, entries))
        },
        |s, denom| {
            let key = bank::denom_key(bank::SEND_ENABLED, denom.as_bytes());
            s.get("bank", &key)?.as_deref().map(decode).transpose()
        },
    )?;
    Ok(disabled.is_none())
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
pub(super) fn check_transfer_denom(store: &impl Store, denom: &str) -> Result<()> {
    ensure!(enabled_for(store, [denom])?, "bank sends disabled");
    check_hook_for(store, denom)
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

/// Reuse the SDK balance and index updates used by swaps.
pub(super) fn apply(
    store: &impl Store,
    sender: &tx::Authenticated,
    locked: &[(String, cosmos_sdk_math::Int)],
    bytes: &[u8],
    changes: &mut Changes,
) -> Result<Vec<u8>> {
    let msg: Send = decode(bytes)?;
    ensure!(msg.from == sender.sender, "bank send signer mismatch");
    pay(store, &sender.address, locked, &msg, changes)
}

impl Send {
    pub(super) fn payment(&self) -> Result<Vec<(&str, cosmos_sdk_math::Int)>> {
        payment(&self.coins)
    }
}

pub(super) fn payment(coins: &[Coin]) -> Result<Vec<(&str, cosmos_sdk_math::Int)>> {
    ensure!(!coins.is_empty(), "empty bank send");
    let mut payment = Vec::new();
    let mut previous = "";
    for coin in coins {
        crate::fees::validate_next(previous, &coin.denom)?;
        let value = amount(&coin.amount)?;
        ensure!(value.is_positive(), "nonpositive send amount");
        payment.push((coin.denom.as_str(), value));
        previous = &coin.denom;
    }
    Ok(payment)
}

/// Apply the bank policy once the caller has established the sender's authority.
pub(super) fn pay(
    store: &impl Store,
    owner: &[u8],
    locked: &[(String, cosmos_sdk_math::Int)],
    msg: &Send,
    changes: &mut Changes,
) -> Result<Vec<u8>> {
    pay_with_hooks(store, owner, locked, msg, changes, |step, _| {
        if step == SendStep::BlockBeforeSend {
            for coin in &msg.coins {
                check_hook_for(store, &coin.denom)?;
            }
        }
        Ok(())
    })
}

pub(super) fn pay_with_hooks(
    store: &impl Store,
    owner: &[u8],
    locked: &[(String, cosmos_sdk_math::Int)],
    msg: &Send,
    changes: &mut Changes,
    mut hooks: impl FnMut(SendStep, &mut Changes) -> Result<()>,
) -> Result<Vec<u8>> {
    let recipient = balances::address(&msg.to)?;
    let payment = msg.payment()?;
    ensure!(
        enabled_for(store, payment.iter().map(|(denom, _)| *denom))?,
        Rejection::SendDisabled
    );
    ensure!(!blocked(&recipient), Rejection::Blocked);
    // The account check follows both balance writes. Publish the
    // payment only after every step succeeds, including self-sends.
    let mut writes = Changes::default();
    send_coins(crate::SDK_VERSION, |step| -> Result<()> {
        match step {
            SendStep::BlockBeforeSend | SendStep::TrackBeforeSend => hooks(step, &mut writes)?,
            SendStep::Debit => {
                for (denom, value) in &payment {
                    balances::adjust_unlocked(
                        store,
                        &mut writes,
                        owner,
                        denom,
                        &value.neg(),
                        locked,
                    )?;
                }
            }
            SendStep::Credit => {
                for (denom, value) in &payment {
                    balances::adjust(store, &mut writes, &recipient, denom, value)?;
                }
            }
            SendStep::EnsureAccount => tx::ensure_recipient(store, &mut writes, &recipient)?,
            // The caller has already validated the payment and sender.
            SendStep::Restrict | SendStep::Validate | SendStep::Events => {}
        }
        Ok(())
    })?;
    changes.extend(writes);
    // MsgSendResponse has no fields.
    Ok(Vec::new())
}
