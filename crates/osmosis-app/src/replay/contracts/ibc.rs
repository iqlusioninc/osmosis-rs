//! Bridge the transfer encodings used by wasmd to the local ICS-20 path.

use anyhow::{Context as _, Result, ensure};
use celestia_proto::{
    cosmos::base::v1beta1::Coin,
    ibc::{
        applications::transfer::v1::{MsgTransfer, MsgTransferResponse},
        core::client::v1::Height,
    },
};
use cosmwasm_std::{Binary, CosmosMsg, IbcMsg, Reply};
use osmosis_state::OrderedStore;
use prost::{Message, Name};

use super::Dispatch;
use crate::replay::ibc::{decode_transfer, transfer};
use crate::wasm::ContractRejection;

// x/ibc-rate-limit wraps a refused sudo call as ErrRateLimitExceeded.
// Its SDK code differs from an ordinary wasmd execution error.
#[derive(Debug)]
pub(super) struct RateLimitExceeded(anyhow::Error);

impl std::fmt::Display for RateLimitExceeded {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "rate limit exceeded: {}", self.0)
    }
}

impl std::error::Error for RateLimitExceeded {}

pub(super) fn rate_limit_error(err: anyhow::Error) -> anyhow::Error {
    // Wasmd validates events inside Sudo. Only keeper rejections become
    // module errors. Gas limits and unavailable replay inputs keep their type.
    if err.is::<ContractRejection>() || err.is::<super::events::InvalidEvent>() {
        RateLimitExceeded(err).into()
    } else {
        err
    }
}

pub(super) fn parse<T>(sender: &str, message: &CosmosMsg<T>) -> Result<Option<MsgTransfer>> {
    if let Some((url, value)) = super::sdk_envelope(message)
        && url == MsgTransfer::type_url()
    {
        return Ok(Some(decode_transfer(value)?));
    }
    let msg = match message {
        CosmosMsg::Ibc(IbcMsg::Transfer {
            channel_id,
            to_address,
            amount,
            timeout,
            memo,
        }) => MsgTransfer {
            source_port: cosmos_sdk_ibc::transfer::PORT_ID.into(),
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
        let mut metered = None;
        let (writes, packet, route) = {
            let state = self.changes.overlay(self.store);
            let outgoing = transfer::Outgoing::resolve(&state, msg)?;
            self.events
                .outbound(msg, outgoing.action, &outgoing.value)?;
            let mut charge = self.transfer_meter.take();
            let action = outgoing.action;
            let value = outgoing.value.clone();
            transfer::send(&state, self.header, sender, outgoing, |hook| {
                let transfer::SendHook::RateLimit {
                    debits,
                    limiter,
                    body,
                } = hook
                else {
                    if let Some(meter) = &mut charge {
                        meter.begin_transfer(&state, msg, action)?;
                    }
                    return super::hooks::outbound(
                        self.vm,
                        self.index,
                        &state,
                        msg,
                        action,
                        &value,
                        charge.as_mut(),
                    );
                };
                metered = charge
                    .take()
                    .map(|meter| meter.begin_limit(&state, debits, msg, &value, action, limiter))
                    .transpose()?
                    .map(crate::wasm::SudoGas::new);
                self.vm
                    .rate_limit(
                        &debits.overlay(&state),
                        self.index,
                        limiter,
                        body,
                        metered.as_mut(),
                    )
                    .and_then(|(writes, response)| {
                        self.events.call("sudo", limiter, &response)?;
                        ensure!(
                            response.messages.is_empty(),
                            "rate limiter submessages unsupported"
                        );
                        Ok(writes)
                    })
                    .map_err(rate_limit_error)
                    .context("authorizing transfer with the rate limiter")
            })?
        };
        if let Some(gas) = metered
            && gas.complete
            && !route.callback
        {
            let used = crate::replay::meter::Meter::finish_send(
                gas.meter,
                &self.changes.overlay(self.store),
                &packet,
                &route,
            )?;
            self.transfer_gas_used = Some(used);
        }
        self.events.packet(msg, &packet, &route.connection_id)?;
        self.changes.extend(writes);
        Ok(MsgTransferResponse {
            sequence: packet.sequence,
        })
    }
}

pub(super) fn success(id: u64, payload: Binary, result: MsgTransferResponse) -> Reply {
    super::success_reply(
        id,
        payload,
        Some(MsgTransferResponse::type_url()),
        result.encode_to_vec(),
        Vec::new(),
    )
}
