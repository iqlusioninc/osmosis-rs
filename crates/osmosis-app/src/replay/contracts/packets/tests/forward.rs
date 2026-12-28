//! Original packet and later acknowledgement from the same classic transfer.
use super::super::forward;
use super::*;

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
        r#"{"forward":{"port":"transfer","channel":"channel-208","receiver":"abc","next":{}}}"#,
        r#"{"forward":{"port":"transfer","channel":"channel-208","receiver":"abc"},"wasm":{}}"#,
    ] {
        data.memo = memo.into();
        assert!(forward::Request::parse(&incoming, &data).is_err());
    }
    Ok(())
}
