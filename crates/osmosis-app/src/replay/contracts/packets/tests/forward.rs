//! Original packet and later acknowledgement from the same classic transfer.
use super::super::forward;
use super::*;
use celestia_proto::{
    ibc::applications::transfer::v1::MsgTransfer, packetforward::v1::InFlightPacket,
};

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

#[test]
fn distinct_channel_refund_restores_the_original_escrow() -> Result<()> {
    use cosmos_sdk_ibc::{forward as pfm, host, packet};
    use cosmos_sdk_types::address::bech32::Codec;

    // Move native escrow or restore vouchers previously burned on send.
    for full_path in ["uosmo", "transfer/channel-8/uatom"] {
        let (base, seed, packet, data, denom) = synthetic_cross_channel(full_path, true)?;
        let state = seed.overlay(&base);
        let source =
            Codec::Auth("osmo").encode(&transfer::escrow_address("transfer", "channel-8"))?;
        let target =
            Codec::Auth("osmo").encode(&transfer::escrow_address("transfer", "channel-9"))?;
        let initial = if full_path == "uosmo" {
            amount(b"10")?
        } else {
            amount(b"0")?
        };
        assert_eq!(bank::supply(&state, &denom)?, initial);
        assert_eq!(bank::balance(&state, &source, &denom)?, initial);
        assert!(bank::balance(&state, &target, &denom)?.is_zero());
        let checked = CheckedAck::parse(br#"{"error":"denied"}"#)?;
        let mut writes = Changes::default();
        assert!(forward::settle(
            &state,
            &mut writes,
            &packet,
            &data,
            &checked,
            false
        )?);
        let after = writes.overlay(&state);
        assert!(bank::balance(&after, &source, &denom)?.is_zero());
        assert_eq!(bank::balance(&after, &target, &denom)?, amount(b"10")?);
        assert_eq!(bank::supply(&after, &denom)?, amount(b"10")?);
        let total = transfer::total_escrow_for_denom_key(&denom);
        assert_eq!(
            cosmos_sdk_coins::escrow::canonical_total(after.get("transfer", &total)?.as_deref())?,
            amount(b"10")?
        );
        let pending = pfm::refund_packet_key("channel-8", "transfer", packet.sequence);
        assert!(after.get(pfm::STORE_KEY, &pending)?.is_none());
        let ack = host::packet_acknowledgement_key("transfer", "channel-9", 7);
        assert_eq!(
            after.get("ibc", &ack)?,
            Some(packet::commit_acknowledgement(&checked.wire).to_vec())
        );
    }
    Ok(())
}

#[test]
fn pending_nonrefundable_acknowledgement_fails_closed() -> Result<()> {
    use cosmos_sdk_ibc::{forward as pfm, host};

    let (_, _, state) = fixture()?;
    let message: MsgAcknowledgement = state.message(relay::ACK)?;
    let packet = message.packet.context("missing forward")?;
    let data = Transfer::decode(&packet.data)?;
    let key = pfm::refund_packet_key(&packet.source_channel, &packet.source_port, packet.sequence);
    let mut entries = state.before.clone();
    let record = entries
        .iter_mut()
        .find(|(store, encoded_key, _)| {
            store == pfm::STORE_KEY && encoded_key == &hex::encode(&key)
        })
        .context("missing synthetic in-flight record")?;
    let raw = hex::decode(record.2.as_deref().context("missing record bytes")?)?;
    let mut pending: InFlightPacket = decode(&raw)?;
    pending.nonrefundable = true;
    record.2 = Some(hex::encode(pending.encode_to_vec()));
    let synthetic = Case {
        height: state.height,
        time: state.time,
        transaction: state.transaction.clone(),
        before: entries,
        expected: Vec::new(),
    };
    let mut writes = Changes::default();
    let checked = CheckedAck::parse(br#"{"error":"denied"}"#)?;
    assert!(forward::settle(&synthetic, &mut writes, &packet, &data, &checked, false).is_err());
    assert_eq!(writes.iter().count(), 0);
    let receipt = host::packet_receipt_key(
        "transfer",
        &pending.refund_channel_id,
        pending.refund_sequence,
    );
    assert!(synthetic.get("ibc", &receipt)?.is_some());
    Ok(())
}

fn original_channel(state: celestia_proto::ibc::core::channel::v1::State) -> Vec<u8> {
    celestia_proto::ibc::core::channel::v1::Channel {
        state: state as i32,
        ..Default::default()
    }
    .encode_to_vec()
}

#[test]
fn pending_refund_requires_the_stored_channel_capability() -> Result<()> {
    use cosmos_sdk_capability as capability;
    let (base, seed, packet, data, _) = synthetic_cross_channel("transfer/channel-9/uatom", true)?;
    let state = seed.overlay(&base);
    let checked = CheckedAck::parse(relay::SUCCESS)?;
    let mut writes = Changes::default();
    // Pending owner changes invalidate the index hint and force a proof lookup.
    writes.remove(capability::STORE_KEY, capability::owners_key(1));
    let error = forward::settle(&state, &mut writes, &packet, &data, &checked, false)
        .err()
        .context("accepted missing channel ownership")?;
    assert_eq!(
        error.to_string(),
        "transfer and IBC channel capability missing or outside replay limit"
    );
    assert_eq!(writes.iter().count(), 1);
    Ok(())
}

#[test]
fn only_writable_refund_channels_receive_an_acknowledgement() -> Result<()> {
    use celestia_proto::ibc::core::channel::v1::State;
    use cosmos_sdk_ibc::{forward as pfm, host, packet};
    let (base, seed, packet, data, _) = synthetic_cross_channel("transfer/channel-9/uatom", true)?;
    let state = seed.overlay(&base);
    let checked = CheckedAck::parse(relay::SUCCESS)?;
    let key = host::channel_key("transfer", "channel-9");
    let ack = host::packet_acknowledgement_key("transfer", "channel-9", 7);
    let pending = pfm::refund_packet_key("channel-8", "transfer", packet.sequence);
    for status in [
        State::Open,
        State::Flushing,
        State::Flushcomplete,
        State::Closed,
    ] {
        let mut writes = Changes::default();
        writes.set("ibc", key.clone(), original_channel(status));
        let result = forward::settle(&state, &mut writes, &packet, &data, &checked, false);
        let after = writes.overlay(&state);
        if status == State::Closed {
            let error = result.err().context("accepted closed channel")?;
            assert_eq!(
                error.to_string(),
                "original channel cannot accept acknowledgements"
            );
            assert!(after.get("ibc", &ack)?.is_none());
            assert!(after.get(pfm::STORE_KEY, &pending)?.is_some());
        } else {
            assert!(result?);
            assert_eq!(
                after.get("ibc", &ack)?,
                Some(packet::commit_acknowledgement(relay::SUCCESS).to_vec())
            );
            assert!(after.get(pfm::STORE_KEY, &pending)?.is_none());
        }
    }
    Ok(())
}

struct SyntheticStore {
    entries: std::collections::BTreeMap<(String, Vec<u8>), Vec<u8>>,
    channel_capability: String,
}

impl SyntheticStore {
    fn new(channel_capability: String) -> Self {
        Self {
            entries: std::collections::BTreeMap::new(),
            channel_capability,
        }
    }

    fn set(&mut self, store: &str, key: impl AsRef<[u8]>, value: Vec<u8>) {
        self.entries
            .insert((store.to_owned(), key.as_ref().to_vec()), value);
    }
}

impl Store for SyntheticStore {
    fn get(&self, store: &str, key: &[u8]) -> Result<Option<Vec<u8>>> {
        Ok(self.entries.get(&(store.to_owned(), key.to_vec())).cloned())
    }

    fn transfer_capability_hint(&self, name: &str) -> Result<Option<u64>> {
        Ok((name == self.channel_capability).then_some(1))
    }
}

fn synthetic_cross_channel(
    full_path: &str,
    escrow_total: bool,
) -> Result<(SyntheticStore, Changes, Packet, Transfer, String)> {
    use celestia_proto::capability::v1::{CapabilityOwners, Owner};
    use cosmos_sdk_capability as capability;
    use cosmos_sdk_ibc::{forward as pfm, host, transfer::voucher::Voucher};

    let channel = "channel-9";
    let path = host::channel_capability_path("transfer", channel);
    let mut store = SyntheticStore::new(path.clone());
    store.set(
        "ibc",
        host::channel_key("transfer", channel),
        original_channel(celestia_proto::ibc::core::channel::v1::State::Open),
    );
    store.set(
        capability::STORE_KEY,
        capability::KEY_INDEX,
        capability::index_to_key(2).to_vec(),
    );
    let owner_key = capability::owners_key(1);
    store.set(
        capability::STORE_KEY,
        owner_key,
        CapabilityOwners {
            owners: ["ibc", "transfer"]
                .map(|module| Owner {
                    module: module.to_owned(),
                    name: path.clone(),
                })
                .into(),
        }
        .encode_to_vec(),
    );

    let path = crate::IBC_HOST.parse_denom(full_path);
    let denom = if path.path.is_empty() {
        path.base.to_owned()
    } else {
        let voucher = Voucher::new(crate::IBC_HOST, path.path, path.base.as_bytes())
            .context("construct synthetic voucher")?;
        store.set(
            "transfer",
            crate::IBC_HOST.denom_key(voucher.hash()),
            voucher.trace_bytes(),
        );
        voucher.denom().to_owned()
    };

    let packet = Packet {
        sequence: 42,
        source_port: "transfer".into(),
        source_channel: "channel-8".into(),
        destination_port: "transfer".into(),
        destination_channel: "channel-80".into(),
        data: Vec::new(),
        ..Default::default()
    };
    let data = Transfer {
        denom: full_path.into(),
        amount: "10".into(),
        sender: "osmo1sender".into(),
        receiver: "osmo1forward".into(),
        memo: String::new(),
    };
    let pending = InFlightPacket {
        original_sender_address: "osmo1original".into(),
        refund_channel_id: channel.into(),
        refund_port_id: "transfer".into(),
        packet_src_channel_id: "channel-3".into(),
        packet_src_port_id: "transfer".into(),
        packet_timeout_timestamp: 100,
        packet_timeout_height: "0-100".into(),
        packet_data: br#"{"denom":"uatom","amount":"10"}"#.to_vec(),
        refund_sequence: 7,
        retries_remaining: 0,
        timeout: 100,
        nonrefundable: false,
    };
    store.set(
        pfm::STORE_KEY,
        pfm::refund_packet_key("channel-8", "transfer", packet.sequence),
        pending.encode_to_vec(),
    );
    store.set(
        "ibc",
        host::packet_receipt_key("transfer", channel, pending.refund_sequence),
        vec![1],
    );

    let value = amount(data.amount.as_bytes())?;
    let module = bank::module("transfer");
    let source = transfer::escrow_address("transfer", "channel-8");
    let mut seed = Changes::default();
    if full_path == "transfer/channel-8/uatom" {
        // The send burned the voucher, leaving no outstanding supply.
        return Ok((store, seed, packet, data, denom));
    }
    bank::mint(&store, &mut seed, &module, &denom, &value)?;
    bank::transfer(&store, &mut seed, &module, &source, &denom, &value)?;
    if escrow_total {
        crate::replay::ibc::transfer::adjust_escrow(&store, &mut seed, &denom, &value)?;
    }
    Ok((store, seed, packet, data, denom))
}

#[test]
fn distinct_channel_burn_settlement_updates_escrow_supply_and_original_ack() -> Result<()> {
    use cosmos_sdk_ibc::{forward as pfm, host, packet};
    use cosmos_sdk_types::address::bech32::Codec;

    let (base, seed, packet, data, denom) =
        synthetic_cross_channel("transfer/channel-9/uatom", true)?;
    let state = seed.overlay(&base);
    let pending_key =
        pfm::refund_packet_key(&packet.source_channel, &packet.source_port, packet.sequence);
    let source = Codec::Auth("osmo").encode(&transfer::escrow_address("transfer", "channel-8"))?;
    let module = Codec::Auth("osmo").encode(&bank::module("transfer"))?;
    assert_eq!(bank::balance(&state, &source, &denom)?, amount(b"10")?);
    assert_eq!(bank::supply(&state, &denom)?, amount(b"10")?);

    let checked = CheckedAck::parse(br#"{"error":"denied"}"#)?;
    let mut writes = Changes::default();
    assert!(forward::settle(
        &state,
        &mut writes,
        &packet,
        &data,
        &checked,
        false
    )?);
    let after = writes.overlay(&state);
    assert!(after.get(pfm::STORE_KEY, &pending_key)?.is_none());
    assert_eq!(bank::balance(&after, &source, &denom)?, amount(b"0")?);
    assert_eq!(bank::balance(&after, &module, &denom)?, amount(b"0")?);
    assert_eq!(bank::supply(&after, &denom)?, amount(b"0")?);
    let total = transfer::total_escrow_for_denom_key(&denom);
    assert_eq!(
        cosmos_sdk_coins::escrow::canonical_total(after.get("transfer", &total)?.as_deref())?,
        amount(b"0")?
    );
    let ack_key = host::packet_acknowledgement_key("transfer", "channel-9", 7);
    let error_ack = acknowledgement::Response::Error(b"denied").acknowledgement(crate::IBC_HOST);
    assert_eq!(
        after.get("ibc", &ack_key)?,
        Some(packet::commit_acknowledgement(&error_ack).to_vec())
    );
    Ok(())
}

#[test]
fn distinct_channel_burn_partial_failure_discards_all_settlement_writes() -> Result<()> {
    use cosmos_sdk_ibc::{forward as pfm, host};
    use cosmos_sdk_types::address::bech32::Codec;

    // The synthetic source balance and supply are valid, but the escrow total
    // record is absent. Burn succeeds in the refund's private cache, then its
    // total-escrow decrement fails. Settlement must publish none of that cache.
    let (base, seed, packet, data, denom) =
        synthetic_cross_channel("transfer/channel-9/uatom", false)?;
    let state = seed.overlay(&base);
    let pending_key =
        pfm::refund_packet_key(&packet.source_channel, &packet.source_port, packet.sequence);
    let source = Codec::Auth("osmo").encode(&transfer::escrow_address("transfer", "channel-8"))?;
    let module = Codec::Auth("osmo").encode(&bank::module("transfer"))?;
    let supply_before = bank::supply(&state, &denom)?;
    let balance_before = bank::balance(&state, &source, &denom)?;
    let checked = CheckedAck::parse(br#"{"error":"denied"}"#)?;
    let mut writes = Changes::default();
    let error = forward::settle(&state, &mut writes, &packet, &data, &checked, false)
        .err()
        .context("accepted missing total escrow")?;
    assert_eq!(error.to_string(), "insufficient total escrow");
    assert_eq!(writes.iter().count(), 0);
    assert_eq!(bank::supply(&state, &denom)?, supply_before);
    assert_eq!(bank::balance(&state, &source, &denom)?, balance_before);
    assert_eq!(bank::balance(&state, &module, &denom)?, amount(b"0")?);
    assert!(state.get(pfm::STORE_KEY, &pending_key)?.is_some());
    assert!(
        state
            .get(
                "ibc",
                &host::packet_acknowledgement_key("transfer", "channel-9", 7)
            )?
            .is_none()
    );
    Ok(())
}
