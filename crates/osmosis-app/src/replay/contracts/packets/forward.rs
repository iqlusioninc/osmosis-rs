//! Same-channel voucher forwards through packet-forward middleware v8.2.0.
//! An incoming receipt and its outgoing acknowledgement are
//! separate transitions. Only the latter completes the original packet.

use std::collections::BTreeSet;

use anyhow::{Result, bail, ensure};
use celestia_proto::{
    cosmos::base::v1beta1::Coin,
    ibc::{applications::transfer::v1::MsgTransfer, core::channel::v1::Packet},
    packetforward::v1::InFlightPacket,
};
use cosmos_sdk_ibc::{forward as pfm, host, transfer::PORT_ID};
use cosmos_sdk_json::decode::{Kind, parse};
use cosmos_sdk_types::address::bech32::Codec;
use osmosis_state::{Changes, Store};
use prost::Message;

use super::{CheckedAck, Transfer, acknowledgement, amount, decode, relay, transfer};
use crate::{
    bank,
    replay::{ibc::transfer as outgoing, tx},
};

const MIDDLEWARE: pfm::Middleware = pfm::Middleware::for_modules(crate::MODULES)
    .expect("Osmosis v33 packet-forward and IBC host releases");

fn route(memo: &str) -> Result<Option<pfm::ForwardMetadata>> {
    let source = memo.as_bytes();
    // The v8 middleware first tries a generic Go map. Only an exact,
    // non-null forward field enters the typed metadata decoder.
    let Ok(root) = parse(source) else {
        return Ok(None);
    };
    let Some(field) = pfm::forward_field(&root) else {
        return Ok(None);
    };
    ensure!(
        matches!(&root.kind, Kind::Object(members) if members.len() == 1),
        "mixed forwarding instructions"
    );
    let Kind::Object(fields) = &field.kind else {
        bail!("expected a forwarding object");
    };

    // Replay supports one unambiguous route. The next memo is opaque
    // to this hop, including its ordered objects and duplicate keys.
    let mut seen = BTreeSet::new();
    for (key, value) in fields {
        ensure!(
            matches!(
                key.as_str(),
                "port" | "channel" | "receiver" | "timeout" | "retries" | "next"
            ),
            "unknown forwarding field"
        );
        ensure!(seen.insert(key), "duplicate forwarding field");
        // Keep numeric durations in the exact float64 integer range.
        // Check the literal at the boundary in case Go rounded it down.
        if key == "timeout"
            && let Kind::Number(text) = &value.kind
            && text.parse::<f64>()?.abs() >= 9_007_199_254_740_992.0
        {
            ensure!(
                text.parse::<i64>()?.unsigned_abs() == 1_u64 << 53,
                "inexact forwarding duration"
            );
        }
    }
    MIDDLEWARE
        .rules()
        .decode_metadata(&root, source)
        .map_err(anyhow::Error::msg)
}

pub(super) struct Request {
    port: String,
    channel: String,
    receiver: String,
    next: String,
    pub(super) account: String,
    timeout_ns: i64,
    retries: u8,
}

/// Only the middleware can reject a route on chain. Unsupported replay
/// inputs still stop the local transition before any receipt is committed.
pub(super) enum Decision {
    Deliver,
    Reject(Vec<u8>),
    Forward(Request),
}

impl Decision {
    pub(super) fn parse(packet: &Packet, data: &Transfer) -> Result<Self> {
        if data.memo.is_empty() {
            return Ok(Self::Deliver);
        }
        let Some(route) = route(&data.memo)? else {
            return Ok(Self::Deliver);
        };
        let next = route.next.as_ref().and_then(|value| value.as_deref().ok());
        if let Err(reason) = MIDDLEWARE.validate_route(
            route.receiver.as_bytes(),
            route.port.as_bytes(),
            route.channel.as_bytes(),
            next,
        ) {
            let cause = MIDDLEWARE.validation_message(reason, &route.port, &route.channel);
            return Ok(Self::Reject(
                MIDDLEWARE.error_acknowledgement(cause.as_bytes()),
            ));
        }
        ensure!(
            route.port == PORT_ID && route.channel == packet.destination_channel,
            "unsupported forwarding path"
        );
        let next = route
            .next
            .transpose()
            .map_err(anyhow::Error::msg)?
            .map(String::from_utf8)
            .transpose()?
            .unwrap_or_default();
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
        let account = Codec::Auth("osmo").encode(&bytes)?;
        Ok(Self::Forward(Request {
            port: route.port,
            channel: route.channel,
            receiver: route.receiver,
            next,
            account,
            timeout_ns,
            retries,
        }))
    }
}

impl Request {
    pub(super) fn transfer(
        &self,
        data: &Transfer,
        denom: &str,
        now_ns: i128,
    ) -> Result<MsgTransfer> {
        let value = amount(data.amount.as_bytes())?;
        ensure!(value.is_positive(), "empty forwarded transfer");
        Ok(MsgTransfer {
            source_port: self.port.clone(),
            source_channel: self.channel.clone(),
            token: Some(Coin {
                denom: denom.to_owned(),
                amount: value.to_string(),
            }),
            sender: self.account.clone(),
            receiver: self.receiver.clone(),
            timeout_timestamp: pfm::timeout_timestamp(now_ns, self.timeout_ns),
            timeout_height: Some(Default::default()),
            memo: self.next.clone(),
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
        let key = pfm::refund_packet_key(&self.channel, &self.port, sequence);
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

// Called only after verifying the outgoing packet and the counterparty's
// acknowledgement. Return true if PFM consumed this acknowledgement.
pub(super) fn settle(
    store: &impl Store,
    changes: &mut Changes,
    packet: &Packet,
    data: &Transfer,
    ack: &CheckedAck,
    callback: bool,
) -> Result<bool> {
    let key = pfm::refund_packet_key(&packet.source_channel, &packet.source_port, packet.sequence);
    let Some(raw) = changes.get(store, pfm::STORE_KEY, &key)? else {
        return Ok(false);
    };
    ensure!(!callback, "forward with a local callback unsupported");
    let pending: InFlightPacket = decode(&raw)?;
    ensure!(
        packet.source_port == PORT_ID
            && pending.refund_port_id == PORT_ID
            && pending.refund_channel_id == packet.source_channel
            && !pending.nonrefundable,
        "unsupported forward refund path"
    );
    let channel = &pending.refund_channel_id;
    let sequence = pending.refund_sequence;
    let receipt = host::packet_receipt_key(PORT_ID, channel, sequence);
    let original_ack = host::packet_acknowledgement_key(PORT_ID, channel, sequence);
    ensure!(
        changes.get(store, "ibc", &receipt)?.as_deref() == Some(&[1]),
        "missing forward receipt"
    );
    ensure!(
        changes.get(store, "ibc", &original_ack)?.is_none(),
        "forward already acknowledged"
    );
    let error_ack;
    let wire = if let Some(error) = &ack.error {
        // Commit bank writes together. An absent proof or failed debit
        // cannot consume the pending record.
        let refund = refund(&changes.overlay(store), packet, &pending, data)?;
        changes.extend(refund);
        error_ack =
            acknowledgement::Response::Error(error.as_bytes()).acknowledgement(crate::IBC_HOST);
        error_ack.as_slice()
    } else {
        ack.wire.as_slice()
    };
    changes.remove(pfm::STORE_KEY, key);
    relay::write_ack(
        changes,
        &Packet {
            sequence,
            destination_channel: pending.refund_channel_id,
            ..Packet::default()
        },
        wire,
    );
    Ok(true)
}

fn refund(
    store: &impl Store,
    packet: &Packet,
    pending: &InFlightPacket,
    data: &Transfer,
) -> Result<Changes> {
    use pfm::RefundAction;

    let value = amount(data.amount.as_bytes())?;
    ensure!(value.is_positive(), "empty forward refund");
    let sent = (packet.source_port.as_str(), packet.source_channel.as_str());
    let original = (
        pending.refund_port_id.as_str(),
        pending.refund_channel_id.as_str(),
    );
    // The outgoing transfer keeper sends full paths on the wire.
    ensure!(
        !data.denom.starts_with("ibc/"),
        "missing forward denomination path"
    );
    let plan = MIDDLEWARE.refund(sent, original, &data.denom);
    let denom = if plan.trace.path.is_empty() {
        crate::fees::validate_denom(plan.trace.base)?;
        crate::replay::send::check_hook_for(store, plan.trace.base)?;
        plan.trace.base.to_owned()
    } else {
        super::proven_voucher(store, plan.trace)?
    };
    let destination = transfer::escrow_address(original.0, original.1);
    let mut changes = Changes::default();
    match plan.action {
        RefundAction::MintToEscrow => {
            let module = bank::module(PORT_ID);
            bank::mint(store, &mut changes, &module, &denom, &value)?;
            bank::transfer(store, &mut changes, &module, &destination, &denom, &value)?;
            tx::ensure_recipient(store, &mut changes, &destination)?;
            outgoing::adjust_escrow(store, &mut changes, &denom, &value)?;
        }
        RefundAction::MoveEscrow => {
            let source = transfer::escrow_address(sent.0, sent.1);
            bank::transfer(store, &mut changes, &source, &destination, &denom, &value)?;
            tx::ensure_recipient(store, &mut changes, &destination)?;
        }
        // With the same source and refund channel the first hop always
        // matches both legs or neither. Cross-channel returns need more proofs.
        RefundAction::BurnEscrow => bail!("cross-channel forward burn unsupported"),
    }
    Ok(changes)
}
