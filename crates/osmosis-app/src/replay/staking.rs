//! Bonded delegations, validator power and time-ordered staking queues.

pub(super) mod delegate;
pub(super) mod power;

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
use bech32::{FromBase32 as _, Variant};

const STORE: &str = "staking";
const MAX_TIMES: usize = 64;
const MAX_RECORDS: usize = 256;
const MAX_BYTES: usize = 64 * 1024;

pub(in crate::replay) fn operator(s: &str) -> Result<Vec<u8>> {
    let (prefix, digits, variant) = bech32::decode(s)?;
    let bytes = Vec::from_base32(&digits)?;
    ensure!(
        prefix == "osmovaloper" && variant == Variant::Bech32 && bytes.len() == 20,
        "invalid validator operator"
    );
    Ok(bytes)
}

/// A key shorter than a queue timestamp cannot itself be a queue key. After
/// each leaf, seek just past the full key. Both gaps are provable remotely.
fn visit(
    store: &impl OrderedStore,
    end: &[u8],
    changes: &mut Changes,
    mut complete: impl FnMut(&[u8], &mut Changes) -> Result<()>,
) -> Result<()> {
    let mut seek = vec![end[0]];
    for count in 0..=MAX_TIMES {
        let Some(leaf) = store
            .neighbors(STORE, &seek)
            .with_context(|| format!("staking queue at {}", hex::encode(&seek)))?
            .right
        else {
            break;
        };
        ensure!(leaf.key > seek, "nonincreasing staking queue");
        if leaf.key.as_slice() > end {
            break;
        }
        ensure!(
            leaf.key.len() == end.len() && count < MAX_TIMES && leaf.value.len() <= MAX_BYTES,
            "unsupported staking queue key or size"
        );
        seek = leaf.key.clone();
        seek.push(0);
        changes.remove(STORE, leaf.key);
        complete(&leaf.value, changes)?;
    }
    Ok(())
}

pub(super) fn complete(store: &impl OrderedStore, time: Time, changes: &mut Changes) -> Result<()> {
    let formatted = begin::timestamp(time)?;
    let now = unix_nanos(time.seconds, time.nanos);
    let mut remaining = MAX_RECORDS;
    // No supported transaction changes the two time queues. Read them from
    // the verified parent and consult pending writes for records and balances.
    visit(
        store,
        &keys::unbonding_queue(formatted.as_bytes()),
        changes,
        |raw, changes| {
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
        &keys::redelegation_queue(formatted.as_bytes()),
        changes,
        |raw, changes| {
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

fn unbond(
    store: &impl OrderedStore,
    changes: &mut Changes,
    now: i128,
    pair: &DvPair,
) -> Result<()> {
    let delegator = balances::address(&pair.delegator_address)?;
    let del = length_prefixed(&delegator)?;
    let val = length_prefixed(&operator(&pair.validator_address)?)?;
    let key = keys::unbonding(&del, &val);
    let Some(raw) = changes.get(store, STORE, &key)? else {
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
    for entry in keys::mature_entries(&mut record.entries, now, |entry| {
        (
            entry
                .completion_time
                .as_ref()
                .map_or(i128::MAX, |time| unix_nanos(time.seconds, time.nanos)),
            entry.unbonding_on_hold_ref_count,
        )
    }) {
        changes.remove(STORE, keys::unbonding_index(entry.unbonding_id));
        let value = amount(entry.balance.as_bytes())?;
        if !value.is_zero() {
            // Vesting accounts need separate vesting and delegation accounting.
            tx::existing_recipient(&changes.overlay(store), &delegator)?;
            balances::transfer(
                store,
                changes,
                &balances::module("not_bonded_tokens_pool"),
                &delegator,
                &denom,
                &value,
            )?;
        }
    }
    let index = keys::unbonding_by_validator(&del, &val);
    if record.entries.is_empty() {
        changes.remove(STORE, key);
        changes.remove(STORE, index);
    } else {
        changes.set(STORE, key, record.encode_to_vec());
        changes.set(STORE, index, Vec::new());
    }
    Ok(())
}

fn redelegate(store: &impl Store, changes: &mut Changes, now: i128, t: &DvvTriplet) -> Result<()> {
    let del = length_prefixed(&balances::address(&t.delegator_address)?)?;
    let src = length_prefixed(&operator(&t.validator_src_address)?)?;
    let dst = length_prefixed(&operator(&t.validator_dst_address)?)?;
    let key = keys::redelegation(&del, &src, &dst);
    let Some(raw) = changes.get(store, STORE, &key)? else {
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
    for entry in keys::mature_entries(&mut record.entries, now, |entry| {
        (
            entry
                .completion_time
                .as_ref()
                .map_or(i128::MAX, |time| unix_nanos(time.seconds, time.nanos)),
            entry.unbonding_on_hold_ref_count,
        )
    }) {
        amount(entry.initial_balance.as_bytes())?;
        changes.remove(STORE, keys::unbonding_index(entry.unbonding_id));
    }
    let indexes = [
        keys::redelegation_by_source(&del, &src, &dst),
        keys::redelegation_by_destination(&del, &src, &dst),
    ];
    if record.entries.is_empty() {
        changes.remove(STORE, key);
        for index in indexes {
            changes.remove(STORE, index);
        }
    } else {
        changes.set(STORE, key, record.encode_to_vec());
        for index in indexes {
            changes.set(STORE, index, Vec::new());
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests;
