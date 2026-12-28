//! Single-input native bank multi-sends to existing base accounts.

use anyhow::{Result, ensure};
use celestia_proto::cosmos::{
    bank::v1beta1::{MsgMultiSend, Params},
    base::v1beta1::Coin,
};
use cosmos_sdk_coins::bank::{MultiSendStep, multi_send};
use cosmos_sdk_math::Int;
use cosmos_sdk_store::tokenfactory;
use osmosis_state::{Changes, Store};
use serde_json::{Value, json};

use crate::replay::{amount, balances, decode, read, tx};

pub(in crate::replay) const MULTI_SEND: &str = "/cosmos.bank.v1beta1.MsgMultiSend";
const DENOM: &str = "uosmo";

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

fn enabled(store: &impl Store) -> Result<bool> {
    let params: Params = decode(&read(store, "bank", &[5])?)?;
    let Some(flag) = store.get("bank", b"\x04uosmo")? else {
        return Ok(params.default_send_enabled);
    };
    // The bank keeper uses the protobuf BoolValue even after migrating
    // the key to SDK collections.
    decode(&flag)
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

    // All outputs use the same denomination and hooks cannot change
    // during this message. A configured hook needs a separate VM path.
    let hook = store.get(
        tokenfactory::STORE,
        &tokenfactory::before_send_hook_key(DENOM),
    )?;
    let mut writes = Changes::default();
    multi_send(crate::SDK_VERSION, &outputs, |step| -> Result<()> {
        match step {
            MultiSendStep::BeforeSend(_) => {
                ensure!(hook.is_none(), "native before-send hook unsupported");
            }
            MultiSendStep::Debit => {
                balances::adjust(store, &mut writes, &sender.address, DENOM, &total.neg())?;
            }
            MultiSendStep::Transfer(output, _) => {
                balances::adjust(store, &mut writes, &output.address, DENOM, &output.value)?;
            }
            MultiSendStep::EnsureAccount(output) => {
                // Exclude new accounts, module recipients and vesting.
                tx::existing_recipient(store, &output.address)?;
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
