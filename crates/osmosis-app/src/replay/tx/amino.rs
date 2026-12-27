//! Legacy Amino JSON sign bytes in the Osmosis SDK x/tx encoder.

use anyhow::Result;
use celestia_proto::cosmos::distribution::v1beta1::MsgWithdrawDelegatorReward;
use serde_json::{Value, json};

use super::{Body, Fee};
use crate::replay::{Coin, amount, decode, rewards::withdraw::WITHDRAW, swaps};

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
        let value = match entry.type_url.as_str() {
            WITHDRAW => {
                let msg: MsgWithdrawDelegatorReward = decode(&entry.value)?;
                // The Amino name uses Delegation, the proto uses Delegator.
                json!({
                    "type":"cosmos-sdk/MsgWithdrawDelegationReward",
                    "value":{
                        "delegator_address":msg.delegator_address,
                        "validator_address":msg.validator_address,
                    }
                })
            }
            swaps::EXACT_IN | swaps::GAMM_EXACT_IN => swaps::legacy_exact_in(entry)?,
            _ => anyhow::bail!("unsupported legacy Amino message"),
        };
        messages.push(value);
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::replay::tx::{Account, Any, BASE_ACCOUNT, Raw, authenticate, balances};
    use ctypes::Header;
    use osmosis_state::{Changes, Store};
    use prost::Message as _;

    // The signed Osmosis transaction from block 79,255,089 is unchanged.
    // Only its account and fee balance are modeled to exercise signing.
    const SENDER: &str = "osmo1cwuuh4e2p29j5300xlmnrt755hm07k5puw7x09";

    struct Before;
    impl Store for Before {
        fn get(&self, name: &str, key: &[u8]) -> Result<Option<Vec<u8>>> {
            let address = balances::address(SENDER)?;
            if name == "acc" && key == [&[1][..], &address].concat() {
                let account = Account {
                    address: SENDER.into(),
                    public_key: None,
                    number: 4_715_963,
                    sequence: 500,
                };
                let envelope = Any {
                    type_url: BASE_ACCOUNT.into(),
                    value: account.encode_to_vec(),
                };
                return Ok(Some(envelope.encode_to_vec()));
            }
            if name == "bank" && key == [&[2, 20][..], &address, b"uosmo"].concat() {
                return Ok(Some(b"100000".to_vec()));
            }
            Ok(None)
        }
    }

    #[test]
    fn signs_the_route_memo_timeout_and_amino_name() -> Result<()> {
        let bytes =
            hex::decode(include_str!("../../../tests/fixtures/legacy-79255089.hex").trim())?;
        let header = Header {
            height: 79_255_089,
            chain_id: "osmosis-1".into(),
            ..Default::default()
        };
        let tx = authenticate(&Before, &header, &bytes, 1, &mut Changes::default())?;
        assert_eq!(tx.sender, SENDER);
        assert_eq!(tx.gas_wanted, 809390);
        let mut raw: Raw = decode(&bytes)?;
        let body: Body = decode(&raw.body)?;
        let mut reject = |bad: Body| -> Result<()> {
            raw.body = bad.encode_to_vec();
            let mut writes = Changes::default();
            let result = authenticate(&Before, &header, &raw.encode_to_vec(), 1, &mut writes);
            assert!(
                result.is_err_and(|e| e.to_string().contains("invalid legacy Amino signature"))
            );
            assert_eq!(writes.iter().count(), 0);
            Ok(())
        };
        let mut changed = body.clone();
        changed.timeout += 1;
        reject(changed)?;
        let mut changed = body.clone();
        changed.memo.push('!');
        reject(changed)?;
        let mut changed = body;
        changed.messages[0].type_url = swaps::GAMM_EXACT_IN.into();
        reject(changed)
    }
}
