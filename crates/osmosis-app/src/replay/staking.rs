//! Bonded delegations, validator power and time-ordered staking queues.

pub(super) mod delegate;
pub(super) mod edit;
pub(super) mod power;
mod rotation;
pub(super) mod slash;
pub(super) use rotation::{load as ranked_validator, voting_params};
mod validators;

use anyhow::{Context as _, Result, ensure};
use celestia_proto::cosmos::staking::v1beta1::{
    DvPair, DvPairs, DvvTriplet, DvvTriplets, Params, Redelegation, UnbondingDelegation,
};
use cosmos_sdk_store::{length_prefixed, staking as keys};
use cosmos_sdk_types::time::unix_nanos;
use ctypes::Time;
use osmosis_state::{Changes, OrderedStore, Store};
use prost::Message;

use super::{amount, balances, begin, decode, read, tx};

const STORE: &str = "staking";
const MAX_TIMES: usize = 64;
const MAX_RECORDS: usize = 256;
const MAX_BYTES: usize = 64 * 1024;

pub(crate) fn operator(s: &str) -> Result<Vec<u8>> {
    let bytes =
        cosmos_sdk_types::address::bech32::Codec::Sdk("osmovaloper").decode(s.as_bytes())?;
    ensure!(bytes.len() == 20, "invalid validator operator");
    Ok(bytes)
}

/// A key shorter than a queue timestamp cannot itself be a queue key. After
/// each leaf, seek just past the full key. Both gaps are provable remotely.
fn visit(
    store: &impl OrderedStore,
    range: std::ops::Range<Vec<u8>>,
    changes: &mut Changes,
    mut complete: impl FnMut(Vec<u8>, &[u8], &mut Changes) -> Result<()>,
) -> Result<()> {
    // Include a queue row exactly at the cutoff. Pending entries
    // can create a row or replace its value at an existing timestamp.
    let mut seek = range.start;
    let upper = range.end;
    for count in 0..=MAX_TIMES {
        let Some(leaf) = changes
            .overlay(store)
            .first_in_range(STORE, &seek, &upper, false)
            .with_context(|| format!("staking queue at {}", hex::encode(&seek)))?
        else {
            break;
        };
        ensure!(leaf.key > seek, "nonincreasing staking queue");
        if leaf.key >= upper {
            break;
        }
        ensure!(
            leaf.key.len() + 1 == upper.len() && count < MAX_TIMES && leaf.value.len() <= MAX_BYTES,
            "unsupported staking queue key or size"
        );
        seek = leaf.key.clone();
        seek.push(0);
        complete(leaf.key, &leaf.value, changes)?;
    }
    Ok(())
}

pub(super) fn complete(
    store: &impl OrderedStore,
    time: Time,
    height: i64,
    changes: &mut Changes,
    removals: &mut super::rewards::removal::Removals,
) -> Result<()> {
    let formatted = begin::timestamp(time)?;
    validators::complete(store, formatted.as_bytes(), removals, height, changes)?;
    let now = unix_nanos(time.seconds, time.nanos);
    let mut remaining = MAX_RECORDS;
    // A redelegation can inherit a source validator's unbonding
    // deadline that already matured while executing this block.
    visit(
        store,
        keys::MaturityQueue::Unbondings.range(formatted.as_bytes()),
        changes,
        |key, raw, changes| {
            changes.remove(STORE, key);
            let batch: DvPairs = decode(raw)?;
            ensure!(
                batch.pairs.len() <= remaining,
                "too many staking completions"
            );
            remaining -= batch.pairs.len();
            for pair in batch.pairs {
                unbond(store, changes, now, &pair)?;
            }
            Ok(())
        },
    )?;
    visit(
        store,
        keys::MaturityQueue::Redelegations.range(formatted.as_bytes()),
        changes,
        |key, raw, changes| {
            changes.remove(STORE, key);
            let batch: DvvTriplets = decode(raw)?;
            ensure!(
                batch.triplets.len() <= remaining,
                "too many staking completions"
            );
            remaining -= batch.triplets.len();
            for triplet in batch.triplets {
                redelegate(store, changes, now, &triplet)?;
            }
            Ok(())
        },
    )
}

fn bond_denom(store: &impl Store) -> Result<String> {
    let params: Params = decode(&read(store, STORE, keys::PARAMS)?)?;
    ensure!(params.bond_denom == "uosmo", "unexpected staking token");
    Ok(params.bond_denom)
}

/// A missing primary removes every index. An empty index value still counts as a write.
fn save_record<const N: usize>(
    changes: &mut Changes,
    keys: keys::RecordKeys<N>,
    data: Option<Vec<u8>>,
) {
    if let Some(value) = data {
        for (key, bytes) in keys.into_writes(value) {
            changes.set(STORE, key, bytes);
        }
    } else {
        for key in keys.into_keys() {
            changes.remove(STORE, key);
        }
    }
}

// Run the bank keeper in its own cache. A failed refund must not
// publish a debit, an account rewrite or a partial credit.
fn refund_stake(
    store: &impl Store,
    changes: &mut Changes,
    delegator: &[u8],
    denom: &str,
    value: &cosmos_sdk_math::Int,
) -> Result<()> {
    use cosmos_sdk_coins::bank::{self, StakeStep, StakeTransfer};
    use cosmos_sdk_coins::staking::NOT_BONDED_POOL;
    let pool = balances::module(NOT_BONDED_POOL);
    let parent = changes.overlay(store);
    let mut writes = Changes::default();
    bank::transfer_stake(
        crate::SDK_VERSION,
        StakeTransfer::Refund,
        |step| match step {
            StakeStep::ModuleAccount => {
                let key = cosmos_sdk_store::auth::account_key(&pool);
                read(&parent, "acc", &key).context("unknown staking pool account")?;
                Ok(())
            }
            StakeStep::CheckClawback => anyhow::bail!("unexpected delegation check on refund"),
            StakeStep::Validate => {
                ensure!(value.is_positive(), "invalid staking refund");
                Ok(())
            }
            StakeStep::BlockBeforeSend | StakeStep::TrackBeforeSend => {
                super::send::check_hook_for(&parent, denom)
            }
            StakeStep::Debit => balances::adjust(&parent, &mut writes, &pool, denom, &value.neg()),
            StakeStep::TrackVesting => {
                tx::track_undelegation(&parent, &mut writes, delegator, denom, value)
            }
            StakeStep::Spent => Ok(()),
            StakeStep::Credit => balances::adjust(&parent, &mut writes, delegator, denom, value),
        },
    )?;
    changes.extend(writes);
    Ok(())
}

fn unbond(
    store: &impl OrderedStore,
    changes: &mut Changes,
    now: i128,
    pair: &DvPair,
) -> Result<()> {
    let delegator = balances::address(&pair.delegator_address)?;
    let del = length_prefixed(&delegator)?;
    let val = length_prefixed(&operator(&pair.validator_address)?)?;
    let keys = keys::unbonding_keys(&del, &val);
    let Some(raw) = changes.get(store, STORE, &keys.primary)? else {
        // A cancellation or a previous pair can already have removed it.
        return Ok(());
    };
    ensure!(raw.len() <= MAX_BYTES, "unbonding record too large");
    let mut record: UnbondingDelegation = decode(&raw)?;
    ensure!(
        record.delegator_address == pair.delegator_address
            && record.validator_address == pair.validator_address
            && record.entries.iter().all(|e| e.completion_time.is_some()),
        "inconsistent unbonding delegation"
    );
    let denom = bond_denom(store)?;
    for step in keys::completion_steps(
        crate::SDK_VERSION.store_layout(),
        &mut record.entries,
        now,
        |entry| {
            (
                entry
                    .completion_time
                    .as_ref()
                    .map_or(i128::MAX, |time| unix_nanos(time.seconds, time.nanos)),
                entry.unbonding_on_hold_ref_count,
            )
        },
        |entry| entry.unbonding_id,
    ) {
        let entry = match step {
            keys::EntryStep::DeleteIndex(id) => {
                changes.remove(STORE, keys::unbonding_index(id));
                continue;
            }
            keys::EntryStep::Settle(entry) => entry,
        };
        let value = amount(entry.balance.as_bytes())?;
        if !value.is_zero() {
            refund_stake(store, changes, &delegator, &denom, &value)?;
        }
    }
    save_record(
        changes,
        keys,
        (!record.entries.is_empty()).then(|| record.encode_to_vec()),
    );
    Ok(())
}

fn redelegate(store: &impl Store, changes: &mut Changes, now: i128, t: &DvvTriplet) -> Result<()> {
    let del = length_prefixed(&balances::address(&t.delegator_address)?)?;
    let src = length_prefixed(&operator(&t.validator_src_address)?)?;
    let dst = length_prefixed(&operator(&t.validator_dst_address)?)?;
    let keys = keys::redelegation_keys(&del, &src, &dst);
    let Some(raw) = changes.get(store, STORE, &keys.primary)? else {
        return Ok(());
    };
    ensure!(raw.len() <= MAX_BYTES, "redelegation record too large");
    let mut record: Redelegation = decode(&raw)?;
    ensure!(
        record.delegator_address == t.delegator_address
            && record.validator_src_address == t.validator_src_address
            && record.validator_dst_address == t.validator_dst_address
            && record.entries.iter().all(|e| e.completion_time.is_some()),
        "inconsistent redelegation"
    );
    // The initial balance is reported by Go. The stake moved at the start.
    bond_denom(store)?;
    for step in keys::completion_steps(
        crate::SDK_VERSION.store_layout(),
        &mut record.entries,
        now,
        |entry| {
            (
                entry
                    .completion_time
                    .as_ref()
                    .map_or(i128::MAX, |time| unix_nanos(time.seconds, time.nanos)),
                entry.unbonding_on_hold_ref_count,
            )
        },
        |entry| entry.unbonding_id,
    ) {
        match step {
            keys::EntryStep::DeleteIndex(id) => changes.remove(STORE, keys::unbonding_index(id)),
            keys::EntryStep::Settle(entry) => {
                amount(entry.initial_balance.as_bytes())?;
            }
        }
    }
    save_record(
        changes,
        keys,
        (!record.entries.is_empty()).then(|| record.encode_to_vec()),
    );
    Ok(())
}

#[cfg(test)]
mod tests;
