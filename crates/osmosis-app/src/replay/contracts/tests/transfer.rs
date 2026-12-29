//! Bind the replay adapter to the real channel and bank state at
//! 79,255,110. The synthetic Wasm exports record their inputs in storage,
//! so the tests exercise the VM without redistributing deployed code.

use anyhow::{Context as _, Result, bail, ensure};
use celestia_proto::ibc::applications::transfer::v1::{MsgTransfer, MsgTransferResponse};
use cosmwasm_std::{
    AnyMsg, Binary, CosmosMsg, IbcMsg, IbcTimeout, Reply, Response, SubMsg, Timestamp,
};
use ctypes::{Header, Time};
use osmosis_state::{Changes, Store};
use prost::{Message, Name};
use serde_json::{Value, json};
use sha2::{Digest as _, Sha256};

use super::super::{Dispatch, ibc};
use super::{OUTPUT, Parent};
use crate::{
    bank,
    replay::ibc::transfer::{Outgoing, SendHook, send},
    wasm::Runtime,
};

const SENDER: &str = "osmo1m8wg4vxkefhs374qxmmqpyusgz289wmulex5qdwpfx7jnrxzer5s9cv83q";
const RECEIVER: &str = "cosmos1m50uqddrhnkjv2gna5h6yxwhns8churry0udkf";
const LIMITER: &str = "osmo17r7qdw2zk6jyw62cvwm6flmhtj9q7zd26r8zc6sqyf0pnaq46cfss8hgxg";
const TIMEOUT: u64 = 1_798_466_495_198_840_600;
const SEQUENCE: u64 = 4_667_860;

#[derive(serde::Deserialize)]
struct Recorded {
    parent: Parent,
    expected: Parent,
}

fn load() -> Result<(Recorded, Changes)> {
    let mut recorded: Recorded = serde_json::from_str(include_str!(
        "../../../../tests/fixtures/return-79255111.json"
    ))?;
    // Model the absent override separately. Its left neighbor is an empty
    // balance index that ICS-23 cannot authenticate. The default policy
    // and absence of a factory hook are in the verified parent fixture.
    let key =
        cosmos_sdk_store::bank::denom_key(cosmos_sdk_store::bank::SEND_ENABLED, OUTPUT.as_bytes());
    recorded
        .parent
        .0
        .push(("bank".into(), hex::encode(key), None));
    let mut pending = Changes::default();
    // The immediately preceding transfer funds this contract.
    let mut key = bank::prefix(&bank::address(SENDER)?)?;
    key.extend_from_slice(OUTPUT.as_bytes());
    pending.set("bank", key, b"4299408".to_vec());
    Ok((recorded, pending))
}

fn header() -> Header {
    Header {
        chain_id: "osmosis-1".into(),
        height: 79_255_111,
        time: Time::from_unix(1_798_380_096, 35_861_320),
        ..Default::default()
    }
}

fn outbound() -> CosmosMsg {
    CosmosMsg::Ibc(IbcMsg::Transfer {
        channel_id: "channel-0".into(),
        to_address: RECEIVER.into(),
        amount: cosmwasm_std::Coin::new(4_299_408u128, OUTPUT),
        timeout: IbcTimeout::with_timestamp(Timestamp::from_nanos(TIMEOUT)),
        memo: Some(json!({"ibc_callback":SENDER}).to_string()),
    })
}

fn request() -> Result<MsgTransfer> {
    ibc::parse(SENDER, &outbound())?.context("missing transfer")
}

fn contract_key(addr: &str, key: &[u8]) -> Result<Vec<u8>> {
    Ok([&[3][..], &bank::address(addr)?, key].concat())
}

#[test]
fn rate_limiter_sees_the_burn_and_can_refuse_before_publication() -> Result<()> {
    let (recorded, pending) = load()?;
    let state = pending.overlay(&recorded.parent);
    let result = send(
        &state,
        &header(),
        SENDER,
        Outgoing::resolve(&state, &request()?)?,
        |hook| {
            let SendHook::RateLimit {
                debits: delta,
                limiter: addr,
                body: msg,
            } = hook
            else {
                return Ok(Changes::default());
            };
            assert_eq!(addr, LIMITER);
            assert_eq!(
                delta.get(&state, "bank", &[&[0][..], OUTPUT.as_bytes()].concat())?,
                Some(b"3678868517842".to_vec())
            );
            assert!(delta.iter().all(|(store, _, _)| store == "bank"));
            let body: Value = serde_json::from_slice(msg)?;
            let packet = &body["send_packet"]["packet"];
            assert_eq!(packet["sequence"], 0);
            assert_eq!(packet["destination_port"], "omitted");
            assert_eq!(packet["destination_channel"], "omitted");
            assert_eq!(packet["data"]["memo"], request()?.memo);
            assert_eq!(packet["data"]["denom"], "transfer/channel-0/uatom");
            assert_eq!(packet["timeout_timestamp"], TIMEOUT);
            bail!("rate limited")
        },
    );
    assert!(result.is_err_and(|e| e.to_string() == "rate limited"));
    assert_eq!(
        bank::balance(&state, SENDER, OUTPUT)?.to_string(),
        "4299408"
    );
    assert_eq!(bank::supply(&state, OUTPUT)?.to_string(), "3678872817250");
    Ok(())
}

// Use the recorded Hub client at 4-34526408 to exercise the plain
// ICS-20 path with a height in place of the contract callback.
#[test]
fn height_only_transfer_commits_sorted_data_and_no_callback() -> Result<()> {
    use celestia_proto::ibc::core::client::v1::Height;
    let (recorded, pending) = load()?;
    let state = pending.overlay(&recorded.parent);
    let mut msg = request()?;
    msg.memo.clear();
    msg.timeout_timestamp = 0;
    for (revision, height) in [(0, 0), (4, 0), (3, 99_999_999), (4, 34_526_408)] {
        msg.timeout_height = Some(Height {
            revision_number: revision,
            revision_height: height,
        });
        let mut invoked = false;
        let result = send(
            &state,
            &header(),
            SENDER,
            Outgoing::resolve(&state, &msg)?,
            |_| {
                invoked = true;
                Ok(Changes::default())
            },
        );
        assert!(result.is_err_and(|e| e.to_string().contains("timeout")));
        assert!(!invoked);
    }
    msg.timeout_height = Some(Height {
        revision_number: 4,
        revision_height: 34_526_409,
    });
    let mut invoked = false;
    let (writes, packet, _) = send(
        &state,
        &header(),
        SENDER,
        Outgoing::resolve(&state, &msg)?,
        |hook| {
            let SendHook::RateLimit {
                limiter: addr,
                body,
                ..
            } = hook
            else {
                return Ok(Changes::default());
            };
            invoked = true;
            assert_eq!(addr, LIMITER);
            let value: Value = serde_json::from_slice(body)?;
            let packet = &value["send_packet"]["packet"];
            assert_eq!(
                packet["timeout_height"],
                json!({"revision_number":4,"revision_height":34526409})
            );
            assert!(packet.get("timeout_timestamp").is_none());
            assert!(packet["data"].get("memo").is_none());
            Ok(Changes::default())
        },
    )?;
    assert!(invoked);
    assert_eq!(packet.timeout_height, msg.timeout_height);
    assert_eq!(packet.timeout_timestamp, 0);
    let expected = format!(
        r#"{{"amount":"4299408","denom":"transfer/channel-0/uatom","receiver":"{RECEIVER}","sender":"{SENDER}"}}"#
    );
    assert_eq!(packet.data, expected.as_bytes());
    assert_eq!(writes.iter().count(), 7);
    assert!(writes.iter().all(|(name, _, _)| name != "hooks-for-ibc"));
    Ok(())
}

#[test]
fn bad_transfers_fail_before_the_limiter() -> Result<()> {
    let (recorded, mut pending) = load()?;
    let reject = |pending: &Changes, msg: MsgTransfer, expected: &str| -> Result<()> {
        let mut invoked = false;
        let result = send(
            &pending.overlay(&recorded.parent),
            &header(),
            SENDER,
            Outgoing::resolve(&pending.overlay(&recorded.parent), &msg)?,
            |_| {
                invoked = true;
                Ok(Changes::default())
            },
        );
        assert!(!invoked);
        let error = result.err().context("transfer unexpectedly succeeded")?;
        ensure!(
            error.to_string().contains(expected),
            "expected {expected}, got {error}"
        );
        Ok(())
    };
    let mut msg = request()?;
    msg.sender = LIMITER.into();
    reject(&pending, msg, "signer mismatch")?;
    let mut msg = request()?;
    msg.memo = json!({"ibc_callback":LIMITER}).to_string();
    reject(&pending, msg, "expected sender callback")?;
    let mut msg = request()?;
    msg.timeout_timestamp = 1;
    reject(&pending, msg, "timeout elapsed")?;
    pending.set(
        "capability",
        b"index".to_vec(),
        2_u64.to_be_bytes().to_vec(),
    );
    reject(&pending, request()?, "channel capability")?;
    Ok(())
}

#[test]
fn successful_contract_send_matches_all_eight_archived_records_and_replies() -> Result<()> {
    check_contract_send(false)
}

#[test]
fn unbounded_transfer_reports_request_and_resolved_amounts_in_their_own_events() -> Result<()> {
    check_contract_send(true)
}

fn install_contracts(pending: &mut Changes) -> Result<tempfile::TempDir> {
    let dir = tempfile::tempdir()?;
    // Both exports save the exact message at k, returning the bytes at r.
    let text = include_str!("../../../../tests/fixtures/abi.wat").replace(
        "(memory (export",
        r#"(import "env" "db_write" (func $write (param i32 i32)))
        (data (i32.const 32) "\41\00\00\00\01\00\00\00\01\00\00\00")
        (data (i32.const 65) "r")
        (func $record (export "sudo") (export "reply") (param i32 i32) (result i32)
            (call $write (i32.const 16) (local.get 1))
            (call $read (i32.const 32)))
        (memory (export"#,
    );
    let wasm = wat::parse_str(text)?;
    let checksum = Sha256::digest(&wasm).to_vec();
    std::fs::create_dir(dir.path().join("wasm"))?;
    std::fs::write(dir.path().join("wasm").join(hex::encode(&checksum)), wasm)?;
    for (addr, code_id) in [(SENDER, 1239_u64), (LIMITER, 1905)] {
        pending.set(
            "wasm",
            [&[1][..], &code_id.to_be_bytes()].concat(),
            checksum.encode_to_vec(),
        );
        let raw = br#"{"ok":{"messages":[],"attributes":[],"events":[],"data":"AQI="}}"#;
        pending.set("wasm", contract_key(addr, b"r")?, raw.to_vec());
    }

    Ok(dir)
}

// Dispatch a real transfer through the VM and the channel fixture.
// A parent that requested an error reply could recover from rejection.
#[test]
fn transfer_limit_respects_the_parent_reply_mode() -> Result<()> {
    use crate::replay::{Delivery, tx};
    use cosmwasm_std::ReplyOn;
    let (recorded, mut pending) = load()?;
    let dir = install_contracts(&mut pending)?;
    pending.set(
        "wasm",
        contract_key(LIMITER, b"r")?,
        br#"{"error":"rate limited"}"#.to_vec(),
    );
    let header = header();
    let mut vm = Runtime::new(dir.path(), &header)?;
    let tx = tx::Authenticated {
        sender: SENDER.into(),
        address: bank::address(SENDER)?,
        messages: vec![crate::replay::Any {
            type_url: super::super::EXEC.into(),
            value: vec![],
        }],
        gas_wanted: 500_000,
    };
    for mode in [
        ReplyOn::Error,
        ReplyOn::Always,
        ReplyOn::Never,
        ReplyOn::Success,
    ] {
        let mut changes = Changes::default();
        let mut touched = crate::replay::swaps::Activity::default();
        let state = pending.overlay(&recorded.parent);
        let mut dispatch = Dispatch::new(&state, &mut changes, &mut vm, 0, &header, &mut touched);
        let mut sub = SubMsg::new(outbound());
        sub.reply_on = mode.clone();
        let response = Response::new().add_submessage(sub);
        let err = dispatch
            .respond(SENDER, Changes::default(), response, 0)
            .err()
            .context("expected limiter rejection")?;
        assert!(format!("{err:#}").contains("rate limited"), "{err:#}");
        let classified = Delivery::failed_execution(&tx, err);
        if matches!(mode, ReplyOn::Always | ReplyOn::Error) {
            assert!(classified.is_err(), "{mode:?} may handle the failure");
        } else {
            let failed = classified?;
            assert_eq!(failed.receipt.code, 2);
            assert_eq!(failed.changes.iter().count(), 0);
        }
        assert_eq!(changes.iter().count(), 0);
    }
    Ok(())
}

fn check_contract_send(unbounded: bool) -> Result<()> {
    const LIMIT: &str =
        "115792089237316195423570985008687907853269984665640564039457584007913129639935";
    let (recorded, mut pending) = load()?;
    let dir = install_contracts(&mut pending)?;
    let mut msg = request()?;
    if unbounded {
        msg.token.as_mut().context("missing token")?.amount = LIMIT.into();
    }
    let outbound = CosmosMsg::Any(AnyMsg {
        type_url: MsgTransfer::type_url(),
        value: msg.encode_to_vec().into(),
    });
    assert_eq!(ibc::parse(SENDER, &outbound)?, Some(msg));
    let payload = Binary::from(b"ibc".to_vec());
    let sub = SubMsg::reply_on_success(outbound, 77).with_payload(payload.clone());
    let response = Response::new()
        .add_submessage(sub)
        .set_data(b"first".as_slice());
    let header = header();
    let mut vm = Runtime::new(dir.path(), &header)?;
    let mut touched = crate::replay::swaps::Activity::default();
    let mut dispatch = Dispatch::new(
        &recorded.parent,
        &mut pending,
        &mut vm,
        0,
        &header,
        &mut touched,
    );
    // Capture the same events an enclosing Wasm submessage sees.
    dispatch.events.start()?;
    let data = dispatch.respond(SENDER, Changes::default(), response, 0)?;
    let events = dispatch.events.finish();
    let attribute = |kind: &str, key: &str| {
        events
            .iter()
            .find(|event| event.ty == kind)
            .and_then(|event| event.attributes.iter().find(|attr| attr.key == key))
            .map(|attr| attr.value.as_str())
            .with_context(|| format!("missing {kind}.{key}"))
    };
    let request_amount = if unbounded { LIMIT } else { "4299408" };
    assert_eq!(attribute("ibc_transfer", "amount")?, request_amount);
    assert_eq!(attribute("transfer", "amount")?, format!("4299408{OUTPUT}"));
    assert_eq!(attribute("burn", "amount")?, format!("4299408{OUTPUT}"));
    let packet_event = events
        .iter()
        .find(|e| e.ty == "send_packet")
        .context("missing send_packet")?;
    assert_eq!(
        packet_event
            .attributes
            .iter()
            .map(|a| a.key.as_str())
            .collect::<Vec<_>>(),
        [
            "connection_id",
            "packet_channel_ordering",
            "packet_connection",
            "packet_data",
            "packet_data_hex",
            "packet_dst_channel",
            "packet_dst_port",
            "packet_sequence",
            "packet_src_channel",
            "packet_src_port",
            "packet_timeout_height",
            "packet_timeout_timestamp",
        ]
    );
    let raw = attribute("send_packet", "packet_data")?;
    assert_eq!(
        attribute("send_packet", "packet_data_hex")?,
        hex::encode(raw)
    );
    assert_eq!(
        attribute("send_packet", "packet_channel_ordering")?,
        "ORDER_UNORDERED"
    );
    assert_eq!(
        attribute("send_packet", "packet_connection")?,
        attribute("send_packet", "connection_id")?
    );
    let packet: Value = serde_json::from_str(raw)?;
    assert_eq!(packet["amount"], "4299408");
    assert_eq!(data.context("missing reply override")?.as_slice(), [1, 2]);
    let updated = pending.overlay(&recorded.parent);
    assert_eq!(recorded.expected.0.len(), 8);
    for (name, key, bytes) in recorded.expected.0 {
        assert_eq!(
            updated.get(&name, &hex::decode(&key)?)?,
            bytes.map(hex::decode).transpose()?,
            "{name} {key}"
        );
    }
    let body = updated
        .get("wasm", &contract_key(SENDER, b"k")?)?
        .context("no reply recorded")?;
    let reply: Reply = serde_json::from_slice(&body)?;
    assert_eq!(
        reply,
        ibc::success(77, payload, MsgTransferResponse { sequence: SEQUENCE })
    );
    let result = reply.result.into_result().map_err(anyhow::Error::msg)?;
    assert!(result.events.is_empty());
    assert_eq!(result.msg_responses.len(), 1);
    assert_eq!(
        result.msg_responses[0].type_url,
        "/ibc.applications.transfer.v1.MsgTransferResponse"
    );
    let raw = result.msg_responses[0].value.as_slice();
    assert_eq!(MsgTransferResponse::decode(raw)?.sequence, SEQUENCE);
    assert!(
        updated
            .get("wasm", &contract_key(LIMITER, b"k")?)?
            .is_some()
    );
    Ok(())
}

// Keep the archived channel, capability and limiter. Substitute a funded
// native account and an unused escrow recipient to cover a refused send.
#[test]
fn refused_native_transfer_stages_escrow_and_emits_a_bank_send() -> Result<()> {
    use bech32::{ToBase32 as _, Variant};
    use celestia_proto::cosmos::base::v1beta1::IntProto;
    use cosmos_sdk_ibc::transfer::{escrow_address, total_escrow_for_denom_key};
    use cosmos_sdk_store::{auth, bank as layout, tokenfactory};

    let (recorded, mut pending) = load()?;
    let mut msg = request()?;
    let token = msg.token.as_mut().context("missing transfer token")?;
    token.denom = "uosmo".into();
    let escrow = escrow_address("transfer", &msg.source_channel);
    let dest = bech32::encode("osmo", escrow.to_base32(), Variant::Bech32)?;
    let balance = |owner: &[u8]| -> Result<Vec<u8>> {
        let mut key = bank::prefix(owner)?;
        key.extend_from_slice(b"uosmo");
        Ok(key)
    };
    pending.set(
        "bank",
        balance(&bank::address(SENDER)?)?,
        b"4299408".to_vec(),
    );
    pending.remove("wasm", b"listener".to_vec());
    pending.remove("bank", balance(&escrow)?);
    pending.remove("bank", layout::denom_key(layout::SEND_ENABLED, b"uosmo"));
    pending.remove(
        tokenfactory::STORE,
        tokenfactory::before_send_hook_key("uosmo"),
    );
    pending.remove("acc", auth::account_key(&escrow));
    pending.remove("acc", auth::number_key(123));
    pending.set(
        "acc",
        auth::next_number_key(crate::SDK_VERSION).to_vec(),
        123u64.to_be_bytes().to_vec(),
    );
    let total = total_escrow_for_denom_key("uosmo");
    pending.remove("transfer", total.clone());
    let state = pending.overlay(&recorded.parent);
    let plan = Outgoing::resolve(&state, &msg)?;
    let mut events = super::super::events::Events::default();
    events.start()?;
    events.outbound(&msg, plan.action, &plan.value)?;
    let items = events.finish();
    assert_eq!(
        items.iter().map(|e| e.ty.as_str()).collect::<Vec<_>>(),
        ["coin_spent", "coin_received", "transfer"]
    );
    assert!(
        items[2]
            .attributes
            .iter()
            .any(|a| a.key == "recipient" && a.value == dest)
    );
    let result = send(&state, &header(), SENDER, plan, |hook| {
        let SendHook::RateLimit {
            debits: delta,
            limiter: addr,
            body,
        } = hook
        else {
            let mut callback = Changes::default();
            callback.set("wasm", b"listener".to_vec(), vec![1]);
            return Ok(callback);
        };
        assert_eq!(delta.get(&state, "wasm", b"listener")?, Some(vec![1]));
        assert_eq!(addr, LIMITER);
        let message: Value = serde_json::from_slice(body)?;
        assert_eq!(message["send_packet"]["packet"]["data"]["denom"], "uosmo");
        assert_eq!(
            bank::balance(&delta.overlay(&state), &dest, "uosmo")?.to_string(),
            "4299408"
        );
        assert_eq!(
            delta.get(&state, "transfer", &total)?,
            Some(
                IntProto {
                    int: "4299408".into()
                }
                .encode_to_vec()
            )
        );
        bail!("rate limited")
    });
    let err = result.err().context("expected limiter rejection")?;
    assert_eq!(err.to_string(), "rate limited");
    assert!(state.get("transfer", &total)?.is_none());
    assert!(state.get("wasm", b"listener")?.is_none());
    assert_eq!(
        bank::balance(&state, SENDER, "uosmo")?.to_string(),
        "4299408"
    );
    Ok(())
}

#[test]
fn limiter_sudo_classifies_invalid_events_but_preserves_replay_errors() -> Result<()> {
    let (recorded, mut pending) = load()?;
    let dir = install_contracts(&mut pending)?;
    let header = header();
    let mut vm = Runtime::new(dir.path(), &header)?;
    for (response, expected) in [
        (
            r#"{"ok":{"messages":[],"attributes":[],"events":[{"type":"x","attributes":[]}],"data":null}}"#,
            Some(2),
        ),
        (
            r#"{"ok":{"messages":[],"attributes":[{"key":" _private","value":"x"}],"events":[],"data":null}}"#,
            Some(2),
        ),
        ("not a contract response", None),
    ] {
        pending.set(
            "wasm",
            contract_key(LIMITER, b"r")?,
            response.as_bytes().to_vec(),
        );
        let mut changes = Changes::default();
        let mut touched = crate::replay::swaps::Activity::default();
        let state = pending.overlay(&recorded.parent);
        let mut dispatch = Dispatch::new(&state, &mut changes, &mut vm, 0, &header, &mut touched);
        let error = dispatch
            .transfer(SENDER, &request()?)
            .err()
            .context("limiter should stop the transfer")?;
        assert_eq!(super::super::rejection_code(&error), expected, "{error:#}");
        assert_eq!(changes.iter().count(), 0);
    }
    Ok(())
}
