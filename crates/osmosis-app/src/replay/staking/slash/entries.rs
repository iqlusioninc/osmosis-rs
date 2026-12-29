//! Slash withdrawals and outgoing redelegations in SDK iteration order.

use anyhow::{Context as _, Result, ensure};
use celestia_proto::cosmos::staking::v1beta1::{Redelegation, UnbondingDelegation};
use cosmos_sdk_coins::staking::{
    RedelegationEntry, RedelegationSlash, RedelegationTotals, UnbondingEntry, UnbondingSlash,
};
use cosmos_sdk_math::{Int, LegacyDec};
use cosmos_sdk_store::{length_prefixed, staking as keys};
use cosmos_sdk_types::time::unix_nanos;
use osmosis_state::{Changes, OrderedStore, Store};
use prost::Message;

use super::super::{
    MAX_BYTES, MAX_RECORDS, STORE, amount, balances, decode, delegate, operator, save_record,
};
use crate::replay::BlockContext;

pub(super) fn withdrawal<'a>(
    store: &impl Store,
    changes: &mut Changes,
    key: &[u8],
    height: i64,
    now_ns: i128,
    factor: &'a LegacyDec,
) -> Result<UnbondingSlash<'a>> {
    let mut slash = UnbondingSlash::new(crate::SDK_VERSION, height, now_ns, factor);
    let found = update_withdrawal(store, changes, key, |entry, held| slash.apply(entry, held))?;
    ensure!(found, "missing indexed unbonding delegation");
    Ok(slash)
}

// The same withdrawal can be charged once for its own validator and
// again for a previous source. Always read through pending writes.
fn update_withdrawal(
    store: &impl Store,
    changes: &mut Changes,
    key: &[u8],
    mut apply: impl FnMut(UnbondingEntry<'_>, bool) -> cosmos_sdk_math::Result<Option<Int>>,
) -> Result<bool> {
    let Some(bytes) = changes.get(store, STORE, key)? else {
        return Ok(false);
    };
    ensure!(bytes.len() <= MAX_BYTES, "unbonding record too large");
    let mut record: UnbondingDelegation = decode(&bytes)?;
    let del = length_prefixed(&balances::address(&record.delegator_address)?)?;
    let val = length_prefixed(&operator(&record.validator_address)?)?;
    let keys = keys::unbonding_keys(&del, &val);
    ensure!(keys.primary == key, "wrong indexed unbonding delegation");
    ensure!(
        record.entries.len() <= MAX_RECORDS,
        "too many withdrawal entries"
    );
    let mut modified = false;
    for entry in &mut record.entries {
        let time = entry
            .completion_time
            .as_ref()
            .context("missing withdrawal time")?;
        let initial = amount(entry.initial_balance.as_bytes())?;
        let balance = amount(entry.balance.as_bytes())?;
        ensure!(balance <= initial, "invalid withdrawal balance");
        let charge = UnbondingEntry {
            creation_height: entry.creation_height,
            completion_ns: unix_nanos(time.seconds, time.nanos),
            initial_balance: &initial,
            balance: &balance,
        };
        if let Some(next) = apply(charge, entry.unbonding_on_hold_ref_count > 0)? {
            entry.balance = next.to_string();
            modified = true;
        }
    }
    if modified {
        save_record(changes, keys, Some(record.encode_to_vec()));
    }
    Ok(true)
}

pub(super) fn outgoing(
    store: &impl OrderedStore,
    changes: &mut Changes,
    context: &mut BlockContext<'_>,
    key: &[u8],
    height: i64,
    factor: &LegacyDec,
) -> Result<RedelegationTotals> {
    let raw = changes
        .get(store, STORE, key)?
        .context("missing indexed redelegation")?;
    ensure!(raw.len() <= MAX_BYTES, "redelegation record too large");
    let record: Redelegation = decode(&raw)?;
    let del = length_prefixed(&balances::address(&record.delegator_address)?)?;
    let src = length_prefixed(&operator(&record.validator_src_address)?)?;
    let dst = length_prefixed(&operator(&record.validator_dst_address)?)?;
    ensure!(
        src != dst && keys::redelegation(&del, &src, &dst) == key,
        "wrong indexed redelegation"
    );
    ensure!(
        record.entries.len() <= MAX_RECORDS,
        "too many redelegation entries"
    );
    let withdrawal = keys::unbonding(&del, &dst);
    let mut slash = RedelegationSlash::new(
        crate::SDK_VERSION,
        height,
        context.header.time.unix_nanos(),
        factor,
    );
    for entry in &record.entries {
        let end = entry
            .completion_time
            .as_ref()
            .context("missing redelegation time")?;
        let initial = amount(entry.initial_balance.as_bytes())?;
        let shares = LegacyDec::unmarshal(entry.shares_dst.as_bytes())?;
        let Some(mut debit) = slash.assess(RedelegationEntry {
            creation_height: entry.creation_height,
            completion_ns: unix_nanos(end.seconds, end.nanos),
            on_hold: entry.unbonding_on_hold_ref_count > 0,
            initial_balance: &initial,
            shares_dst: &shares,
        })?
        else {
            continue;
        };
        if debit.check_unbonding() {
            update_withdrawal(store, changes, &withdrawal, |entry, held| {
                debit.apply(entry, held)
            })?;
        }
        let Some(requested) = debit.shares()? else {
            continue;
        };
        let mut writes = Changes::default();
        if let Some((status, tokens)) = delegate::slash_destination(
            &changes.overlay(store),
            &mut writes,
            context,
            &record.delegator_address,
            &record.validator_dst_address,
            requested,
        )? {
            slash.record_unbond(status, &tokens)?;
            changes.extend(writes);
        }
    }
    Ok(slash.finish())
}
