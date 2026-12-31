//! Legacy Amino JSON sign bytes in the Osmosis SDK x/tx encoder.

use anyhow::{Context as _, Result};
use celestia_proto::cosmos::distribution::v1beta1::{
    MsgWithdrawDelegatorReward, MsgWithdrawValidatorCommission,
};
#[cfg(test)]
use celestia_proto::ibc::applications::transfer::v1::MsgTransfer;
use cosmos_sdk_signing::{Extensions, SignDoc, json_string};
use serde_json::{Value, json};

use super::{Body, Fee};
use crate::replay::{
    Coin, amount, decode, governance,
    registration::{self, supply},
    rewards::withdraw::WITHDRAW,
    send,
    staking::delegate,
    swaps,
};

#[cfg(feature = "wasm-runtime")]
pub(in crate::replay) const EXECUTE: &str = "/cosmwasm.wasm.v1.MsgExecuteContract";

#[cfg(feature = "wasm-runtime")]
#[derive(Clone, prost::Message)]
pub(in crate::replay) struct Execute {
    #[prost(string, tag = "1")]
    pub(in crate::replay) sender: String,
    #[prost(string, tag = "2")]
    pub(in crate::replay) contract: String,
    #[prost(bytes, tag = "3")]
    pub(in crate::replay) msg: Vec<u8>,
    #[prost(message, repeated, tag = "5")]
    pub(in crate::replay) funds: Vec<Coin>,
}

// Only the inline field is decoded into a generic Go object. Preserve
// the original contract bytes for delivery and sign the normalized copy.
#[cfg(feature = "wasm-runtime")]
fn sign_execute(exec: &Execute) -> Result<String> {
    let inline = cosmos_sdk_json::normalize(&exec.msg).map_err(anyhow::Error::msg)?;
    let mut text = String::from(r#"{"type":"wasm/MsgExecuteContract","value":{"contract":"#);
    json_string(&mut text, &exec.contract);
    text.push_str(r#","funds":"#);
    text.push_str(&sorted_text(Value::Array(coins(&exec.funds)?))?);
    text.push_str(r#","msg":"#);
    text.push_str(&inline);
    text.push_str(r#","sender":"#);
    json_string(&mut text, &exec.sender);
    text.push_str("}}");
    Ok(text)
}

pub(in crate::replay) fn coins(input: &[Coin]) -> Result<Vec<Value>> {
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

// ibc-go v8.8.0 keeps the height object even for timestamp-only
// transfers. As for other Amino uint64 fields, zero components are
// omitted and nonzero components are strings.
fn transfer(bytes: &[u8]) -> Result<Value> {
    let msg = crate::replay::ibc::decode_transfer(bytes)?;
    let coin = msg.token.context("missing transfer token")?;
    let height = msg.timeout_height.unwrap_or_default();
    let mut value = json!({
        "source_port":msg.source_port, "source_channel":msg.source_channel,
        "sender":msg.sender, "receiver":msg.receiver,
        "token":{"denom":coin.denom, "amount":amount(coin.amount.as_bytes())?.to_string()},
        "timeout_height":{},
    });
    if height.revision_number != 0 {
        value["timeout_height"]["revision_number"] = json!(height.revision_number.to_string());
    }
    if height.revision_height != 0 {
        value["timeout_height"]["revision_height"] = json!(height.revision_height.to_string());
    }
    if msg.timeout_timestamp != 0 {
        value["timeout_timestamp"] = json!(msg.timeout_timestamp.to_string());
    }
    if !msg.memo.is_empty() {
        value["memo"] = json!(msg.memo);
    }
    Ok(json!({"type":"cosmos-sdk/MsgTransfer","value":value}))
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
            #[cfg(feature = "wasm-runtime")]
            super::smart::register::ADD | super::smart::register::REMOVE => {
                super::smart::register::legacy(entry)?
            }
            #[cfg(feature = "wasm-runtime")]
            EXECUTE => {
                let exec: Execute = decode(&entry.value)?;
                messages.push(sign_execute(&exec)?);
                continue;
            }
            super::grant::CREATE | super::grant::LOCK | super::grant::PERIODIC => {
                super::grant::legacy(entry)?
            }
            registration::CREATE => {
                let msg: registration::Create = decode(&entry.value)?;
                let mut value = serde_json::Map::new();
                for (name, text) in [("sender", msg.sender), ("subdenom", msg.subdenom)] {
                    if !text.is_empty() {
                        value.insert(name.into(), Value::String(text));
                    }
                }
                json!({"type":"osmosis/tokenfactory/create-denom","value":value})
            }
            supply::force::FORCE => {
                let msg: supply::force::ForceTransfer = decode(&entry.value)?;
                json!({
                    "type":"osmosis/tokenfactory/force-transfer",
                    "value":{
                        "amount":{"amount":amount(&msg.amount.amount)?.to_string(),"denom":msg.amount.denom},
                        "sender":msg.sender,
                        "transferFromAddress":msg.from,
                        "transferToAddress":msg.to,
                    }
                })
            }
            supply::MINT | supply::BURN => {
                let msg: supply::SupplyChange = decode(&entry.value)?;
                let (name, field) = if entry.type_url == supply::MINT {
                    ("osmosis/tokenfactory/mint", "mintToAddress")
                } else {
                    ("osmosis/tokenfactory/burn", "burnFromAddress")
                };
                json!({
                    "type":name,
                    "value":{
                        "amount":{"amount":amount(&msg.amount.amount)?.to_string(),"denom":msg.amount.denom},
                        "sender":msg.sender,
                        (field):msg.account,
                    }
                })
            }
            send::multi::MULTI_SEND => send::multi::legacy(&entry.value)?,
            send::MSG_SEND => {
                let msg: send::Send = decode(&entry.value)?;
                json!({
                    "type":"cosmos-sdk/MsgSend",
                    "value":{
                        "amount":coins(&msg.coins)?,
                        "from_address":msg.from,
                        "to_address":msg.to,
                    }
                })
            }
            crate::replay::ibc::TRANSFER => transfer(&entry.value)?,
            delegate::preferences::SET | delegate::preferences::DELEGATE_SET => {
                delegate::preferences::legacy(entry)?
            }
            delegate::DELEGATE | delegate::REDELEGATE | delegate::UNDELEGATE | delegate::CANCEL => {
                delegate::legacy(entry)?
            }
            crate::replay::lockup::LOCK => crate::replay::lockup::legacy(&entry.value)?,
            crate::replay::lockup::unlock::BEGIN => {
                crate::replay::lockup::unlock::legacy(&entry.value)?
            }
            governance::proposal::SUBMIT => governance::proposal::legacy(entry)?,
            governance::deposit::DEPOSIT | governance::deposit::LEGACY_DEPOSIT => {
                governance::deposit::legacy(entry)?
            }
            governance::VOTE
            | governance::WEIGHTED
            | governance::LEGACY
            | governance::LEGACY_WEIGHTED => governance::legacy(entry)?,
            crate::replay::gamm::JOIN
            | crate::replay::gamm::EXIT
            | crate::replay::gamm::EXIT_SWAP
            | crate::replay::gamm::JOIN_EXACT_IN => crate::replay::gamm::legacy(entry)?,
            crate::replay::liquidity::position::claim::SPREAD
            | crate::replay::liquidity::position::claim::INCENTIVES => {
                crate::replay::liquidity::position::claim::legacy(entry)?
            }
            crate::replay::liquidity::position::withdraw::WITHDRAW => {
                crate::replay::liquidity::position::withdraw::legacy(&entry.value)?
            }
            crate::replay::liquidity::position::create::CREATE => {
                crate::replay::liquidity::position::create::legacy(&entry.value)?
            }
            crate::replay::liquidity::position::ADD => {
                crate::replay::liquidity::position::legacy(&entry.value)?
            }
            crate::replay::rewards::community::FUND => {
                let msg: crate::replay::rewards::community::Fund = decode(&entry.value)?;
                json!({
                    "type":"cosmos-sdk/MsgFundCommunityPool",
                    "value":{"amount":coins(&msg.amount)?,"depositor":msg.depositor}
                })
            }
            delegate::create::CREATE => delegate::create::legacy(&entry.value)?,
            crate::replay::staking::edit::EDIT => {
                crate::replay::staking::edit::legacy(&entry.value)?
            }
            delegate::unjail::UNJAIL => {
                let msg: celestia_proto::cosmos::slashing::v1beta1::MsgUnjail =
                    decode(&entry.value)?;
                json!({"type":"cosmos-sdk/MsgUnjail","value":{"address":msg.validator_addr}})
            }
            crate::replay::rewards::withdraw::COMMISSION => {
                let msg: MsgWithdrawValidatorCommission = decode(&entry.value)?;
                json!({
                    "type":"cosmos-sdk/MsgWithdrawValCommission",
                    "value":{"validator_address":msg.validator_address},
                })
            }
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
            swaps::EXACT_IN
            | swaps::GAMM_EXACT_IN
            | swaps::EXACT_OUT
            | swaps::GAMM_EXACT_OUT
            | swaps::SPLIT_IN
            | swaps::SPLIT_OUT => swaps::legacy_swap(entry)?,
            _ => anyhow::bail!("unsupported legacy Amino message"),
        };
        messages.push(sorted_text(value)?);
    }
    let amount = coins(&fee.amount)?;
    let doc = SignDoc {
        account_number: account,
        chain_id: chain,
        amount: &amount,
        gas: fee.gas_limit,
        granter: "",
        payer: &fee.payer,
        memo: body.memo(),
        messages: &messages,
        sequence,
        timeout_height: body.timeout(),
    };
    let text = doc.encode(
        json_string,
        |coin, out| {
            out.push_str(&sorted_text(coin.clone())?);
            Ok(())
        },
        |_, message, out| {
            out.push_str(message);
            Ok(())
        },
        || Ok::<_, anyhow::Error>(Extensions::default()),
    )?;
    Ok(text.into_bytes())
}

pub(in crate::replay) fn sorted_text(mut doc: Value) -> Result<String> {
    doc.sort_all_objects();
    // encoding/json.Marshal escapes HTML and the two JavaScript line
    // separators, including in transaction memos.
    Ok(escape_html(serde_json::to_string(&doc)?))
}

pub(super) fn escape_html(text: String) -> String {
    cosmos_sdk_json::escape_encoded(text, cosmos_sdk_json::Escaping::Go).into_owned()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::replay::tx::{Account, Any, BASE_ACCOUNT, Raw, authenticate, balances};
    use ctypes::Header;
    use osmosis_state::{Changes, Store};
    use prost::Message as _;

    // Keep the signed mainnet transactions intact. The account
    // metadata, fee balances and store reads are modeled for these tests.
    struct Before {
        sender: &'static str,
        number: u64,
        sequence: u64,
    }

    impl osmosis_state::OrderedStore for Before {
        fn neighbors(&self, _: &str, _: &[u8]) -> Result<osmosis_state::Neighbors> {
            anyhow::bail!("unexpected ordered read")
        }
    }

    impl Store for Before {
        fn get(&self, name: &str, key: &[u8]) -> Result<Option<Vec<u8>>> {
            let address = balances::address(self.sender)?;
            // Model the ante reads separately from the sign bytes. Only
            // the encoded size of the fee collector is used for gas.
            if name == "txfees" && key == b"base_denom" {
                return Ok(Some(b"uosmo".to_vec()));
            }
            if name == "params" && key == b"smartaccount/IsSmartAccountActive" {
                return Ok(Some(b"true".to_vec()));
            }
            if name == "acc"
                && key == cosmos_sdk_store::auth::account_key(&balances::module("fee_collector"))
            {
                return Ok(Some(vec![0; 104]));
            }
            if name == "acc" && key == [0] {
                // The v33 x/auth parameters at 79,255,001.
                return Ok(Some(hex::decode("0880021007181e20ce0428e807")?));
            }
            if name == "acc" && key == [&[1][..], &address].concat() {
                let account = Account {
                    address: self.sender.into(),
                    pub_key: None,
                    account_number: self.number,
                    sequence: self.sequence,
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
    fn direct_sign_bytes_preserve_an_explicit_empty_memo() -> Result<()> {
        let before = Before {
            sender: "osmo1d235y9cfapj64pyejuhrfafcrnud5qcsku0ucl",
            number: 4_730_308,
            sequence: 36,
        };
        let bytes =
            hex::decode(include_str!("../../../tests/fixtures/direct-79261794.hex").trim())?;
        let header = Header {
            chain_id: "osmosis-1".into(),
            height: 79_261_794,
            ..Default::default()
        };
        let signed = authenticate(&before, &header, &bytes, 1, &mut Changes::default())?;
        assert_eq!(signed.sender, before.sender);
        let mut raw: Raw = decode(&bytes)?;
        // The message has the same meaning without field 2. A direct
        // signature commits to its actual presence in the TxBody.
        raw.body = raw
            .body
            .strip_suffix(&[0x12, 0])
            .context("expected an explicit empty memo")?
            .to_vec();
        let mut writes = Changes::default();
        let bad = authenticate(&before, &header, &raw.encode_to_vec(), 1, &mut writes);
        assert!(bad.is_err_and(|e| e.to_string().contains("invalid direct signature")));
        assert_eq!(writes.iter().count(), 0);
        Ok(())
    }

    #[test]
    fn direct_signature_covers_unknown_noncritical_fields() -> Result<()> {
        use prost::encoding::{WireType, encode_key, encode_varint};
        use sha2::{Digest as _, Sha256};
        let before = Before {
            sender: "osmo13srapmqp44gl59lee256pwuj36jxr4v92m6gs3",
            number: 4_731_464,
            sequence: 206,
        };
        let header = Header {
            chain_id: "osmosis-1".into(),
            height: 79_272_323,
            ..Default::default()
        };
        // Keep the fixture small by restoring the all-zero field here.
        let fixture = hex::decode(
            include_str!("../../../tests/fixtures/direct-79272323-unpadded.hex").trim(),
        )?;
        let mut raw: Raw = decode(&fixture)?;
        encode_key(1100, WireType::LengthDelimited, &mut raw.body);
        encode_varint(69_594, &mut raw.body);
        raw.body.resize(raw.body.len() + 69_594, 0);
        let signed = raw.encode_to_vec();
        assert_eq!(
            hex::encode_upper(Sha256::digest(&signed)),
            "BDCA26D7E6A31AC578B20B08A5CFE5AFD3375FDFD7E9FD76AD4A62558B46AD45"
        );
        let tx = authenticate(&before, &header, &signed, 1, &mut Changes::default())?;
        assert_eq!(tx.sender, before.sender);
        *raw.body.last_mut().context("padding")? = 1;
        for changed in [raw.encode_to_vec(), fixture] {
            let mut writes = Changes::default();
            let bad = authenticate(&before, &header, &changed, 1, &mut writes);
            assert!(bad.is_err_and(|err| err.to_string().contains("invalid direct signature")));
            assert_eq!(writes.iter().count(), 0);
        }
        Ok(())
    }

    #[test]
    fn legacy_amino_refuses_unknown_fields_even_when_they_are_noncritical() -> Result<()> {
        let bytes =
            hex::decode(include_str!("../../../tests/fixtures/legacy-79255633.hex").trim())?;
        let mut raw: Raw = decode(&bytes)?;
        raw.body.extend_from_slice(b"\xe2\x44\x01X");
        let result = super::super::envelope(&raw.encode_to_vec(), 79_255_633);
        assert!(result.is_err_and(|err| err.to_string().contains("requires direct signing")));
        Ok(())
    }

    #[test]
    fn signed_bank_send_binds_the_recipient_and_coin() -> Result<()> {
        let before = Before {
            sender: "osmo1qu3wfqnvfm9relynajdzalm6e9avwsd4n4g3d4",
            number: 795_518,
            sequence: 17,
        };
        let bytes =
            hex::decode(include_str!("../../../tests/fixtures/legacy-79255633.hex").trim())?;
        let header = Header {
            chain_id: "osmosis-1".into(),
            height: 79_255_633,
            ..Default::default()
        };
        let tx = authenticate(&before, &header, &bytes, 1, &mut Changes::default())?;
        assert_eq!(tx.sender, before.sender);
        let mut raw: Raw = decode(&bytes)?;
        let mut body: Body = decode(&raw.body)?;
        let transfer: send::Send = decode(&body.messages[0].value)?;
        assert_eq!(transfer.coins[0].amount, b"50000");
        let mut redirected = transfer.clone();
        redirected.to.clone_from(&transfer.from);
        let mut raised = transfer;
        raised.coins[0].amount = b"50001".to_vec();
        for changed in [redirected, raised] {
            body.messages[0].value = changed.encode_to_vec();
            raw.body = body.encode_to_vec();
            let mut writes = Changes::default();
            let bad = authenticate(&before, &header, &raw.encode_to_vec(), 1, &mut writes);
            assert!(bad.is_err_and(|e| e.to_string().contains("invalid legacy Amino signature")));
            assert_eq!(writes.iter().count(), 0);
        }
        Ok(())
    }

    #[test]
    fn transfer_explicit_height_zeros_keep_the_original_direct_signature() -> Result<()> {
        let before = Before {
            sender: "osmo1qtua3vkru4xcydy4zyy0k46u90ck4qy2tq7eg6",
            number: 4_735_083,
            sequence: 62,
        };
        let bytes =
            hex::decode(include_str!("../../../tests/fixtures/direct-79267743.hex").trim())?;
        let header = Header {
            height: 79_267_743,
            chain_id: "osmosis-1".into(),
            ..Default::default()
        };
        let tx = authenticate(&before, &header, &bytes, 1, &mut Changes::default())?;
        assert_eq!(tx.sender, before.sender);
        let value = &tx.messages[0].value;
        let amino = transfer(value)?;
        assert_eq!(amino["value"]["timeout_height"], json!({}));

        // Both fields of the timeout height are present with value zero.
        // Re-encoding that message drops them but preserves its meaning.
        let normalized = MsgTransfer::decode(value.as_slice())?.encode_to_vec();
        assert_ne!(value, &normalized);
        assert_eq!(transfer(&normalized)?, amino);
        let mut raw: Raw = decode(&bytes)?;
        let mut body: Body = decode(&raw.body)?;
        body.messages[0].value = normalized;
        raw.body = body.encode_to_vec();
        let mut writes = Changes::default();
        let bad = authenticate(&before, &header, &raw.encode_to_vec(), 1, &mut writes);
        assert!(bad.is_err_and(|e| e.to_string().contains("invalid direct signature")));
        assert_eq!(writes.iter().count(), 0);
        Ok(())
    }

    #[test]
    fn signed_voucher_return_commits_the_height_and_receiver() -> Result<()> {
        let before = Before {
            sender: "osmo18am0a8g26yc536w68znrmaamy5aczkyh0p9txm",
            number: 168_589,
            sequence: 199,
        };
        let bytes =
            hex::decode(include_str!("../../../tests/fixtures/legacy-79255296.hex").trim())?;
        let header = Header {
            height: 79_255_296,
            chain_id: "osmosis-1".into(),
            ..Default::default()
        };
        let tx = authenticate(&before, &header, &bytes, 1, &mut Changes::default())?;
        assert_eq!(tx.sender, before.sender);
        assert_eq!(tx.gas_wanted, 291_759);
        let mut raw: Raw = decode(&bytes)?;
        let mut body: Body = decode(&raw.body)?;
        let transfer: MsgTransfer = decode(&body.messages[0].value)?;
        let mut later = transfer.clone();
        later
            .timeout_height
            .as_mut()
            .context("missing timeout")?
            .revision_height += 1;
        let mut redirected = transfer;
        redirected.receiver.push('x');
        for changed in [later, redirected] {
            body.messages[0].value = changed.encode_to_vec();
            raw.body = body.encode_to_vec();
            let mut writes = Changes::default();
            let bad = authenticate(&before, &header, &raw.encode_to_vec(), 1, &mut writes);
            assert!(bad.is_err_and(|e| e.to_string().contains("invalid legacy Amino signature")));
            assert_eq!(writes.iter().count(), 0);
        }
        Ok(())
    }

    #[test]
    fn signed_withdrawal_uses_scaled_liquidity() -> Result<()> {
        let before = Before {
            sender: "osmo1sftalsx2jnnpn6az2zm989x68haenu49myd0g2",
            number: 700_605,
            sequence: 4_548,
        };
        let bytes =
            hex::decode(include_str!("../../../tests/fixtures/legacy-79259145.hex").trim())?;
        let header = Header {
            chain_id: "osmosis-1".into(),
            height: 79_259_145,
            ..Default::default()
        };
        let tx = authenticate(&before, &header, &bytes, 1, &mut Changes::default())?;
        assert_eq!(tx.sender, before.sender);
        let mut raw: Raw = decode(&bytes)?;
        let mut body: Body = decode(&raw.body)?;
        let encoded = &mut body.messages[0].value;
        assert!(encoded.ends_with(b"2031501294112636287704667005"));
        *encoded.last_mut().context("missing liquidity")? = b'6';
        raw.body = body.encode_to_vec();
        let mut writes = Changes::default();
        let changed = authenticate(&before, &header, &raw.encode_to_vec(), 1, &mut writes);
        assert!(changed.is_err_and(|e| e.to_string().contains("invalid legacy Amino signature")));
        assert_eq!(writes.iter().count(), 0);
        Ok(())
    }

    #[test]
    fn validator_edits_keep_the_go_amino_description_and_optional_fields() -> Result<()> {
        let data = include_str!("../staking/tests/rotation/edits.json");
        compare_staking("/cosmos.staking.v1beta1.MsgEditValidator", data)
    }

    #[test]
    fn validator_creation_signs_the_go_public_key_and_self_bond() -> Result<()> {
        let data = include_str!("../staking/tests/rotation/creations.json");
        compare_staking("/cosmos.staking.v1beta1.MsgCreateValidator", data)
    }

    fn compare_staking(kind: &str, data: &str) -> Result<()> {
        let data: Value = serde_json::from_str(data)?;
        for case in data["Cases"].as_array().context("missing edit cases")? {
            let body = Body {
                messages: vec![Any {
                    type_url: kind.into(),
                    value: hex::decode(case["Message"].as_str().context("missing message")?)?,
                }],
                ..Default::default()
            };
            let bytes = sign_bytes("osmosis-1", 1, 2, &body, &Fee::default())?;
            let doc: Value = serde_json::from_slice(&bytes)?;
            assert_eq!(doc["msgs"][0], case["Amino"], "{}", case["Name"]);
        }
        Ok(())
    }

    #[test]
    fn unjail_uses_the_legacy_address_field() -> Result<()> {
        use celestia_proto::cosmos::slashing::v1beta1::MsgUnjail;
        let fixture: Value =
            serde_json::from_str(include_str!("../staking/tests/rotation/unjail.json"))?;
        let case = &fixture["Cases"][0];
        let msg = MsgUnjail {
            validator_addr: case["Address"]
                .as_str()
                .context("missing operator")?
                .to_owned(),
        };
        let body = Body {
            messages: vec![Any {
                type_url: "/cosmos.slashing.v1beta1.MsgUnjail".into(),
                value: msg.encode_to_vec(),
            }],
            ..Default::default()
        };
        let bytes = sign_bytes("osmosis-1", 1, 2, &body, &Fee::default())?;
        let doc: Value = serde_json::from_slice(&bytes)?;
        assert_eq!(doc["msgs"][0], case["Amino"]);
        Ok(())
    }

    #[test]
    fn legacy_messages_match_v33_amino() -> Result<()> {
        let mut count = 0;
        for row in include_str!("../../../tests/fixtures/legacy-swaps.tsv").lines() {
            let mut fields = row.split('\t');
            let type_url = fields.next().context("missing message type")?;
            let value = hex::decode(fields.next().context("missing message body")?)?;
            let expected = fields.next().context("missing Go sign message")?;
            assert!(fields.next().is_none());
            let body = Body {
                messages: vec![Any {
                    type_url: type_url.into(),
                    value,
                }],
                ..Default::default()
            };
            let bytes = sign_bytes("osmosis-1", 1, 2, &body, &Fee::default())?;
            let doc = std::str::from_utf8(&bytes)?;
            assert!(
                doc.contains(&format!("\"msgs\":[{expected}]")),
                "{type_url}"
            );
            count += 1;
        }
        assert_eq!(count, 36);
        Ok(())
    }

    #[test]
    fn legacy_swap_binds_the_split_limit() -> Result<()> {
        let before = Before {
            sender: "osmo1mc36ksav9622w3taareeeqsqzp348rysk4e507",
            number: 144_129,
            sequence: 5_579,
        };
        let header = Header {
            chain_id: "osmosis-1".into(),
            height: 79_257_963,
            ..Default::default()
        };
        let bytes =
            hex::decode(include_str!("../../../tests/fixtures/legacy-79257963.hex").trim())?;
        let tx = authenticate(&before, &header, &bytes, 1, &mut Changes::default())?;
        assert_eq!(tx.sender, before.sender);
        assert_eq!(tx.gas_wanted, 1_874_284);
        let mut raw: Raw = decode(&bytes)?;
        let mut body: Body = decode(&raw.body)?;
        let msg = &mut body.messages[0];
        assert_eq!(msg.type_url, swaps::SPLIT_IN);
        let limit = b"6951364551";
        let pos = msg
            .value
            .windows(limit.len())
            .position(|b| b == limit)
            .context("signed minimum")?;
        msg.value[pos + limit.len() - 1] = b'2';
        raw.body = body.encode_to_vec();
        let mut changes = Changes::default();
        let rejected = authenticate(&before, &header, &raw.encode_to_vec(), 1, &mut changes);
        assert!(rejected.is_err_and(|e| e.to_string().contains("invalid legacy Amino signature")));
        assert_eq!(changes.iter().count(), 0);
        Ok(())
    }

    #[test]
    fn memo_limit_counts_wire_bytes_before_signature_verification() -> Result<()> {
        let before = Before {
            sender: "osmo1cwuuh4e2p29j5300xlmnrt755hm07k5puw7x09",
            number: 4_715_963,
            sequence: 500,
        };
        let bytes =
            hex::decode(include_str!("../../../tests/fixtures/legacy-79255089.hex").trim())?;
        let mut raw: Raw = decode(&bytes)?;
        let mut body: Body = decode(&raw.body)?;
        let mut header = Header {
            height: 79_255_089,
            ..Header::default()
        };
        body.timeout = Some(header.height.try_into()?);
        for (count, expected) in [
            (128, "invalid legacy Amino signature"),
            (
                129,
                "maximum number of characters is 256 but received 258 characters",
            ),
        ] {
            body.memo = Some("é".repeat(count));
            raw.body = body.encode_to_vec();
            let mut writes = Changes::default();
            let err = authenticate(&before, &header, &raw.encode_to_vec(), 1, &mut writes)
                .err()
                .context("expected modified transaction to be rejected")?;
            assert!(err.to_string().contains(expected), "{err:#}");
            assert_eq!(writes.iter().count(), 0);
        }
        header.height += 1;
        let err = authenticate(
            &before,
            &header,
            &raw.encode_to_vec(),
            1,
            &mut Changes::default(),
        )
        .err()
        .context("accepted expired transaction")?;
        assert!(err.to_string().contains("transaction expired"), "{err:#}");
        Ok(())
    }

    #[test]
    fn signs_the_route_memo_timeout_and_amino_name() -> Result<()> {
        let before = Before {
            sender: "osmo1cwuuh4e2p29j5300xlmnrt755hm07k5puw7x09",
            number: 4_715_963,
            sequence: 500,
        };
        let bytes =
            hex::decode(include_str!("../../../tests/fixtures/legacy-79255089.hex").trim())?;
        let header = Header {
            height: 79_255_089,
            chain_id: "osmosis-1".into(),
            ..Default::default()
        };
        let tx = authenticate(&before, &header, &bytes, 1, &mut Changes::default())?;
        assert_eq!(tx.sender, before.sender);
        assert_eq!(tx.gas_wanted, 809390);
        let mut raw: Raw = decode(&bytes)?;
        let body: Body = decode(&raw.body)?;
        let mut reject = |bad: Body| -> Result<()> {
            raw.body = bad.encode_to_vec();
            let mut writes = Changes::default();
            let result = authenticate(&before, &header, &raw.encode_to_vec(), 1, &mut writes);
            assert!(
                result.is_err_and(|e| e.to_string().contains("invalid legacy Amino signature"))
            );
            assert_eq!(writes.iter().count(), 0);
            Ok(())
        };
        let mut changed = body.clone();
        changed.timeout = Some(changed.timeout() + 1);
        reject(changed)?;
        let mut changed = body.clone();
        changed.memo.get_or_insert_default().push('!');
        reject(changed)?;
        let mut changed = body;
        changed.messages[0].type_url = swaps::GAMM_EXACT_IN.into();
        reject(changed)
    }

    #[cfg(feature = "wasm-runtime")]
    #[test]
    fn only_the_signed_copy_of_inline_json_is_normalized() -> Result<()> {
        let wire = br#"{ "n" : [1,1798466402152643800,9007199254740993,1.5] }"#;
        let msg = Execute {
            msg: wire.to_vec(),
            ..Execute::default()
        };
        let text = sign_execute(&msg)?;
        assert!(text.contains(r#""msg":{"n":[1,1798466402152643800,9007199254740992,1.5]}"#));
        assert_eq!(msg.msg, wire);
        Ok(())
    }

    #[cfg(feature = "wasm-runtime")]
    #[test]
    fn legacy_contract_sign_documents_match_osmosis_v33() -> Result<()> {
        let cases = include_str!("../../../tests/fixtures/legacy-wasm.tsv");
        assert_eq!(cases.lines().count(), 6);
        let fee = Fee {
            gas_limit: 400_000,
            ..Fee::default()
        };
        for (index, line) in cases.lines().enumerate() {
            let (wire, expected) = line.split_once('\t').context("missing sign document")?;
            let body = Body {
                messages: vec![Any {
                    type_url: EXECUTE.into(),
                    value: hex::decode(wire)?,
                }],
                ..Body::default()
            };
            let doc = sign_bytes("osmosis-1", 123, 4, &body, &fee);
            if expected == "-" {
                assert!(doc.is_err(), "case {index}");
            } else {
                assert_eq!(doc?, expected.as_bytes(), "case {index}");
            }
        }
        Ok(())
    }

    #[cfg(feature = "wasm-runtime")]
    #[test]
    fn signed_mainnet_execution_binds_the_inline_message() -> Result<()> {
        let before = Before {
            sender: "osmo18am0a8g26yc536w68znrmaamy5aczkyh0p9txm",
            number: 168589,
            sequence: 198,
        };
        let bytes =
            hex::decode(include_str!("../../../tests/fixtures/legacy-79255003.hex").trim())?;
        let header = Header {
            height: 79_255_003,
            chain_id: "osmosis-1".into(),
            ..Default::default()
        };
        let tx = authenticate(&before, &header, &bytes, 1, &mut Changes::default())?;
        assert_eq!(tx.sender, before.sender);
        assert_eq!(tx.gas_wanted, 525393);

        let mut raw: Raw = decode(&bytes)?;
        let mut body: Body = decode(&raw.body)?;
        let mut exec: Execute = decode(&body.messages[0].value)?;
        exec.msg = br#"{"different":{}}"#.to_vec();
        body.messages[0].value = exec.encode_to_vec();
        raw.body = body.encode_to_vec();
        let mut writes = Changes::default();
        let invalid = authenticate(&before, &header, &raw.encode_to_vec(), 1, &mut writes);
        assert!(
            invalid.is_err_and(|err| err.to_string().contains("invalid legacy Amino signature"))
        );
        assert_eq!(writes.iter().count(), 0);
        Ok(())
    }
}
