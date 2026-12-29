//! x/ibc-rate-limit calls the contract with Go's UnwrappedPacket.
//! The VM charges instructions while parsing JSON, so both field order
//! and string escaping matter even for semantically identical messages.

use anyhow::Result;
use celestia_proto::ibc::core::channel::v1::Packet;
use cosmos_sdk_json::{Escaping, escape_encoded};
use serde::Serialize;

#[derive(Clone, Copy)]
pub(in crate::replay) enum Limit {
    Send,
    Receive,
    UndoSend,
}

#[derive(Serialize)]
#[serde(rename_all = "snake_case")]
enum Message<T> {
    SendPacket { packet: T },
    RecvPacket { packet: T },
    UndoSend { packet: T },
}

#[derive(Serialize)]
struct Unwrapped<'a, T> {
    sequence: u64,
    source_port: &'a str,
    source_channel: &'a str,
    destination_port: &'a str,
    destination_channel: &'a str,
    data: &'a T,
    timeout_height: Height,
    #[serde(skip_serializing_if = "zero")]
    timeout_timestamp: u64,
}

#[derive(Serialize)]
struct Height {
    #[serde(skip_serializing_if = "zero")]
    revision_number: u64,
    #[serde(skip_serializing_if = "zero")]
    revision_height: u64,
}

fn zero(value: &u64) -> bool {
    *value == 0
}

impl Limit {
    pub(in crate::replay) fn message(self, p: &Packet, data: &impl Serialize) -> Result<Vec<u8>> {
        let height = p.timeout_height.unwrap_or_default();
        // SendPacket runs before the channel keeper assigns the sequence
        // and resolves its counterparty. UndoSend uses the committed packet.
        let (sequence, destination_port, destination_channel) = match self {
            Self::Send => (0, "omitted", "omitted"),
            Self::Receive | Self::UndoSend => (
                p.sequence,
                p.destination_port.as_str(),
                p.destination_channel.as_str(),
            ),
        };
        let packet = Unwrapped {
            sequence,
            source_port: &p.source_port,
            source_channel: &p.source_channel,
            destination_port,
            destination_channel,
            data,
            timeout_height: Height {
                revision_number: height.revision_number,
                revision_height: height.revision_height,
            },
            timeout_timestamp: p.timeout_timestamp,
        };
        let message = match self {
            Self::Send => Message::SendPacket { packet },
            Self::Receive => Message::RecvPacket { packet },
            Self::UndoSend => Message::UndoSend { packet },
        };
        let encoded = serde_json::to_string(&message)?;
        Ok(escape_encoded(encoded, Escaping::Go)
            .into_owned()
            .into_bytes())
    }
}
