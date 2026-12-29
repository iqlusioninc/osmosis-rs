//! Osmosis v33 calls the recovery-lock hook before distribution and
//! slashing. The staking keeper owns the cache for the whole completion.

use anyhow::{Context as _, Result, ensure};
use cosmos_sdk_coins::distribution::{RemovalStep, validator_removal};
use cosmos_sdk_store::{address_key, distribution as keys, length_prefixed, prefix_end};
use osmosis_state::{Changes, OrderedStore};
use prost::Message as _;

use super::{
    FeePool, STORE, ValidatorAccumulatedCommission, ValidatorOutstandingRewards, accrue,
    from_proto, withdraw,
};
use crate::replay::{decode, read, restrictions};

/// Limit the combined historical and slash event scans across the block.
const MAX_RECORDS: usize = 4096;

pub(in crate::replay) struct Removals {
    height: i64,
    seconds: i64,
    remaining: usize,
}

impl Removals {
    pub(in crate::replay) fn new(height: i64, seconds: i64) -> Self {
        Self {
            height,
            seconds,
            remaining: MAX_RECORDS,
        }
    }

    pub(in crate::replay) fn settle(
        &mut self,
        store: &impl OrderedStore,
        operator: &[u8],
        changes: &mut Changes,
    ) -> Result<()> {
        let field = length_prefixed(operator)?;
        if restrictions::recovery_locked(self.height, self.seconds, operator)? {
            let key = address_key(keys::WITHDRAW_ADDR, &field);
            if let Some(to) = store.get(STORE, &key)?
                && to != operator
                && !restrictions::is_recovery(&to)?
            {
                changes.remove(STORE, key);
            }
        }
        // A proven absent record decodes to the empty SDK coin list.
        // Preserve proof and storage failures as replay errors.
        let record = |prefix| -> Result<Vec<u8>> {
            Ok(store
                .get(STORE, &address_key(prefix, &field))?
                .unwrap_or_default())
        };
        let outstanding: ValidatorOutstandingRewards = decode(&record(keys::OUTSTANDING_REWARDS)?)?;
        let commission: ValidatorAccumulatedCommission =
            decode(&record(keys::ACCUMULATED_COMMISSION)?)?;
        let plan = validator_removal(
            crate::SDK_VERSION,
            &from_proto(&outstanding.rewards)?,
            &from_proto(&commission.commission)?,
            |denom, amount| (denom.to_owned(), amount),
        )?
        .context("commission exceeds outstanding rewards")?;
        plan.settle(&field, |step| {
            let state = changes.overlay(store);
            match step {
                RemovalStep::CommunityPool(amount) => {
                    // The second credit includes the first one's fractional change.
                    let mut pool: FeePool = decode(&read(&state, STORE, &[0])?)?;
                    pool.community_pool = accrue(&pool.community_pool, &amount)?;
                    changes.set(STORE, vec![0], pool.encode_to_vec());
                }
                RemovalStep::Withdraw { whole, remainder } => {
                    ensure!(remainder.is_empty(), "unexpected commission remainder");
                    let mut payment = Changes::default();
                    withdraw::transfer_rewards(&state, &mut payment, operator, &whole)?;
                    changes.extend(payment);
                }
                RemovalStep::Delete(key) => changes.remove(STORE, key),
                RemovalStep::DeletePrefix(prefix) => self.delete_records(store, changes, prefix)?,
            }
            Ok(())
        })
    }

    fn delete_records(
        &mut self,
        store: &impl OrderedStore,
        changes: &mut Changes,
        prefix: Vec<u8>,
    ) -> Result<()> {
        let suffix = match prefix.first() {
            Some(&keys::HISTORICAL_REWARDS) => 8,
            Some(&keys::SLASH_EVENT) => 16,
            _ => anyhow::bail!("unknown validator history prefix"),
        };
        let end = prefix_end(&prefix).context("unbounded validator history")?;
        let mut seek = prefix.clone();
        for _ in 0..=self.remaining {
            let Some(row) = store.first_in_range(STORE, &seek, &end, false)? else {
                return Ok(());
            };
            ensure!(
                row.key >= seek
                    && row.key.starts_with(&prefix)
                    && row.key.len() == prefix.len() + suffix,
                "unexpected validator history key"
            );
            self.remaining = self
                .remaining
                .checked_sub(1)
                .context("too many validator history records")?;
            seek = row.key.clone();
            seek.push(0);
            changes.remove(STORE, row.key);
        }
        anyhow::bail!("too many validator history records")
    }
}
