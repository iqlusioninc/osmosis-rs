//! v33 x/staking MsgDelegate and its distribution hooks. Replay computes
//! the candidate once. This pass charges the SDK's intermediate writes,
//! including those that disappear from the final cache.

use crate::replay::rewards::withdraw::{release_record, visit_slashes};
use anyhow::{Context as _, Result};
use celestia_proto::cosmos::{
    distribution::v1beta1::{
        DelegatorStartingInfo, ValidatorCurrentRewards, ValidatorHistoricalRewards,
    },
    staking::v1beta1::{MsgDelegate, Validator},
};
use cosmos_sdk_coins::staking::PowerReduction;
use cosmos_sdk_store::{address_key, distribution as rewards, length_prefixed, staking};
use osmosis_state::{Changes, OrderedStore, Store};
use prost::Message;

use super::{KV, Meter, SMART_ACTIVE};
use crate::replay::{Delivery, amount, balances, decode, read, staking::operator, tx};

const STAKE: &str = "staking";
const DIST: &str = "distribution";

impl Meter {
    pub(in crate::replay) fn settle(
        mut self,
        store: &impl OrderedStore,
        tx: &tx::Authenticated,
        height: i64,
        mut delivery: Delivery,
    ) -> Result<Delivery> {
        let charged = self.delegate(store, &delivery.changes, tx, u64::try_from(height)?);
        if self.0.first_out_of_gas().is_some() {
            delivery = Delivery::failed(tx, 11);
        } else {
            charged?;
        }
        delivery.receipt.gas_used = Some(i64::try_from(self.0.consumed())?);
        Ok(delivery)
    }

    fn delegate(
        &mut self,
        store: &impl OrderedStore,
        writes: &Changes,
        tx: &tx::Authenticated,
        height: u64,
    ) -> Result<()> {
        let msg: MsgDelegate = decode(&tx.messages[0].value)?;
        let owner = tx.address.as_slice();
        let validator = operator(&msg.validator_address)?;
        let op = length_prefixed(&validator)?;
        let account = length_prefixed(owner)?;
        let val = address_key(staking::VALIDATORS, &op);
        let keys = staking::delegation_keys(crate::SDK_VERSION.store_layout(), &account, &op);
        let after = writes.overlay(store);
        let validator_bytes = self.read(store, STAKE, &val)?;
        let params = self.read(store, STAKE, staking::PARAMS)?;
        let held = self.get(store, STAKE, &keys.primary)?;
        // BeforeDelegationCreated and BeforeDelegationSharesModified
        // both read the validator again through the staking keeper.
        self.cached(&val, &validator_bytes)?;
        if let Some(held) = &held {
            self.cached(&keys.primary, held)?;
            self.charge(KV.has())?;
        }

        let start_key = rewards::starting_info(&op, &account);
        let old = self.close_period(store, &after, &op)?;
        if held.is_some() {
            self.withdraw(store, &old, &start_key, &op, height)?;
        }
        let credited = self.pay_rewards(store, writes, &msg, owner)?;
        if held.is_some() {
            self.settle_rewards(store, &after, &old, &start_key, &op)?;
        }

        self.cached(staking::PARAMS, &params)?;
        self.stake_tokens(store, &after, owner, credited.as_deref())?;
        // The power-index delete and set are both charged even when the
        // validator remains at the same rank.
        self.charge(KV.delete())?;
        let next_val = read(&after, STAKE, &val)?;
        self.set(&val, &next_val)?;
        let updated: Validator = decode(&next_val)?;
        let power = PowerReduction::default()
            .potential(&amount(updated.tokens.as_bytes())?)
            .context("validator power overflow")?;
        self.set(&staking::power_index(power, &op), &validator)?;
        let next_del = read(&after, STAKE, &keys.primary)?;
        self.set(&keys.primary, &next_del)?;
        self.set(&keys.by_validator.context("missing delegation index")?, &[])?;

        // AfterDelegationModified acquires a history reference before
        // staking re-reads the updated exchange rate and delegation.
        self.read(&after, DIST, &old.current_key)?;
        self.cached(&old.next_key, &old.initial)?;
        self.set(&old.next_key, &read(&after, DIST, &old.next_key)?)?;
        self.cached(&val, &next_val)?;
        self.cached(&keys.primary, &next_del)?;
        self.set(&start_key, &read(&after, DIST, &start_key)?)?;
        // The post-handler checks the circuit breaker once more.
        self.read(store, "params", SMART_ACTIVE)?;
        Ok(())
    }
}

// The consolidated store retains just the final reference counts. Keep
// the intermediate history for the two reads between closing the previous
// period and acquiring the new delegation's reference.
struct Closed {
    number: u64,
    current_key: Vec<u8>,
    next_key: Vec<u8>,
    initial: Vec<u8>,
    released: Changes,
}

impl Meter {
    fn close_period(
        &mut self,
        before: &impl Store,
        after: &impl Store,
        op: &[u8],
    ) -> Result<Closed> {
        let current_key = address_key(rewards::CURRENT_REWARDS, op);
        let current: ValidatorCurrentRewards = decode(&self.read(before, DIST, &current_key)?)?;
        let prior = current
            .period
            .checked_sub(1)
            .context("zero reward period")?;
        let old_key = rewards::historical(op, prior);
        let bytes = self.read(before, DIST, &old_key)?;
        self.cached(&old_key, &bytes)?;
        let mut released = Changes::default();
        if let Some(value) = release_record(&bytes)? {
            self.set(&old_key, &value)?;
            released.set(DIST, old_key, value);
        } else {
            self.charge(KV.delete())?;
            released.remove(DIST, old_key);
        }
        let next_key = rewards::historical(op, current.period);
        let mut history: ValidatorHistoricalRewards = decode(&read(after, DIST, &next_key)?)?;
        history.reference_count = 1;
        let initial = history.encode_to_vec();
        self.set(&next_key, &initial)?;
        self.set(&current_key, &read(after, DIST, &current_key)?)?;
        Ok(Closed {
            number: current.period,
            current_key,
            next_key,
            initial,
            released,
        })
    }

    fn withdraw(
        &mut self,
        store: &impl OrderedStore,
        old: &Closed,
        start_key: &[u8],
        op: &[u8],
        height: u64,
    ) -> Result<()> {
        let info: DelegatorStartingInfo = decode(&self.read(store, DIST, start_key)?)?;
        if info.height < height {
            let prior = old.released.overlay(store);
            let mut period = info.previous_period;
            let mut empty = true;
            visit_slashes(
                store,
                op,
                info.height,
                height,
                old.number,
                |event, lengths| {
                    // Iterator creation charges the first record. Next charges
                    // the current record before advancing, including the last.
                    if empty {
                        KV.seek(Some(lengths), |cost| self.charge(cost))?;
                        empty = false;
                    }
                    if event.validator_period > period {
                        self.read(&prior, DIST, &rewards::historical(op, period))?;
                        period = event.validator_period;
                        self.read(&prior, DIST, &rewards::historical(op, period))?;
                    }
                    KV.seek(Some(lengths), |cost| self.charge(cost))
                },
            )?;
            if empty {
                KV.seek(None, |cost| self.charge(cost))?;
            }
            self.read(&prior, DIST, &rewards::historical(op, period))?;
            self.cached(&old.next_key, &old.initial)?;
        }
        self.read(store, DIST, &address_key(rewards::OUTSTANDING_REWARDS, op))?;
        Ok(())
    }

    fn settle_rewards(
        &mut self,
        store: &impl Store,
        after: &impl Store,
        old: &Closed,
        start_key: &[u8],
        op: &[u8],
    ) -> Result<()> {
        let outstanding = address_key(rewards::OUTSTANDING_REWARDS, op);
        self.set(&outstanding, &read(after, DIST, &outstanding)?)?;
        // Cosmos SDK v0.50 writes the community pool even for zero change.
        self.read(store, DIST, &[0])?;
        self.set(&[0], &read(after, DIST, &[0])?)?;
        let info: DelegatorStartingInfo = decode(&self.read(store, DIST, start_key)?)?;
        let prior = rewards::historical(op, info.previous_period);
        self.read(&old.released.overlay(store), DIST, &prior)?;
        if let Some(bytes) = after.get(DIST, &prior)? {
            self.set(&prior, &bytes)?;
        } else {
            self.charge(KV.delete())?;
        }
        self.charge(KV.delete())
    }

    // The two bank transfers may update the same balance. Recover the
    // intermediate credit from the final balance and the signed principal.
    fn pay_rewards(
        &mut self,
        store: &impl Store,
        writes: &Changes,
        msg: &MsgDelegate,
        owner: &[u8],
    ) -> Result<Option<Vec<u8>>> {
        let module = balances::module(DIST);
        let key = Self::balance_key(&module)?;
        if !writes.iter().any(|(s, k, _)| s == "bank" && k == key) {
            return Ok(None);
        }
        let to = self.get(
            store,
            DIST,
            &address_key(rewards::WITHDRAW_ADDR, &length_prefixed(owner)?),
        )?;
        let to = to.as_deref().unwrap_or(owner);
        let after = writes.overlay(store);
        self.send_hooks(store)?;
        self.account(store, &module)?;
        self.balance(store, &after, &module)?;
        let credited = if to == owner {
            let key = Self::balance_key(owner)?;
            self.get(store, "bank", &key)?;
            let final_amount = after
                .get("bank", &key)?
                .as_deref()
                .map(balances::stored_amount)
                .transpose()?
                .unwrap_or_else(cosmos_sdk_math::Int::zero);
            let stake = amount(
                msg.amount
                    .as_ref()
                    .context("missing stake")?
                    .amount
                    .as_bytes(),
            )?;
            let value = final_amount.checked_add(&stake)?.to_string().into_bytes();
            self.set_balance(owner, Some(value.clone()))?;
            Some(value)
        } else {
            self.balance(store, &after, to)?;
            None
        };
        self.charge(KV.has())?;
        Ok(credited)
    }

    fn stake_tokens(
        &mut self,
        store: &impl Store,
        after: &impl Store,
        owner: &[u8],
        credited: Option<&[u8]>,
    ) -> Result<()> {
        let pool = balances::module("bonded_tokens_pool");
        self.account(store, &pool)?;
        self.account(store, &pool)?;
        self.account(store, owner)?;
        self.send_hooks(store)?;
        if let Some(value) = credited {
            let key = Self::balance_key(owner)?;
            self.cached(&key, value)?;
            self.set_balance(owner, after.get("bank", &key)?)?;
        } else {
            self.balance(store, after, owner)?;
        }
        self.account(store, owner)?;
        self.balance(store, after, &pool)
    }
}
