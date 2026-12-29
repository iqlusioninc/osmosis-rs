//! Duration-gauge lock lookups. Seek to the minimum duration in each
//! index, avoiding a second scan to filter shorter locks.

use super::*;
use crate::fees::Int;
use cosmos_sdk_store::inclusive_end;

const MAX_LOCKS: usize = 65_536;

pub(in crate::replay) struct Stake {
    pub owner: String,
    pub receiver: String,
    pub value: Int,
}

pub(in crate::replay) fn eligible(
    store: &impl OrderedStore,
    denom: &str,
    minimum: i64,
    capacity: usize,
) -> Result<Vec<Stake>> {
    crate::fees::validate_denom(denom)?;
    let min_ns = u64::try_from(minimum)?;
    let mut locks = Vec::new();
    for kind in [3, 4] {
        let prefix = [&[kind, 255, 9, 255][..], denom.as_bytes()].concat();
        let end = prefix_end(&prefix).context("invalid lock duration prefix")?;
        let base = [&prefix[..], b"\xff\x06\xff"].concat();
        let mut start = [&base[..], &min_ns.to_be_bytes()].concat();
        for _ in 0..=MAX_LOCKS {
            let Some(row) = store.first_in_range(STORE, &start, &end, false)? else {
                break;
            };
            ensure!(
                locks.len() < capacity.min(MAX_LOCKS),
                "too many incentive locks"
            );
            ensure!(row.key >= start && row.key < end, "unordered lock index");
            start = inclusive_end(&row.key);
            let suffix = row
                .key
                .strip_prefix(base.as_slice())
                .context("wrong lock index prefix")?;
            ensure!(
                suffix.len() == 17 && suffix[8] == 255 && suffix[9..] == row.value,
                "invalid lock duration index"
            );
            let key = [b"\x02\xff".as_slice(), &row.value].concat();
            let raw = read(store, STORE, &key)?;
            ensure!(raw.len() <= 64 * 1024, "oversized incentive lock");
            let lock: PeriodLock = decode(&raw)?;
            let ns = duration_from_proto(lock.duration.seconds, lock.duration.nanos)?;
            ensure!(
                ns >= minimum && ns.to_be_bytes() == suffix[..8],
                "wrong lock duration"
            );
            ensure!(
                lock.id > 0 && lock.id.to_be_bytes() == suffix[9..],
                "wrong lock ID"
            );
            let coin = lock
                .coins
                .iter()
                .find(|c| c.denom == denom)
                .context("missing locked denomination")?;
            let value = amount(&coin.amount)?;
            ensure!(value.is_positive(), "invalid incentive lock balance");
            locks.push(Stake {
                owner: lock.owner,
                receiver: lock.reward_receiver_address,
                value,
            });
        }
    }
    Ok(locks)
}
