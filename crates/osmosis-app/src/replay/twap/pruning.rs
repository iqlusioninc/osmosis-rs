//! x/twap EndBlock walks descending pool IDs and ascending denom pairs.
//! The cursor is inclusive. When the budget runs out, Go starts the same
//! pool again, retaining one observation on the old side of each cutoff.

use anyhow::{Context as _, Result, ensure};
use cosmos_sdk_store::prefix_end;
use cosmos_sdk_types::time::validate_timestamp;
use ctypes::Time;
use osmosis_state::{Changes, OrderedStore};
use prost::Message;
use prost_types::Timestamp;

use super::{decode, timestamp};
use crate::fees::validate_denom;
use crate::pools;

const STORE: &str = "twap";
const KEY: &[u8] = &[1];
const DELETIONS: usize = 200;
// Fail closed on an unsupported index size. A normal v33 day starts at
// fewer than 4,000 pools. A native GAMM pool has at most eight assets.
const MAX_POOLS: u64 = 16_384;
const MAX_ASSETS: usize = 8;

#[derive(Clone, Message)]
struct State {
    #[prost(bool, tag = "1")]
    active: bool,
    #[prost(message, required, tag = "2")]
    cutoff: Timestamp,
    #[prost(uint64, tag = "4")]
    last_pool: u64,
}

pub(in crate::replay) fn schedule(
    store: &impl OrderedStore,
    changes: &mut Changes,
    time: Time,
    id: &str,
) -> Result<()> {
    use crate::replay::epochs::parameter;
    let epoch: String = parameter(store, b"twap/PruneEpochIdentifier")?;
    if id != epoch {
        return Ok(());
    }
    let period: String = parameter(store, b"twap/RecordHistoryKeepPeriod")?;
    let keep = period.parse::<i64>()?;
    ensure!(keep > 0, "nonpositive TWAP history period");
    let last_pool = pools::count(store)?;
    if last_pool == 0 {
        return Ok(());
    }
    let nanos = time.unix_nanos() - i128::from(keep);
    let cutoff = Timestamp {
        seconds: i64::try_from(nanos.div_euclid(1_000_000_000))?,
        nanos: i32::try_from(nanos.rem_euclid(1_000_000_000))?,
    };
    validate_timestamp(cutoff.seconds, cutoff.nanos).context("invalid TWAP history period")?;
    let state = State {
        active: true,
        cutoff,
        last_pool,
    };
    changes.set(STORE, KEY.to_vec(), state.encode_to_vec());
    Ok(())
}

pub(in crate::replay) fn end_block(store: &impl OrderedStore) -> Result<Changes> {
    prune(store, |id| {
        if let Some(denoms) = pools::native_denoms(store, id)? {
            return Ok(denoms);
        }
        // v33 registers TWAP listeners for GAMM and CL only. There is no
        // need to run contract code when this pool's whole index is empty.
        let start = format!("historical_pool_index|{id}|").into_bytes();
        let end = prefix_end(&start).context("invalid TWAP prefix")?;
        ensure!(
            store.first_in_range(STORE, &start, &end, false)?.is_none(),
            "unexpected TWAP history for contract pool {id}"
        );
        Ok(Vec::new())
    })
}

fn prune(
    store: &impl OrderedStore,
    mut denoms: impl FnMut(u64) -> Result<Vec<String>>,
) -> Result<Changes> {
    let mut changes = Changes::default();
    let Some(raw) = store.get(STORE, KEY)? else {
        return Ok(changes);
    };
    let mut state: State = decode(&raw)?;
    if !state.active {
        return Ok(changes);
    }
    ensure!(
        (1..=MAX_POOLS).contains(&state.last_pool),
        "unsupported TWAP cursor"
    );
    validate_timestamp(state.cutoff.seconds, state.cutoff.nanos).context("invalid TWAP cutoff")?;
    let cutoff = timestamp(Time::from_unix(state.cutoff.seconds, state.cutoff.nanos))?;
    let mut left = DELETIONS;
    for id in (1..=state.last_pool).rev() {
        let mut assets = denoms(id)?;
        ensure!(assets.len() <= MAX_ASSETS, "too many TWAP assets");
        assets.sort_unstable();
        for asset in &assets {
            validate_denom(asset)?;
        }
        ensure!(
            assets.windows(2).all(|p| p[0] != p[1]),
            "duplicate TWAP asset"
        );
        for (i, a) in assets.iter().enumerate() {
            for b in &assets[i + 1..] {
                let prefix = format!("historical_pool_index|{id}|{a}|{b}|");
                left -= prune_pair(store, &mut changes, &prefix, &cutoff, left)?;
                if left == 0 {
                    state.last_pool = id;
                    changes.set(STORE, KEY.to_vec(), state.encode_to_vec());
                    return Ok(changes);
                }
            }
        }
    }
    // Completing pool 1 clears only the flag, leaving the old pool ID.
    state.active = false;
    changes.set(STORE, KEY.to_vec(), state.encode_to_vec());
    Ok(changes)
}

fn prune_pair(
    store: &impl OrderedStore,
    changes: &mut Changes,
    prefix: &str,
    cutoff: &str,
    limit: usize,
) -> Result<usize> {
    let mut end = format!("{prefix}{cutoff}").into_bytes();
    let mut deleted = 0;
    // Read at most one retained observation plus the remaining budget.
    // The reverse iterator excludes the previous key, even after deletion.
    for index in 0..=limit {
        let Some(row) = store.first_in_range(STORE, prefix.as_bytes(), &end, true)? else {
            break;
        };
        ensure!(
            row.key.starts_with(prefix.as_bytes()) && row.key < end,
            "invalid TWAP iterator"
        );
        end = row.key;
        if index != 0 {
            changes.remove(STORE, end.clone());
            deleted += 1;
        }
    }
    Ok(deleted)
}

#[cfg(test)]
mod tests;
