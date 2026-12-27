//! Bridge the transfer encodings used by wasmd to the local ICS-20 path.

use anyhow::{Context as _, Result, ensure};
use celestia_proto::{
    cosmos::base::v1beta1::Coin,
    ibc::{
        applications::transfer::v1::{MsgTransfer, MsgTransferResponse},
        core::client::v1::Height,
    },
};
use cosmwasm_std::{Binary, CosmosMsg, IbcMsg, MsgResponse, Reply, SubMsgResponse, SubMsgResult};
use osmosis_state::OrderedStore;
use prost::{Message, Name};

use super::Dispatch;
use crate::codec::decode;
use crate::replay::ibc::transfer;

// Legacy adapters use Stargate. The SDK also accepts the same protobuf
// through Any, and wasmd encodes native IBC transfer messages for the caller.
#[allow(deprecated, reason = "deployed v33 adapters still use Stargate")]
pub(super) fn parse(sender: &str, message: &CosmosMsg) -> Result<Option<MsgTransfer>> {
    let msg = match message {
        CosmosMsg::Any(any) if any.type_url == MsgTransfer::type_url() => decode(&any.value)?,
        CosmosMsg::Stargate { type_url, value } if *type_url == MsgTransfer::type_url() => {
            decode(value)?
        }
        CosmosMsg::Ibc(IbcMsg::Transfer {
            channel_id,
            to_address,
            amount,
            timeout,
            memo,
        }) => MsgTransfer {
            source_port: ibc_types::transfer::PORT_ID.into(),
            source_channel: channel_id.clone(),
            token: Some(Coin {
                denom: amount.denom.clone(),
                amount: amount.amount.to_string(),
            }),
            sender: sender.to_owned(),
            receiver: to_address.clone(),
            timeout_height: Some(timeout.block().map_or_else(Height::default, |b| Height {
                revision_number: b.revision,
                revision_height: b.height,
            })),
            timeout_timestamp: timeout.timestamp().map_or(0, |ts| ts.nanos()),
            memo: memo.clone().unwrap_or_default(),
        },
        _ => return Ok(None),
    };
    Ok(Some(msg))
}

impl<S: OrderedStore> Dispatch<'_, '_, S> {
    pub(super) fn transfer(
        &mut self,
        sender: &str,
        msg: &MsgTransfer,
    ) -> Result<MsgTransferResponse> {
        self.events.burn(msg)?;
        let (writes, packet, connection) = {
            let state = self.changes.overlay(self.store);
            transfer::send(
                &state,
                self.header.time,
                sender,
                msg,
                |debits, limiter, body| {
                    let (writes, response) = self
                        .vm
                        .dispatch(&debits.overlay(&state), self.index, limiter, None, body)
                        .context("authorizing transfer with the rate limiter")?;
                    ensure!(
                        response.messages.is_empty(),
                        "rate limiter submessages unsupported"
                    );
                    self.events.call("sudo", limiter, &response)?;
                    Ok(writes)
                },
            )?
        };
        self.events.packet(msg, &packet, &connection)?;
        self.changes.extend(writes);
        Ok(MsgTransferResponse {
            sequence: packet.sequence,
        })
    }
}

/// wasmd v0.54 sends both the legacy data and the SDK message response.
/// It filters all events from non-Wasm submessages and leaves gas_used zero.
#[allow(
    deprecated,
    reason = "wasmd populates SubMsgResponse.data for older contracts"
)]
pub(super) fn success(id: u64, payload: Binary, result: MsgTransferResponse) -> Reply {
    let value = Binary::from(result.encode_to_vec());
    Reply {
        id,
        payload,
        gas_used: 0,
        result: SubMsgResult::Ok(SubMsgResponse {
            events: Vec::new(),
            data: Some(value.clone()),
            msg_responses: vec![MsgResponse {
                type_url: MsgTransferResponse::type_url(),
                value,
            }],
        }),
    }
}
