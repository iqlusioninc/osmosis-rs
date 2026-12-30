//! Packet-forward middleware v8.2.0. New forwards use the incoming channel.
//! Stored packets can also refund a different local transfer channel.
//! An incoming receipt and its outgoing acknowledgement are
//! separate transitions. Only the latter completes the original packet.

use std::collections::BTreeSet;

use anyhow::{Context as _, Result, bail, ensure};
use celestia_proto::{
    cosmos::base::v1beta1::Coin,
    ibc::{applications::transfer::v1::MsgTransfer, core::channel::v1::Packet},
    packetforward::v1::InFlightPacket,
};
use cosmos_sdk_ibc::{forward as pfm, host, transfer::PORT_ID};
use cosmos_sdk_json::decode::{Kind, parse};
use cosmos_sdk_types::address::bech32::Codec;
use osmosis_state::{Changes, Store};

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
    pub(super) metadata: pfm::ForwardMetadata,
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
        // Keep parsed metadata intact. The Go middleware's next memo is raw
        // bytes here, but this generated MsgTransfer stores it as a String.
        if let Some(Ok(next)) = route.next.as_ref() {
            std::str::from_utf8(next)?;
        }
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
            metadata: route,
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
        let forwarded = MIDDLEWARE
            .forward_transfer(
                &self.metadata,
                Coin {
                    denom: denom.to_owned(),
                    amount: value.to_string(),
                },
                &self.account,
                now_ns,
                self.timeout_ns,
                false,
            )
            .map_err(|error| anyhow::anyhow!("{error}"))?;
        let height = forwarded.timeout_height;
        let memo = forwarded
            .memo
            .map(|memo| std::str::from_utf8(memo).map(str::to_owned))
            .transpose()?
            .unwrap_or_default();
        Ok(MsgTransfer {
            source_port: forwarded.port.to_owned(),
            source_channel: forwarded.channel.to_owned(),
            token: Some(forwarded.token),
            sender: forwarded.sender.to_owned(),
            receiver: forwarded.receiver.to_owned(),
            timeout_timestamp: forwarded.timeout_timestamp,
            timeout_height: Some(celestia_proto::ibc::core::client::v1::Height {
                revision_number: height.revision_number,
                revision_height: height.revision_height,
            }),
            memo,
        })
    }

    pub(super) fn remember(
        &self,
        store: &impl Store,
        changes: &mut Changes,
        packet: &Packet,
        sender: &str,
        key: Vec<u8>,
    ) -> Result<()> {
        ensure!(
            changes.get(store, pfm::STORE_KEY, &key)?.is_none(),
            "duplicate pending forward"
        );
        let record = pfm::InFlight::from_packet(
            relay::packet_fields(packet),
            sender,
            u64::try_from(self.timeout_ns)?,
            self.retries,
            false,
        );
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
        packet.source_port == PORT_ID && pending.refund_port_id == PORT_ID,
        "unsupported forward refund port"
    );
    // relay::acknowledge already proved the outgoing endpoint. For a
    // different refund channel we need both the module lookup and the
    // channel state accepted by WriteAcknowledgement.
    if pending.refund_channel_id != packet.source_channel {
        outgoing::verify_ack_channel(&changes.overlay(store), &pending.refund_channel_id)?;
    }
    let disposition = MIDDLEWARE
        .acknowledgement_disposition(ack.error.is_none(), pending.nonrefundable)
        .map_err(anyhow::Error::msg)?;
    ensure!(
        disposition != pfm::AcknowledgementDisposition::RecoverNonrefundable,
        "nonrefundable forward recovery unsupported"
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
    let wire = if disposition == pfm::AcknowledgementDisposition::Refund {
        let error = ack
            .error
            .as_ref()
            .context("refund requires an error acknowledgement")?;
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
    use pfm::RefundOperation;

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
    let module = bank::module(PORT_ID);
    let mut changes = Changes::default();
    plan.action.apply(|operation| -> Result<()> {
        match operation {
            RefundOperation::MoveEscrow => {
                let source = transfer::escrow_address(sent.0, sent.1);
                bank::transfer(store, &mut changes, &source, &destination, &denom, &value)?;
                tx::ensure_recipient(store, &mut changes, &destination)?;
            }
            RefundOperation::SendToModule => {
                let source = transfer::escrow_address(sent.0, sent.1);
                bank::transfer(store, &mut changes, &source, &module, &denom, &value)?;
            }
            RefundOperation::Burn => {
                bank::burn(store, &mut changes, &module, &denom, &value)?;
            }
            RefundOperation::DecreaseEscrow => {
                outgoing::adjust_escrow(store, &mut changes, &denom, &value.neg())?;
            }
            RefundOperation::Mint => {
                bank::mint(store, &mut changes, &module, &denom, &value)?;
            }
            RefundOperation::PayEscrow => {
                bank::transfer(store, &mut changes, &module, &destination, &denom, &value)?;
                tx::ensure_recipient(store, &mut changes, &destination)?;
            }
            RefundOperation::IncreaseEscrow => {
                outgoing::adjust_escrow(store, &mut changes, &denom, &value)?;
            }
        }
        Ok(())
    })?;
    Ok(changes)
}
