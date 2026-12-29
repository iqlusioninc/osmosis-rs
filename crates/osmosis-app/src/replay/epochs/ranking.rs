//! x/protorev distributes the previous day's base asset earnings before
//! rebuilding the pair index consulted by fee swaps and the post-handler.

use std::collections::BTreeMap;

use anyhow::{Context as _, Result, ensure};
use cosmos_sdk_store::{inclusive_end, prefix_end};
use osmosis_state::{Changes, OrderedStore, Store};

use super::{fees, parameter};
use crate::bank;
use crate::fees::Int;
use crate::pools;
use crate::replay::{protocol, read, rewards::community};

const STORE: &str = "protorev";
const DAYS: &[u8] = &[9, 9];
const MAX_POOLS: u64 = 16_384;
const MAX_PAIRS: usize = 65_536;

fn developer_cut(days: u64, value: &Int) -> Result<Int> {
    let share = match days {
        0..365 => 20,
        365..730 => 10,
        _ => 5,
    };
    Ok(value.checked_mul_raw(share)?.checked_quo_raw(100)?)
}

fn distribute(
    store: &impl Store,
    changes: &mut Changes,
    bases: &[String],
    days: u64,
) -> Result<()> {
    let owner = bank::module(STORE);
    let developer = read(store, STORE, &[8, 8])?;
    ensure!(developer.len() == 20, "unsupported developer account");
    let mut community_funds = Vec::new();
    for base in bases {
        let value = fees::balance(store, &owner, base)?;
        if value.is_zero() {
            continue;
        }
        let part = developer_cut(days, &value)?;
        fees::pay(store, changes, &owner, &developer, base, &part)?;
        let net = value.checked_sub(&part)?;
        if base == "uosmo" {
            fees::pay(store, changes, &owner, &[0; 20], base, &net)?;
        } else {
            community_funds.push((base.as_str(), net));
        }
    }
    // Go invokes FundCommunityPool even if only OSMO was collected.
    community::fund(store, changes, &owner, &community_funds)
}

struct Winner {
    id: u64,
    liquidity: Int,
}

type Pairs = BTreeMap<String, Winner>;

fn compare(pairs: &mut Pairs, denom: &str, id: u64, liquidity: &Int) {
    // AllPools is ordered by ID. Only a strictly larger product replaces
    // an earlier winner, so the first ID wins a tie.
    if pairs
        .get(denom)
        .is_none_or(|prev| *liquidity > prev.liquidity)
    {
        pairs.insert(
            denom.to_owned(),
            Winner {
                id,
                liquidity: liquidity.clone(),
            },
        );
    }
}

fn refresh(store: &impl OrderedStore, changes: &mut Changes, bases: &[String]) -> Result<()> {
    let count = pools::count(store)?;
    ensure!(count <= MAX_POOLS, "too many ProtoRev pools");
    let mut index: BTreeMap<_, _> = bases
        .iter()
        .map(|base| (base.as_str(), Pairs::new()))
        .collect();
    for id in 1..=count {
        let Some(pool) =
            pools::candidate(store, id).with_context(|| format!("ranking pool {id}"))?
        else {
            continue;
        };
        let [a, b] = &pool.denoms;
        for (base, other) in [(a, b), (b, a)] {
            if let Some(pairs) = index.get_mut(base.as_str()) {
                compare(pairs, other, id, &pool.product);
            }
        }
    }
    let mut scanned = 0;
    for (base, pairs) in index {
        let prefix = format!("\x02\x02{base}|").into_bytes();
        let end = prefix_end(&prefix).context("invalid liquidity index prefix")?;
        let mut start = prefix.clone();
        // v33 deletes every existing entry for *current* base denoms.
        // New entries must be written even if the winner did not change.
        for _ in 0..=MAX_PAIRS {
            let Some(row) = store.first_in_range(STORE, &start, &end, false)? else {
                break;
            };
            scanned += 1;
            ensure!(scanned <= MAX_PAIRS, "too many existing ProtoRev pairs");
            ensure!(
                row.key.starts_with(&prefix) && row.key >= start,
                "invalid pair index"
            );
            start = inclusive_end(&row.key);
            changes.remove(STORE, row.key);
        }
        for (other, winner) in pairs {
            let key = [&prefix[..], other.as_bytes()].concat();
            changes.set(STORE, key, winner.id.to_be_bytes().to_vec());
        }
    }
    Ok(())
}

pub(super) fn run(store: &impl OrderedStore, changes: &mut Changes) -> Result<()> {
    if !parameter::<bool>(store, b"protorev/EnableProtoRevModule")? {
        return Ok(());
    }
    let bases = protocol::daily_bases(store)?;
    let days = store
        .get(STORE, DAYS)?
        .map(|bytes| {
            bytes
                .try_into()
                .map(u64::from_be_bytes)
                .map_err(|_| anyhow::anyhow!("invalid ProtoRev day counter"))
        })
        .transpose()?;
    if let Some(day) = days {
        distribute(store, changes, &bases, day)?;
    }
    let next = days
        .unwrap_or_default()
        .checked_add(1)
        .context("ProtoRev day counter overflow")?;
    changes.set(STORE, DAYS.to_vec(), next.to_be_bytes().to_vec());
    let mut new_index = Changes::default();
    refresh(&changes.overlay(store), &mut new_index, &bases)?;
    changes.extend(new_index);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fees::Int;
    use anyhow::Result;

    #[test]
    fn developer_share_uses_the_previous_day_and_truncates_per_denom() -> Result<()> {
        for (day, expected) in [(0, 20), (364, 20), (365, 10), (729, 10), (730, 5)] {
            assert_eq!(
                developer_cut(day, &Int::from_u64(101))?,
                Int::from_u64(expected)
            );
        }
        assert_eq!(developer_cut(730, &Int::from_u64(19))?, Int::zero());
        Ok(())
    }

    #[test]
    fn first_pool_wins_a_tie() {
        let mut pairs = Pairs::new();
        compare(&mut pairs, "uatom", 3, &Int::from_u64(100));
        compare(&mut pairs, "uatom", 4, &Int::from_u64(100));
        assert_eq!(pairs["uatom"].id, 3);
        compare(&mut pairs, "uatom", 6, &Int::from_u64(101));
        assert_eq!(pairs["uatom"].id, 6);
    }
}
