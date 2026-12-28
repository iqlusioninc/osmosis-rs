//! Direct, Wasm and forwarded ICS-20 receipts on known denominations.

mod forward;

use anyhow::{Context as _, Result, bail, ensure};
use bech32::{ToBase32 as _, Variant};
use celestia_proto::ibc::{
    applications::transfer::v1::{DenomTrace, Params},
    core::channel::v1::{
        MsgAcknowledgement, MsgAcknowledgementResponse, MsgRecvPacketResponse, Packet,
        ResponseResultType,
    },
};
use cosmos_sdk_ibc::{
    IbcGo,
    transfer::{self, ReceiveAction},
};
use cosmos_sdk_store::wasmd;
use cosmwasm_std::{Binary, Coin};
use osmosis_state::{Changes, OrderedStore, Store};
use prost::Message;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use super::Dispatch;
use crate::bank;
use crate::fees::validate_denom;
use crate::replay::tx::amino::hook_message;
use crate::replay::{amount, decode, ibc::relay, read, tx};

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Transfer {
    denom: String,
    amount: String,
    sender: String,
    receiver: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    memo: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Memo {
    wasm: Hook,
}

// ValidateAndParseMemo reads only contract and msg from the wasm object.
// Axelar adds source_chain and source_address to that same object.
#[derive(Deserialize)]
struct Hook {
    contract: String,
    msg: Value,
}

// A direct packet must have no routing instruction. Accept the Axelar
// metadata envelope found on channel-208, but never ignore an unknown
// top-level key such as a forwarding or a second hook instruction.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Axelar {
    source_chain: String,
    source_address: String,
    payload: String,
    #[serde(rename = "type")]
    kind: u8,
}

struct Call {
    contract: String,
    message: Vec<u8>,
}

impl Transfer {
    // The limiter and the transfer module see the intermediary only
    // for a Wasm hook. The packet proof always covers the original data.
    fn prepare(&mut self, channel: &str) -> Result<Option<Call>> {
        bank::address(&self.receiver)?;
        if self.memo.is_empty() {
            return Ok(None);
        }
        if let Ok(meta) = serde_json::from_str::<Axelar>(&self.memo) {
            ensure!(
                meta.kind == 2
                    && !meta.source_chain.is_empty()
                    && !meta.source_address.is_empty()
                    && !meta.payload.is_empty(),
                "unsupported Axelar memo"
            );
            return Ok(None);
        }
        let Memo { wasm } = serde_json::from_str(&self.memo)?;
        ensure!(
            self.receiver == wasm.contract,
            "transfer hook contract mismatch"
        );
        let message = hook_message(wasm.msg)?;
        self.receiver = intermediary(channel, &self.sender)?;
        Ok(Some(Call {
            contract: wasm.contract,
            message,
        }))
    }

    /// Credit the packet in a private batch. A failed aggregate escrow
    /// check must discard the debit, credit and any new recipient.
    fn receive_tokens(&self, store: &impl Store, packet: &Packet) -> Result<(String, Changes)> {
        let (action, denom) = local_token(store, packet, &self.denom)?;
        let value = amount(self.amount.as_bytes())?;
        ensure!(value.is_positive(), "empty voucher transfer");
        let mut changes = Changes::default();
        let owner = tx::receive_account(store, &mut changes, &self.receiver)?;
        match action {
            ReceiveAction::Mint => {
                let module = bank::module(transfer::PORT_ID);
                bank::mint(store, &mut changes, &module, &denom, &value)?;
                bank::transfer(store, &mut changes, &module, &owner, &denom, &value)?;
            }
            ReceiveAction::Unescrow => {
                let escrow =
                    transfer::escrow_address(&packet.destination_port, &packet.destination_channel);
                bank::transfer(store, &mut changes, &escrow, &owner, &denom, &value)?;
                subtract_escrow(store, &mut changes, &denom, &value)?;
            }
        }
        Ok((denom, changes))
    }
}

fn intermediary(channel: &str, sender: &str) -> Result<String> {
    let address = cosmos_sdk_types::address::hash(
        b"ibc-wasm-hook-intermediary",
        &[channel.as_bytes(), b"/", sender.as_bytes()],
    );
    Ok(bech32::encode(
        "osmo",
        address.to_base32(),
        Variant::Bech32,
    )?)
}

fn subtract_escrow(
    store: &impl Store,
    changes: &mut Changes,
    denom: &str,
    value: &cosmos_sdk_math::Int,
) -> Result<()> {
    use celestia_proto::cosmos::base::v1beta1::IntProto;

    // The module total includes every channel. The channel balance is
    // only one part of it. An exhausted total has no leaf in IBC-Go.
    let key = transfer::total_escrow_for_denom_key(denom);
    let total: IntProto = decode(&read(store, transfer::PORT_ID, &key)?)?;
    let left = amount(total.int.as_bytes())?.checked_sub(value)?;
    ensure!(!left.is_negative(), "insufficient total escrow");
    if left.is_zero() {
        changes.remove(transfer::PORT_ID, key);
    } else {
        let record = IntProto {
            int: left.to_string(),
        };
        changes.set(transfer::PORT_ID, key, record.encode_to_vec());
    }
    Ok(())
}

fn local_token(
    store: &impl Store,
    packet: &Packet,
    denom: &str,
) -> Result<(ReceiveAction, String)> {
    let local = IbcGo::V8.receive_denom(
        (&packet.source_port, &packet.source_channel),
        (&packet.destination_port, &packet.destination_channel),
        denom,
    );
    if local.action == ReceiveAction::Unescrow && local.path.is_empty() {
        validate_denom(&local.base)?;
        crate::replay::send::check_hook_for(store, &local.base)?;
        return Ok((local.action, local.base));
    }
    Ok((local.action, proven_voucher(store, local.trace())?))
}

fn voucher(store: &impl Store, channel: &str, denom: &str) -> Result<String> {
    let full = format!("transfer/{channel}/{denom}");
    proven_voucher(store, IbcGo::V8.parse_denom(&full))
}

fn proven_voucher(store: &impl Store, parsed: transfer::Trace<'_>) -> Result<String> {
    ensure!(
        !parsed.path.is_empty() && parsed.hops().all(|(port, _)| port == transfer::PORT_ID),
        "unsupported transfer path"
    );
    validate_denom(parsed.base)?;
    ensure!(!parsed.base.ends_with('/'), "blank transfer base");
    let trace = DenomTrace {
        path: parsed.path.to_owned(),
        base_denom: parsed.base.to_owned(),
    };
    let hash = transfer::denom_trace_hash(&trace.path, &trace.base_denom);
    let key = IbcGo::V8.denom_key(&hash);
    let proven: DenomTrace = decode(&read(store, transfer::PORT_ID, &key)?)?;
    ensure!(proven == trace, "inbound denomination trace mismatch");
    Ok(transfer::ibc_denom(&trace.path, &trace.base_denom))
}

fn limiter_message(packet: &Packet, data: &Transfer) -> Result<Vec<u8>> {
    let height = packet.timeout_height.unwrap_or_default();
    let mut time = json!({});
    if height.revision_number != 0 {
        time["revision_number"] = json!(height.revision_number);
    }
    if height.revision_height != 0 {
        time["revision_height"] = json!(height.revision_height);
    }
    let mut body = json!({
        "sequence": packet.sequence, "source_port": packet.source_port, "source_channel": packet.source_channel,
        "destination_port": packet.destination_port, "destination_channel": packet.destination_channel,
        "timeout_height": time, "data": data,
    });
    if packet.timeout_timestamp != 0 {
        body["timeout_timestamp"] = json!(packet.timeout_timestamp);
    }
    Ok(serde_json::to_vec(
        &json!({"recv_packet": {"packet": body}}),
    )?)
}

fn empty_contract_ack() -> Result<Vec<u8>> {
    // Go marshals a nil contract result as null. Both byte fields in the
    // nested acknowledgement use standard base64.
    let inner = serde_json::to_vec(&json!({
        "contract_result": null,
        "ibc_ack": Binary::from(relay::SUCCESS),
    }))?;
    Ok(serde_json::to_vec(&json!({"result": Binary::from(inner)}))?)
}

pub(in crate::replay) enum Outcome {
    Data(Vec<u8>),
    CallbackOutOfGas,
}

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
enum Acknowledgement {
    Result(Binary),
    Error(String),
}

// Successful applications may return arbitrary nonempty data, including
// an acknowledgement wrapped by a remote Wasm hook. The callback receives
// the complete JSON acknowledgement whose bytes were proven by the relay.
fn success_ack(bytes: &[u8]) -> Result<Option<Binary>> {
    let ack: Acknowledgement = serde_json::from_slice(bytes)?;
    let wire = serde_json::to_vec(&ack)?;
    ensure!(wire == bytes, "noncanonical transfer acknowledgement");
    match ack {
        Acknowledgement::Result(data) => {
            ensure!(!data.is_empty(), "empty acknowledgement result");
            Ok(Some(Binary::from(wire)))
        }
        Acknowledgement::Error(error) => {
            ensure!(!error.trim().is_empty(), "empty acknowledgement error");
            Ok(None)
        }
    }
}

// x/ibc-hooks v0.0.22 charges the full CallbackGasLimit after a
// failed sudo call. With a smaller total gas budget the whole transaction
// must run out of gas, independent of its gas consumption so far.
const CALLBACK_GAS_LIMIT: i64 = 5_000_000;

fn failed_callback(
    state: &impl Store,
    packet: &Packet,
    data: &Transfer,
    contract: &str,
    gas_wanted: i64,
) -> Result<Outcome> {
    ensure!(
        (1..CALLBACK_GAS_LIMIT).contains(&gas_wanted),
        "cannot establish callback gas exhaustion"
    );
    let owner = bank::address(contract)?;
    ensure!(
        state
            .get(wasmd::STORE, &wasmd::contract_key(&owner))?
            .is_none(),
        "error acknowledgement for a live contract unsupported"
    );
    // Support a direct refund of a voucher previously burned on return.
    // Check the trace, recipient and bank operations in a throwaway cache.
    // The transaction failure also discards the rate limiter's undo.
    tx::existing_recipient(state, &owner)?;
    let channel = &packet.source_channel;
    let base = data
        .denom
        .strip_prefix(&format!("transfer/{channel}/"))
        .context("expected a returning voucher")?;
    ensure!(!base.contains('/'), "only direct voucher refunds supported");
    let denom = voucher(state, channel, base)?;
    let value = amount(data.amount.as_bytes())?;
    let module = bank::module(transfer::PORT_ID);
    let mut refund = Changes::default();
    bank::mint(state, &mut refund, &module, &denom, &value)?;
    bank::transfer(state, &mut refund, &module, &owner, &denom, &value)?;
    Ok(Outcome::CallbackOutOfGas)
}

impl<S: OrderedStore> Dispatch<'_, '_, S> {
    pub(in crate::replay) fn apply_message(
        &mut self,
        sender: &str,
        url: &str,
        msg: &[u8],
        gas_wanted: i64,
    ) -> Result<Outcome> {
        let data = match url {
            tx::amino::EXECUTE => self.apply(sender, msg)?,
            super::EXEC => self.exec(sender, msg)?,
            crate::replay::ibc::TRANSFER => self.transfer(sender, &decode(msg)?)?.encode_to_vec(),
            relay::RECV => self.receive(sender, msg)?,
            relay::ACK => return self.acknowledge(sender, msg, gas_wanted),
            _ => bail!("unsupported contract message"),
        };
        Ok(Outcome::Data(data))
    }

    fn receive(&mut self, signer: &str, msg: &[u8]) -> Result<Vec<u8>> {
        let Some(packet) =
            relay::receive(self.store, self.header, signer, decode(msg)?, self.changes)?
        else {
            return Ok(MsgRecvPacketResponse {
                result: ResponseResultType::Noop as i32,
            }
            .encode_to_vec());
        };
        let params: Params = decode(&read(self.store, transfer::PORT_ID, transfer::PARAMS_KEY)?)?;
        ensure!(params.receive_enabled, "IBC receives disabled");
        let mut data: Transfer = serde_json::from_slice(&packet.data)?;
        ensure!(!data.sender.trim().is_empty(), "empty transfer sender");
        let channel = &packet.destination_channel;
        let forward = forward::Request::parse(&packet, &data)?;
        let call = if forward.is_none() {
            data.prepare(channel)?
        } else {
            None
        };
        let limiter: String =
            serde_json::from_slice(&read(self.store, "params", b"rate-limited-ibc/contract")?)?;
        if !limiter.is_empty() {
            bank::address(&limiter)?;
            let body = limiter_message(&packet, &data)?;
            let (writes, response) = self
                .vm
                .dispatch(
                    &self.changes.overlay(self.store),
                    self.index,
                    &limiter,
                    None,
                    &body,
                )
                .context("authorizing received voucher")?;
            ensure!(
                response.messages.is_empty(),
                "rate limiter submessages unsupported"
            );
            self.changes.extend(writes);
        }
        // The rate limiter wraps packet-forward middleware, so it sees
        // the original receiver and memo. Only the transfer sees the override.
        if let Some(request) = &forward {
            data.receiver.clone_from(&request.account);
        }
        let (denom, received) = data.receive_tokens(&self.changes.overlay(self.store), &packet)?;
        self.changes.extend(received);
        if let Some(request) = forward {
            let msg = request.transfer(&data, &denom, self.header.time.unix_nanos())?;
            let sent = self.transfer(&request.account, &msg)?;
            request.remember(
                self.store,
                self.changes,
                &packet,
                &data.sender,
                sent.sequence,
            )?;
        } else if let Some(call) = call {
            let funds = Coin::new(data.amount.parse::<u128>()?, &denom);
            let result = self.execute(
                &data.receiver,
                &call.contract,
                vec![funds],
                &call.message,
                0,
            )?;
            ensure!(
                result.is_empty(),
                "nonempty or asynchronous Wasm hook response unsupported"
            );
            relay::write_ack(self.changes, &packet, &empty_contract_ack()?);
        } else {
            relay::write_ack(self.changes, &packet, relay::SUCCESS);
        }
        Ok(MsgRecvPacketResponse {
            result: ResponseResultType::Success as i32,
        }
        .encode_to_vec())
    }

    fn acknowledge(&mut self, signer: &str, msg: &[u8], gas_wanted: i64) -> Result<Outcome> {
        let msg: MsgAcknowledgement = decode(msg)?;
        let success = success_ack(&msg.acknowledgement)?;
        let (packet, callback) =
            relay::acknowledge(self.store, self.header, signer, msg, self.changes)?;
        forward::settle(
            self.store,
            self.changes,
            &packet,
            success.as_deref(),
            callback.is_some(),
        )?;
        let data: Transfer = serde_json::from_slice(&packet.data)?;
        ensure!(
            success.is_some() || callback.is_some(),
            "refund without a callback unsupported"
        );
        if let Some(contract) = callback {
            ensure!(data.sender == contract, "unexpected packet callback");
            let Some(ack) = success else {
                return failed_callback(self.store, &packet, &data, &contract, gas_wanted);
            };
            bank::address(&contract)?;
            let body = serde_json::to_vec(&json!({"ibc_lifecycle_complete":{"ibc_ack":{
                "channel":packet.source_channel, "sequence":packet.sequence,
                "ack":ack, "success":true,
            }}}))?;
            self.call(&contract, None, &body, 0)
                .context("processing acknowledgement callback")?;
        }
        Ok(Outcome::Data(
            MsgAcknowledgementResponse {
                result: ResponseResultType::Success as i32,
            }
            .encode_to_vec(),
        ))
    }
}

#[cfg(test)]
mod tests;
