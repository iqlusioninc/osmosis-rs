//! ByDuration gauges pay each position its truncated share if the value
//! clears the minimum. Grouping by recipient happens only after this step.

use super::*;
use crate::bank;
use crate::fees::{QuoteFees, validate_denom};
use crate::pools::{self, Kind, NoQuote};
use crate::replay::{lockup, protocol};
use serde::Deserialize;
use std::collections::BTreeMap;

const MAX_LOCKS: usize = 100_000;
const MAX_SHARES: usize = 1_000_000;
const MAX_QUOTES: usize = 1024;

#[derive(Deserialize)]
struct Minimum {
    denom: String,
    amount: String,
}

struct Thresholds {
    denom: String,
    amount: Int,
    values: BTreeMap<String, Int>,
}

impl Thresholds {
    fn load(store: &impl Store) -> Result<Self> {
        let Minimum { denom, amount: raw } =
            super::super::parameter(store, b"incentives/MinValueForDistr")?;
        validate_denom(&denom)?;
        let amount = amount(raw.as_bytes())?;
        ensure!(amount.is_positive(), "invalid distribution minimum");
        Ok(Self {
            denom,
            amount,
            values: BTreeMap::new(),
        })
    }

    fn get(&mut self, store: &impl OrderedStore, other: &str) -> Result<Int> {
        if other == self.denom {
            return Ok(self.amount.clone());
        }
        if let Some(price) = self.values.get(other) {
            return Ok(price.clone());
        }
        ensure!(
            self.values.len() < MAX_QUOTES,
            "too many distribution price queries"
        );
        let mut limit = Int::zero();
        if let Some(pool) = protocol::pair(store, &self.denom, other)? {
            limit = quote(store, pool, &self.denom, other, &self.amount)?;
            if limit.is_zero() {
                let one = quote(store, pool, other, &self.denom, &Int::from_u64(1))?;
                if one.is_positive() {
                    // Small quotes can round to zero. In that case use
                    // ceil(minimum / price of a single distribution unit).
                    limit = self
                        .amount
                        .checked_sub(&Int::from_u64(1))?
                        .checked_quo(&one)?
                        .checked_add(&Int::from_u64(1))?;
                }
            }
        }
        self.values.insert(other.to_owned(), limit.clone());
        Ok(limit)
    }
}

fn quote(store: &impl OrderedStore, id: u64, from: &str, to: &str, input: &Int) -> Result<Int> {
    match pools::quote_with_fee(
        store,
        id,
        from,
        to,
        input,
        Kind::ExactIn,
        QuoteFees::IncentiveProbe,
    ) {
        Ok(quote) => Ok(quote.output().clone()),
        Err(error) if error.is::<NoQuote>() => Ok(Int::zero()),
        Err(error) => Err(error.context(format!("pricing {from} in {to} for gauge distribution"))),
    }
}

type Positions = BTreeMap<(String, i64), Vec<lockup::Stake>>;

pub(super) struct Payments {
    thresholds: Thresholds,
    stakes: Positions,
    remaining: usize,
    work: usize,
    rewards: BTreeMap<String, CoinTotals>,
}

impl Payments {
    pub(super) fn new(store: &impl Store) -> Result<Self> {
        Ok(Self {
            thresholds: Thresholds::load(store)?,
            stakes: BTreeMap::new(),
            remaining: MAX_LOCKS,
            work: MAX_SHARES,
            rewards: BTreeMap::new(),
        })
    }

    pub(super) fn distribute(
        &mut self,
        store: &impl OrderedStore,
        changes: &mut Changes,
        gauge: Gauge,
    ) -> Result<()> {
        ensure!(
            !gauge.synthetic(),
            "unsupported synthetic lock distribution"
        );
        let ns = duration(&gauge.to.duration)?;
        ensure!(ns > 0, "invalid lock reward duration");
        let key = (gauge.to.denom.clone(), ns);
        let locks = match self.stakes.entry(key) {
            std::collections::btree_map::Entry::Occupied(e) => e.into_mut(),
            std::collections::btree_map::Entry::Vacant(e) => {
                let locks = lockup::eligible(store, &gauge.to.denom, ns, self.remaining)?;
                self.remaining -= locks.len();
                e.insert(locks)
            }
        };
        if locks.is_empty() {
            return Ok(());
        }
        let coins = gauge.remaining()?;
        let mut paid = CoinTotals::default();
        if !coins.is_empty() && !index::spam(&coins) {
            self.work = self
                .work
                .checked_sub(locks.len() * coins.len())
                .context("too many incentive shares")?;
            let total = locks
                .iter()
                .try_fold(Int::zero(), |n, l| n.checked_add(&l.value))?;
            let divisor = total.checked_mul(&gauge.periods()?)?;
            for (denom, remaining) in coins {
                let minimum = self.thresholds.get(store, &denom)?;
                if minimum.is_zero() {
                    continue;
                }
                for lock in &*locks {
                    let reward = share(&remaining, &lock.value, &divisor)?;
                    if reward < minimum {
                        continue;
                    }
                    ensure!(
                        lock.receiver.is_empty() || lock.receiver == lock.owner,
                        "custom lock reward receiver unsupported"
                    );
                    self.rewards
                        .entry(lock.owner.clone())
                        .or_default()
                        .add(denom.clone(), reward.clone())?;
                    paid.add(denom.clone(), reward)?;
                }
            }
        }
        gauge.finish(paid, changes)
    }

    pub(super) fn send(self, store: &impl Store, changes: &mut Changes) -> Result<()> {
        let source = bank::module(STORE);
        for (receiver, coins) in self.rewards {
            let account = bank::address(&receiver)?;
            for (denom, reward) in coins {
                super::super::fees::pay(store, changes, &source, &account, &denom, &reward)?;
            }
        }
        Ok(())
    }
}

fn share(remaining: &Int, stake: &Int, divisor: &Int) -> Result<Int> {
    // v33 multiplies in big.Int before dividing, so the intermediate
    // product can exceed the SDK Int limit.
    ensure!(divisor.is_positive(), "empty lock distribution");
    Ok(Int::from_bigint(
        (remaining.as_bigint() * stake.as_bigint()) / divisor.as_bigint(),
    )?)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn shares_truncate_individually_and_allow_a_wide_intermediate() -> Result<()> {
        let large = Int::from_bigint(num_bigint::BigInt::from(1) << 220usize)?;
        assert_eq!(share(&large, &large, &large)?, large);
        let one = Int::from_u64(1);
        let dist = Int::from_u64(5);
        let denominator = Int::from_u64(6);
        assert_eq!(share(&dist, &one, &denominator)?, Int::zero());
        assert_eq!(share(&dist, &Int::from_u64(2), &denominator)?, one);
        Ok(())
    }
}
