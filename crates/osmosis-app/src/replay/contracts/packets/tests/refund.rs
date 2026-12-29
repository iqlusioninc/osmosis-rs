//! Channel 216 returned an error without requesting a local callback.
//! The rate limiter releases the reservation and ICS-20 pays the sender.

use super::*;
use crate::replay::recorded::Recording;
use cosmwasm_std::ContractResult;
use osmosis_verify::chain::{Config, Follower};
use osmosis_verify::state::State;

#[test]
fn ordinary_refund_restores_the_sender_and_releases_the_channel_quota() -> Result<()> {
    let rpc = Recording(serde_json::from_str(include_str!(
        "../../../../../../osmosis-verify/tests/fixtures/packet-refund-79267176.json"
    ))?);
    let checkpoint =
        hex::decode("6EB5FF6C3DEBC4BB0B0E38C8F3A9ADF7E6787D4D787D4D82F51B21B4A9B96744")?;
    let mut follower = Follower::for_replay(&rpc, 79_267_176, &checkpoint, Config::default())?;
    let now = Time::from_unix(1_798_400_000, 0);
    let block = follower.advance(&rpc, now)?;
    let next = follower.advance(&rpc, now)?;
    let state = State::new(&rpc, &block);
    let after = State::new(&rpc, &next);
    let tx: TxRaw = decode(&block.block().data.txs[1].0)?;
    let body: TxBody = decode(&tx.body_bytes)?;
    assert_eq!(body.messages[1].type_url, relay::ACK);
    let ack: MsgAcknowledgement = decode(&body.messages[1].value)?;
    assert!(!CheckedAck::parse(&ack.acknowledgement)?.success);
    let packet = ack.packet.context("packet")?;
    let data: Transfer = serde_json::from_slice(&packet.data)?;
    let undo: Value = serde_json::from_slice(&Limit::UndoSend.message(&packet, &data)?)?;
    let sent = &undo["undo_send"]["packet"];
    assert_eq!(sent["sequence"], 112264);
    assert_eq!(sent["source_channel"], "channel-216");
    assert_eq!(sent["destination_channel"], "channel-13");
    assert_eq!(sent["data"], serde_json::from_slice::<Value>(&packet.data)?);
    assert_eq!(sent["timeout_timestamp"], packet.timeout_timestamp);

    let contract: String =
        serde_json::from_slice(&read(&state, "params", b"rate-limited-ibc/contract")?)?;
    let key = [
        vec![3],
        bank::address(&contract)?,
        b"\x00\x04flow\x00\x03anyuosmo".to_vec(),
    ]
    .concat();
    let outflows = |store: &dyn Store| -> Result<Vec<u64>> {
        let entries: Vec<Value> =
            serde_json::from_slice(&store.get("wasm", &key)?.context("rate limits")?)?;
        entries
            .iter()
            .map(|e| Ok(e["flow"]["outflow"].as_str().context("quota")?.parse()?))
            .collect()
    };
    let mut released = outflows(&state)?;
    assert_eq!(released.len(), 4);
    for amount in &mut released {
        *amount -= 1_000_000;
    }
    assert_eq!(outflows(&after)?, released);

    let (denom, refund) =
        data.refund_tokens(&state, (&packet.source_port, &packet.source_channel))?;
    assert_eq!(denom, "uosmo");
    assert_eq!(refund.iter().count(), 5);
    for (store, key, value) in refund.iter() {
        if store == "bank" && key.starts_with(&[3]) {
            // The reverse index is present and empty for each nonzero balance.
            assert_eq!(value, Some([].as_slice()));
        } else {
            assert_eq!(
                value,
                after.get(store, key)?.as_deref(),
                "{store}/{}",
                hex::encode(key)
            );
        }
    }
    Ok(())
}

#[test]
fn only_undo_ignores_an_explicit_limiter_rejection() {
    let rejected = || ContractResult::Err("unknown reservation".into());
    assert!(Limit::UndoSend.check(rejected()).is_ok());
    assert!(Limit::Receive.check(rejected()).is_err());
    assert!(
        Limit::UndoSend
            .check(ContractResult::Err(String::new()))
            .is_err()
    );
}

// At this height a contract receives the voucher first, then sends the
// full refund to a user. Exercise the proven inputs and the two bank steps
// independently of the contract VM.
#[test]
fn live_callback_spends_the_refunded_voucher() -> Result<()> {
    use crate::replay::send;
    let rpc = Recording(serde_json::from_str(include_str!(
        "../../../../../../osmosis-verify/tests/fixtures/refund-callback-79268759.json"
    ))?);
    let checkpoint =
        hex::decode("C9F327651FA062BB61E9A2B38B9BE44CE80B63F7655D5E00ED9BD6FC020CF0B3")?;
    let mut follower = Follower::for_replay(&rpc, 79_268_759, &checkpoint, Config::default())?;
    let now = Time::from_unix(1_798_400_000, 0);
    let block = follower.advance(&rpc, now)?;
    let next = follower.advance(&rpc, now)?;
    let state = State::new(&rpc, &block);
    let after = State::new(&rpc, &next);
    let tx: TxRaw = decode(&block.block().data.txs[0].0)?;
    let body: TxBody = decode(&tx.body_bytes)?;
    assert_eq!(body.messages[1].type_url, relay::ACK);
    let ack: MsgAcknowledgement = decode(&body.messages[1].value)?;
    let packet = ack.packet.context("packet")?;
    let data: Transfer = serde_json::from_slice(&packet.data)?;
    let hook = b"channel-188::195741";
    assert_eq!(packet.sequence, 195741);
    assert_eq!(packet.source_channel, "channel-188");
    assert_eq!(read(&state, "hooks-for-ibc", hook)?, data.sender.as_bytes());
    assert!(after.get("hooks-for-ibc", hook)?.is_none());
    assert!(!refund_exhausts_callback(&state, &packet, &data, 697_476)?);
    let checked = CheckedAck::parse(&ack.acknowledgement)?;
    let body: Value = serde_json::from_slice(&checked.callback(&packet)?)?;
    let callback = &body["ibc_lifecycle_complete"]["ibc_ack"];
    assert_eq!(callback["success"], false);
    assert_eq!(callback["channel"], "channel-188");
    assert_eq!(callback["sequence"], 195741);
    assert_eq!(
        callback["ack"],
        Binary::from(ack.acknowledgement).to_base64()
    );

    let (denom, mut writes) = data
        .refund_tokens(&state, (&packet.source_port, &packet.source_channel))
        .context("refund callback sender")?;
    let contract = bank::address(&data.sender)?;
    let send = send::Send {
        from: data.sender,
        to: "osmo1xskd0v7q9f6uzm7kfrrlapyf9yadj43mxtt5xq".into(),
        coins: vec![crate::codec::Coin {
            denom: denom.clone(),
            amount: data.amount.into_bytes(),
        }],
    };
    let mut sent = Changes::default();
    let policy = crate::replay::recorded::send_policy(
        &rpc,
        &block,
        include_str!("../../../../../../osmosis-verify/tests/fixtures/bank-79268759.json"),
        &[&denom],
    )?;
    send::pay(
        &writes.overlay(&policy.overlay(&state)),
        &contract,
        &send,
        &mut sent,
    )
    .context("pay callback recipient")?;
    writes.extend(sent);
    let overlay = writes.overlay(&state);
    assert_eq!(
        bank::supply(&overlay, &denom)?,
        bank::supply(&after, &denom)?
    );
    for owner in [&send.from, &send.to] {
        assert_eq!(
            bank::balance(&overlay, owner, &denom)?,
            bank::balance(&after, owner, &denom).context("callback final balance")?
        );
    }
    Ok(())
}

#[test]
fn success_callback_matches_the_go_sudo_message_bytes() -> Result<()> {
    let packet = Packet {
        source_channel: "channel-4".into(),
        sequence: 42,
        ..Default::default()
    };
    let checked = CheckedAck::parse(relay::SUCCESS)?;
    assert_eq!(
        checked.callback(&packet)?,
        br#"{"ibc_lifecycle_complete": {"ibc_ack": {"channel": "channel-4", "sequence": 42, "ack": "eyJyZXN1bHQiOiJBUT09In0=", "success": true}}}"#
    );
    Ok(())
}
