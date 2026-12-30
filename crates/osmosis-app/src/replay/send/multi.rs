//! Single-input bank multi-sends with independent output coin sets.

use anyhow::{Result, ensure};
use celestia_proto::cosmos::{bank::v1beta1::MsgMultiSend, base::v1beta1::Coin};
use cosmos_sdk_coins::{
    CoinTotals,
    bank::{MultiSendStep, check_multi_send_counts, check_multi_send_totals, multi_send},
};
use osmosis_state::{Changes, Store};
use serde_json::{Value, json};

use super::{
    Rejection, check_hook_for,
    coins::{self, Payment},
    enabled_for,
};
use crate::replay::{balances, decode, tx};

pub(in crate::replay) const MULTI_SEND: &str = "/cosmos.bank.v1beta1.MsgMultiSend";

pub(in crate::replay) fn legacy(bytes: &[u8]) -> Result<Value> {
    let msg: MsgMultiSend = decode(bytes)?;
    let party = |address: &str, coins: &[Coin]| -> Result<Value> {
        Ok(json!({"address":address,"coins":coins::legacy_coins(coins)?}))
    };
    let inputs = msg
        .inputs
        .iter()
        .map(|i| party(&i.address, &i.coins))
        .collect::<Result<Vec<_>>>()?;
    let outputs = msg
        .outputs
        .iter()
        .map(|o| party(&o.address, &o.coins))
        .collect::<Result<Vec<_>>>()?;
    // Amino serializes absent party lists as null and empty coin lists as [].
    let parties = |values: Vec<Value>| (!values.is_empty()).then_some(values);
    Ok(
        json!({"type":"cosmos-sdk/MsgMultiSend","value":{"inputs":parties(inputs),"outputs":parties(outputs)}}),
    )
}

struct Output<'a> {
    address: Vec<u8>,
    payment: Payment<'a>,
}

fn payment<'a>(raw: &'a [Coin], total: &mut CoinTotals) -> Result<Payment<'a>> {
    let coins = coins::decode_payment(raw)?;
    ensure!(
        !coins.is_empty() && coins::valid(&coins),
        Rejection::InvalidCoins
    );
    for (denom, value) in &coins {
        total.add((*denom).to_owned(), value.clone())?;
    }
    Ok(coins)
}

pub(in crate::replay) fn apply(
    store: &impl Store,
    sender: &tx::Authenticated,
    locked: &[(String, cosmos_sdk_math::Int)],
    bytes: &[u8],
    changes: &mut Changes,
) -> Result<Vec<u8>> {
    let msg: MsgMultiSend = decode(bytes)?;
    check_multi_send_counts(crate::SDK_VERSION, msg.inputs.len(), msg.outputs.len())?;
    let [input] = msg.inputs.as_slice() else {
        anyhow::bail!("expected the single-input bank keeper")
    };
    ensure!(input.address == sender.sender, "multi-send signer mismatch");
    let mut sent = CoinTotals::default();
    let mut received = CoinTotals::default();
    let debit = payment(&input.coins, &mut sent)?;
    let mut outputs = Vec::with_capacity(msg.outputs.len());
    for out in &msg.outputs {
        outputs.push(Output {
            address: balances::address(&out.address)?,
            payment: payment(&out.coins, &mut received)?,
        });
    }
    check_multi_send_totals(crate::SDK_VERSION, sent, received)?;
    ensure!(
        enabled_for(store, debit.iter().map(|(denom, _)| *denom))?,
        Rejection::SendDisabled
    );
    ensure!(
        !outputs.iter().any(|output| super::blocked(&output.address)),
        Rejection::Blocked
    );
    let mut writes = Changes::default();
    multi_send(crate::SDK_VERSION, &outputs, |step| -> Result<()> {
        match step {
            MultiSendStep::BeforeSend(output) => {
                for (denom, _) in &output.payment {
                    check_hook_for(store, denom)?;
                }
            }
            MultiSendStep::Debit => {
                for (denom, value) in &debit {
                    balances::adjust_unlocked(
                        store,
                        &mut writes,
                        &sender.address,
                        denom,
                        &value.neg(),
                        locked,
                    )?;
                }
            }
            MultiSendStep::Transfer(output, _) => {
                for (denom, value) in &output.payment {
                    balances::adjust(store, &mut writes, &output.address, denom, value)?;
                }
            }
            MultiSendStep::EnsureAccount(output) => {
                tx::ensure_recipient(store, &mut writes, &output.address)?;
            }
            // Authentication already checked the sender's recovery and
            // freeze rules. Events do not enter the response protobuf.
            MultiSendStep::Restrict(_) | MultiSendStep::Message => {}
        }
        Ok(())
    })?;
    changes.extend(writes);
    Ok(Vec::new())
}

#[cfg(test)]
mod tests;
