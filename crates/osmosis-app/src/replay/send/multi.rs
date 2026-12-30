//! Single-input native bank multi-sends to base accounts.

use anyhow::{Result, ensure};
use celestia_proto::cosmos::{bank::v1beta1::MsgMultiSend, base::v1beta1::Coin};
use cosmos_sdk_coins::bank::{MultiSendStep, multi_send};
use cosmos_sdk_math::Int;
use osmosis_state::{Changes, Store};
use serde_json::{Value, json};

use super::{DENOM, check_hook, enabled};
use crate::replay::{amount, balances, decode, tx};

pub(in crate::replay) const MULTI_SEND: &str = "/cosmos.bank.v1beta1.MsgMultiSend";

fn native(coins: &[Coin]) -> Result<Int> {
    let [coin] = coins else {
        anyhow::bail!("expected one native coin")
    };
    ensure!(coin.denom == DENOM, "expected uosmo");
    let value = amount(coin.amount.as_bytes())?;
    ensure!(value.is_positive(), "nonpositive bank amount");
    Ok(value)
}

pub(in crate::replay) fn legacy(bytes: &[u8]) -> Result<Value> {
    let msg: MsgMultiSend = decode(bytes)?;
    let party = |address: &str, coins: &[Coin]| -> Result<Value> {
        Ok(json!({"address":address,"coins":[
            {"amount":native(coins)?.to_string(),"denom":DENOM}
        ]}))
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
    Ok(json!({"type":"cosmos-sdk/MsgMultiSend","value":{"inputs":inputs,"outputs":outputs}}))
}

struct Output {
    address: Vec<u8>,
    value: Int,
}

pub(in crate::replay) fn apply(
    store: &impl Store,
    sender: &tx::Authenticated,
    bytes: &[u8],
    changes: &mut Changes,
) -> Result<Vec<u8>> {
    let msg: MsgMultiSend = decode(bytes)?;
    let [input] = msg.inputs.as_slice() else {
        anyhow::bail!("multi-send requires one input")
    };
    ensure!(input.address == sender.sender, "multi-send signer mismatch");
    ensure!(!msg.outputs.is_empty(), "missing multi-send outputs");
    let total = native(&input.coins)?;
    let mut sum = Int::zero();
    let mut outputs = Vec::with_capacity(msg.outputs.len());
    for out in &msg.outputs {
        let address = balances::address(&out.address)?;
        let value = native(&out.coins)?;
        sum = sum.checked_add(&value)?;
        outputs.push(Output { address, value });
    }
    ensure!(total == sum, "multi-send totals differ");
    ensure!(enabled(store)?, "uosmo sends disabled");
    ensure!(
        !outputs.iter().any(|output| super::blocked(&output.address)),
        super::BlockedRecipient
    );

    // All outputs use the same denomination and hooks cannot change
    // during this message. A configured hook needs a separate VM path.
    check_hook(store)?;
    let mut writes = Changes::default();
    multi_send(crate::SDK_VERSION, &outputs, |step| -> Result<()> {
        match step {
            MultiSendStep::BeforeSend(_) => {}
            MultiSendStep::Debit => {
                balances::adjust(store, &mut writes, &sender.address, DENOM, &total.neg())?;
            }
            MultiSendStep::Transfer(output, _) => {
                balances::adjust(store, &mut writes, &output.address, DENOM, &output.value)?;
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
