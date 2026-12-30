//! Direct, Wasm and forwarded ICS-20 receipts on known denominations.

mod forward;
mod registration;
use registration::proven_voucher;

use anyhow::{Context as _, Result, bail, ensure};
use bech32::{ToBase32 as _, Variant};
use celestia_proto::ibc::{
    applications::transfer::v1::Params,
    core::channel::v1::{
        MsgAcknowledgement, MsgAcknowledgementResponse, MsgRecvPacketResponse, Packet,
        ResponseResultType,
    },
};
use cosmos_sdk_ibc::{
    acknowledgement,
    transfer::{
        self, ReceiveAction,
        credit::{Credit, Flow, Operation},
    },
};
use cosmos_sdk_store::wasmd;
use cosmwasm_std::{Binary, Coin, ContractResult};
use osmosis_state::{Changes, OrderedStore, Store};
use prost::Message;
use serde::Serialize;
use serde_json::json;

use super::Dispatch;
use crate::bank;
use crate::fees::validate_denom;
use crate::replay::{
    amount, decode,
    ibc::{alias, decode_transfer, limiter::Limit, relay},
    read, swaps, tx,
};

#[derive(Debug, PartialEq, Eq, Serialize)]
struct Transfer {
    denom: String,
    amount: String,
    sender: String,
    receiver: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    memo: String,
}

struct Call {
    contract: String,
    message: Vec<u8>,
}

// ValidateAndParseMemo decodes the entire memo as a Go map, then
// marshals just wasm.msg. Use its normalized span so the numbers never
// pass through another serializer. Axelar may add fields inside wasm.
fn wasm_call(memo: &str) -> Result<Call> {
    use cosmos_sdk_json::decode::{Kind, parse};

    let text = cosmos_sdk_json::normalize(memo.as_bytes()).map_err(anyhow::Error::msg)?;
    let doc = parse(text.as_bytes()).map_err(anyhow::Error::msg)?;
    let Kind::Object(routes) = &doc.kind else {
        bail!("expected an object as a transfer memo")
    };
    let [(key, wasm)] = routes.as_slice() else {
        bail!("expected a single transfer hook")
    };
    ensure!(key == "wasm", "unknown transfer hook");
    let Kind::Object(fields) = &wasm.kind else {
        bail!("missing Wasm hook envelope")
    };
    let field = |name: &str| fields.iter().find(|(key, _)| key == name).map(|(_, v)| v);
    let Kind::String(contract) = &field("contract").context("missing hook contract")?.kind else {
        bail!("expected a Wasm hook contract address")
    };
    let msg = field("msg").context("missing Wasm hook message")?;
    ensure!(
        matches!(msg.kind, Kind::Object(_)),
        "expected an object as Wasm hook message"
    );
    Ok(Call {
        contract: contract.clone(),
        message: text.as_bytes()[msg.span.clone()].to_vec(),
    })
}

impl From<transfer::DecodedPacketData> for Transfer {
    fn from(data: transfer::DecodedPacketData) -> Self {
        let [denom, amount, sender, receiver, memo] = data.into_fields();
        Self {
            denom,
            amount,
            sender,
            receiver,
            memo,
        }
    }
}

impl Transfer {
    fn decode(raw: &[u8]) -> Result<Self> {
        Ok(crate::IBC_HOST
            .decode_packet_json(raw)?
            .context("nil transfer packet")?
            .into())
    }

    // Aliasing reads the protobuf module codec first. When it rewrites
    // the packet, GetBytes sends fresh JSON to every inner middleware.
    // Otherwise the Wasm hooks decode the original bytes into a concrete
    // struct. Replay only a common interpretation of those fields.
    fn incoming(store: &impl Store, chain: &str, packet: &Packet) -> Result<Option<Self>> {
        let mut data = Self::decode(&packet.data)?;
        match alias::receive(store, chain, packet, &mut data.denom, &data.memo)? {
            alias::Receive::ForwardDisabled => return Ok(None),
            alias::Receive::Rewritten => {}
            alias::Receive::Deliver => {
                let hooks = crate::IBC_HOST.decode_packet_struct(&packet.data)?;
                ensure!(
                    data == Self::from(hooks),
                    "inconsistent transfer middleware inputs"
                );
            }
        }
        Ok(Some(data))
    }

    // The limiter and the transfer module see the intermediary only
    // for a Wasm hook. The packet proof always covers the original data.
    fn prepare(&mut self, channel: &str) -> Result<Option<Call>> {
        bank::address(&self.receiver)?;
        if self.memo.is_empty() {
            return Ok(None);
        }
        // The hooks keeper looks for the exact Wasm key in a Go map.
        // Ordinary text and unrelated metadata pass through unchanged.
        // A present null Wasm value is still a routed packet.
        let Ok(root) = cosmos_sdk_json::decode::parse(self.memo.as_bytes()) else {
            return Ok(None);
        };
        ensure!(
            cosmos_sdk_ibc::forward::forward_field(&root).is_none(),
            "forwarding instruction in direct transfer"
        );
        if root.map_field("wasm").is_none() {
            return Ok(None);
        }
        drop(root);
        let call = wasm_call(&self.memo)?;
        ensure!(
            self.receiver == call.contract,
            "transfer hook contract mismatch"
        );
        self.receiver = intermediary(channel, &self.sender)?;
        Ok(Some(call))
    }

    /// Credit the packet in a private batch. A failed aggregate escrow
    /// check must discard the debit, credit and any new recipient.
    fn receive_tokens(&self, store: &impl Store, packet: &Packet) -> Result<(String, Changes)> {
        let value = crate::IBC_HOST.validate_transfer_packet(
            &self.denom,
            &self.amount,
            &self.sender,
            &self.receiver,
        )?;
        // The wire parser accepts more SDK forms than the current replay
        // paths. Forwarding and Wasm funds both require canonical decimal.
        ensure!(
            value.to_string() == self.amount,
            "noncanonical token amount"
        );
        let local = local_token(packet, &self.denom);
        let mut changes = Changes::default();
        let token = match local.action {
            ReceiveAction::Mint => (
                local.action,
                registration::register(store, &mut changes, local.trace())?,
            ),
            ReceiveAction::Unescrow => resolve_token(store, local)?,
        };
        let destination = (
            packet.destination_port.as_str(),
            packet.destination_channel.as_str(),
        );
        Self::credit(
            store,
            Flow::Receipt,
            destination,
            token,
            &self.receiver,
            value,
            changes,
        )
    }

    fn refund_tokens(&self, store: &impl Store, source: (&str, &str)) -> Result<(String, Changes)> {
        let local = crate::IBC_HOST.refund_denom(source, &self.denom);
        let token = resolve_token(store, local)?;
        let value = amount(self.amount.as_bytes())?;
        ensure!(value.is_positive(), "empty voucher transfer");
        Self::credit(
            store,
            Flow::Refund,
            source,
            token,
            &self.sender,
            value,
            Changes::default(),
        )
    }

    fn credit(
        store: &impl Store,
        flow: Flow,
        channel: (&str, &str),
        (action, denom): (ReceiveAction, String),
        recipient: &str,
        value: cosmos_sdk_math::Int,
        mut changes: Changes,
    ) -> Result<(String, Changes)> {
        let owner = bank::address(recipient)?;
        let module = bank::module(transfer::PORT_ID);
        let credit = Credit {
            host: crate::IBC_HOST,
            flow,
            action,
        };
        ensure!(
            !credit.blocked(&owner, &module, crate::replay::send::blocked),
            "blocked transfer recipient"
        );
        credit
            .execute(channel, |op| {
                let from = match op {
                    Operation::Mint => {
                        return bank::mint(store, &mut changes, &module, &denom, &value);
                    }
                    Operation::SendFromModule => {
                        // The v8 bank checks its block list independently of
                        // the transfer keeper, even for a fresh recipient.
                        ensure!(
                            !crate::replay::send::blocked(&owner),
                            "blocked transfer recipient"
                        );
                        module
                    }
                    Operation::SendFromAddress => {
                        bail!("unsupported direct module payout for Osmosis v33")
                    }
                    Operation::Unescrow(from) => from,
                    Operation::ReduceEscrow => {
                        return crate::replay::ibc::transfer::adjust_escrow(
                            store,
                            &mut changes,
                            &denom,
                            &value.neg(),
                        );
                    }
                };
                bank::transfer(store, &mut changes, &from, &owner, &denom, &value)?;
                tx::ensure_recipient(store, &mut changes, &owner)
            })
            .map_err(transfer::credit::Error::into_inner)?;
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

fn local_token(packet: &Packet, denom: &str) -> transfer::ReceivedDenom {
    crate::IBC_HOST.receive_denom(
        (&packet.source_port, &packet.source_channel),
        (&packet.destination_port, &packet.destination_channel),
        denom,
    )
}

fn resolve_token(
    store: &impl Store,
    local: transfer::ReceivedDenom,
) -> Result<(ReceiveAction, String)> {
    if local.action == ReceiveAction::Unescrow && local.path.is_empty() {
        validate_denom(&local.base)?;
        crate::replay::send::check_hook_for(store, &local.base)?;
        return Ok((local.action, local.base));
    }
    Ok((local.action, proven_voucher(store, local.trace())?))
}

impl Limit {
    // The rate-limit middleware records a failed undo and still calls the
    // transfer keeper. A missing proof, trap or invalid VM response cannot
    // establish that the contract rejected the undo.
    fn check(self, result: ContractResult<crate::wasm::WireResponse>) -> Result<()> {
        if matches!(self, Self::UndoSend)
            && matches!(&result, ContractResult::Err(reason) if !reason.is_empty())
        {
            return Ok(());
        }
        let response = crate::wasm::ContractRejection::response("execution", result)?;
        ensure!(
            response.messages.is_empty(),
            "rate limiter submessages unsupported"
        );
        Ok(())
    }
}

fn empty_contract_ack() -> Result<Vec<u8>> {
    // Go marshals a nil contract result as null. Both byte fields in the
    // nested acknowledgement use standard base64.
    let inner = serde_json::to_vec(&json!({
        "contract_result": null,
        "ibc_ack": Binary::from(relay::SUCCESS),
    }))?;
    Ok(acknowledgement::result(&inner))
}

/// Cache the application's state and swap bookkeeping independently
/// from the packet receipt, which the channel has already committed.
#[derive(Default)]
struct ReceiveCache {
    changes: Changes,
    touched: swaps::Activity,
}

enum ReceiveAck {
    Success(Vec<u8>),
    Forwarded,
    Error(Vec<u8>),
}

impl ReceiveAck {
    fn hook(outcome: Result<Vec<u8>>) -> Result<Self> {
        match outcome {
            Ok(result) => {
                ensure!(
                    result.is_empty(),
                    "nonempty or asynchronous Wasm hook response unsupported"
                );
                Ok(Self::Success(empty_contract_ack()?))
            }
            // ibc-hooks ErrWasmError
            Err(error) if super::rejection_code(&error).is_some() => {
                Ok(Self::Error(acknowledgement::error(6)))
            }
            Err(error) => Err(error),
        }
    }
}

impl ReceiveCache {
    fn finish(
        self,
        ack: ReceiveAck,
        packet: &Packet,
        changes: &mut Changes,
        touched: &mut swaps::Activity,
    ) {
        if let ReceiveAck::Error(bytes) = &ack {
            relay::write_ack(changes, packet, bytes);
            return;
        }
        changes.extend(self.changes);
        touched.prices.extend(self.touched.prices);
        touched.swaps.extend(self.touched.swaps);
        if let ReceiveAck::Success(bytes) = ack {
            relay::write_ack(changes, packet, &bytes);
        }
        // Forwarded packets get their acknowledgement on the return leg.
    }
}

pub(in crate::replay) enum Outcome {
    Data(Vec<u8>),
    CallbackOutOfGas,
}

// Every callback receives the complete acknowledgement whose bytes were
// proven by the relay, including the remote error on a refund.
struct CheckedAck {
    wire: Binary,
    error: Option<String>,
}

impl CheckedAck {
    fn parse(bytes: &[u8]) -> Result<Self> {
        use acknowledgement::DecodedResponse;
        let ack = acknowledgement::decode_json(bytes).map_err(anyhow::Error::msg)?;
        // The replay subset requires a nonempty response. Preserve the
        // transfer codec's exact escaping in the authenticated callback.
        match &ack {
            DecodedResponse::Result(Some(data)) => {
                ensure!(!data.is_empty(), "empty acknowledgement result");
            }
            DecodedResponse::Error(error) => {
                ensure!(!error.trim().is_empty(), "empty acknowledgement error");
            }
            DecodedResponse::Empty | DecodedResponse::Result(None) => {
                bail!("empty acknowledgement result");
            }
        }
        let response = ack.as_response();
        let wire = response.marshal_json();
        ensure!(wire == bytes, "noncanonical transfer acknowledgement");
        let error = match ack {
            DecodedResponse::Error(message) => Some(message),
            _ => None,
        };
        Ok(Self {
            wire: Binary::from(wire),
            error,
        })
    }

    // Match the field order and spaces in v0.0.22 OnAcknowledgementPacketOverride.
    fn callback(&self, packet: &Packet) -> Result<Vec<u8>> {
        let channel = serde_json::to_string(&packet.source_channel)?;
        let ack = serde_json::to_string(&self.wire)?;
        Ok(format!(
            r#"{{"ibc_lifecycle_complete": {{"ibc_ack": {{"channel": {channel}, "sequence": {}, "ack": {ack}, "success": {}}}}}}}"#,
            packet.sequence,self.error.is_none()
        ).into_bytes())
    }
}

// x/ibc-hooks v0.0.22 charges the full CallbackGasLimit after a
// failed sudo call. With a smaller total gas budget the whole transaction
// must run out of gas, independent of its gas consumption so far.
const CALLBACK_GAS_LIMIT: i64 = 5_000_000;

fn refund_exhausts_callback(
    state: &impl Store,
    packet: &Packet,
    data: &Transfer,
    gas_wanted: i64,
) -> Result<bool> {
    let owner = bank::address(&data.sender)?;
    if state
        .get(wasmd::STORE, &wasmd::contract_key(&owner))?
        .is_some()
    {
        return Ok(false);
    }
    ensure!(
        (1..CALLBACK_GAS_LIMIT).contains(&gas_wanted),
        "cannot establish callback gas exhaustion"
    );
    // Reconstruct the refund in a private batch. The exhausted callback
    // rolls back both the bank operations and the rate limiter's undo.
    tx::existing_recipient(state, &owner)?;
    data.refund_tokens(state, (&packet.source_port, &packet.source_channel))?;
    Ok(true)
}

impl<S: OrderedStore> Dispatch<'_, '_, S> {
    pub(in crate::replay) fn apply_message(
        &mut self,
        tx: &tx::Authenticated,
        message: &crate::replay::Any,
    ) -> Result<Outcome> {
        let sender = &tx.sender;
        let msg = &message.value;
        let data = match message.type_url.as_str() {
            tx::amino::EXECUTE => self.apply(sender, msg)?,
            super::EXEC => self.exec(sender, msg, tx.messages.len())?,
            crate::replay::ibc::TRANSFER => self
                .transfer(sender, &decode_transfer(msg)?)?
                .encode_to_vec(),
            relay::RECV => self.receive(sender, msg)?,
            relay::ACK => return self.acknowledge(sender, msg, tx.gas_wanted),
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
        let mut cache = ReceiveCache::default();
        let ack = {
            let view = self.changes.overlay(self.store);
            let mut app = Dispatch::new(
                &view,
                &mut cache.changes,
                self.vm,
                self.index,
                self.header,
                &mut cache.touched,
            );
            app.receive_transfer(&packet)?
        };
        cache.finish(ack, &packet, self.changes, self.touched);
        Ok(MsgRecvPacketResponse {
            result: ResponseResultType::Success as i32,
        }
        .encode_to_vec())
    }

    fn update_limit(&mut self, action: Limit, packet: &Packet, data: &Transfer) -> Result<()> {
        let limiter: String =
            serde_json::from_slice(&read(self.store, "params", b"rate-limited-ibc/contract")?)?;
        if limiter.is_empty() {
            return Ok(());
        }
        bank::address(&limiter)?;
        let body = action.message(packet, data)?;
        let (writes, result) = self
            .vm
            .dispatch_result(
                &self.changes.overlay(self.store),
                self.index,
                &limiter,
                None,
                &body,
            )
            .context("updating IBC rate limits")?;
        action.check(result)?;
        // The Go middleware invokes Sudo directly on the message context.
        self.changes.extend(writes);
        Ok(())
    }

    fn receive_transfer(&mut self, packet: &Packet) -> Result<ReceiveAck> {
        let Some(mut data) = Transfer::incoming(self.store, &self.header.chain_id, packet)? else {
            // Denom alias ErrForwardDisabled, before the rate limiter.
            return Ok(ReceiveAck::Error(acknowledgement::error(2)));
        };
        let channel = &packet.destination_channel;
        let route = forward::Decision::parse(packet, &data)?;
        let call = if matches!(route, forward::Decision::Deliver) {
            data.prepare(channel)?
        } else {
            None
        };
        // The rate limiter wraps packet forwarding. Even a rejected
        // route must pass it before the inner middleware can reply.
        if data.receiver.len() >= 4096 {
            // x/ibc-rate-limit ValidateReceiverAddress returns ErrBadMessage.
            return Ok(ReceiveAck::Error(acknowledgement::error(3)));
        }
        self.update_limit(Limit::Receive, packet, &data)?;
        let forward = match route {
            forward::Decision::Reject(bytes) => return Ok(ReceiveAck::Error(bytes)),
            forward::Decision::Deliver => None,
            forward::Decision::Forward(request) => {
                data.receiver.clone_from(&request.account);
                Some(request)
            }
        };
        let params: Params = decode(&read(self.store, transfer::PORT_ID, transfer::PARAMS_KEY)?)?;
        ensure!(params.receive_enabled, "IBC receives disabled");
        ensure!(!data.sender.trim().is_empty(), "empty transfer sender");
        let (denom, received) = data.receive_tokens(&self.changes.overlay(self.store), packet)?;
        self.changes.extend(received);
        if let Some(request) = forward {
            let msg = request.transfer(&data, &denom, self.header.time.unix_nanos())?;
            request.metadata.send_then_record(
                self,
                |dispatch| {
                    dispatch
                        .transfer(&request.account, &msg)
                        .map(|sent| sent.sequence)
                },
                |dispatch, key| {
                    request.remember(dispatch.store, dispatch.changes, packet, &data.sender, key)
                },
            )?;
            Ok(ReceiveAck::Forwarded)
        } else if let Some(call) = call {
            let funds = Coin::new(data.amount.parse::<u128>()?, &denom);
            ReceiveAck::hook(self.execute(
                &data.receiver,
                &call.contract,
                vec![funds],
                &call.message,
                0,
            ))
        } else {
            Ok(ReceiveAck::Success(relay::SUCCESS.to_vec()))
        }
    }

    fn acknowledge(&mut self, signer: &str, msg: &[u8], gas_wanted: i64) -> Result<Outcome> {
        let msg: MsgAcknowledgement = decode(msg)?;
        let ack = CheckedAck::parse(&msg.acknowledgement)?;
        let (packet, callback) =
            relay::acknowledge(self.store, self.header, signer, msg, self.changes)?;
        let mut data = Transfer::decode(&packet.data)?;
        alias::rewrite_refund(self.store, &self.header.chain_id, &mut data.denom)?;
        let exhausted = if let Some(contract) = &callback {
            ensure!(&data.sender == contract, "unexpected packet callback");
            ack.error.is_some() && refund_exhausts_callback(self.store, &packet, &data, gas_wanted)?
        } else {
            false
        };
        // The underlying app settles first. A live callback can spend the
        // refund in a bank submessage in the same transaction.
        if ack.error.is_some() && !exhausted {
            self.update_limit(Limit::UndoSend, &packet, &data)?;
        }
        // A pending forward consumes the error itself. Refunding the
        // intermediary through ICS-20 as well would pay the packet twice.
        let forwarded = forward::settle(
            self.store,
            self.changes,
            &packet,
            &data,
            &ack,
            callback.is_some(),
        )?;
        // Even the rolled-back callback path needs proof that there
        // is no competing packet-forward handler for this sequence.
        if exhausted {
            return Ok(Outcome::CallbackOutOfGas);
        }
        if ack.error.is_some() && !forwarded {
            let (_, refund) = data.refund_tokens(
                &self.changes.overlay(self.store),
                (&packet.source_port, &packet.source_channel),
            )?;
            self.changes.extend(refund);
        }
        if let Some(contract) = callback {
            bank::address(&contract)?;
            self.call(&contract, None, &ack.callback(&packet)?, 0)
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
