//! v33 volume-split groups. Update every member atomically even when the
//! parent gauge is already fully distributed.
use super::*;

const MAX_GROUPS: usize = 1024;
const MAX_MEMBERS: usize = 256;

#[derive(Clone, Message)]
struct Group {
    #[prost(uint64, tag = "1")]
    id: u64,
    #[prost(message, required, tag = "2")]
    info: Members,
    #[prost(int32, tag = "3")]
    policy: i32,
}

#[derive(Clone, Message)]
struct Members {
    #[prost(bytes, tag = "1")]
    total: Vec<u8>,
    #[prost(message, repeated, tag = "2")]
    records: Vec<Member>,
}

#[derive(Clone, Message)]
struct Member {
    #[prost(uint64, tag = "1")]
    id: u64,
    #[prost(bytes, tag = "2")]
    current: Vec<u8>,
    #[prost(bytes, tag = "3")]
    cumulative: Vec<u8>,
}

#[derive(Clone, Message)]
struct Durations {
    #[prost(message, repeated, tag = "1")]
    values: Vec<Duration>,
}

#[derive(Debug, PartialEq)]
enum Outcome {
    Keep,
    Skip,
    Write,
}

impl Group {
    fn sync(&mut self, mut volume: impl FnMut(u64) -> Result<Int>) -> Result<Outcome> {
        let len = self.info.records.len();
        ensure!((1..=MAX_MEMBERS).contains(&len), "unsupported group size");
        ensure!(self.policy == 0, "unsupported group split policy");
        let max_bits = 256 - u64::from(len.ilog2() + 1);
        let mut sum = Int::zero();
        let mut members = self.info.records.clone();
        for member in &mut members {
            let now = volume(member.id)?;
            let was = amount(&member.cumulative)?;
            if !now.is_positive() || now < was {
                return Ok(Outcome::Skip);
            }
            if now == was {
                return Ok(Outcome::Keep);
            }
            let delta = now.checked_sub(&was)?;
            let weight = if delta.as_bigint().bits() > max_bits {
                Int::zero()
            } else {
                delta
            };
            member.cumulative = now.marshal();
            member.current = weight.marshal();
            sum = sum.checked_add(&weight)?;
        }
        self.info = Members {
            total: sum.marshal(),
            records: members,
        };
        Ok(Outcome::Write)
    }
}

fn longest(store: &impl Store) -> Result<i64> {
    let durations: Durations = decode(&read(store, POOLS, b"lockable_durations")?)?;
    ensure!(durations.values.len() <= 64, "too many lockable durations");
    durations
        .values
        .iter()
        .try_fold(0, |max, d| Ok(max.max(duration(d)?)))
}

pub(super) fn apply(
    store: &impl OrderedStore,
    changes: &mut Changes,
    time: Time,
    day: i64,
) -> Result<()> {
    let mut next = vec![8];
    let mut longest_duration = None;
    for index in 0..=MAX_GROUPS {
        let Some(row) = store.first_in_range(STORE, &next, &[9], false)? else {
            return Ok(());
        };
        ensure!(
            index < MAX_GROUPS && row.key >= next,
            "invalid incentives group range"
        );
        next = inclusive_end(&row.key);
        ensure!(row.value.len() <= 128 * 1024, "oversized incentive group");
        let mut group: Group = decode(&row.value)?;
        ensure!(
            row.key == format!("\x08{}\x07", group.id).as_bytes(),
            "wrong group ID"
        );
        let outcome = group.sync(|id| {
            let child = Gauge::load(store, id)?;
            let ns = match child.to.kind {
                NO_LOCK => day,
                BY_DURATION => match longest_duration {
                    Some(ns) => ns,
                    None => {
                        let ns = longest(store)?;
                        longest_duration = Some(ns);
                        ns
                    }
                },
                _ => anyhow::bail!("unsupported member gauge"),
            };
            swaps::osmo_volume(store, child.pool_id(store, ns)?)
        })?;
        match outcome {
            Outcome::Skip => continue,
            Outcome::Keep => {}
            Outcome::Write => {
                changes.set(STORE, row.key, group.encode_to_vec());
                if amount(&group.info.total)?.is_zero() {
                    continue;
                }
            }
        }
        let gauge = Gauge::load(store, group.id)?;
        if gauge.active(time) {
            ensure!(
                gauge.to.kind == GROUP && gauge.perpetual && gauge.remaining()?.is_empty(),
                "unsupported funded or expiring group {}",
                group.id
            );
            gauge.finish(CoinTotals::default(), changes)?;
        }
    }
    anyhow::bail!("too many incentive groups")
}

#[cfg(test)]
mod tests;
