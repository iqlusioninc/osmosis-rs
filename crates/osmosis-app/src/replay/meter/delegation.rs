//! v33 delegations and direct reward withdrawals. Replay computes
//! the candidate once. This pass charges the SDK's intermediate writes,
//! including those that disappear from the final cache.

use crate::replay::rewards::withdraw::{period_increase, release_record, visit_slashes};
use anyhow::{Context as _, Result, ensure};
use celestia_proto::cosmos::{
    distribution::v1beta1::{
        DelegatorStartingInfo, MsgWithdrawDelegatorReward, ValidatorCurrentRewards,
        ValidatorHistoricalRewards,
    },
    staking::v1beta1::{MsgDelegate, Validator},
};
use cosmos_sdk_coins::staking::{
    BondStatus, DelegationTransfer, NOT_BONDED_POOL, PowerReduction, delegation_transfer,
};
use cosmos_sdk_store::{address_key, distribution as rewards, length_prefixed, slashing, staking};
use osmosis_state::{Changes, OrderedStore, Store};
use prost::Message;

use super::{KV, Meter};
use crate::replay::{
    Delivery, amount, balances, decode, read,
    staking::{delegate::create, operator, power},
    tx,
};

const STAKE: &str = "staking";
const DIST: &str = "distribution";

#[derive(Clone, Copy)]
enum StakeDebit<'a> {
    Insufficient,
    Balance,
    AfterReward(&'a [u8]),
}

impl Meter {
    pub(in crate::replay) fn delegate(
        &mut self,
        store: &impl OrderedStore,
        writes: &Changes,
        owner: &[u8],
        message: &[u8],
        height: u64,
        rejected: bool,
    ) -> Result<()> {
        let msg: MsgDelegate = decode(message)?;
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
        let old = self.close_period(store, &after, &op, None)?;
        if held.is_some() {
            self.withdraw(store, &old, &start_key, &op, height)?;
        }
        let credited = self.pay_rewards(store, writes, (!rejected).then_some(&msg), owner)?;
        if held.is_some() {
            self.settle_rewards(store, &after, &old, &start_key, &op)?;
        }

        self.cached(staking::PARAMS, &params)?;
        let prior: Validator = decode(&validator_bytes)?;
        let status = BondStatus::from_i32(prior.status);
        let DelegationTransfer::FromAccount(pool) =
            delegation_transfer(BondStatus::Unbonded, status, true)
                .map_err(|err| anyhow::anyhow!(err.message()))?
        else {
            anyhow::bail!("expected account-funded delegation")
        };
        if rejected {
            return self.stake_tokens(store, &after, owner, pool, StakeDebit::Insufficient);
        }
        let debit = credited
            .as_deref()
            .map_or(StakeDebit::Balance, StakeDebit::AfterReward);
        self.stake_tokens(store, &after, owner, pool, debit)?;
        self.bond_writes(&after, &validator, keys, &old, &start_key)
    }

    pub(super) fn create_validator(
        &mut self,
        store: &impl OrderedStore,
        delivery: &Delivery,
        tx: &tx::Authenticated,
        header: &ctypes::Header,
    ) -> Result<()> {
        let code = delivery.receipt.code;
        let start = match create::evaluate(
            |key| self.get(store, STAKE, key),
            header.time,
            tx,
            &tx.messages[0].value,
        )? {
            create::Decision::Reject(expected) => {
                ensure!(code == expected, "inconsistent creation rejection");
                return Ok(());
            }
            create::Decision::Create(start) => start,
        };
        let owner = tx.address.as_slice();
        let op = length_prefixed(owner)?;
        let val = address_key(staking::VALIDATORS, &op);
        let initial = start.initial()?;
        let before = initial.overlay(store);
        let encoded = read(&before, STAKE, &val)?;
        let cons = length_prefixed(&power::consensus_key(&start.validator)?.address())?;
        self.set(&val, &encoded)?;
        self.set(&address_key(staking::VALIDATORS_BY_CONS_ADDR, &cons), owner)?;
        self.set(&staking::power_index(0, &op), owner)?;

        // AfterValidatorCreated reads the temporary record once in
        // distribution and once in slashing, before any stake is credited.
        self.cached(&val, &encoded)?;
        for (key, value) in rewards::initial_validator_rewards(&op) {
            self.set(&key, &value)?;
        }
        self.cached(&val, &encoded)?;
        let pubkey = address_key(slashing::ADDR_PUBKEY, &cons);
        self.set(&pubkey, &read(&before, "slashing", &pubkey)?)?;

        let keys = staking::delegation_keys(crate::SDK_VERSION.store_layout(), &op, &op);
        ensure!(
            self.get(store, STAKE, &keys.primary)?.is_none(),
            "existing self-bond"
        );
        self.cached(&val, &encoded)?;
        // A failed bank transfer discards the entire registration, but
        // distribution has already closed the initial reward period.
        let mut failed = Changes::default();
        let writes = if code == 5 {
            let err = start
                .bond(&before, header, tx, &mut failed)
                .err()
                .context("expected failed self-bond")?;
            ensure!(
                err.is::<balances::InsufficientBalance>(),
                "unexpected bond failure: {err}"
            );
            &failed
        } else {
            ensure!(code == 0, "unexpected validator creation result");
            &delivery.changes
        };
        let after = writes.overlay(&before);
        let old = self.close_period(&before, &after, &op, Some(owner))?;
        self.read(store, STAKE, staking::PARAMS)?;
        if code == 5 {
            return self.stake_tokens(
                store,
                store,
                owner,
                NOT_BONDED_POOL,
                StakeDebit::Insufficient,
            );
        }
        self.stake_tokens(store, &after, owner, NOT_BONDED_POOL, StakeDebit::Balance)?;
        self.bond_writes(&after, owner, keys, &old, &rewards::starting_info(&op, &op))
    }

    fn bond_writes(
        &mut self,
        after: &impl Store,
        validator: &[u8],
        keys: staking::DelegationKeys,
        old: &Closed,
        start_key: &[u8],
    ) -> Result<()> {
        let op = length_prefixed(validator)?;
        let val = address_key(staking::VALIDATORS, &op);
        // The keeper always deletes the old rank. It charges for a new
        // rank even when unchanged, unless the validator is jailed.
        self.charge(KV.delete())?;
        let next_val = read(after, STAKE, &val)?;
        self.set(&val, &next_val)?;
        let updated: Validator = decode(&next_val)?;
        if !updated.jailed {
            let power = PowerReduction::default()
                .potential(&amount(updated.tokens.as_bytes())?)
                .context("validator power overflow")?;
            self.set(&staking::power_index(power, &op), validator)?;
        }
        let next_del = read(after, STAKE, &keys.primary)?;
        self.set(&keys.primary, &next_del)?;
        self.set(&keys.by_validator.context("missing delegation index")?, &[])?;

        self.initialize_rewards(
            after,
            old,
            (&val, &next_val),
            (&keys.primary, &next_del),
            start_key,
        )
    }

    pub(in crate::replay) fn direct_withdrawal(
        &mut self,
        store: &impl OrderedStore,
        writes: &Changes,
        owner: &[u8],
        message: &[u8],
        height: u64,
    ) -> Result<()> {
        let msg: MsgWithdrawDelegatorReward = decode(message)?;
        let validator = operator(&msg.validator_address)?;
        let op = length_prefixed(&validator)?;
        let account = length_prefixed(owner)?;
        let val = address_key(staking::VALIDATORS, &op);
        let key = staking::delegation(&account, &op);
        // The keeper returns its rejection immediately at either missing record.
        let Some(val_bytes) = self.get(store, STAKE, &val)? else {
            return Ok(());
        };
        let Some(del_bytes) = self.get(store, STAKE, &key)? else {
            return Ok(());
        };
        let record: Validator = decode(&val_bytes)?;
        let zero = amount(record.tokens.as_bytes())?
            .is_zero()
            .then_some(validator.as_slice());
        self.charge(KV.has())?;
        let after = writes.overlay(store);
        let start_key = rewards::starting_info(&op, &account);
        let old = self.close_period(store, &after, &op, zero)?;
        self.withdraw(store, &old, &start_key, &op, height)?;
        self.pay_rewards(store, writes, None, owner)?;
        self.settle_rewards(store, &after, &old, &start_key, &op)?;
        self.initialize_rewards(
            &after,
            &old,
            (&val, &val_bytes),
            (&key, &del_bytes),
            &start_key,
        )
    }

    fn initialize_rewards(
        &mut self,
        after: &impl Store,
        old: &Closed,
        validator: (&[u8], &[u8]),
        delegation: (&[u8], &[u8]),
        start_key: &[u8],
    ) -> Result<()> {
        // AfterDelegationModified acquires a history reference before
        // staking re-reads the updated exchange rate and delegation.
        self.read(after, DIST, &old.current_key)?;
        self.cached(&old.next_key, &old.initial)?;
        self.set(&old.next_key, &read(after, DIST, &old.next_key)?)?;
        self.cached(validator.0, validator.1)?;
        self.cached(delegation.0, delegation.1)?;
        self.set(start_key, &read(after, DIST, start_key)?)?;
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
        zero_token_validator: Option<&[u8]>,
    ) -> Result<Closed> {
        let current_key = address_key(rewards::CURRENT_REWARDS, op);
        let current: ValidatorCurrentRewards = decode(&self.read(before, DIST, &current_key)?)?;
        let mut released = Changes::default();
        if let Some(validator) = zero_token_validator {
            let outstanding = address_key(rewards::OUTSTANDING_REWARDS, op);
            self.read(before, DIST, &[0])?;
            self.read(before, DIST, &outstanding)?;
            period_increase(
                before,
                &mut released,
                validator,
                &cosmos_sdk_math::Int::zero(),
                &current,
            )?;
            let redirect = released.overlay(before);
            self.set(&[0], &read(&redirect, DIST, &[0])?)?;
            self.set(&outstanding, &read(&redirect, DIST, &outstanding)?)?;
        }
        let prior = current
            .period
            .checked_sub(1)
            .context("zero reward period")?;
        let old_key = rewards::historical(op, prior);
        let bytes = self.read(before, DIST, &old_key)?;
        self.cached(&old_key, &bytes)?;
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
        self.read(
            &old.released.overlay(store),
            DIST,
            &address_key(rewards::OUTSTANDING_REWARDS, op),
        )?;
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
        self.read(&old.released.overlay(store), DIST, &[0])?;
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
        msg: Option<&MsgDelegate>,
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
        let credited = if let Some(msg) = msg.filter(|_| to == owner) {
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
        module: &str,
        debit: StakeDebit<'_>,
    ) -> Result<()> {
        use crate::replay::staking::delegate::InsufficientStake;
        use cosmos_sdk_coins::bank::{self, StakeStep, StakeTransfer};

        let pool = balances::module(module);
        let hook = cosmos_sdk_store::tokenfactory::before_send_hook_key(super::DENOM);
        // DelegateCoinsFromAccountToModule resolves the address before DelegateCoins.
        self.account(store, &pool)?;
        let result =
            bank::transfer_stake(
                crate::SDK_VERSION,
                StakeTransfer::Delegate,
                |step| match step {
                    StakeStep::ModuleAccount => self.account(store, &pool),
                    StakeStep::CheckClawback => self.account(store, owner),
                    StakeStep::BlockBeforeSend => self.denom_hook(store, &hook),
                    StakeStep::TrackBeforeSend => self.cached(&hook, &[]),
                    StakeStep::Validate | StakeStep::Spent => Ok(()),
                    StakeStep::Debit => match debit {
                        StakeDebit::Insufficient => {
                            self.get(after, "bank", &Self::balance_key(owner)?)?;
                            Err(anyhow::anyhow!(InsufficientStake))
                        }
                        StakeDebit::Balance => self.balance(store, after, owner),
                        StakeDebit::AfterReward(value) => {
                            let key = Self::balance_key(owner)?;
                            self.cached(&key, value)?;
                            self.set_balance(owner, after.get("bank", &key)?)
                        }
                    },
                    StakeStep::TrackVesting => self.stake_vesting(store, after, owner),
                    StakeStep::Credit => self.balance(store, after, &pool),
                },
            );
        // The bank rejected the debit. Only that stop is a complete gas trace.
        match result {
            Err(err) if err.is::<InsufficientStake>() => Ok(()),
            other => other,
        }
    }

    fn stake_vesting(
        &mut self,
        store: &impl Store,
        after: &impl Store,
        owner: &[u8],
    ) -> Result<()> {
        // TrackDelegation reads every delegator but writes the account
        // and its account-number index only for a vesting record.
        let key = cosmos_sdk_store::auth::account_key(owner);
        let previous = self.read(store, "acc", &key)?;
        let updated = read(after, "acc", &key)?;
        if previous != updated {
            let wrapper: super::Any = decode(&updated)?;
            let account =
                crate::vesting::Account::decode(&wrapper.type_url, &wrapper.value, owner)?;
            self.write_account(
                owner,
                account.signer()?.account_number,
                Some(&previous),
                updated,
            )?;
        }
        Ok(())
    }
}
