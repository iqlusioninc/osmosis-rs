//! Same-channel voucher forwards through packet-forward middleware v8.2.0.
//! An incoming receipt and a successful outgoing acknowledgement are
//! separate transitions. Only the latter completes the original packet.

use anyhow::{Context as _, Result, ensure};
use bech32::{ToBase32 as _, Variant};
use celestia_proto::{
    cosmos::base::v1beta1::Coin,
    ibc::{applications::transfer::v1::MsgTransfer, core::channel::v1::Packet},
    packetforward::v1::InFlightPacket,
};
use cosmos_sdk_ibc::{forward as pfm, host, transfer::PORT_ID};
use osmosis_state::{Changes, Store};
use prost::Message;
use serde::Deserialize;

use super::{Transfer, amount, decode, relay};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Memo {
    forward: Route,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Route {
    port: String,
    channel: String,
    receiver: String,
    #[serde(default)]
    timeout: i64,
    retries: Option<u8>,
    // v8 removes one level of JSON quoting for string next memos.
    // Ordered object re-encoding needs a separate implementation.
    #[serde(default)]
    next: String,
}

pub(super) struct Request {
    route: Route,
    pub(super) account: String,
    timeout_ns: i64,
    retries: u8,
}

impl Request {
    pub(super) fn parse(packet: &Packet, data: &Transfer) -> Result<Option<Self>> {
        if data.memo.is_empty() {
            return Ok(None);
        }
        let keys: std::collections::BTreeMap<String, serde::de::IgnoredAny> =
            serde_json::from_str(&data.memo)?;
        if !keys.contains_key("forward") {
            return Ok(None);
        }
        let Memo { forward: route } = serde_json::from_str(&data.memo)?;
        ensure!(
            route.port == PORT_ID && route.channel == packet.destination_channel,
            "unsupported forwarding path"
        );
        ensure!(!route.receiver.is_empty(), "missing forward receiver");
        // v8 decodes numeric durations via float64. Stay in the range
        // where integers have an exact representation in that format.
        ensure!(
            route.timeout.unsigned_abs() <= 1_u64 << 53,
            "inexact forwarding duration"
        );
        let (timeout_ns, retries) = pfm::timeout_and_retries(
            route.timeout,
            route.retries,
            pfm::DEFAULT_FORWARD_TIMEOUT_NS,
            0,
        );
        let bytes = pfm::receiver_address(
            packet.destination_channel.as_bytes(),
            data.sender.as_bytes(),
        );
        let account = bech32::encode("osmo", bytes.to_base32(), Variant::Bech32)?;
        Ok(Some(Self {
            route,
            account,
            timeout_ns,
            retries,
        }))
    }

    pub(super) fn transfer(
        &self,
        data: &Transfer,
        denom: &str,
        now_ns: i128,
    ) -> Result<MsgTransfer> {
        let value = amount(data.amount.as_bytes())?;
        ensure!(value.is_positive(), "empty forwarded transfer");
        Ok(MsgTransfer {
            source_port: self.route.port.clone(),
            source_channel: self.route.channel.clone(),
            token: Some(Coin {
                denom: denom.to_owned(),
                amount: value.to_string(),
            }),
            sender: self.account.clone(),
            receiver: self.route.receiver.clone(),
            timeout_timestamp: pfm::timeout_timestamp(now_ns, self.timeout_ns),
            timeout_height: Some(Default::default()),
            memo: self.route.next.clone(),
        })
    }

    pub(super) fn remember(
        &self,
        store: &impl Store,
        changes: &mut Changes,
        packet: &Packet,
        sender: &str,
        sequence: u64,
    ) -> Result<()> {
        let key = pfm::refund_packet_key(&self.route.channel, &self.route.port, sequence);
        ensure!(
            store.get(pfm::STORE_KEY, &key)?.is_none(),
            "duplicate pending forward"
        );
        let height = packet.timeout_height.unwrap_or_default();
        let record = InFlightPacket {
            original_sender_address: sender.to_owned(),
            refund_channel_id: packet.destination_channel.clone(),
            refund_port_id: packet.destination_port.clone(),
            packet_src_channel_id: packet.source_channel.clone(),
            packet_src_port_id: packet.source_port.clone(),
            packet_timeout_timestamp: packet.timeout_timestamp,
            packet_timeout_height: format!("{}-{}", height.revision_number, height.revision_height),
            packet_data: packet.data.clone(),
            refund_sequence: packet.sequence,
            retries_remaining: i32::from(self.retries),
            timeout: u64::try_from(self.timeout_ns)?,
            nonrefundable: false,
        };
        changes.set(pfm::STORE_KEY, key, record.encode_to_vec());
        Ok(())
    }
}

// Called only after verifying the outgoing packet commitment and the
// counterparty's acknowledgement. A failed forward needs the refund path.
pub(super) fn settle(
    store: &impl Store,
    changes: &mut Changes,
    packet: &Packet,
    ack: Option<&[u8]>,
    callback: bool,
) -> Result<()> {
    let key = pfm::refund_packet_key(&packet.source_channel, &packet.source_port, packet.sequence);
    let Some(raw) = store.get(pfm::STORE_KEY, &key)? else {
        return Ok(());
    };
    ensure!(!callback, "forward with a local callback unsupported");
    let ack = ack.context("forwarded packet refund unsupported")?;
    let pending: InFlightPacket = decode(&raw)?;
    ensure!(
        pending.refund_port_id == PORT_ID && pending.refund_channel_id == packet.source_channel,
        "unsupported forward refund path"
    );
    let channel = &pending.refund_channel_id;
    let sequence = pending.refund_sequence;
    let receipt = host::packet_receipt_key(PORT_ID, channel, sequence);
    let original_ack = host::packet_acknowledgement_key(PORT_ID, channel, sequence);
    ensure!(
        store.get("ibc", &receipt)?.as_deref() == Some(&[1]),
        "missing forward receipt"
    );
    ensure!(
        store.get("ibc", &original_ack)?.is_none(),
        "forward already acknowledged"
    );
    changes.remove(pfm::STORE_KEY, key);
    relay::write_ack(
        changes,
        &Packet {
            sequence,
            destination_channel: pending.refund_channel_id,
            ..Packet::default()
        },
        ack,
    );
    Ok(())
}
