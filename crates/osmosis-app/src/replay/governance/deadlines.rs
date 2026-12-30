//! Process the v33 deposit and voting queues before staking rotates the
//! validator set. Keep end-block changes private until every lookup succeeds.

use super::{decode, deposit, proposal, tally};
use crate::replay::{balances, ibc, read, send, staking};
use anyhow::{Context as _, Result, ensure};
use celestia_proto::cosmos::gov::v1::{Deposit, Proposal, ProposalStatus};
use cosmos_sdk_coins::{
    CoinTotals,
    governance::{DepositDisposition, VotingOutcome},
};
use cosmos_sdk_store::{governance as keys, length_prefixed, prefix_end};
use ctypes::Time;
use osmosis_state::{Changes, Leaf, OrderedStore, Store};
use prost::Message;

const STORE: &str = "gov";
// Local replay limits. Never treat a truncated scan as a complete result.
const MAX_PROPOSALS: usize = 64;
const MAX_ENTRIES: usize = 65_536;

// The prefix and each full key followed by zero are outside the SDK
// key space. An authenticated gap at each seek proves the next entry.
fn scan(
    store: &impl OrderedStore,
    mut start: Vec<u8>,
    end: &[u8],
    limit: usize,
    mut visit: impl FnMut(Leaf) -> Result<()>,
) -> Result<()> {
    for n in 0..=limit {
        let Some(row) = store.first_in_range(STORE, &start, end, false)? else {
            return Ok(());
        };
        ensure!(n < limit, "governance replay scan limit reached");
        ensure!(
            row.key > start && row.key.as_slice() < end,
            "nonincreasing governance index"
        );
        start.clone_from(&row.key);
        start.push(0);
        visit(row)?;
    }
    anyhow::bail!("governance scan did not terminate")
}

pub(super) fn visit(
    store: &impl OrderedStore,
    prefix: &[u8],
    visit: impl FnMut(Leaf) -> Result<()>,
) -> Result<()> {
    let end = prefix_end(prefix).context("invalid governance prefix")?;
    scan(store, prefix.to_vec(), &end, MAX_ENTRIES, visit)
}

fn due(store: &impl OrderedStore, queue: u8, time: Time) -> Result<Vec<Leaf>> {
    let end = keys::queue_end(queue, time.seconds, time.nanos).context("invalid queue end")?;
    let mut items = Vec::new();
    scan(store, vec![queue], &end, MAX_PROPOSALS, |row| {
        ensure!(
            row.key.len() == end.len() + 8 && row.value.len() == 8,
            "invalid governance queue row"
        );
        items.push(row);
        Ok(())
    })?;
    Ok(items)
}

fn load(store: &impl Store, queue: u8, row: &Leaf) -> Result<Proposal> {
    let id = u64::from_be_bytes(row.value.as_slice().try_into()?);
    let p: Proposal = decode(&read(store, STORE, &keys::proposal(id))?)?;
    let (status, deadline) = if queue == keys::INACTIVE_QUEUE {
        (ProposalStatus::DepositPeriod, p.deposit_end_time)
    } else {
        (ProposalStatus::VotingPeriod, p.voting_end_time)
    };
    let t = deadline.context("missing governance deadline")?;
    ensure!(
        p.id == id && p.status == status as i32,
        "unexpected queued proposal"
    );
    ensure!(
        row.key == keys::queue_key(queue, t.seconds, t.nanos, id),
        "stale governance deadline"
    );
    Ok(p)
}

// Both expiration and cancellation settle one stored deposit at a time.
// Validate the full key before moving balances or deleting the record.
pub(super) fn visit_deposits(
    store: &impl OrderedStore,
    id: u64,
    delta: &mut Changes,
    mut pay: impl FnMut(&[u8], &str, cosmos_sdk_math::Int, &mut Changes) -> Result<()>,
) -> Result<()> {
    visit(store, &keys::deposits(id), |row| {
        let d: Deposit = decode(&row.value)?;
        let owner = balances::address(&d.depositor)?;
        ensure!(
            d.proposal_id == id && row.key == keys::deposit(id, &length_prefixed(&owner)?),
            "mismatched governance deposit"
        );
        for (denom, n) in deposit::payment(&d.amount)? {
            pay(&owner, denom, n, delta)?;
        }
        delta.remove(STORE, row.key);
        Ok(())
    })
}

fn settle(
    store: &impl OrderedStore,
    id: u64,
    effect: DepositDisposition,
    delta: &mut Changes,
) -> Result<()> {
    if effect == DepositDisposition::Retain {
        return Ok(());
    }
    let module = balances::module(STORE);
    let mut burns = CoinTotals::default();
    visit_deposits(store, id, delta, |owner, denom, n, delta| {
        if effect == DepositDisposition::Burn {
            burns.add(denom.to_owned(), n)?;
        } else {
            send::check_hook_for(store, denom)?;
            balances::transfer(store, delta, &module, owner, denom, &n)?;
        }
        Ok(())
    })?;
    for (denom, n) in burns {
        balances::burn(store, delta, &module, &denom, &n)?;
    }
    Ok(())
}

pub(in crate::replay) fn execute(
    store: &impl Store,
    now: Time,
    p: &mut Proposal,
    delta: &mut Changes,
) -> Result<()> {
    let mut cache = Changes::default();
    for msg in &p.messages {
        let action = proposal::recovery(msg)?;
        ensure!(
            proposal::validate_action(&action).is_none(),
            "unsupported governance authority or recovery IDs"
        );
        ensure!(
            balances::address(&action.signer)? == balances::module(STORE),
            "noncanonical recovery authority"
        );
        let result = ibc::recover(&cache.overlay(store), now, &action)?;
        match result {
            ibc::Recovery::Applied(writes) => cache.extend(writes),
            ibc::Recovery::Failed(reason) => {
                p.status = ProposalStatus::Failed as i32;
                p.failed_reason = format!("client recovery failed: {reason}");
                return Ok(());
            }
        }
    }
    p.status = ProposalStatus::Passed as i32;
    delta.extend(cache);
    Ok(())
}

fn expire(store: &impl OrderedStore, row: Leaf) -> Result<Changes> {
    let p = load(store, keys::INACTIVE_QUEUE, &row)?;
    let mut delta = Changes::default();
    delta.remove(STORE, row.key);
    delta.remove(STORE, keys::proposal(p.id).to_vec());
    let burn = deposit::params(store)?.burn_proposal_deposit_prevote;
    settle(
        store,
        p.id,
        DepositDisposition::inactive(crate::SDK_VERSION, burn),
        &mut delta,
    )?;
    Ok(delta)
}

fn vote_end(store: &impl OrderedStore, time: Time, row: Leaf) -> Result<Changes> {
    let mut p = load(store, keys::ACTIVE_QUEUE, &row)?;
    let mut delta = Changes::default();
    let settlement = tally::tally(store, &mut p, &mut delta)?;
    settle(store, p.id, settlement.deposits, &mut delta)?;
    delta.remove(STORE, row.key);
    let index =
        keys::voting_period(crate::SDK_VERSION, p.id).context("missing voting period index")?;
    match settlement.outcome {
        VotingOutcome::Execute => execute(store, time, &mut p, &mut delta)?,
        VotingOutcome::Reject => {
            p.status = ProposalStatus::Rejected as i32;
            p.failed_reason = "proposal did not get enough votes to pass".into();
        }
        VotingOutcome::Extend => {
            let start = p
                .voting_start_time
                .context("missing original voting start")?;
            let period = deposit::params(store)?
                .voting_period
                .context("missing ordinary voting period")?;
            let end = deposit::deadline(
                Time::from_unix(start.seconds, start.nanos),
                period.seconds,
                period.nanos,
            )?;
            p.expedited = false;
            let deadline = p.voting_end_time.get_or_insert_default();
            deadline.seconds = end.seconds;
            deadline.nanos = end.nanos;
            let key = keys::queue_key(keys::ACTIVE_QUEUE, end.seconds, end.nanos, p.id);
            delta.set(STORE, key, p.id.to_be_bytes().to_vec());
        }
    }
    if p.status == ProposalStatus::VotingPeriod as i32 {
        delta.set(STORE, index.to_vec(), vec![1]);
    } else {
        delta.remove(STORE, index.to_vec());
    }
    delta.set(STORE, keys::proposal(p.id).to_vec(), p.encode_to_vec());
    Ok(delta)
}

pub(in crate::replay) fn finish(
    store: &impl OrderedStore,
    time: Time,
    changes: &mut Changes,
) -> Result<()> {
    let state = changes.overlay(store);
    let mut staged = Changes::default();
    for row in due(&state, keys::INACTIVE_QUEUE, time)? {
        let delta = expire(&staged.overlay(&state), row)?;
        staged.extend(delta);
    }
    let voting = due(&staged.overlay(&state), keys::ACTIVE_QUEUE, time)?;
    if !voting.is_empty() {
        let ranks = staking::power::voting_ranks(store, changes)?;
        let ranked = ranks.overlay(&state);
        for row in voting {
            let delta = vote_end(&staged.overlay(&ranked), time, row)?;
            staged.extend(delta);
        }
    }
    changes.extend(staged);
    Ok(())
}
