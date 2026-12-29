//! v33 downtime with a zero slash fraction.
use super::{MISSED, Params, STORE, SigningInfo};
use crate::replay::staking::power;
use anyhow::{Context as _, Result, ensure};
use cosmos_sdk_coins::staking::BondStatus;
use cosmos_sdk_store::{address_key, length_prefixed, prefix_end, slashing};
use cosmos_sdk_types::time::{duration_from_proto, split_unix_nanos, validate_timestamp};
use ctypes::Header;
use osmosis_state::{Changes, OrderedStore};
use prost::Message;

// The 80,000-block window uses 79 chunks. Allow old chunks after a
// window change, and bound the number of ordered proofs per penalty.
const MAX_CHUNKS: usize = 1024;

pub(super) fn apply(
    store: &impl OrderedStore,
    changes: &mut Changes,
    params: &Params,
    header: &Header,
    address: &[u8],
    mut info: SigningInfo,
) -> Result<()> {
    // The Go staking keeper returns before the burn and the distribution
    // slash hook when the fraction is zero. A nonzero fraction needs the
    // full historical stake, unbonding and redelegation calculations.
    ensure!(
        params.slash_fraction_downtime == b"0",
        "unsupported downtime slash fraction"
    );
    let duration = params
        .downtime_jail_duration
        .as_ref()
        .context("missing downtime jail duration")?;
    let delay =
        duration_from_proto(duration.seconds, duration.nanos).context("invalid jail duration")?;
    ensure!(delay > 0, "nonpositive jail duration");
    let (seconds, nanos) = split_unix_nanos(header.time.unix_nanos() + i128::from(delay));
    let seconds = i64::try_from(seconds)?;
    validate_timestamp(seconds, nanos).context("invalid jail deadline")?;

    let (key, mut validator) = power::by_consensus(store, address)?;
    let status = BondStatus::from_i32(validator.status);
    ensure!(
        !validator.jailed && matches!(status, BondStatus::Bonded | BondStatus::Unbonding),
        "unexpected validator for downtime"
    );
    validator.jailed = true;
    info.after_downtime(MISSED, prost_types::Timestamp { seconds, nanos });
    clear_bitmap(store, changes, address)?;
    // EndBlock stages power index deletions for every newly jailed
    // operator before it chooses the next validator set.
    changes.set("staking", key, validator.encode_to_vec());
    let signing = address_key(slashing::SIGNING_INFO, &length_prefixed(address)?);
    changes.set(STORE, signing, info.encode_to_vec());
    Ok(())
}

fn clear_bitmap(store: &impl OrderedStore, changes: &mut Changes, address: &[u8]) -> Result<()> {
    let prefix = MISSED.validator_prefix(address)?;
    let end = prefix_end(&prefix).context("unbounded missed vote prefix")?;
    let mut start = prefix.clone();
    for count in 0..=MAX_CHUNKS {
        let Some(row) = store.first_in_range(STORE, &start, &end, false)? else {
            return Ok(());
        };
        ensure!(count < MAX_CHUNKS, "too many missed vote chunks");
        ensure!(
            row.key >= start && row.key.starts_with(&prefix) && row.key.len() == prefix.len() + 8,
            "invalid missed vote key"
        );
        changes.remove(STORE, row.key.clone());
        start = row.key;
        start.push(0);
    }
    anyhow::bail!("too many missed vote chunks")
}
