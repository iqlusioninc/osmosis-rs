//! v1 MsgCancelProposal. The message has no registered legacy Amino name.
use super::{deadlines, decode, deposit, tx};
use crate::replay::{balances, rewards, send};
use anyhow::{Context as _, Result, ensure};
use bech32::{ToBase32 as _, Variant};
use celestia_proto::cosmos::gov::v1;
use cosmos_sdk_coins::{
    CoinTotals,
    governance::{ChargeDestination, cancellation_payment, check_cancellation},
};
use cosmos_sdk_math::LegacyDec;
use cosmos_sdk_store::governance as keys;
use ctypes::Header;
use osmosis_state::{Changes, OrderedStore, Store};
use prost::Message;

pub(in crate::replay) const CANCEL: &str = "/cosmos.gov.v1.MsgCancelProposal";
const STORE: &str = "gov";

pub(in crate::replay) enum Outcome {
    Cancelled(Vec<u8>),
    Rejected(u32),
}

fn route(
    store: &impl Store,
    changes: &mut Changes,
    destination: &str,
    charges: CoinTotals,
) -> Result<()> {
    let coins: Vec<_> = charges.into_iter().collect();
    if coins.is_empty() {
        return Ok(());
    }
    let module = balances::module(STORE);
    let distribution = bech32::encode(
        "osmo",
        balances::module("distribution").to_base32(),
        Variant::Bech32,
    )?;
    match ChargeDestination::resolve(destination, &distribution) {
        ChargeDestination::Burn => {
            for (denom, n) in &coins {
                balances::burn(store, changes, &module, denom, n)?;
            }
        }
        ChargeDestination::CommunityPool => {
            let funds: Vec<_> = coins.iter().map(|(d, n)| (d.as_str(), n.clone())).collect();
            rewards::community::fund(store, changes, &module, &funds)?;
        }
        ChargeDestination::Account(address) => {
            let to = balances::address(address)?;
            for (denom, n) in &coins {
                send::check_hook_for(store, denom)?;
                balances::transfer(store, changes, &module, &to, denom, n)?;
            }
            tx::ensure_recipient(store, changes, &to)?;
        }
    }
    Ok(())
}

fn pay(store: &impl OrderedStore, id: u64, changes: &mut Changes) -> Result<()> {
    let params = deposit::params(store)?;
    let rate = LegacyDec::from_str_go(&params.proposal_cancel_ratio)?;
    ensure!(
        !rate.is_negative() && rate <= LegacyDec::one(),
        "invalid cancellation ratio"
    );
    let module = balances::module(STORE);
    let mut charges = CoinTotals::default();
    deadlines::visit_deposits(store, id, changes, |owner, denom, n, delta| {
        let split = cancellation_payment(&n, &rate)?;
        if !split.refund.is_zero() {
            send::check_hook_for(store, denom)?;
            balances::transfer(store, delta, &module, owner, denom, &split.refund)?;
        }
        charges.add(denom.into(), split.charge)?;
        Ok(())
    })?;
    route(store, changes, &params.proposal_cancel_dest, charges)
}

pub(in crate::replay) fn apply(
    store: &impl OrderedStore,
    header: &Header,
    sender: &tx::Authenticated,
    raw: &[u8],
    writes: &mut Changes,
) -> Result<Outcome> {
    ensure!(
        crate::SDK_VERSION.has_proposal_cancellation(),
        "SDK has no cancellation route"
    );
    let msg: v1::MsgCancelProposal = decode(raw)?;
    ensure!(
        msg.proposer == sender.sender,
        "cancellation signer mismatch"
    );
    let id = msg.proposal_id;
    let key = keys::proposal(id);
    let Some(raw) = store.get(STORE, &key)? else {
        // The message server returns the unwrapped collections error.
        return Ok(Outcome::Rejected(1));
    };
    let proposal: v1::Proposal = decode(&raw)?;
    ensure!(proposal.id == id, "mismatched governance proposal");
    let end = proposal.voting_end_time.map(|t| (t.seconds, t.nanos));
    let now = header.time;
    if let Err(e) = check_cancellation(
        &proposal.proposer,
        &msg.proposer,
        proposal.status,
        end,
        (now.seconds, now.nanos),
    ) {
        return Ok(Outcome::Rejected(e.code()));
    }
    let mut changes = Changes::default();
    pay(store, id, &mut changes)?;
    if proposal.voting_start_time.is_some() {
        deadlines::visit(store, &keys::votes(id), |row| {
            changes.remove(STORE, row.key);
            Ok(())
        })?;
    }
    if let Some(t) = proposal.deposit_end_time {
        changes.remove(
            STORE,
            keys::queue_key(keys::INACTIVE_QUEUE, t.seconds, t.nanos, id),
        );
    }
    if let Some(t) = proposal.voting_end_time {
        changes.remove(
            STORE,
            keys::queue_key(keys::ACTIVE_QUEUE, t.seconds, t.nanos, id),
        );
        let active = keys::voting_period(crate::SDK_VERSION, id).context("missing voting index")?;
        changes.remove(STORE, active.to_vec());
    }
    changes.remove(STORE, key.to_vec());
    let mut result = v1::MsgCancelProposalResponse {
        proposal_id: id,
        canceled_height: u64::try_from(header.height)?,
        ..Default::default()
    };
    let time = result.canceled_time.get_or_insert_default();
    time.seconds = now.seconds;
    time.nanos = now.nanos;
    writes.extend(changes);
    Ok(Outcome::Cancelled(result.encode_to_vec()))
}
