//! v33 x/epochs reads the schedules before any per-height keeper work.
//! Mainnet has two active schedules, in day then week key order.

#[cfg(test)]
mod tests;

mod fees;
mod incentives;
mod ranking;

use anyhow::{Context as _, Result, ensure};
use cosmos_sdk_types::time::{
    duration_from_proto, split_unix_nanos, unix_nanos, validate_timestamp,
};
use ctypes::Time;
use osmosis_state::{Changes, OrderedStore};
use prost::Message;
use prost_types::{Duration, Timestamp};

const STORE: &str = "epochs";

#[derive(Clone, Message)]
struct Info {
    #[prost(string, tag = "1")]
    identifier: String,
    #[prost(message, required, tag = "2")]
    start: Timestamp,
    #[prost(message, required, tag = "3")]
    duration: Duration,
    #[prost(int64, tag = "4")]
    current: i64,
    #[prost(message, required, tag = "5")]
    current_start: Timestamp,
    #[prost(bool, tag = "6")]
    started: bool,
    #[prost(int64, tag = "8")]
    start_height: i64,
}

fn nanos(time: &Timestamp) -> Result<i128> {
    validate_timestamp(time.seconds, time.nanos).context("invalid epoch time")?;
    Ok(unix_nanos(time.seconds, time.nanos))
}

impl Info {
    fn deadline(&self) -> Result<i128> {
        ensure!(self.started && self.current > 0, "inactive epoch");
        let start = nanos(&self.current_start)?;
        ensure!(start >= nanos(&self.start)?, "epoch starts before creation");
        let duration = duration_from_proto(self.duration.seconds, self.duration.nanos)
            .context("invalid epoch duration")?;
        ensure!(duration > 0, "nonpositive epoch duration");
        Ok(start + i128::from(duration))
    }

    // Late blocks only advance a single period. Keep the original schedule.
    fn advance(&mut self, deadline: i128, height: i64) -> Result<()> {
        self.current = self
            .current
            .checked_add(1)
            .context("epoch number overflow")?;
        let (seconds, fraction) = split_unix_nanos(deadline);
        self.current_start = Timestamp {
            seconds: seconds.try_into()?,
            nanos: fraction,
        };
        nanos(&self.current_start)?;
        self.start_height = height;
        Ok(())
    }
}

// The after-end hook runs on the old record. All v33 before-start hooks
// are no-ops. Discard the whole candidate on any unsupported transition.
pub(super) fn advance(
    store: &impl OrderedStore,
    time: Time,
    height: i64,
    changes: &mut Changes,
    mut after_end: impl FnMut(&str, i64, &mut Changes) -> Result<()>,
) -> Result<()> {
    validate_timestamp(time.seconds, time.nanos).context("invalid epoch block time")?;
    let now = unix_nanos(time.seconds, time.nanos);
    let mut staged = Changes::default();
    let mut start = vec![1];
    for id in ["day", "week"] {
        let row = store
            .first_in_range(STORE, &start, &[2], false)?
            .context("missing epoch record")?;
        ensure!(
            row.key == [&[1][..], id.as_bytes()].concat(),
            "unexpected epoch key"
        );
        ensure!(row.value.len() <= 256, "oversized epoch record");
        let mut info: Info = super::decode(&row.value)?;
        ensure!(info.identifier == id, "epoch identifier mismatch");
        ensure!(info.start_height < height, "invalid epoch height");
        let deadline = info.deadline()?;
        start = cosmos_sdk_store::inclusive_end(&row.key);
        if now > deadline {
            after_end(id, info.current, &mut staged)?;
            info.advance(deadline, height)?;
            staged.set(STORE, row.key, info.encode_to_vec());
        }
    }
    ensure!(
        store.first_in_range(STORE, &start, &[2], false)?.is_none(),
        "unknown epoch schedule"
    );
    changes.extend(staged);
    Ok(())
}

pub(super) fn parameter<T: serde::de::DeserializeOwned>(
    store: &impl osmosis_state::Store,
    key: &[u8],
) -> Result<T> {
    let bytes = super::read(store, "params", key)?;
    ensure!(bytes.len() <= 64 * 1024, "oversized epoch parameter");
    Ok(serde_json::from_slice(&bytes)?)
}

/// Stage all hooks and the clock together. A failed epoch cannot expose
/// partial keeper writes or leave fee swaps in the next transaction.
pub(super) fn run(
    store: &impl OrderedStore,
    time: Time,
    height: i64,
    changes: &mut Changes,
    activity: &mut super::swaps::Activity,
) -> Result<()> {
    let mut hooks = super::swaps::Activity::default();
    advance(store, time, height, changes, |id, number, writes| {
        ensure!(id == "day", "unsupported {id} epoch end {number}");
        daily(store, time, number, writes, &mut hooks)
    })?;
    activity.swaps.extend(hooks.swaps);
    activity.prices.extend(hooks.prices);
    Ok(())
}

fn daily(
    store: &impl OrderedStore,
    time: Time,
    number: i64,
    changes: &mut Changes,
    activity: &mut super::swaps::Activity,
) -> Result<()> {
    // v33 removed superfluid accounts, assets and synthetic locks. A
    // remaining registration would require a separate BeginBlock update.
    for (name, prefix) in [("superfluid", 1u8), ("superfluid", 4), ("lockup", 15)] {
        ensure!(
            store
                .first_in_range(name, &[prefix], &[prefix + 1], false)?
                .is_none(),
            "unsupported active superfluid state"
        );
    }
    let mint: String = parameter(store, b"mint/EpochIdentifier")?;
    if mint == "day" {
        let start: String = parameter(store, b"mint/MintingRewardsDistributionStartEpoch")?;
        ensure!(number < start.parse::<i64>()?, "epoch minting is active");
    }
    fees::run(store, changes, time, activity)?;
    super::twap::schedule(store, changes, time, "day")?;
    let mut incentives = Changes::default();
    incentives::run(&changes.overlay(store), &mut incentives, time)?;
    changes.extend(incentives);
    let mut pairs = Changes::default();
    ranking::run(&changes.overlay(store), &mut pairs)?;
    changes.extend(pairs);
    Ok(())
}
