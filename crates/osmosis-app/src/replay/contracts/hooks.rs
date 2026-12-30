//! Tokenfactory listeners for bank sends dispatched from Wasm and ICS-20.
//!
//! The two SDK passes both run before the debit. They use a private event
//! manager and the same transaction cache, including any listener writes.

use super::{Dispatch, balances, events, send};
use crate::replay::meter::Meter;
use crate::wasm::{ContractRejection, Runtime, SudoGas, TransferOutOfGas};
use anyhow::{Context as _, Result, bail, ensure};
use bech32::{ToBase32, Variant};
use celestia_proto::ibc::applications::transfer::v1::MsgTransfer;
use cosmos_sdk_coins::bank::SendStep;
use cosmos_sdk_ibc::transfer::{PORT_ID, SendAction};
use cosmos_sdk_math::Int;
use cosmos_sdk_store::{tokenfactory, wasmd};
use cosmwasm_std::ContractResult;
use osmosis_state::{Changes, OrderedStore, Store};
use serde::Serialize;

// x/tokenfactory/types.BeforeSendHookGasLimit. A candidate must still
// match the parent transaction's authenticated result and the next root.
pub(super) const LISTENER_GAS: u64 = 500_000;

// Go uses structs and writes these fields in declaration order.
#[derive(Serialize)]
#[serde(rename_all = "snake_case")]
enum Request<'a> {
    BlockBeforeSend(Payment<'a>),
    TrackBeforeSend(Payment<'a>),
}

#[derive(Serialize)]
struct Payment<'a> {
    from: &'a str,
    to: &'a str,
    amount: Amount<'a>,
}

#[derive(Serialize)]
struct Amount<'a> {
    denom: &'a str,
    amount: &'a str,
}

impl<S: OrderedStore> Dispatch<'_, '_, S> {
    pub(super) fn pay(&mut self, msg: &send::Send, writes: &mut Changes) -> Result<Vec<u8>> {
        let store = self.changes.overlay(self.store);
        let owner = balances::address(&msg.from)?;
        send::pay_with_hooks(&store, &owner, &[], msg, writes, |step, staged| {
            notify(self.vm, self.index, &store, staged, msg, step, None)
        })
    }
}

// The bank sees the local denomination and the resolved amount. The
// counterparty address and the packet denomination belong to ICS-20.
pub(super) fn outbound(
    vm: &mut Runtime<'_>,
    index: u32,
    store: &impl OrderedStore,
    msg: &MsgTransfer,
    action: SendAction,
    value: &Int,
    mut parent: Option<&mut Meter>,
) -> Result<Changes> {
    let token = msg.token.as_ref().context("missing transfer token")?;
    let to = match action {
        SendAction::Burn => events::module(PORT_ID)?,
        SendAction::Escrow(addr) => bech32::encode("osmo", addr.to_base32(), Variant::Bech32)?,
    };
    let payment = send::Send {
        from: msg.sender.clone(),
        to,
        coins: vec![super::Coin {
            denom: token.denom.clone(),
            amount: value.marshal(),
        }],
    };
    let mut delta = Changes::default();
    for step in [SendStep::BlockBeforeSend, SendStep::TrackBeforeSend] {
        notify(
            vm,
            index,
            store,
            &mut delta,
            &payment,
            step,
            parent.as_deref_mut(),
        )?;
    }
    Ok(delta)
}

fn notify(
    vm: &mut Runtime<'_>,
    index: u32,
    store: &impl OrderedStore,
    staged: &mut Changes,
    msg: &send::Send,
    step: SendStep,
    mut parent: Option<&mut Meter>,
) -> Result<()> {
    for coin in &msg.coins {
        let state = staged.overlay(store);
        let key = tokenfactory::before_send_hook_key(&coin.denom);
        let binding = match parent.as_deref_mut() {
            Some(meter) => meter.listener(&state, &key)?,
            None => state.get(tokenfactory::STORE, &key)?,
        };
        let Some(raw) = binding else {
            continue;
        };
        if raw.is_empty() {
            continue;
        }
        let contract = std::str::from_utf8(&raw)?;
        let addr = balances::address(contract)?;
        let limit = parent
            .as_ref()
            .map_or(LISTENER_GAS, |m| m.listener_limit(LISTENER_GAS));
        let child = Meter::new(limit);
        if state
            .get(wasmd::STORE, &wasmd::contract_key(&addr))?
            .is_none()
        {
            // The listener stops this pass on "no such contract", after
            // charging its child for the absent contract record.
            if let Some(meter) = parent {
                meter.charge_listener(child.missing_contract(&state, &addr)?)?;
            }
            return Ok(());
        }
        let payment = Payment {
            from: &msg.from,
            to: &msg.to,
            amount: Amount {
                denom: &coin.denom,
                amount: std::str::from_utf8(&coin.amount)?,
            },
        };
        let request = match step {
            SendStep::BlockBeforeSend => Request::BlockBeforeSend(payment),
            SendStep::TrackBeforeSend => Request::TrackBeforeSend(payment),
            _ => bail!("unexpected bank step"),
        };
        let payload = serde_json::to_vec(&request)?;
        let meter = child.sudo_meter(&state, contract)?;
        let mut gas = SudoGas::new(meter);
        let (delta, result) = vm
            .metered_sudo(&state, index, contract, &payload, &mut gas)
            .map_err(|err| {
                if err.is::<TransferOutOfGas>() {
                    // This is a child meter. It cannot prove code 11 for the transaction.
                    anyhow::anyhow!("tokenfactory listener exceeded its gas limit")
                } else {
                    err
                }
            })?;
        ensure!(gas.complete, "unmetered tokenfactory listener query");
        if let Some(meter) = parent.as_deref_mut() {
            meter.charge_listener(gas.meter.consumed())?;
        }
        if let ContractResult::Err(reason) = &result
            && !reason.is_empty()
            && (step == SendStep::TrackBeforeSend || reason.contains("no such contract"))
        {
            // TrackBeforeSend suppresses contract rejections and stops
            // iterating. Sudo shares its caller's store even on rejection.
            staged.extend(delta);
            return Ok(());
        }
        let response = ContractRejection::response("execution", result)?;
        if let Err(err) = events::Events::default().call("sudo", contract, &response) {
            if err.is::<events::InvalidEvent>()
                && (step == SendStep::TrackBeforeSend
                    || err.to_string().contains("no such contract"))
            {
                staged.extend(delta);
                return Ok(());
            }
            return Err(err);
        }
        ensure!(
            response.messages.is_empty(),
            "nested tokenfactory listener messages unsupported"
        );
        staged.extend(delta);
    }
    Ok(())
}
