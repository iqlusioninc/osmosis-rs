//! Direct signatures commit to the original TxBody. Preserve the presence
//! of each height component for the strict wire check, then expose normal
//! ibc-go transfer semantics for Amino and execution.

use anyhow::Result;
use celestia_proto::{
    cosmos::base::v1beta1::Coin,
    ibc::{applications::transfer::v1::MsgTransfer, core::client::v1::Height},
};
use prost::Message;

use super::decode;

#[derive(Clone, Message)]
struct Timeout {
    #[prost(uint64, optional, tag = "1")]
    revision_number: Option<u64>,
    #[prost(uint64, optional, tag = "2")]
    revision_height: Option<u64>,
}

#[derive(Clone, Message)]
struct Transfer {
    #[prost(string, tag = "1")]
    source_port: String,
    #[prost(string, tag = "2")]
    source_channel: String,
    #[prost(message, optional, tag = "3")]
    token: Option<Coin>,
    #[prost(string, tag = "4")]
    sender: String,
    #[prost(string, tag = "5")]
    receiver: String,
    #[prost(message, optional, tag = "6")]
    timeout_height: Option<Timeout>,
    #[prost(uint64, tag = "7")]
    timeout_timestamp: u64,
    #[prost(string, tag = "8")]
    memo: String,
}

pub(in crate::replay) fn decode_transfer(bytes: &[u8]) -> Result<MsgTransfer> {
    let message: Transfer = decode(bytes)?;
    Ok(MsgTransfer {
        source_port: message.source_port,
        source_channel: message.source_channel,
        token: message.token,
        sender: message.sender,
        receiver: message.receiver,
        timeout_height: message.timeout_height.map(|h| Height {
            revision_number: h.revision_number.unwrap_or_default(),
            revision_height: h.revision_height.unwrap_or_default(),
        }),
        timeout_timestamp: message.timeout_timestamp,
        memo: message.memo,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_height_presence_varies() -> Result<()> {
        for wire in [
            &[0x32, 0][..],
            &[0x32, 2, 8, 0],
            &[0x32, 2, 16, 0],
            &[0x32, 4, 8, 0, 16, 0],
        ] {
            assert_eq!(
                decode_transfer(wire)?.timeout_height,
                Some(Height::default())
            );
        }
        let mixed = decode_transfer(&[0x32, 4, 8, 0, 16, 5])?;
        assert_eq!(
            mixed.timeout_height,
            Some(Height {
                revision_number: 0,
                revision_height: 5
            })
        );
        assert_eq!(decode_transfer(&[])?.timeout_height, None);

        for wire in [
            &[0x32, 4, 8, 1, 8, 0][..], // duplicate revision number
            &[0x32, 2, 24, 0],          // unknown height component
            &[0x32, 3, 8, 0x80, 0],     // non-minimal varint
            &[0x32, 0, 0x32, 0],        // repeated height
            &[0x32, 0, 0x48, 0],        // unknown transfer field
        ] {
            assert!(decode_transfer(wire).is_err());
        }
        Ok(())
    }
}
