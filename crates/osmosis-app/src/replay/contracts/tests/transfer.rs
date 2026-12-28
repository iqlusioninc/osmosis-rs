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
use crate::{bank, replay::ibc::transfer::send, wasm::Runtime};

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
    let recorded = serde_json::from_str(include_str!(
        "../../../../tests/fixtures/return-79255111.json"
    ))?;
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
        header().time,
        SENDER,
        &request()?,
        |delta, addr, msg| {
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
        let result = send(&state, header().time, SENDER, &msg, |_, _, _| {
            invoked = true;
            Ok(Changes::default())
        });
        assert!(result.is_err_and(|e| e.to_string().contains("timeout")));
        assert!(!invoked);
    }
    msg.timeout_height = Some(Height {
        revision_number: 4,
        revision_height: 34_526_409,
    });
    let mut invoked = false;
    let (writes, packet, _) = send(&state, header().time, SENDER, &msg, |_, addr, body| {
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
    })?;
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
            header().time,
            SENDER,
            &msg,
            |_, _, _| {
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
    let (recorded, mut pending) = load()?;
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

    let msg = request()?;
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
    let data = dispatch.respond(SENDER, Changes::default(), response, 0)?;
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
