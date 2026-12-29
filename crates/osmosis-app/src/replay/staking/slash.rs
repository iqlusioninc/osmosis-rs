//! Execute a staking infraction over the same block cache as the evidence
//! or vote handler. Only a completed charge returns its writes.

mod entries;

use anyhow::{Context as _, Result, ensure};
use celestia_proto::cosmos::staking::v1beta1::Validator;
use cosmos_sdk_coins::staking::{
    BONDED_POOL, BondStatus, NOT_BONDED_POOL, PowerReduction, SlashCharge, SlashError, SlashKeeper,
};
use cosmos_sdk_math::{Int, LegacyDec};
use cosmos_sdk_store::{length_prefixed, prefix_end, staking::ValidatorIndex};
use osmosis_state::{Changes, OrderedStore};
use prost::Message;

use super::{STORE, amount, balances, bond_denom, operator, power};
use crate::replay::{BlockContext, rewards};

// Bound the index reads in a single charge. Hold only primary keys while
// walking a range, and decode each record at the point it is charged.
const MAX_INDEX_ROWS: usize = 8192;

pub(in crate::replay) fn apply(
    store: &impl OrderedStore,
    context: &mut BlockContext<'_>,
    address: &[u8],
    power: i64,
    height: i64,
    factor: &LegacyDec,
) -> Result<Changes> {
    ensure!(
        !factor.is_negative() && factor <= &LegacyDec::one(),
        "invalid slash fraction"
    );
    let charge = SlashCharge::new(
        crate::SDK_VERSION,
        &PowerReduction::default(),
        height,
        power,
        factor,
    )?;
    let (key, validator) = power::by_consensus(store, address)?;
    let status = BondStatus::from_i32(validator.status);
    ensure!(
        matches!(status, BondStatus::Bonded | BondStatus::Unbonding),
        "validator cannot be slashed"
    );
    let tokens = amount(validator.tokens.as_bytes())?;
    let mut changes = Changes::default();
    let at = context.header.height;
    let keeper = Adapter {
        store,
        changes: &mut changes,
        context,
        operator: operator(&validator.operator_address)?,
        key,
        validator,
        tokens: &tokens,
    };
    charge
        .execute(at, &tokens, keeper)
        .map_err(|error| match error {
            SlashError::Keeper(error) => error,
            SlashError::FutureHeight => anyhow::anyhow!("future staking infraction"),
            SlashError::Arithmetic(error) => error.into(),
        })?;
    Ok(changes)
}

struct Adapter<'a, 'b, S> {
    store: &'a S,
    changes: &'a mut Changes,
    context: &'a mut BlockContext<'b>,
    operator: Vec<u8>,
    key: Vec<u8>,
    validator: Validator,
    tokens: &'a Int,
}

impl<S: OrderedStore> Adapter<'_, '_, S> {
    fn index(&self, lookup: ValidatorIndex) -> Result<Vec<Vec<u8>>> {
        let state = self.changes.overlay(self.store);
        let prefix = lookup.prefix(&length_prefixed(&self.operator)?);
        let end = prefix_end(&prefix).context("invalid staking index")?;
        let mut start = prefix.clone();
        let mut keys = Vec::new();
        for _ in 0..=MAX_INDEX_ROWS {
            let Some(row) = state.first_in_range(STORE, &start, &end, false)? else {
                return Ok(keys);
            };
            ensure!(
                keys.len() < MAX_INDEX_ROWS,
                "too many staking penalty records"
            );
            ensure!(
                row.key >= start && row.key.starts_with(&prefix),
                "invalid staking index range"
            );
            ensure!(row.value.is_empty(), "nonempty secondary staking record");
            keys.push(
                lookup
                    .primary(&row.key)
                    .context("invalid staking penalty key")?,
            );
            start = row.key;
            start.push(0);
        }
        anyhow::bail!("too many staking penalty records")
    }

    fn burn(&mut self, pool: &str, value: &Int) -> Result<()> {
        if value.is_zero() {
            return Ok(());
        }
        let denom = bond_denom(self.store)?;
        crate::bank::burn(
            self.store,
            self.changes,
            &balances::module(pool),
            &denom,
            value,
        )
    }
}

impl<S: OrderedStore> SlashKeeper for Adapter<'_, '_, S> {
    type Error = anyhow::Error;
    type Unbonding = Vec<u8>;
    type Redelegation = Vec<u8>;

    fn before_modified(&mut self) -> Result<()> {
        // Neither of v33's staking hooks writes here.
        Ok(())
    }

    fn unbondings(&mut self) -> Result<Vec<Vec<u8>>> {
        self.index(ValidatorIndex::Unbonding)
    }

    fn slash_unbonding(&mut self, key: Vec<u8>, height: i64, factor: &LegacyDec) -> Result<Int> {
        let slash = entries::withdrawal(
            self.store,
            self.changes,
            &key,
            height,
            self.context.header.time.unix_nanos(),
            factor,
        )?;
        self.burn(NOT_BONDED_POOL, slash.burned())?;
        Ok(slash.assessed().clone())
    }

    fn redelegations(&mut self) -> Result<Vec<Vec<u8>>> {
        self.index(ValidatorIndex::RedelegationSource)
    }

    fn slash_redelegation(&mut self, key: Vec<u8>, height: i64, factor: &LegacyDec) -> Result<Int> {
        let totals =
            entries::outgoing(self.store, self.changes, self.context, &key, height, factor)?;
        self.burn(BONDED_POOL, &totals.bonded)?;
        self.burn(NOT_BONDED_POOL, &totals.not_bonded)?;
        Ok(totals.assessed)
    }

    fn before_slashed(&mut self, fraction: &LegacyDec) -> Result<()> {
        let mut writes = Changes::default();
        rewards::withdraw::record_slash(
            &self.changes.overlay(self.store),
            &mut writes,
            &self.operator,
            self.tokens,
            u64::try_from(self.context.header.height)?,
            fraction,
        )?;
        self.changes.extend(writes);
        Ok(())
    }

    fn remove_and_burn(mut self, value: &Int) -> Result<()> {
        let after = self.tokens.checked_sub(value)?;
        ensure!(!after.is_negative(), "insufficient validator tokens");
        self.validator.tokens = after.to_string();
        self.changes
            .set(STORE, self.key.clone(), self.validator.encode_to_vec());
        let pool = BondStatus::from_i32(self.validator.status)
            .pool()
            .context("unknown staking pool")?;
        self.burn(pool, value)
    }
}
