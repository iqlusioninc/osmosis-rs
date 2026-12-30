//! Original packet and later acknowledgement from the same classic transfer.
use super::super::forward;
use super::*;
use celestia_proto::ibc::applications::transfer::v1::MsgTransfer;

#[derive(Deserialize)]
struct Recorded {
    time_ns: i64,
    incoming: String,
    ack: String,
    before: Entries,
    pending: Entries,
    after: Entries,
}

fn fixture() -> Result<(i128, Case, Case)> {
    let record: Recorded = serde_json::from_str(include_str!(
        "../../../../../tests/fixtures/forward-79257957.json"
    ))?;
    let recv = Case {
        height: 79_257_957,
        time: (0, 0),
        transaction: record.incoming,
        before: record.before,
        expected: vec![record.pending[0].clone()],
    };
    let ack = Case {
        height: 79_257_963,
        time: (0, 0),
        transaction: record.ack,
        before: record.pending,
        expected: vec![record.after[0].clone(), record.after[2].clone()],
    };
    Ok((i128::from(record.time_ns), recv, ack))
}

// Row two of the SDK's Osmosis forward comparison uses the real
// OnRecvPacket acknowledgement from ibc-go v8.8.0 with middleware v8.2.0.
#[test]
fn rejected_route_commits_the_osmosis_error_without_token_writes() -> Result<()> {
    let route = "4f52463aa32cdb60e9d6fa1d6ae34438d5e310388d0321d22300dfc91d788d80";
    let limiter = "7c0763ca3a4b187b2f891d92a701df1296cb484d63b25db715bbc018c7b2b5c3";
    check_rejected_route("pfm".into(), route)?;
    // ValidateReceiverAddress counts Go bytes before rate-limit execution.
    check_rejected_route("é".repeat(2047) + "x", route)?;
    check_rejected_route("é".repeat(2048), limiter)
}

fn check_rejected_route(receiver: String, commitment: &str) -> Result<()> {
    use cosmos_sdk_ibc::host;
    let state = Case {
        height: 79_257_957,
        time: (1_798_400_000, 0),
        transaction: String::new(),
        // Neither route reaches the transfer keeper. The outer rejection
        // also happens before a rate-limit contract lookup.
        before: if receiver.len() < 4096 {
            vec![(
                "params".into(),
                hex::encode(b"rate-limited-ibc/contract"),
                Some(hex::encode(br#""""#)),
            )]
        } else {
            vec![]
        },
        expected: Vec::new(),
    };
    let data = Transfer {
        denom: "uatom".into(),
        amount: "1".into(),
        sender: "remote".into(),
        receiver,
        memo: r#"{"forward":{"receiver":"alice","port":"","channel":"","next":null}}"#.into(),
    };
    let packet = Packet {
        sequence: 1,
        source_port: "transfer".into(),
        source_channel: "channel-0".into(),
        destination_port: "transfer".into(),
        destination_channel: "channel-1".into(),
        data: serde_json::to_vec(&data)?,
        ..Default::default()
    };
    let header = state.header();
    let dir = tempfile::tempdir()?;
    let mut vm = crate::wasm::Runtime::new(dir.path(), &header)?;
    let mut cache = ReceiveCache::default();
    let mut dispatcher = Dispatch::new(
        &state,
        &mut cache.changes,
        &mut vm,
        0,
        &header,
        &mut cache.touched,
    );
    let ack = dispatcher.receive_transfer(&packet)?;
    // Rate-limit writes live in the application cache. Only the channel
    // receipt survives outside it when the middleware rejects the route.
    cache.changes.set("wasm", vec![3], vec![4]);
    let channel = &packet.destination_channel;
    let receipt = host::packet_receipt_key("transfer", channel, packet.sequence);
    let key = host::packet_acknowledgement_key("transfer", channel, packet.sequence);
    let mut writes = Changes::default();
    writes.set("ibc", receipt.clone(), vec![1]);
    cache.finish(ack, &packet, &mut writes, &mut swaps::Activity::default());
    assert_eq!(writes.iter().count(), 2);
    assert_eq!(writes.get(&state, "ibc", &receipt)?, Some(vec![1]));
    assert_eq!(
        writes.get(&state, "ibc", &key)?,
        Some(hex::decode(commitment)?)
    );
    Ok(())
}

#[test]
fn pending_packet_binds_the_original_data_until_success() -> Result<()> {
    let (now, recv, ack) = fixture()?;
    let message: MsgRecvPacket = recv.message(relay::RECV)?;
    let incoming = message.packet.context("missing original")?;
    let msg: MsgAcknowledgement = ack.message(relay::ACK)?;
    let outgoing = msg.packet.context("missing forward")?;
    let data = Transfer::decode(&incoming.data)?;
    let sent = Transfer::decode(&outgoing.data)?;
    let forward::Decision::Forward(request) = forward::Decision::parse(&incoming, &data)? else {
        bail!("expected a forwarding memo");
    };
    let transfer = request.transfer(&data, "ibc/local", now)?;
    assert_eq!(transfer.source_port, outgoing.source_port);
    assert_eq!(transfer.source_channel, outgoing.source_channel);
    assert_eq!(transfer.sender, sent.sender);
    assert_eq!(transfer.receiver, sent.receiver);
    assert_eq!(transfer.timeout_timestamp, outgoing.timeout_timestamp);
    assert_eq!(transfer.timeout_height, outgoing.timeout_height);
    assert_eq!(transfer.memo, sent.memo);
    assert_eq!(transfer.token.context("missing token")?.amount, sent.amount);
    let mut pending = Changes::default();
    let send = |changes: &mut Changes| {
        request.metadata.send_then_record(
            changes,
            |_| Ok(outgoing.sequence),
            |changes, key| request.remember(&recv, changes, &incoming, &data.sender, key),
        )
    };
    send(&mut pending)?;
    // A second message in the same transaction sees the staged key.
    let error = send(&mut pending)
        .err()
        .context("accepted a duplicate pending forward")?;
    assert_eq!(error.to_string(), "duplicate pending forward");
    recv.check(&pending)?;
    // The authenticated receipt is present during forwarding. Its ack is deferred.
    assert_eq!(ack.before[1].2.as_deref(), Some("01"));
    assert!(ack.before[2].2.is_none());
    let mut writes = Changes::default();
    forward::settle(
        &ack,
        &mut writes,
        &outgoing,
        &sent,
        &CheckedAck::parse(&msg.acknowledgement)?,
        false,
    )?;
    ack.check(&writes)?;
    Ok(())
}

// The original acknowledgement succeeded. Apply an error to its signed
// pre-state to exercise the alternative branch of the v8 keeper.
#[test]
fn failed_return_restores_the_burned_voucher_to_escrow() -> Result<()> {
    use crate::replay::recorded::Recording;
    use cosmos_sdk_ibc::{forward as pfm, host, packet};
    use cosmos_sdk_types::address::bech32::Codec;
    use osmosis_verify::chain::{Config, Follower};

    let rpc = Recording(serde_json::from_str(include_str!(
        "../../../../../../osmosis-verify/tests/fixtures/forward-escrow-79257962.json"
    ))?);
    let hash = hex::decode("C9237B9E1592293A8586598A7A53042D479FFE2C1B40BFC636C8D3A0E76155AD")?;
    let mut follower = Follower::new(&rpc, 79_257_962, &hash, Config::default())?;
    let verified = follower.advance(&rpc, Time::from_unix(1_798_400_000, 0))?;
    let state = osmosis_verify::state::State::new(&rpc, &verified);
    let (_, _, case) = fixture()?;
    let msg: MsgAcknowledgement = case.message(relay::ACK)?;
    let outgoing = msg.packet.context("missing forward")?;
    let denom = transfer::ibc_denom("transfer/channel-208", "arb-wei");
    let escrow =
        Codec::Auth("osmo").encode(&transfer::escrow_address("transfer", "channel-208"))?;
    assert!(bank::balance(&state, &escrow, &denom)?.is_zero());
    assert_eq!(
        bank::supply(&state, &denom)?.to_string(),
        "43042396867005542271033"
    );

    let error = br#"{"error":"denied"}"#;
    let mut writes = Changes::default();
    let sent = Transfer::decode(&outgoing.data)?;
    let checked = CheckedAck::parse(error)?;
    assert!(forward::settle(
        &state,
        &mut writes,
        &outgoing,
        &sent,
        &checked,
        false
    )?);
    let after = writes.overlay(&state);
    assert_eq!(
        bank::balance(&after, &escrow, &denom)?.to_string(),
        "131949719434271261823"
    );
    assert_eq!(
        bank::supply(&after, &denom)?.to_string(),
        "43174346586439813532856"
    );
    let total = after.get("transfer", &transfer::total_escrow_for_denom_key(&denom))?;
    assert_eq!(
        cosmos_sdk_coins::escrow::canonical_total(total.as_deref())?.to_string(),
        "131949719434271261823"
    );
    let pending = pfm::refund_packet_key("channel-208", "transfer", 1_744_671);
    assert!(after.get(pfm::STORE_KEY, &pending)?.is_none());
    let ack = host::packet_acknowledgement_key("transfer", "channel-208", 2_502_698);
    assert_eq!(
        after.get("ibc", &ack)?,
        Some(packet::commit_acknowledgement(error).to_vec())
    );
    // The relay filters duplicates. The middleware also observes a deletion
    // made earlier in the transaction and cannot apply the refund twice.
    let count = writes.iter().count();
    assert!(!forward::settle(
        &state,
        &mut writes,
        &outgoing,
        &sent,
        &checked,
        false
    )?);
    assert_eq!(writes.iter().count(), count);
    assert_eq!(
        bank::supply(&writes.overlay(&state), &denom)?.to_string(),
        "43174346586439813532856"
    );
    Ok(())
}

#[test]
fn pending_packet_rejects_errors_and_competing_handlers() -> Result<()> {
    let (_, recv, ack) = fixture()?;
    let msg: MsgAcknowledgement = ack.message(relay::ACK)?;
    let outgoing = msg.packet.context("missing forward")?;
    let mut writes = Changes::default();
    // This fixture proves only the receipt, with no bank proofs. A failed
    // packet must stop before writing either a refund or an acknowledgement.
    let sent = Transfer::decode(&outgoing.data)?;
    let rejected = CheckedAck::parse(br#"{"error":"denied"}"#)?;
    let accepted = CheckedAck::parse(&msg.acknowledgement)?;
    for (receipt, callback) in [(&rejected, false), (&accepted, true)] {
        assert!(forward::settle(&ack, &mut writes, &outgoing, &sent, receipt, callback).is_err());
        assert_eq!(writes.iter().count(), 0);
    }
    let message: MsgRecvPacket = recv.message(relay::RECV)?;
    let incoming = message.packet.context("missing original")?;
    let mut data = Transfer::decode(&incoming.data)?;
    for memo in [
        r#"{"forward":{"port":"transfer","channel":"channel-100","receiver":"abc"}}"#,
        r#"{"forward":{"port":"transfer","channel":"channel-208","receiver":"abc"},"wasm":{}}"#,
    ] {
        data.memo = memo.into();
        assert!(forward::Decision::parse(&incoming, &data).is_err());
    }
    Ok(())
}

// A typed route keeps the next-hop marshal error for the send step.
#[test]
fn invalid_next_memo_is_reported_when_building_the_forward() -> Result<()> {
    let (_, recv, _) = fixture()?;
    let message: MsgRecvPacket = recv.message(relay::RECV)?;
    let incoming = message.packet.context("missing original")?;
    let mut data = Transfer::decode(&incoming.data)?;
    data.memo =
        r#"{"forward":{"port":"transfer","channel":"channel-208","receiver":"abc","next":"bad"}}"#
            .into();
    let forward::Decision::Forward(request) = forward::Decision::parse(&incoming, &data)? else {
        bail!("expected a forwarding route");
    };
    let error = request
        .transfer(&data, "ibc/local", 123)
        .err()
        .context("unexpectedly built a forward")?;
    assert!(error.to_string().contains("MarshalJSON"));
    Ok(())
}

fn outgoing(fields: &str) -> Result<MsgTransfer> {
    let (_, recv, _) = fixture()?;
    let message: MsgRecvPacket = recv.message(relay::RECV)?;
    let incoming = message.packet.context("missing original")?;
    let mut data = Transfer::decode(&incoming.data)?;
    data.memo =
        r#"{"forward":{"port":"transfer","channel":"channel-208","receiver":"abc",FIELDS}}"#
            .replace("FIELDS", fields);
    let forward::Decision::Forward(request) = forward::Decision::parse(&incoming, &data)? else {
        bail!("expected a forwarding memo");
    };
    request.transfer(&data, "ibc/local", 123)
}

#[test]
fn next_memo_uses_middleware_order_and_primitive_rules() -> Result<()> {
    for (fields, expected) in [
        (r#""next":{}"#, "{}"),
        (r#""next":null"#, ""),
        (r#""next":false"#, "false"),
        (r#""next": [1.50, 2]"#, "[1.50,2]"),
        (
            r#""next":"{ \"z\": 1.50, \"a\": true }""#,
            r#"{"z":1.50,"a":true}"#,
        ),
        (
            r#""next":{"a":0,"y":[{"z":1.0,"x":"<>&"}],"a":-0.0}"#,
            r#"{"y":[{"z":1,"x":"\u003c\u003e\u0026"}],"a":-0}"#,
        ),
    ] {
        assert_eq!(outgoing(fields)?.memo, expected, "{fields}");
    }
    Ok(())
}

#[test]
fn forwarding_timeouts_use_go_duration_decoding() -> Result<()> {
    for (timeout, expected) in [
        ("1.9", 1_u64),
        ("1e6", 1_000_000),
        (r#""2m30s""#, 150_000_000_000),
        (r#""1.5ms""#, 1_500_000),
        ("-2", 600_000_000_000),
        ("9007199254740992", 1_u64 << 53),
        (r#""3000h""#, 10_800_000_000_000_000),
    ] {
        let tx = outgoing(&format!(r#""timeout":{timeout}"#))?;
        assert_eq!(tx.timeout_timestamp, 123 + expected, "{timeout}");
    }
    for fields in [
        r#""timeout":"10""#,
        r#""timeout":1e400"#,
        r#""timeout":1e21"#,
        r#""timeout":9007199254740993"#,
        r#""timeout":null"#,
        r#""retries":256"#,
        r#""retries":2.0"#,
        r#""port":"transfer""#,
        r#""next":{},"next":{}"#,
        r#""next":{"ignored":1e400,"ignored":1}"#,
        r#""unrecognized":true"#,
    ] {
        assert!(outgoing(fields).is_err(), "{fields}");
    }
    Ok(())
}
