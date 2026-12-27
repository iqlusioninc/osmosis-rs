//! Legacy Amino JSON sign bytes in the Osmosis SDK x/tx encoder.

use anyhow::Result;
use celestia_proto::cosmos::distribution::v1beta1::MsgWithdrawDelegatorReward;
use serde_json::{Value, json};

use super::{Body, Fee};
use crate::replay::{Coin, amount, decode, rewards::withdraw::WITHDRAW};

fn coins(input: &[Coin]) -> Result<Vec<Value>> {
    input
        .iter()
        .map(|c| {
            Ok(json!({
                "amount":amount(&c.amount)?.to_string(),
                "denom":c.denom,
            }))
        })
        .collect()
}

pub(super) fn sign_bytes(
    chain: &str,
    account: u64,
    sequence: u64,
    body: &Body,
    fee: &Fee,
) -> Result<Vec<u8>> {
    let mut messages = Vec::with_capacity(body.messages.len());
    for entry in &body.messages {
        if entry.type_url == WITHDRAW {
            let msg: MsgWithdrawDelegatorReward = decode(&entry.value)?;
            // The legacy Amino name uses Delegation, the proto uses Delegator.
            messages.push(json!({
                "type":"cosmos-sdk/MsgWithdrawDelegationReward",
                "value":{
                    "delegator_address":msg.delegator_address,
                    "validator_address":msg.validator_address,
                }
            }));
            continue;
        }
        anyhow::bail!("unsupported legacy Amino message");
    }
    let mut doc = json!({
        "account_number":account.to_string(),
        "chain_id":chain,
        "fee":{"amount":coins(&fee.amount)?,"gas":fee.gas_limit.to_string()},
        "memo":body.memo,
        "msgs":messages,
        "sequence":sequence.to_string(),
    });
    if !fee.payer.is_empty() {
        doc["fee"]["payer"] = json!(fee.payer);
    }
    if body.timeout > 0 {
        doc["timeout_height"] = json!(body.timeout.to_string());
    }
    doc.sort_all_objects();
    // encoding/json.Marshal escapes HTML and the two JavaScript line
    // separators, including in transaction memos.
    Ok(serde_json::to_string(&doc)?
        .replace('&', "\\u0026")
        .replace('<', "\\u003c")
        .replace('>', "\\u003e")
        .replace('\u{2028}', "\\u2028")
        .replace('\u{2029}', "\\u2029")
        .into_bytes())
}
