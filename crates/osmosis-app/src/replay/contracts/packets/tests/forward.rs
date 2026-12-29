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

#[test]
fn pending_packet_binds_the_original_data_until_success() -> Result<()> {
    let (now, recv, ack) = fixture()?;
    let message: MsgRecvPacket = recv.message(relay::RECV)?;
    let incoming = message.packet.context("missing original")?;
    let msg: MsgAcknowledgement = ack.message(relay::ACK)?;
    let outgoing = msg.packet.context("missing forward")?;
    let data: Transfer = serde_json::from_slice(&incoming.data)?;
    let sent: Transfer = serde_json::from_slice(&outgoing.data)?;
    let request = forward::Request::parse(&incoming, &data)?.context("forwarding memo")?;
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
    request.remember(
        &recv,
        &mut pending,
        &incoming,
        &data.sender,
        outgoing.sequence,
    )?;
    recv.check(&pending)?;
    // The authenticated receipt is present during forwarding. Its ack is deferred.
    assert_eq!(ack.before[1].2.as_deref(), Some("01"));
    assert!(ack.before[2].2.is_none());
    let mut writes = Changes::default();
    forward::settle(
        &ack,
        &mut writes,
        &outgoing,
        Some(&msg.acknowledgement),
        false,
    )?;
    ack.check(&writes)?;
    Ok(())
}

#[test]
fn pending_packet_rejects_errors_and_competing_handlers() -> Result<()> {
    let (_, recv, ack) = fixture()?;
    let msg: MsgAcknowledgement = ack.message(relay::ACK)?;
    let outgoing = msg.packet.context("missing forward")?;
    let mut writes = Changes::default();
    for (receipt, callback) in [(None, false), (Some(msg.acknowledgement.as_slice()), true)] {
        assert!(forward::settle(&ack, &mut writes, &outgoing, receipt, callback).is_err());
        assert_eq!(writes.iter().count(), 0);
    }
    let message: MsgRecvPacket = recv.message(relay::RECV)?;
    let incoming = message.packet.context("missing original")?;
    let mut data: Transfer = serde_json::from_slice(&incoming.data)?;
    for memo in [
        r#"{"forward":{"port":"transfer","channel":"channel-100","receiver":"abc"}}"#,
        r#"{"forward":{"port":"transfer","channel":"channel-208","receiver":"abc","next":"bad"}}"#,
        r#"{"forward":{"port":"transfer","channel":"channel-208","receiver":"abc"},"wasm":{}}"#,
    ] {
        data.memo = memo.into();
        assert!(forward::Request::parse(&incoming, &data).is_err());
    }
    Ok(())
}

fn outgoing(fields: &str) -> Result<MsgTransfer> {
    let (_, recv, _) = fixture()?;
    let message: MsgRecvPacket = recv.message(relay::RECV)?;
    let incoming = message.packet.context("missing original")?;
    let mut data: Transfer = serde_json::from_slice(&incoming.data)?;
    data.memo =
        r#"{"forward":{"port":"transfer","channel":"channel-208","receiver":"abc",FIELDS}}"#
            .replace("FIELDS", fields);
    let request = forward::Request::parse(&incoming, &data)?.context("forwarding memo")?;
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
