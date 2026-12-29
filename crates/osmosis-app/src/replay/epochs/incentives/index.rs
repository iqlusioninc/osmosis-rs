//! Gauge references are compact JSON arrays ordered by insertion. Each
//! bucket is keyed by the original start time, independent of payout time.
use super::*;

use crate::replay::begin::timestamp;

const MAX_GAUGES: usize = 65_536;

fn time_key(kind: u8, start: Time) -> Result<Vec<u8>> {
    let ts = timestamp(start)?;
    Ok([
        &[4, kind, 7, 1][..],
        &u64::try_from(ts.len())?.to_be_bytes(),
        ts.as_bytes(),
    ]
    .concat())
}

fn references(bytes: &[u8]) -> Result<Vec<u64>> {
    ensure!(bytes.len() <= 1024 * 1024, "oversized gauge index");
    let ids: Vec<u64> = serde_json::from_slice(bytes)?;
    ensure!(
        !ids.is_empty() && ids.len() <= MAX_GAUGES,
        "invalid gauge bucket"
    );
    Ok(ids)
}

pub(super) fn activate(store: &impl OrderedStore, time: Time, changes: &mut Changes) -> Result<()> {
    let mut start = vec![4, 0];
    let end = inclusive_end(&time_key(0, time)?);
    let mut count = 0;
    for _ in 0..=MAX_GAUGES {
        let Some(row) = store.first_in_range(STORE, &start, &end, false)? else {
            return Ok(());
        };
        ensure!(
            row.key >= start && row.key < end,
            "invalid upcoming gauge order"
        );
        start = inclusive_end(&row.key);
        let upcoming = references(&row.value)?;
        count += upcoming.len();
        ensure!(count <= MAX_GAUGES, "too many upcoming gauges");
        let mut active_key = row.key.clone();
        active_key[1] = 1;
        let mut active = store
            .get(STORE, &active_key)?
            .as_deref()
            .map(references)
            .transpose()?
            .unwrap_or_default();
        let mut seen = active
            .iter()
            .copied()
            .collect::<std::collections::BTreeSet<_>>();
        for id in upcoming {
            let gauge = Gauge::load(store, id)?;
            let at = Time::from_unix(gauge.start.seconds, gauge.start.nanos);
            ensure!(
                row.key == time_key(0, at)? && at <= time,
                "wrong upcoming gauge start"
            );
            ensure!(seen.insert(id), "repeated upcoming gauge");
            active.push(id);
        }
        changes.remove(STORE, row.key);
        changes.set(STORE, active_key, serde_json::to_vec(&active)?);
    }
    anyhow::bail!("too many upcoming gauge buckets")
}

pub(super) fn active(
    store: &impl OrderedStore,
    mut apply: impl FnMut(Gauge) -> Result<()>,
) -> Result<()> {
    let mut next = vec![4, 1];
    let mut count = 0;
    for _ in 0..=MAX_GAUGES {
        let Some(row) = store.first_in_range(STORE, &next, &[4, 2], false)? else {
            return Ok(());
        };
        ensure!(
            row.key >= next && row.key.starts_with(&[4, 1]),
            "invalid active gauge order"
        );
        next = inclusive_end(&row.key);
        let ids = references(&row.value)?;
        count += ids.len();
        ensure!(count <= MAX_GAUGES, "too many active gauges");
        for id in ids {
            let gauge = Gauge::load(store, id)?;
            if gauge.perpetual && gauge.synthetic() {
                continue;
            }
            let remain = gauge.remaining()?;
            if gauge.perpetual
                && (remain.is_empty() || gauge.to.kind == BY_DURATION && spam(&remain))
            {
                continue;
            }
            apply(gauge)?;
        }
    }
    anyhow::bail!("too many active gauge buckets")
}

pub(super) fn spam(coins: &[(String, Int)]) -> bool {
    matches!(coins,[(denom,value)] if denom!="stake" && *value<=Int::from_u64(100))
}
