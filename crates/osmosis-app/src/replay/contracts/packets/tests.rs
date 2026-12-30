//! Check real transfer proofs and writes without requiring the Wasm artifacts.

mod alias;
mod forward;
mod refund;
mod registration;
mod unescrow;

use super::*;
use celestia_proto::cosmos::tx::v1beta1::{TxBody, TxRaw};
use celestia_proto::ibc::core::channel::v1::{MsgAcknowledgement, MsgRecvPacket};
use ctypes::{Header, Time};
use osmosis_state::Neighbors;
use serde::Deserialize;
use serde_json::Value;

type Entries = Vec<(String, String, Option<String>)>;

#[derive(Deserialize)]
struct Case {
    height: i64,
    time: (i64, i32),
    transaction: String,
    before: Entries,
    expected: Entries,
}

impl Store for Case {
    fn get(&self, store: &str, key: &[u8]) -> Result<Option<Vec<u8>>> {
        let encoded = hex::encode(key);
        if let Some((_, _, raw)) = self
            .before
            .iter()
            .find(|(name, k, _)| name == store && k == &encoded)
        {
            return Ok(raw.as_deref().map(hex::decode).transpose()?);
        }
        // Each fixture contains just the matching capability ownership
        // record. Model unrelated entries as holes in the lookup.
        if store == "capability" && key.starts_with(b"capability_index") {
            return Ok(None);
        }
        bail!("unexpected {store} read of {encoded}")
    }
}
impl OrderedStore for Case {
    fn neighbors(&self, store: &str, key: &[u8]) -> Result<Neighbors> {
        // The failed update fixture includes the oldest consensus index
        // entry, the first leaf after the client prefix.
        ensure!(
            store == "ibc" && key == b"clients/07-tendermint-1862/iterateConsensusStates",
            "unexpected gap read"
        );
        let (_, raw, value) = self
            .before
            .iter()
            .find(|(s, k, _)| s == store && k.starts_with(&hex::encode(key)))
            .context("oldest consensus index")?;
        Ok(Neighbors {
            left: None,
            right: Some(osmosis_state::Leaf {
                key: hex::decode(raw)?,
                value: hex::decode(value.as_ref().context("index value")?)?,
            }),
        })
    }
}

impl Case {
    fn header(&self) -> Header {
        Header {
            height: self.height,
            time: Time::from_unix(self.time.0, self.time.1),
            chain_id: "osmosis-1".into(),
            ..Default::default()
        }
    }

    fn message<M: Message + Default>(&self, url: &str) -> Result<M> {
        let tx: TxRaw = decode(&hex::decode(&self.transaction)?)?;
        let body: TxBody = decode(&tx.body_bytes)?;
        let [update, packet] = body.messages.as_slice() else {
            bail!("expected a client update and a packet")
        };
        assert_eq!(update.type_url, crate::replay::ibc::UPDATE);
        assert_eq!(packet.type_url, url);
        decode(&packet.value)
    }

    fn check(&self, changes: &Changes) -> Result<()> {
        assert_eq!(changes.iter().count(), self.expected.len());
        for (name, key, raw) in &self.expected {
            let k = hex::decode(key)?;
            let (_, _, data) = changes
                .iter()
                .find(|(s, field, _)| *s == name && *field == k)
                .with_context(|| format!("missing {name}/{key}"))?;
            assert_eq!(data.map(hex::encode), *raw);
        }
        Ok(())
    }
}

#[test]
fn transfer_codec_preserves_go_packet_strings() -> Result<()> {
    let raw = br#"{"denom":"uatom","amount":"1","sender":"a","receiver":"b","amount":"20","memo":"\ud800"}"#;
    let decoded = Transfer::decode(raw)?;
    assert_eq!(decoded.amount, "20");
    assert_eq!(decoded.memo, "\u{fffd}");
    assert_eq!(Transfer::decode(br#"{"amount":"3"} {}"#)?.amount, "3");
    assert!(Transfer::decode(br#"{"unexpected":"x"}"#).is_err());
    assert!(Transfer::decode(br#"{"amount":3}"#).is_err());
    Ok(())
}

#[test]
fn only_an_alias_rewrite_can_replace_disagreeing_hook_input() -> Result<()> {
    struct Empty;
    impl Store for Empty {
        fn get(&self, store: &str, _: &[u8]) -> Result<Option<Vec<u8>>> {
            assert_eq!(store, "transfer");
            Ok(None)
        }
    }
    let mut packet = Packet {
        source_port: "transfer".to_owned(),
        source_channel: "channel-1".to_owned(),
        data: br#"{"denom":"uatom","amount":"1","amount":"2"}"#.to_vec(),
        ..Packet::default()
    };
    let received =
        Transfer::incoming(&Empty, "osmosis-1", &packet)?.context("expected transfer")?;
    assert_eq!(received.amount, "2");
    packet.data = br#"{"denom":"uatom","memo":"first","memo":null}"#.to_vec();
    let mismatch = Transfer::incoming(&Empty, "osmosis-1", &packet);
    assert!(mismatch.is_err_and(|e| e.to_string().contains("inconsistent transfer")));
    packet.data = br#"{"denom":"uatom"} {}"#.to_vec();
    assert!(Transfer::incoming(&Empty, "osmosis-1", &packet).is_err());

    packet.data = br#"{"denom":"transfer/channel-1/factory/osmo1z0qrq605sjgcqpylfl4aa6s90x738j7m58wyatt0tdzflg2ha26q67k743/wbtc","memo":"first","memo":null}"#.to_vec();
    assert!(Transfer::incoming(&Empty, "other", &packet).is_err());
    let converted = Transfer::incoming(&Empty, "osmosis-1", &packet)?.context("expected alias")?;
    assert!(converted.denom.ends_with("/alloyed/allBTC"));
    assert!(converted.memo.is_empty());
    Ok(())
}

#[test]
fn acknowledgements_must_be_nonempty_and_canonical() -> Result<()> {
    for raw in [
        r#"{}"#,
        r#"{"result":null}"#,
        r#"{"result":""}"#,
        r#"{"error":" "}"#,
        r#"{"result":[1]}"#,
        r#"{"result":"AR=="}"#,
        r#"{"result":"AQ=="} {}"#,
        r#"{"error":"x","result":"AQ=="}"#,
    ] {
        assert!(CheckedAck::parse(raw.as_bytes()).is_err(), "{raw}");
    }
    assert!(CheckedAck::parse(br#"{"result":"AQ=="}"#)?.error.is_none());
    assert!(CheckedAck::parse(br#"{"error":"denied"}"#)?.error.is_some());
    Ok(())
}

// A malformed packet must stop at the transfer keeper before computing
// a local balance key. Refunds follow their own v8 keeper path.
#[test]
fn receive_checks_wire_fields_before_reading_balances() -> Result<()> {
    struct Unread;
    impl Store for Unread {
        fn get(&self, _: &str, _: &[u8]) -> Result<Option<Vec<u8>>> {
            anyhow::bail!("unexpected bank lookup")
        }
    }
    let mut data = Transfer {
        denom: "p/channel-1/ucoin".into(),
        amount: "0".into(),
        sender: " ".into(),
        receiver: " ".into(),
        memo: String::new(),
    };
    let packet = Packet::default();
    let error = |data: &Transfer| -> Result<String> {
        let Err(error) = data.receive_tokens(&Unread, &packet) else {
            anyhow::bail!("unexpected credit")
        };
        Ok(error.to_string())
    };
    assert_eq!(error(&data)?, "amount must be strictly positive");
    data.amount = "1".into();
    assert_eq!(error(&data)?, "sender address cannot be blank");
    data.sender = "sender".into();
    assert_eq!(error(&data)?, "receiver address cannot be blank");
    data.receiver = "receiver".into();
    assert!(error(&data)?.starts_with("invalid port ID at position 0: "));
    data.denom = "transfer/channel-1/factory/alice/".into();
    assert_eq!(error(&data)?, "base denomination cannot be blank");
    data.denom = "uosmo".into();
    data.amount = "010".into();
    assert_eq!(error(&data)?, "noncanonical token amount");
    Ok(())
}

fn cases() -> Result<[Case; 4]> {
    Ok(serde_json::from_str(include_str!(
        "../../../../tests/fixtures/packets-v33.json"
    ))?)
}

#[test]
fn receive_binds_the_original_packet_and_writes_the_intermediary_and_ack() -> Result<()> {
    let [state, ..] = cases()?;
    let msg: MsgRecvPacket = state.message(relay::RECV)?;
    let mut changes = Changes::default();
    let header = state.header();
    let packet = relay::receive(&state, &header, &msg.signer, msg.clone(), &mut changes)?
        .context("expected a fresh packet")?;
    let mut data = Transfer::decode(&packet.data)?;
    let receiver = data.receiver.clone();
    let call = data
        .prepare(&packet.destination_channel)?
        .context("missing hook")?;
    assert_eq!(call.contract, receiver);
    let payload = call.message;
    let normalized: Value = serde_json::from_slice(&payload)?;
    assert_eq!(
        normalized["swap_and_action"]["timeout_timestamp"],
        1_798_466_498_871_400_200_u64
    );
    assert_eq!(
        resolve_token(&state, local_token(&packet, &data.denom))?.1,
        "ibc/498A0751C798A0D9A389AA3691123DADA57DAA4FE165D5C75894505B876BA6E4"
    );
    assert_eq!(
        data.receiver,
        "osmo16qtgjag3t8mhzygs2cm892kxack3563krrpp2le2j605rsh06p6qtnjvqt"
    );
    let limit: Value = serde_json::from_slice(&Limit::Receive.message(&packet, &data)?)?;
    assert_eq!(
        limit["recv_packet"]["packet"]["data"]["receiver"],
        data.receiver
    );
    let recipient = bank::address(&data.receiver)?;
    tx::ensure_recipient(&state, &mut changes, &recipient)?;
    relay::write_ack(&mut changes, &packet, &empty_contract_ack()?);
    state.check(&changes)?;
    let after = changes.overlay(&state);
    let mut repeated = Changes::default();
    assert!(relay::receive(&after, &header, &msg.signer, msg.clone(), &mut repeated)?.is_none());
    let mut bad = msg.clone();
    bad.proof_commitment.clear();
    assert!(relay::receive(&after, &header, &msg.signer, bad, &mut repeated).is_err());
    tx::ensure_recipient(&after, &mut repeated, &recipient)?;
    assert_eq!(repeated.iter().count(), 0);
    Ok(())
}

#[test]
fn juno_voucher_binds_the_remote_contract_and_local_transfer_port() -> Result<()> {
    let state: Case = serde_json::from_str(include_str!(
        "../../../../tests/fixtures/juno-79260414.json"
    ))?;
    let msg: MsgRecvPacket = state.message(relay::RECV)?;
    let header = state.header();
    let mut changes = Changes::default();
    let packet = relay::receive(&state, &header, &msg.signer, msg.clone(), &mut changes)?
        .context("expected a fresh receipt from Juno")?;
    assert!(packet.source_port.starts_with("wasm.juno1"));
    let data = Transfer::decode(&packet.data)?;
    let (action, denom) = resolve_token(&state, local_token(&packet, &data.denom))?;
    assert_eq!(action, ReceiveAction::Mint);
    assert_eq!(
        denom,
        "ibc/297C64CC42B5A8D8F82FE2EBE208A6FE8F94B86037FA28C4529A23701C228F7A"
    );
    relay::write_ack(&mut changes, &packet, relay::SUCCESS);
    state.check(&changes)?;

    for (source, channel, dest) in [
        ("transfer", "channel-47", "transfer"),
        (&packet.source_port, "channel-48", "transfer"),
        (&packet.source_port, "channel-47", "other"),
    ] {
        let mut bad = msg.clone();
        let p = bad.packet.as_mut().context("missing packet")?;
        p.source_port = source.to_owned();
        p.source_channel = channel.to_owned();
        p.destination_port = dest.to_owned();
        let mut writes = Changes::default();
        assert!(relay::receive(&state, &header, &msg.signer, bad, &mut writes).is_err());
        assert_eq!(writes.iter().count(), 0);
    }
    Ok(())
}

#[test]
fn invalid_receipts_leave_no_writes() -> Result<()> {
    let [state, ..] = cases()?;
    let msg: MsgRecvPacket = state.message(relay::RECV)?;
    let signer = msg.signer.clone();
    let check = |mutated| -> Result<()> {
        let mut writes = Changes::default();
        assert!(relay::receive(&state, &state.header(), &signer, mutated, &mut writes).is_err());
        assert_eq!(writes.iter().count(), 0);
        Ok(())
    };
    let mut bad = msg.clone();
    bad.signer.clear();
    check(bad)?;
    let mut bad = msg.clone();
    bad.packet.as_mut().context("packet")?.data.push(b' ');
    check(bad)?;
    let mut bad = msg.clone();
    bad.proof_commitment.clear();
    check(bad)?;
    let mut bad = msg.clone();
    bad.proof_height
        .as_mut()
        .context("proof height")?
        .revision_height += 1;
    check(bad)?;
    let mut bad = msg.clone();
    bad.packet.as_mut().context("packet")?.source_channel = "channel-0".into();
    check(bad)?;
    let mut bad = msg;
    bad.packet.as_mut().context("packet")?.timeout_timestamp = 1;
    check(bad)?;
    Ok(())
}

#[test]
fn acknowledgements_check_both_commitments_before_releasing_a_callback() -> Result<()> {
    for state in cases()?.into_iter().skip(1).take(2) {
        let msg: MsgAcknowledgement = state.message(relay::ACK)?;
        let mut changes = Changes::default();
        let header = state.header();
        for remote in [false, true] {
            let mut bad = msg.clone();
            let p = bad.packet.as_mut().context("packet")?;
            if remote {
                p.destination_port = "wrong".into();
            } else {
                p.source_port = "wrong".into();
            }
            assert!(relay::acknowledge(&state, &header, &msg.signer, bad, &mut changes).is_err());
            assert_eq!(changes.iter().count(), 0);
        }
        let mut bad = msg.clone();
        bad.proof_acked.clear();
        assert!(relay::acknowledge(&state, &header, &msg.signer, bad, &mut changes).is_err());
        let mut bad = msg.clone();
        bad.packet.as_mut().context("packet")?.data.push(b' ');
        assert!(relay::acknowledge(&state, &header, &msg.signer, bad, &mut changes).is_err());
        assert_eq!(changes.iter().count(), 0);
        let (packet, callback) =
            relay::acknowledge(&state, &header, &msg.signer, msg.clone(), &mut changes)?;
        let data = Transfer::decode(&packet.data)?;
        assert_eq!(callback.as_deref(), Some(data.sender.as_str()));
        state.check(&changes)?;
        let mut second = Changes::default();
        assert!(
            relay::acknowledge(
                &changes.overlay(&state),
                &header,
                &msg.signer,
                msg.clone(),
                &mut second
            )
            .is_err()
        );
        assert_eq!(second.iter().count(), 0);
    }
    Ok(())
}

#[test]
fn wasm_hook_message_uses_go_numbers_and_original_packet_data() -> Result<()> {
    let dest = "osmo1sftalsx2jnnpn6az2zm989x68haenu49myd0g2";
    let memo = r#"{"wasm":{"contract":"DEST","msg":{"z":-0,"x":2,"x":[-0.5,1e21,18446744073709551615,1000000000000000.25]}}}"#.replace("DEST", dest);
    let mut transfer = Transfer {
        denom: "uatom".into(),
        amount: "1".into(),
        sender: "remote".into(),
        receiver: dest.into(),
        memo: memo.clone(),
    };
    let call = transfer
        .prepare("channel-0")?
        .context("missing Wasm call")?;
    assert_eq!(call.contract, dest);
    assert_eq!(
        call.message,
        br#"{"x":[-0.5,1e+21,18446744073709552000,1000000000000000.2],"z":-0}"#
    );
    assert_eq!(transfer.memo, memo);
    transfer.receiver = dest.into();
    transfer.memo = memo.replace("2,", "1e400,");
    // The number cannot be marshaled as a Wasm call. Even though the
    // duplicate key replaces it, decoding the generic Go map fails first,
    // so ValidateAndParseMemo delegates to the transfer application.
    assert!(wasm_call(&transfer.memo).is_err());
    assert!(transfer.prepare("channel-0")?.is_none());
    assert_eq!(transfer.receiver, dest);
    Ok(())
}

#[test]
fn axelar_metadata_stays_out_of_the_contract_message() -> Result<()> {
    let call = wasm_call(
        r#"{"wasm":{
        "source_chain":"Ethereum","source_address":"0x01",
        "contract":"target","msg":{"swap_and_action_with_recover":{}}
    }}"#,
    )?;
    assert_eq!(call.contract, "target");
    assert_eq!(call.message, br#"{"swap_and_action_with_recover":{}}"#);
    assert!(wasm_call(r#"{"wasm":{"source_chain":"Ethereum"}}"#).is_err());
    assert!(wasm_call(r#"{"wasm":{"contract":"target","msg":"not an object"}}"#).is_err());
    assert!(wasm_call(r#"{"wasm":{"contract":"target","msg":{}},"forward":{}}"#).is_err());
    assert!(wasm_call(r#"{"other":{"contract":"target","msg":{}}}"#).is_err());
    Ok(())
}

fn failed_ack() -> Result<Case> {
    Ok(serde_json::from_str(include_str!(
        "../../../../tests/fixtures/failed-ack-v33.json"
    ))?)
}

#[test]
fn callback_failure_rolls_back_both_messages_but_keeps_ante() -> Result<()> {
    let state = failed_ack()?;
    let header = state.header();
    let mut ante = Changes::default();
    let tx = tx::authenticate(
        &state,
        &header,
        &hex::decode(&state.transaction)?,
        1,
        &mut ante,
    )?;
    assert_eq!(tx.messages.len(), 2);
    assert_eq!(tx.messages[0].type_url, crate::replay::ibc::UPDATE);
    assert_eq!(tx.messages[1].type_url, relay::ACK);
    state.check(&ante)?;

    let dir = tempfile::tempdir()?;
    let mut vm = crate::wasm::Runtime::new(dir.path(), &header)?;
    let pending = ante.overlay(&state);
    let delivery = crate::replay::run_messages(&pending, &header, &tx, Some(&mut vm), 0)?;
    assert_eq!(delivery.receipt.code, 11);
    assert_eq!(delivery.receipt.gas_wanted, 526_382);
    assert!(delivery.receipt.data.is_empty());
    assert_eq!(delivery.changes.iter().count(), 0);
    assert!(delivery.touched.prices.is_empty());
    assert!(delivery.touched.swaps.is_empty());
    Ok(())
}

#[test]
fn callback_failure_requires_a_verified_ack_and_a_strict_gas_bound() -> Result<()> {
    let state = failed_ack()?;
    let header = state.header();
    let mut ante = Changes::default();
    let mut tx = tx::authenticate(
        &state,
        &header,
        &hex::decode(&state.transaction)?,
        1,
        &mut ante,
    )?;
    let dir = tempfile::tempdir()?;
    let mut vm = crate::wasm::Runtime::new(dir.path(), &header)?;
    let pending = ante.overlay(&state);
    for limit in [0, CALLBACK_GAS_LIMIT] {
        tx.gas_wanted = limit;
        assert!(crate::replay::run_messages(&pending, &header, &tx, Some(&mut vm), 0).is_err());
    }
    tx.gas_wanted = CALLBACK_GAS_LIMIT - 1;
    let delivery = crate::replay::run_messages(&pending, &header, &tx, Some(&mut vm), 0)?;
    assert_eq!(delivery.receipt.code, 11);
    let mut ack: MsgAcknowledgement = decode(&tx.messages[1].value)?;
    let packet = ack.packet.as_ref().context("packet")?;
    let data = Transfer::decode(&packet.data)?;
    let key = [&[2][..], &bank::address(&data.sender)?].concat();
    let mut registered = Changes::default();
    registered.set("wasm", key, vec![8, 1]);
    assert!(
        crate::replay::run_messages(
            &registered.overlay(&pending),
            &header,
            &tx,
            Some(&mut vm),
            0
        )
        .is_err()
    );
    ack.proof_acked.clear();
    tx.messages[1].value = ack.encode_to_vec();
    assert!(crate::replay::run_messages(&pending, &header, &tx, Some(&mut vm), 0).is_err());
    Ok(())
}

#[test]
fn signed_alternative_fee_and_remote_acknowledgement() -> Result<()> {
    let mut sent: Case =
        serde_json::from_str(include_str!("../../../../tests/fixtures/fee-79255430.json"))?;
    let tx_bytes = hex::decode(&sent.transaction)?;
    let mut changes = Changes::default();
    let authenticated = tx::authenticate(&sent, &sent.header(), &tx_bytes, 1, &mut changes)?;
    sent.check(&changes)?;
    let transfer: celestia_proto::ibc::applications::transfer::v1::MsgTransfer =
        decode(&authenticated.messages[0].value)?;

    // An absent registration must stop replay before any fee write.
    let (_, _, entry) = sent
        .before
        .iter_mut()
        .find(|(s, k, _)| s == "txfees" && k.starts_with(&hex::encode("fee_tokens")))
        .context("fee token")?;
    *entry = None;
    let mut rejected = Changes::default();
    assert!(tx::authenticate(&sent, &sent.header(), &tx_bytes, 1, &mut rejected).is_err());
    assert_eq!(rejected.iter().count(), 0);

    let [_, _, _, acknowledged] = cases()?;
    let ack: MsgAcknowledgement = acknowledged.message(relay::ACK)?;
    let checked = CheckedAck::parse(&ack.acknowledgement)?;
    assert!(checked.error.is_none());
    let original = checked.wire;
    assert_eq!(original.as_slice(), ack.acknowledgement);
    assert_ne!(original.as_slice(), relay::SUCCESS);
    let mut bad = ack.clone();
    bad.acknowledgement = relay::SUCCESS.to_vec();
    let mut delta = Changes::default();
    let header = acknowledged.header();
    assert!(relay::acknowledge(&acknowledged, &header, &ack.signer, bad, &mut delta).is_err());
    assert_eq!(delta.iter().count(), 0);
    let signer = ack.signer.clone();
    let (packet, callback) = relay::acknowledge(&acknowledged, &header, &signer, ack, &mut delta)?;
    assert!(callback.is_none());
    let data = Transfer::decode(&packet.data)?;
    assert_eq!(data.sender, authenticated.sender);
    assert_eq!(data.memo, transfer.memo);
    assert_eq!(packet.source_channel, transfer.source_channel);
    assert_eq!(packet.sequence, 804_956);
    acknowledged.check(&delta)
}

#[test]
fn callback_preserves_the_go_escaped_error_bytes() -> Result<()> {
    let wire = br#"{"error":"rate \u003c 1 \u0026 2 \u003e 0\u2028retry\u2029"}"#;
    let ack = CheckedAck::parse(wire)?;
    assert!(ack.error.is_some());
    assert_eq!(ack.wire.as_slice(), wire);
    for input in [
        r#"{"error":"a&b"}"#,
        r#"{"error":"<failed>"}"#,
        r#"{"error":"\u003Cfailed\u003E"}"#,
    ] {
        assert!(CheckedAck::parse(input.as_bytes()).is_err());
    }
    Ok(())
}

#[test]
fn rejects_ambiguous_empty_and_noncanonical_acknowledgements() -> Result<()> {
    assert!(CheckedAck::parse(br#"{"error":"refund"}"#)?.error.is_some());
    for input in [
        r#"{"result":""}"#,
        r#"{"error":" "}"#,
        r#"{"result":"AQ==","error":"refund"}"#,
        r#"{"result":"invalid"}"#,
        r#"{ "result": "AQ==" }"#,
    ] {
        assert!(CheckedAck::parse(input.as_bytes()).is_err());
    }
    Ok(())
}

#[test]
fn direct_voucher_credits_the_original_receiver_and_writes_the_plain_ack() -> Result<()> {
    let (balance, supply) = direct_voucher(
        include_str!("../../../../../osmosis-verify/tests/fixtures/direct-voucher-79255721.json"),
        79_255_721,
        "17F1BC9A0B2C98329E8D83A1943FCC3E7DB7D95519F224D438065BA55228A6AB",
        "osmo199mfgsh9aw3jcq7gx223elu7p0fdsd5qcqeygm",
    )?;
    assert_eq!(balance, "6181733088");
    assert_eq!(supply, "2852593012646");
    Ok(())
}

#[test]
fn the_inbound_client_identifier_stays_in_the_v8_base_denom() -> Result<()> {
    let (balance, supply) = direct_voucher(
        include_str!("../../../../../osmosis-verify/tests/fixtures/direct-voucher-79257783.json"),
        79_257_783,
        "3D4FD882A04760E9BAC1C5DB4F97EAAF3A37703B7FD04EA65C8B037E7C03E65E",
        "osmo1psee0upxws59g0tct0a87ka7yp64ft9jmm75yk",
    )?;
    assert_eq!(balance, "401589");
    assert_eq!(supply, "59794640");
    Ok(())
}

fn direct_voucher(
    fixture: &str,
    height: i64,
    hash: &str,
    receiver: &str,
) -> Result<(String, String)> {
    use crate::replay::recorded::Recording;
    use cosmos_sdk_store::{bank as keys, length_prefixed};
    use osmosis_verify::chain::{Config, Follower};
    use osmosis_verify::state::State;

    let rpc = Recording(serde_json::from_str(fixture)?);
    let anchor = hex::decode(hash)?;
    let mut follower = Follower::new(&rpc, height, &anchor, Config::default())?;
    let now = Time::from_unix(1_798_383_660, 0);
    let block = follower.advance(&rpc, now)?;
    let next = follower.advance(&rpc, now)?;
    let state = State::new(&rpc, &block);
    let [raw] = block.block().data.txs.as_slice() else {
        bail!("expected one transfer transaction");
    };
    let tx = TxRaw::decode(raw.0.as_slice())?;
    let body = TxBody::decode(tx.body_bytes.as_slice())?;
    let entry = body.messages.get(1).context("missing receive")?;
    assert_eq!(entry.type_url, relay::RECV);
    let packet = decode::<MsgRecvPacket>(&entry.value)?
        .packet
        .context("packet")?;
    let mut data = Transfer::decode(&packet.data)?;
    let channel = &packet.destination_channel;
    let before = Limit::Receive.message(&packet, &data)?;
    assert!(data.prepare(channel)?.is_none());
    assert_eq!(Limit::Receive.message(&packet, &data)?, before);
    assert_eq!(data.receiver, receiver);
    let returning = format!(
        "{}/{}/{}",
        packet.source_port, packet.source_channel, data.denom
    );
    let direction = cosmos_sdk_ibc::IbcGo::V8.receive_denom(
        (&packet.source_port, &packet.source_channel),
        (&packet.destination_port, &packet.destination_channel),
        &returning,
    );
    assert_eq!(direction.action, ReceiveAction::Unescrow);
    let (denom, mut writes) = data.receive_tokens(&state, &packet)?;
    relay::write_ack(&mut writes, &packet, relay::SUCCESS);
    let after = State::new(&rpc, &next);
    let owner = bank::address(&data.receiver)?;
    let module = bank::module(transfer::PORT_ID);
    let index = |addr: &[u8]| -> Result<Vec<u8>> {
        Ok(keys::reverse_key(&length_prefixed(addr)?, denom.as_bytes()))
    };
    assert_eq!(writes.iter().count(), 6);
    for (store, key, value) in writes.iter() {
        // The reverse index has empty values. Derive its writes
        // from the authenticated balances and account addresses.
        if store == "bank" && key == index(&owner)? {
            assert_eq!(value, Some([].as_slice()));
        } else if store == "bank" && key == index(&module)? {
            assert!(value.is_none());
        } else {
            assert_eq!(
                value,
                after.get(store, key)?.as_deref(),
                "{store}/{}",
                hex::encode(key)
            );
        }
    }
    Ok((
        bank::balance(&after, &data.receiver, &denom)?.to_string(),
        bank::supply(&after, &denom)?.to_string(),
    ))
}

#[test]
fn a_direct_memo_must_not_hide_a_routing_instruction() -> Result<()> {
    let mut data = Transfer {
        sender: "sender".into(),
        receiver: "osmo199mfgsh9aw3jcq7gx223elu7p0fdsd5qcqeygm".into(),
        amount: "5".into(),
        denom: "uaxl".into(),
        memo: String::new(),
    };
    let receiver = data.receiver.clone();
    assert!(data.prepare("channel-208")?.is_none());
    for memo in [
        r#"{"forward":{}}"#,
        r#"{"wasm":null}"#,
        r#"{"source_address":"s","source_chain":"c","payload":"e30=","type":2,"forward":{}}"#,
        r#"{"source_address":"s","source_chain":"c","payload":"e30=","type":2,"wasm":{}}"#,
        r#"{"wasm":{"contract":"other","msg":{}}}"#,
    ] {
        data.memo = memo.to_owned();
        assert!(data.prepare("channel-208").is_err());
        assert_eq!(data.receiver, receiver);
    }
    Ok(())
}

#[test]
fn delayed_receipt_requires_time_height_and_the_original_proof() -> Result<()> {
    use celestia_proto::ibc::core::connection::v1::{ConnectionEnd, Params as ConnectionParams};
    use cosmos_sdk_ibc::{Height as ClientHeight, host, tendermint};

    let [state, ..] = cases()?;
    let header = state.header();
    let now = u64::try_from(header.time.unix_nanos())?;
    let here = u64::try_from(header.height)?;
    let msg: MsgRecvPacket = state.message(relay::RECV)?;
    let height = msg.proof_height.context("missing proof height")?;
    let proof = ClientHeight::new(height.revision_number, height.revision_height);
    let key = host::connection_key("connection-2241");
    let mut connection: ConnectionEnd = decode(&read(&state, "ibc", &key)?)?;
    connection.delay_period = 11;
    let time_key = tendermint::client_key(
        &connection.client_id,
        &tendermint::processed_time_key(proof),
    );
    let height_key = tendermint::client_key(
        &connection.client_id,
        &tendermint::processed_height_key(proof),
    );
    let mut metadata = Changes::default();
    metadata.set("ibc", key, connection.encode_to_vec());
    let params = |expected| {
        ConnectionParams {
            max_expected_time_per_block: expected,
        }
        .encode_to_vec()
    };
    metadata.set("ibc", host::CONNECTION_PARAMS_KEY.to_vec(), params(5));
    let receive = |changes: &Changes, input: &MsgRecvPacket| {
        let mut writes = Changes::default();
        let result = relay::receive(
            &changes.overlay(&state),
            &header,
            &input.signer,
            input.clone(),
            &mut writes,
        );
        if result.is_err() {
            assert_eq!(writes.iter().count(), 0);
        }
        result
    };

    let rejected = |state: &Changes, reason: &str| {
        assert!(receive(state, &msg).is_err_and(|e| e.to_string().contains(reason)));
    };
    metadata.remove("ibc", time_key.clone());
    metadata.remove("ibc", height_key.clone());
    rejected(&metadata, "processed time");
    metadata.set("ibc", time_key.clone(), (now - 10).to_be_bytes().to_vec());
    rejected(&metadata, "time delay");
    metadata.set("ibc", time_key.clone(), (now - 11).to_be_bytes().to_vec());
    rejected(&metadata, "processed height");
    metadata.set("ibc", height_key.clone(), b"1-+2".to_vec());
    assert!(receive(&metadata, &msg).is_err());
    metadata.set(
        "ibc",
        height_key.clone(),
        format!("1-{}", here - 2).into_bytes(),
    );
    rejected(&metadata, "block delay");
    metadata.set(
        "ibc",
        height_key.clone(),
        format!("1-{}", here - 3).into_bytes(),
    );
    assert!(receive(&metadata, &msg)?.is_some());
    let mut bad = msg.clone();
    bad.proof_commitment.clear();
    assert!(receive(&metadata, &bad).is_err());

    metadata.set("ibc", host::CONNECTION_PARAMS_KEY.to_vec(), params(0));
    metadata.remove("ibc", height_key);
    assert!(receive(&metadata, &msg)?.is_some());
    metadata.set("ibc", time_key, vec![0]);
    assert!(receive(&metadata, &msg).is_err());
    Ok(())
}

fn hook_rejection(entry: &'static str) -> Result<Vec<u8>> {
    crate::wasm::ContractRejection::response(
        entry,
        cosmwasm_std::ContractResult::Err("not enough output".into()),
    )
    .map(|_| Vec::new())
}

#[test]
fn rejected_wasm_hook_preserves_the_receipt_and_discards_application_state() -> Result<()> {
    check_rejected_hook(hook_rejection("execution").context("nested wasm message"))
}

#[test]
fn outgoing_rate_limit_in_a_receive_hook_keeps_only_the_receipt_and_error_ack() -> Result<()> {
    let result = hook_rejection("sudo")
        .map_err(super::super::ibc::rate_limit_error)
        .context("authorizing transfer with the rate limiter");
    check_rejected_hook(result)
}

fn check_rejected_hook(result: Result<Vec<u8>>) -> Result<()> {
    use crate::replay::protocol::Swap;
    use cosmos_sdk_ibc::{host, packet};
    let [state, ..] = cases()?;
    let msg: MsgRecvPacket = state.message(relay::RECV)?;
    let mut writes = Changes::default();
    let packet = relay::receive(
        &state,
        &state.header(),
        &msg.signer,
        msg.clone(),
        &mut writes,
    )?
    .context("fresh receipt")?;
    let mut activity = swaps::Activity::default();
    let swap = |pool| Swap {
        pool,
        input: "in".into(),
        output: "out".into(),
    };
    activity.swaps.push(swap(5));
    let mut app = ReceiveCache::default();
    app.changes.set("bank", vec![1], vec![2]);
    app.changes.set("wasm", vec![3], vec![4]);
    app.touched.swaps.push(swap(7));
    let ack = ReceiveAck::hook(result)?;
    app.finish(ack, &packet, &mut writes, &mut activity);
    assert_eq!(activity.swaps.len(), 1);
    assert_eq!(activity.swaps[0].pool, 5);
    assert_eq!(writes.iter().count(), 2);
    let channel = &packet.destination_channel;
    let receipt = host::packet_receipt_key("transfer", channel, packet.sequence);
    let key = host::packet_acknowledgement_key("transfer", channel, packet.sequence);
    let expected = packet::commit_acknowledgement(
        br#"{"error":"ABCI code: 6: error handling packet: see events for details"}"#,
    );
    let after = writes.overlay(&state);
    assert_eq!(after.get("ibc", &receipt)?, Some(vec![1]));
    assert_eq!(after.get("ibc", &key)?, Some(expected.to_vec()));
    let mut again = Changes::default();
    assert!(
        relay::receive(
            &after,
            &state.header(),
            &msg.signer,
            msg.clone(),
            &mut again
        )?
        .is_none()
    );
    assert_eq!(again.iter().count(), 0);
    Ok(())
}

#[test]
fn hook_rejection_is_distinct_from_replay_and_vm_failures() {
    assert!(matches!(
        ReceiveAck::hook(hook_rejection("reply")),
        Ok(ReceiveAck::Error(bytes)) if bytes == acknowledgement::error(6)
    ));
    for reason in [
        "contract execution failed: not enough output",
        "rate limit exceeded: contract sudo failed",
        "missing state proof",
        "VM reply: trap",
    ] {
        assert!(ReceiveAck::hook(Err(anyhow::anyhow!(reason))).is_err());
    }
    assert!(ReceiveAck::hook(Ok(vec![1])).is_err());
    assert!(matches!(
        ReceiveAck::hook(Ok(vec![])),
        Ok(ReceiveAck::Success(_))
    ));
}

#[test]
fn previous_channel_upgrade_precedes_an_existing_receipt() -> Result<()> {
    use cosmos_sdk_ibc::host;

    let [state, ..] = cases()?;
    let msg: MsgRecvPacket = state.message(relay::RECV)?;
    let packet = msg.packet.as_ref().context("packet")?;
    let id = &packet.destination_channel;
    let start = format!("recvStartSequence/ports/transfer/channels/{id}").into_bytes();
    let key = host::packet_receipt_key("transfer", id, packet.sequence);
    let mut pending = Changes::default();
    pending.set("ibc", key, vec![1]);
    pending.set(
        "ibc",
        start.clone(),
        (packet.sequence + 1).to_be_bytes().to_vec(),
    );
    let receive = |prior: &Changes| -> Result<_> {
        let mut changes = Changes::default();
        let result = relay::receive(
            &prior.overlay(&state),
            &state.header(),
            &msg.signer,
            msg.clone(),
            &mut changes,
        );
        assert_eq!(changes.iter().count(), 0);
        result
    };
    let error = receive(&pending)
        .err()
        .context("expected old channel packet error")?;
    assert!(error.to_string().contains("previous channel upgrade"));
    pending.set("ibc", start, packet.sequence.to_be_bytes().to_vec());
    assert!(receive(&pending)?.is_none());
    Ok(())
}

#[test]
fn relay_checks_the_client_type_in_active_parameters() -> Result<()> {
    use celestia_proto::ibc::core::client::v1::Params;
    use prost::Message as _;

    let [state, ..] = cases()?;
    let msg: MsgRecvPacket = state.message(relay::RECV)?;
    let header = state.header();
    let mut params = Changes::default();
    let mut writes = Changes::default();
    for allowed in ["06-solomachine", "07-Tendermint", " 07-tendermint "] {
        let deny = Params {
            allowed_clients: vec![allowed.into()],
        };
        params.set("ibc", b"clientParams".to_vec(), deny.encode_to_vec());
        let result = relay::receive(
            &params.overlay(&state),
            &header,
            &msg.signer,
            msg.clone(),
            &mut writes,
        );
        let error = result.err().context("accepted a disabled client type")?;
        assert!(error.to_string().contains("unauthorized IBC client"));
        assert_eq!(writes.iter().count(), 0);
    }
    let permit = Params {
        allowed_clients: vec!["*".into()],
    };
    params.set("ibc", b"clientParams".to_vec(), permit.encode_to_vec());
    let packet = relay::receive(
        &params.overlay(&state),
        &header,
        &msg.signer,
        msg.clone(),
        &mut writes,
    )?;
    assert!(packet.is_some());
    Ok(())
}

#[test]
fn receive_and_undo_limiter_use_the_go_packet_bytes() -> Result<()> {
    let packet = Packet {
        sequence: 32,
        source_port: "transfer".into(),
        source_channel: "channel-9".into(),
        destination_port: "transfer".into(),
        destination_channel: "channel-0".into(),
        timeout_timestamp: 5,
        ..Packet::default()
    };
    let data = Transfer {
        denom: "uatom".into(),
        amount: "5".into(),
        sender: "a".into(),
        receiver: "b".into(),
        memo: "m\u{2028}".into(),
    };
    let expected = concat!(
        r#"{"recv_packet":{"packet":{"sequence":32,"source_port":"transfer","#,
        r#""source_channel":"channel-9","destination_port":"transfer","#,
        r#""destination_channel":"channel-0","data":{"denom":"uatom","#,
        r#""amount":"5","sender":"a","receiver":"b","memo":"m\u2028"},"#,
        r#""timeout_height":{},"timeout_timestamp":5}}}"#,
    );
    assert_eq!(
        String::from_utf8(Limit::Receive.message(&packet, &data)?)?,
        expected
    );
    assert_eq!(
        String::from_utf8(Limit::UndoSend.message(&packet, &data)?)?,
        expected.replace("recv_packet", "undo_send")
    );
    Ok(())
}

#[test]
fn unrouted_memos_preserve_the_receiver_and_packet_text() -> Result<()> {
    use super::forward::Decision;
    let receiver = "osmo199mfgsh9aw3jcq7gx223elu7p0fdsd5qcqeygm";
    let packet = Packet {
        destination_channel: "channel-2".into(),
        ..Packet::default()
    };
    for memo in [
        "invoice paid",
        "  ",
        "{",
        "null",
        "42",
        r#"["wasm","forward"]"#,
        r#"{"note":"shipment","nested":{"forward":{},"wasm":{}}}"#,
        r#"{"Forward":"other","Wasm":{}}"#,
        r#"{"forward":null}"#,
        r#"{"forward":{},"forward":null}"#,
        r#"{"wasm":{},"ignored":1e400}"#,
    ] {
        let mut data = Transfer {
            sender: "remote".into(),
            receiver: receiver.into(),
            amount: "5".into(),
            denom: "utest".into(),
            memo: memo.into(),
        };
        assert!(
            matches!(Decision::parse(&packet, &data)?, Decision::Deliver),
            "{memo}"
        );
        assert!(
            data.prepare(&packet.destination_channel)?.is_none(),
            "{memo}"
        );
        assert_eq!(data.receiver, receiver);
        assert_eq!(data.memo, memo);
    }
    Ok(())
}
