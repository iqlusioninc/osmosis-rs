//! v33 lockup EndBlocker. Drain the synthetic time index before
//! releasing escrow, including records expiring exactly at block time.

use super::{
    PeriodLock, STORE, accumulation, amount, balances, decode, prefix_end, send, tx, unlock,
};
use anyhow::{Context as _, Result, ensure};
use cosmos_sdk_types::time::{GO_ZERO_UNIX_SECONDS, duration_from_proto, validate_timestamp};
use ctypes::Time;
use osmosis_state::{Changes, Leaf, OrderedStore, Store};
use prost::Message;
use prost_types::{Duration, Timestamp};

const SYNTHETIC: &[u8] = &[0x10];
const NATIVE: &[u8] = &[4, 255, 11];
const MAX_PAYOUTS: usize = 1_000;

#[derive(Clone, Message)]
struct SyntheticLock {
    #[prost(uint64, tag = "1")]
    id: u64,
    #[prost(string, tag = "2")]
    denom: String,
    #[prost(message, required, tag = "3")]
    end: Timestamp,
    #[prost(message, required, tag = "4")]
    duration: Duration,
}

fn ns(duration: &Duration) -> Result<u64> {
    Ok(u64::try_from(duration_from_proto(
        duration.seconds,
        duration.nanos,
    )?)?)
}

fn timestamp_key(prefix: &[u8], seconds: i64, nanos: i32) -> Result<Vec<u8>> {
    validate_timestamp(seconds, nanos)?;
    Ok([prefix, &[255], &unlock::time_key(seconds, nanos)].concat())
}

fn load(store: &impl Store, changes: &Changes, id: u64) -> Result<PeriodLock> {
    let raw = changes
        .get(store, STORE, &unlock::lock_key(id))?
        .context("missing underlying lock")?;
    let lock: PeriodLock = decode(&raw)?;
    ensure!(id != 0 && id == lock.id, "lockup id mismatch");
    Ok(lock)
}

fn decrease(
    store: &impl OrderedStore,
    changes: &mut Changes,
    denom: &str,
    duration: u64,
    raw: &[u8],
) -> Result<()> {
    let value = amount(raw)?;
    ensure!(value.is_positive(), "nonpositive lock balance");
    let mut staged = Changes::default();
    accumulation::increase(
        &changes.overlay(store),
        &mut staged,
        denom,
        duration,
        &value.neg(),
    )?;
    changes.extend(staged);
    Ok(())
}

fn remove_synthetic(store: &impl OrderedStore, changes: &mut Changes, row: Leaf) -> Result<()> {
    let synth: SyntheticLock = decode(&row.value)?;
    ensure!(!synth.denom.is_empty(), "empty synthetic denom");
    let id = synth.id.to_be_bytes();
    let suffix = [id.as_slice(), &[255], synth.denom.as_bytes()].concat();
    let stamp = timestamp_key(SYNTHETIC, synth.end.seconds, synth.end.nanos)?;
    ensure!(
        row.key == [stamp.as_slice(), &[255], &suffix].concat(),
        "synthetic deadline mismatch"
    );
    let lock = load(store, changes, synth.id)?;
    let [coin] = lock.coins.as_slice() else {
        anyhow::bail!("synthetic lock requires one coin")
    };
    let owner = balances::address(&lock.owner)?;
    let object = [b"\x0f\xff".as_slice(), &suffix].concat();
    ensure!(
        changes.get(store, STORE, &object)?.as_deref() == Some(row.value.as_slice()),
        "synthetic lock index mismatch"
    );
    changes.remove(STORE, row.key);
    changes.remove(STORE, object);
    for key in unlock::reference_keys(
        &lock,
        &owner,
        4,
        ns(&synth.duration)?,
        &synth.end,
        Some(&synth.denom),
    ) {
        changes.remove(STORE, key);
    }
    // v33 deleteSyntheticLockupWithObject decreases the native duration,
    // even when the synthetic duration was shorter at creation.
    decrease(
        store,
        changes,
        &synth.denom,
        ns(&lock.duration)?,
        &coin.amount,
    )
}

fn payout(store: &impl OrderedStore, changes: &mut Changes, row: Leaf) -> Result<()> {
    let id = u64::from_be_bytes(row.value.as_slice().try_into()?);
    // Always read the current lock at payout, not a cached lock object.
    let lock = load(store, changes, id)?;
    let stamp = timestamp_key(NATIVE, lock.end.seconds, lock.end.nanos)?;
    ensure!(
        row.key == [stamp.as_slice(), &[255], &id.to_be_bytes()].concat(),
        "lock deadline mismatch"
    );
    ensure!(
        lock.end.seconds != GO_ZERO_UNIX_SECONDS || lock.end.nanos != 0,
        "queue contains an inactive lock"
    );
    let owner = balances::address(&lock.owner)?;
    let escrow = balances::module("lockup");
    let duration = ns(&lock.duration)?;
    let mut returned = Vec::new();
    for coin in &lock.coins {
        let value = amount(&coin.amount)?;
        if coin.denom.starts_with("cl/pool") {
            balances::burn(store, changes, &escrow, &coin.denom, &value)?;
        } else {
            returned.push((coin.denom.as_str(), value));
        }
    }
    if !returned.is_empty() {
        ensure!(!send::blocked(&owner), "blocked lockup recipient");
        for (denom, value) in returned {
            send::check_hook_for(store, denom)?;
            balances::transfer(store, changes, &escrow, &owner, denom, &value)?;
        }
        tx::ensure_recipient(store, changes, &owner)?;
    }
    changes.remove(STORE, unlock::lock_key(id));
    for key in unlock::references(&lock, &owner, 4, duration) {
        changes.remove(STORE, key);
    }
    for coin in lock.coins {
        decrease(store, changes, &coin.denom, duration, &coin.amount)?;
    }
    Ok(())
}

pub(in crate::replay) fn finish(
    store: &impl OrderedStore,
    height: i64,
    now: Time,
) -> Result<Changes> {
    let mut changes = Changes::default();
    if height % 120 != 0 {
        return Ok(changes);
    }
    for prefix in [SYNTHETIC, NATIVE] {
        let mut start = prefix.to_vec();
        let end = prefix_end(&timestamp_key(prefix, now.seconds, now.nanos)?)
            .context("lockup queue end")?;
        for n in 0..=super::MAX_LOCKS {
            // The keeper defers excess native payouts to the next pass.
            // Synthetic expiry must finish before the first native payout.
            if prefix == NATIVE && n == MAX_PAYOUTS {
                break;
            }
            let Some(row) = store.first_in_range(STORE, &start, &end, false)? else {
                break;
            };
            ensure!(n < super::MAX_LOCKS, "synthetic lock replay limit reached");
            ensure!(
                row.key > start && row.key < end,
                "nonincreasing lockup queue"
            );
            start.clone_from(&row.key);
            start.push(0);
            if prefix == SYNTHETIC {
                remove_synthetic(store, &mut changes, row)?;
            } else {
                payout(store, &mut changes, row)?;
            }
        }
    }
    Ok(changes)
}
