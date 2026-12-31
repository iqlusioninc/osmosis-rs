//! F1 accounting over a proven parent, following Osmosis SDK v0.50.14-v30-osmo.
//! Historical periods are little-endian. The slash index sorts by big-endian
//! height and period. Read it from the same parent as the delegation.

use std::rc::Rc;

use anyhow::{Context as _, Result, ensure};
use celestia_proto::cosmos::base::v1beta1::Coin;
use celestia_proto::cosmos::{
    distribution::v1beta1::{
        DelegatorStartingInfo, FeePool, MsgWithdrawDelegatorReward,
        MsgWithdrawDelegatorRewardResponse, ValidatorCurrentRewards, ValidatorHistoricalRewards,
        ValidatorOutstandingRewards, ValidatorSlashEvent,
    },
    staking::v1beta1::{Delegation, Validator},
};
use cosmos_sdk_coins::{
    DecCoin,
    distribution::{self, Payment, Settlement, Trigger, WithdrawalError, WithdrawalSource},
    staking::ExchangeRate,
};
use cosmos_sdk_math::{Int, LegacyDec};
use cosmos_sdk_store::{address_key, distribution as keys, length_prefixed, staking};
use osmosis_state::{Changes, OrderedStore, Store};
use prost::Message;

use super::{STORE, accrue, fraction, from_proto, subtract, to_proto};
use crate::replay::staking::operator;
use crate::replay::{amount, balances, decode, read, tx};

pub(in crate::replay) const WITHDRAW: &str =
    "/cosmos.distribution.v1beta1.MsgWithdrawDelegatorReward";
const MAX_SLASH_EVENTS: usize = 128;

fn key(prefix: u8, address: &[u8]) -> Result<Vec<u8>> {
    Ok(address_key(prefix, &length_prefixed(address)?))
}

fn historical(val: &[u8], period: u64) -> Result<Vec<u8>> {
    Ok(keys::historical(&length_prefixed(val)?, period))
}

fn ratio(store: &impl Store, val: &[u8], period: u64) -> Result<Vec<DecCoin>> {
    let history: ValidatorHistoricalRewards =
        decode(&read(store, STORE, &historical(val, period)?)?)?;
    from_proto(&history.cumulative_reward_ratio)
}

fn release(store: &impl Store, changes: &mut Changes, val: &[u8], period: u64) -> Result<()> {
    let k = historical(val, period)?;
    let bytes = changes
        .get(store, STORE, &k)?
        .context("missing historical rewards")?;
    if let Some(value) = release_record(&bytes)? {
        changes.set(STORE, k, value);
    } else {
        changes.remove(STORE, k);
    }
    Ok(())
}

// Settlement and gas accounting see the same intermediate history.
pub(in crate::replay) fn release_record(bytes: &[u8]) -> Result<Option<Vec<u8>>> {
    let mut history: ValidatorHistoricalRewards = decode(bytes)?;
    let count = distribution::release_reference(history.reference_count)
        .context("unreferenced reward period")?;
    Ok(count.map(|n| {
        history.reference_count = n.get();
        history.encode_to_vec()
    }))
}

struct Period {
    number: u64,
    ratio: Vec<DecCoin>,
}

// A validator with zero tokens redirects its current rewards before
// the ordinary withdrawal. Gas accounting needs both intermediate balances.
pub(in crate::replay) fn period_increase(
    store: &impl Store,
    writes: &mut Changes,
    val: &[u8],
    tokens: &Int,
    current: &ValidatorCurrentRewards,
) -> Result<Vec<DecCoin>> {
    let rewards = from_proto(&current.rewards)?;
    Ok(match distribution::period_increase(tokens, &rewards)? {
        distribution::PeriodIncrease::PerToken(increase) => increase,
        distribution::PeriodIncrease::CommunityPool(transfer) => {
            let mut pool: FeePool = decode(&read(store, STORE, &[0])?)?;
            let pending = key(keys::OUTSTANDING_REWARDS, val)?;
            let mut outstanding: ValidatorOutstandingRewards =
                decode(&read(store, STORE, &pending)?)?;
            let next = transfer
                .balances(
                    &from_proto(&pool.community_pool)?,
                    &from_proto(&outstanding.rewards)?,
                )?
                .context("negative outstanding rewards")?;
            for balance in next {
                match balance {
                    distribution::RewardBalance::CommunityPool(coins) => {
                        pool.community_pool = to_proto(&coins);
                        writes.set(STORE, vec![0], pool.encode_to_vec());
                    }
                    distribution::RewardBalance::Outstanding(coins) => {
                        outstanding.rewards = to_proto(&coins);
                        writes.set(STORE, pending.clone(), outstanding.encode_to_vec());
                    }
                }
            }
            Vec::new()
        }
    })
}

// IncrementValidatorPeriod retains one reference for the validator.
// Delegations and slash events acquire their own references later.
fn close(store: &impl Store, changes: &mut Changes, val: &[u8], tokens: &Int) -> Result<Period> {
    let current_key = key(keys::CURRENT_REWARDS, val)?;
    let current: ValidatorCurrentRewards = decode(&read(store, STORE, &current_key)?)?;
    let period = distribution::Period::new(crate::SDK_VERSION, current.period);
    // Replay stops before reusing a period number, even though the SDK
    // counters themselves wrap in uint64.
    ensure!(current.period != 0, "zero current period");
    ensure!(!tokens.is_negative(), "negative validator tokens");
    let mut writes = Changes::default();
    let increase = period_increase(&changes.overlay(store), &mut writes, val, tokens, &current)?;
    let prior = ratio(store, val, period.previous())?;
    let sum = period
        .close(&prior, &increase, |old| {
            release(&changes.overlay(store), &mut writes, val, old)
        })
        .map_err(|error| match error {
            distribution::PeriodError::Release(error) => error,
            distribution::PeriodError::Recovered(error)
            | distribution::PeriodError::Panic(error) => error.into(),
        })?;
    ensure!(period.next() != 0, "reward period overflow");
    let history = ValidatorHistoricalRewards {
        cumulative_reward_ratio: to_proto(&sum),
        reference_count: 1,
    };
    writes.set(
        STORE,
        historical(val, current.period)?,
        history.encode_to_vec(),
    );
    let next = ValidatorCurrentRewards {
        rewards: Vec::new(),
        period: period.next(),
    };
    writes.set(STORE, current_key, next.encode_to_vec());
    changes.extend(writes);
    Ok(Period {
        number: current.period,
        ratio: sum,
    })
}

fn retain(store: &impl Store, changes: &mut Changes, val: &[u8], period: u64) -> Result<()> {
    let key = historical(val, period)?;
    let bytes = changes
        .get(store, STORE, &key)?
        .context("missing closed reward period")?;
    let mut history: ValidatorHistoricalRewards = decode(&bytes)?;
    history.reference_count =
        distribution::acquire_reference(crate::SDK_VERSION, history.reference_count)?;
    changes.set(STORE, key, history.encode_to_vec());
    Ok(())
}

struct Slash<'a, S> {
    store: &'a S,
    writes: &'a mut Changes,
    operator: &'a [u8],
    tokens: &'a Int,
}

impl<S: Store> distribution::SlashKeeper for Slash<'_, S> {
    type Error = anyhow::Error;

    fn close_period(&mut self) -> Result<u64> {
        Ok(close(self.store, self.writes, self.operator, self.tokens)?.number)
    }

    fn retain_period(&mut self, period: u64) -> Result<(), distribution::RetainError<Self::Error>> {
        // An absent or undecodable proved record is a local replay failure.
        retain(self.store, self.writes, self.operator, period)
            .map_err(distribution::RetainError::Fatal)
    }

    fn write_event(&mut self, height: u64, period: u64, value: Vec<u8>) -> Result<()> {
        let key = keys::slash_event(&length_prefixed(self.operator)?, height, period);
        self.writes.set(STORE, key, value);
        Ok(())
    }
}

pub(in crate::replay) fn record_slash(
    store: &impl Store,
    writes: &mut Changes,
    operator: &[u8],
    tokens: &Int,
    height: u64,
    fraction: &LegacyDec,
) -> Result<()> {
    distribution::record_slash(
        crate::SDK_VERSION,
        i64::try_from(height)?,
        fraction,
        &mut Slash {
            store,
            writes,
            operator,
            tokens,
        },
    )
    .map_err(|err| match err {
        distribution::SlashError::InvalidFraction => {
            anyhow::anyhow!("invalid validator slash fraction")
        }
        distribution::SlashError::Keeper(error) => error,
    })
}

// Keep proof validation and the event bound identical for reward
// calculation and gas accounting. The gas iterator charges the encoded
// key and value even when the period is too old to affect stake.
pub(in crate::replay) fn visit_slashes(
    store: &impl OrderedStore,
    op: &[u8],
    first_height: u64,
    height: u64,
    end_period: u64,
    mut visit: impl FnMut(ValidatorSlashEvent, (usize, usize)) -> Result<()>,
) -> Result<()> {
    let prefix = address_key(keys::SLASH_EVENT, op);
    let mut seek = keys::slash_height(op, first_height);
    for count in 0..=MAX_SLASH_EVENTS {
        let Some(leaf) = store.neighbors(STORE, &seek)?.right else {
            break;
        };
        ensure!(leaf.key > seek, "nonincreasing slash index");
        let Some(suffix) = leaf.key.strip_prefix(prefix.as_slice()) else {
            break;
        };
        ensure!(suffix.len() == 16, "invalid slash key");
        if u64::from_be_bytes(suffix[..8].try_into()?) > height {
            break;
        }
        ensure!(
            count < MAX_SLASH_EVENTS,
            "slash history exceeds replay limit"
        );
        let event: ValidatorSlashEvent = decode(&leaf.value)?;
        ensure!(
            event.validator_period == u64::from_be_bytes(suffix[8..].try_into()?)
                && event.validator_period < end_period,
            "invalid slash period"
        );
        visit(event, (leaf.key.len(), leaf.value.len()))?;
        seek = leaf.key;
        seek.push(0);
    }
    Ok(())
}

fn earned(
    store: &impl OrderedStore,
    val: &[u8],
    start: &DelegatorStartingInfo,
    end: &Period,
    current_stake: &LegacyDec,
    height: u64,
) -> Result<Vec<DecCoin>> {
    ensure!(
        start.height <= height && start.previous_period < end.number,
        "invalid reward interval"
    );
    if start.height == height {
        return Ok(Vec::<DecCoin>::new());
    }
    let stake = LegacyDec::unmarshal(start.stake.as_bytes())?;
    let mut accrued = distribution::DelegationRewards::new(start.previous_period, stake);
    // The next interval starts at the last proven boundary. Retain that
    // ratio across callbacks. The gas meter accounts for both SDK reads.
    let mut prior: Rc<[DecCoin]> = ratio(store, val, start.previous_period)?.into();
    visit_slashes(
        store,
        &length_prefixed(val)?,
        start.height,
        height,
        end.number,
        |event, _| {
            accrued.slash(
                event.validator_period,
                || fraction(&event.fraction),
                |period| {
                    if period == event.validator_period {
                        prior = ratio(store, val, period)?.into();
                    }
                    Ok(Rc::clone(&prior))
                },
            )?;
            Ok(())
        },
    )?;
    Ok(
        accrued.finish(end.number, current_stake, |period| -> Result<&[DecCoin]> {
            Ok(if period == end.number {
                &end.ratio
            } else {
                &prior
            })
        })?,
    )
}

pub(super) fn transfer_rewards(
    store: &impl Store,
    changes: &mut Changes,
    delegator: &[u8],
    paid: &[(String, Int)],
) -> Result<()> {
    let address = store.get(STORE, &key(keys::WITHDRAW_ADDR, delegator)?)?;
    let recipient = address.as_deref().unwrap_or(delegator);
    if recipient != delegator {
        tx::existing_recipient(store, recipient)?;
    }
    for (denom, amount) in paid {
        ensure!(denom == "uosmo", "non-native reward transfer unsupported");
        balances::transfer(
            store,
            changes,
            &balances::module(STORE),
            recipient,
            denom,
            amount,
        )?;
    }
    Ok(())
}

fn response_coins(paid: Vec<(String, Int)>) -> Vec<Coin> {
    paid.into_iter()
        .map(|(denom, amount)| Coin {
            denom,
            amount: amount.to_string(),
        })
        .collect()
}

pub(in crate::replay) const COMMISSION: &str =
    "/cosmos.distribution.v1beta1.MsgWithdrawValidatorCommission";

pub(in crate::replay) fn commission(
    store: &impl Store,
    sender: &tx::Authenticated,
    bytes: &[u8],
    changes: &mut Changes,
) -> Result<Vec<u8>> {
    let val = commission_owner(bytes)?;
    ensure!(val == sender.address, "commission signer mismatch");
    authorized_commission(store, &val, changes)
}

pub(in crate::replay) fn commission_owner(bytes: &[u8]) -> Result<Vec<u8>> {
    use celestia_proto::cosmos::distribution::v1beta1::MsgWithdrawValidatorCommission;
    let msg: MsgWithdrawValidatorCommission = decode(bytes)?;
    operator(&msg.validator_address)
}

/// The operator has either signed directly or granted this message to
/// the signer. Only the operator's withdrawal address may receive funds.
pub(in crate::replay) fn authorized_commission(
    store: &impl Store,
    val: &[u8],
    changes: &mut Changes,
) -> Result<Vec<u8>> {
    use celestia_proto::cosmos::distribution::v1beta1::{
        MsgWithdrawValidatorCommissionResponse, ValidatorAccumulatedCommission,
    };
    use distribution::CommissionStep;

    let k = key(keys::ACCUMULATED_COMMISSION, val)?;
    let record: ValidatorAccumulatedCommission = decode(&read(store, STORE, &k)?)?;
    let earned = from_proto(&record.commission)?;
    let plan = distribution::validator_commission(&earned, |d, n| (d.to_owned(), n))?
        .context("no validator commission to withdraw")?;
    let mut staged = Changes::default();
    let paid = plan.settle(std::convert::identity, |step| -> Result<()> {
        match step {
            CommissionStep::Retain(fraction) => {
                let retained = ValidatorAccumulatedCommission {
                    commission: to_proto(&fraction),
                };
                staged.set(STORE, k.clone(), retained.encode_to_vec());
            }
            CommissionStep::Debit(whole) => {
                let k = key(keys::OUTSTANDING_REWARDS, val)?;
                let mut current: ValidatorOutstandingRewards = decode(&read(store, STORE, &k)?)?;
                let debit: Vec<_> = whole
                    .iter()
                    .map(|(denom, n)| DecCoin::new(denom, LegacyDec::from_int(n)))
                    .collect();
                current.rewards = to_proto(&subtract(&from_proto(&current.rewards)?, &debit)?);
                staged.set(STORE, k, current.encode_to_vec());
            }
            CommissionStep::Pay(whole) => transfer_rewards(store, &mut staged, val, whole)?,
        }
        Ok(())
    })?;
    changes.extend(staged);
    Ok(MsgWithdrawValidatorCommissionResponse {
        amount: response_coins(paid),
    }
    .encode_to_vec())
}

fn pay(
    store: &impl Store,
    changes: &mut Changes,
    val: &[u8],
    delegator: &[u8],
    earned: &[DecCoin],
    trigger: Trigger,
) -> Result<Vec<u8>> {
    let k = key(keys::OUTSTANDING_REWARDS, val)?;
    let mut outstanding: ValidatorOutstandingRewards =
        decode(&read(&changes.overlay(store), STORE, &k)?)?;
    let total = from_proto(&outstanding.rewards)?;
    let mut plan = distribution::withdrawal(
        crate::SDK_VERSION,
        trigger,
        earned,
        &total,
        |denom, amount| (denom.to_owned(), amount),
    )?;
    ensure!(
        matches!(plan.payment, Payment::None | Payment::Direct),
        "unexpected Osmosis reward accrual"
    );
    let mut paid = std::mem::take(&mut plan.whole);
    if plan.payment == Payment::Direct {
        transfer_rewards(store, changes, delegator, &paid)?;
    } else {
        // The SDK response retains the zero coin even with no bank send.
        paid.push(("uosmo".to_owned(), Int::zero()));
    }
    plan.settle(|write| -> Result<()> {
        match write {
            Settlement::Debit(debit) => {
                outstanding.rewards = to_proto(&subtract(&total, &debit)?);
                changes.set(STORE, k.clone(), outstanding.encode_to_vec());
            }
            Settlement::CommunityPool(change) => {
                let mut pool: FeePool = decode(&read(&changes.overlay(store), STORE, &[0])?)?;
                pool.community_pool = accrue(&pool.community_pool, &change)?;
                changes.set(STORE, vec![0], pool.encode_to_vec());
            }
        }
        Ok(())
    })?;
    Ok(MsgWithdrawDelegatorRewardResponse {
        amount: response_coins(paid),
    }
    .encode_to_vec())
}

/// The wasmd distribution query closes a period in a private cache.
/// Only its decimal rewards escape the query. The account keeps its
/// starting record and the next real withdrawal sees the original period.
#[cfg(feature = "wasm-runtime")]
pub(crate) fn delegation_rewards(
    store: &impl OrderedStore,
    owner: &[u8],
    operator: &[u8],
    height: u64,
    rate: ExchangeRate<'_>,
    shares: &LegacyDec,
) -> Result<Vec<DecCoin>> {
    ensure!(
        shares.is_positive() && shares <= rate.shares,
        "invalid delegation shares"
    );
    let mut cache = Changes::default();
    let end = close(store, &mut cache, operator, rate.tokens)?;
    let view = cache.overlay(store);
    let delegation = Delegator {
        owner,
        operator,
        height,
    };
    let start: DelegatorStartingInfo = decode(&read(&view, STORE, &delegation.key()?)?)?;
    let current = rate.tokens_from_shares(shares)?;
    earned(&view, operator, &start, &end, &current, height)
}

/// The F1 hooks close the old period before new shares are issued and
/// initialize the next stake using the validator's post-change rate.
pub(in crate::replay) struct Delegator<'a> {
    pub owner: &'a [u8],
    pub operator: &'a [u8],
    pub height: u64,
}

impl Delegator<'_> {
    fn key(&self) -> Result<Vec<u8>> {
        Ok(keys::starting_info(
            &length_prefixed(self.operator)?,
            &length_prefixed(self.owner)?,
        ))
    }

    pub(in crate::replay) fn settle(
        &self,
        store: &impl OrderedStore,
        changes: &mut Changes,
        rate: ExchangeRate<'_>,
        shares: Option<&LegacyDec>,
        trigger: Trigger,
    ) -> Result<(u64, Vec<u8>)> {
        let val = self.operator;
        let Some(shares) = shares else {
            // BeforeDelegationCreated closes the validator's period.
            let period = close(store, changes, val, rate.tokens)?;
            return Ok((period.number, Vec::new()));
        };
        ensure!(
            shares.is_positive() && shares <= rate.shares,
            "invalid delegation shares"
        );
        let current_stake = rate.tokens_from_shares(shares)?;
        let start: DelegatorStartingInfo = decode(&read(store, STORE, &self.key()?)?)?;
        let end = close(store, changes, val, rate.tokens)?;
        let rewards = earned(store, val, &start, &end, &current_stake, self.height)?;
        let response = pay(store, changes, val, self.owner, &rewards, trigger)?;
        release(store, changes, val, start.previous_period)?;
        Ok((end.number, response))
    }

    // Full redemption deletes starting info without retaining the new period.
    pub(in crate::replay) fn remove(&self, changes: &mut Changes) -> Result<()> {
        changes.remove(STORE, self.key()?);
        Ok(())
    }

    pub(in crate::replay) fn initialize(
        &self,
        store: &impl Store,
        changes: &mut Changes,
        previous_period: u64,
        rate: ExchangeRate<'_>,
        shares: &LegacyDec,
    ) -> Result<()> {
        retain(store, changes, self.operator, previous_period)?;
        let info =
            distribution::StartingInfo::from_shares(previous_period, self.height, rate, shares)?;
        changes.set(STORE, self.key()?, info.encode());
        Ok(())
    }
}

pub(in crate::replay) enum Outcome {
    Paid(Vec<u8>),
    Rejected(WithdrawalError),
}

pub(in crate::replay) fn apply(
    store: &impl OrderedStore,
    height: i64,
    sender: &tx::Authenticated,
    bytes: &[u8],
    changes: &mut Changes,
) -> Result<Outcome> {
    let msg: MsgWithdrawDelegatorReward = decode(bytes)?;
    ensure!(
        msg.delegator_address == sender.sender && sender.address.len() == 20,
        "delegator signer mismatch"
    );
    let height = u64::try_from(height)?;
    let val = operator(&msg.validator_address)?;
    let del = sender.address.as_slice();
    let validator = store
        .get("staking", &key(staking::VALIDATORS, &val)?)?
        .map(|bytes| -> Result<Validator> {
            let v = Validator::decode(bytes.as_slice())?;
            ensure!(
                v.operator_address == msg.validator_address,
                "validator address mismatch"
            );
            Ok(v)
        })
        .transpose()?;
    let stake = distribution::withdrawal_source(crate::SDK_VERSION, validator, || {
        let key = staking::delegation(&length_prefixed(del)?, &length_prefixed(&val)?);
        store
            .get("staking", &key)?
            .as_deref()
            .map(decode::<Delegation>)
            .transpose()
    })?;
    let (validator, delegation) = match stake {
        WithdrawalSource::Active {
            validator,
            delegation,
        } => (validator, delegation),
        WithdrawalSource::Rejected(error) => return Ok(Outcome::Rejected(error)),
        WithdrawalSource::Accrued => anyhow::bail!("unexpected deferred reward in Osmosis"),
    };
    ensure!(
        delegation.validator_address == msg.validator_address
            && delegation.delegator_address == msg.delegator_address,
        "staking address mismatch"
    );
    let tokens = amount(validator.tokens.as_bytes())?;
    let shares = LegacyDec::unmarshal(delegation.shares.as_bytes())?;
    let supply = LegacyDec::unmarshal(validator.delegator_shares.as_bytes())?;
    let rate = ExchangeRate {
        tokens: &tokens,
        shares: &supply,
    };
    let delegator = Delegator {
        owner: del,
        operator: &val,
        height,
    };
    let (period, response) =
        delegator.settle(store, changes, rate, Some(&shares), Trigger::Explicit)?;
    delegator.initialize(store, changes, period, rate, &shares)?;
    Ok(Outcome::Paid(response))
}

#[cfg(test)]
mod tests {
    use super::*;
    use osmosis_state::{Leaf, Neighbors};

    struct Periods;
    fn rewards(n: i64) -> Vec<DecCoin> {
        vec![DecCoin::new("uosmo", LegacyDec::new(n))]
    }

    impl Store for Periods {
        fn get(&self, name: &str, k: &[u8]) -> Result<Option<Vec<u8>>> {
            ensure!(name == STORE, "wrong store");
            for i in 1..=2 {
                if k == historical(&[7; 20], i)? {
                    return Ok(Some(
                        ValidatorHistoricalRewards {
                            cumulative_reward_ratio: to_proto(&rewards(i64::try_from(i)?)),
                            reference_count: 2,
                        }
                        .encode_to_vec(),
                    ));
                }
            }
            Ok(None)
        }
    }
    impl OrderedStore for Periods {
        fn neighbors(&self, name: &str, seek: &[u8]) -> Result<Neighbors> {
            ensure!(name == STORE, "wrong store");
            let mut k = key(8, &[7; 20])?;
            k.extend_from_slice(&45_u64.to_be_bytes());
            k.extend_from_slice(&2_u64.to_be_bytes());
            let e = ValidatorSlashEvent {
                validator_period: 2,
                fraction: "500000000000000000".into(),
            };
            let right = (seek < k.as_slice()).then(|| Leaf {
                key: k,
                value: e.encode_to_vec(),
            });
            Ok(Neighbors { left: None, right })
        }
    }

    #[test]
    fn withdrawal_caps_the_bank_payment_and_credits_decimal_change() -> Result<()> {
        use cosmos_sdk_store::bank::balance_key;
        let val = [7_u8; 20];
        let owner = [8_u8; 20];
        let mut setup = Changes::default();
        let module = balance_key(&length_prefixed(&balances::module(STORE))?, b"uosmo");
        let account = balance_key(&length_prefixed(&owner)?, b"uosmo");
        setup.set("bank", module.clone(), b"10".to_vec());
        setup.set("bank", account.clone(), b"1".to_vec());
        let pending = key(keys::OUTSTANDING_REWARDS, &val)?;
        let limit = DecCoin::new("uosmo", LegacyDec::from_str_go("5.125")?);
        setup.set(
            STORE,
            pending.clone(),
            ValidatorOutstandingRewards {
                rewards: to_proto(&[limit]),
            }
            .encode_to_vec(),
        );
        setup.set(
            STORE,
            vec![0],
            FeePool {
                community_pool: to_proto(&rewards(2)),
            }
            .encode_to_vec(),
        );
        let parent = setup.overlay(&Periods);
        for trigger in [Trigger::Explicit, Trigger::BeforeSharesChange] {
            let mut writes = Changes::default();
            let result = pay(&parent, &mut writes, &val, &owner, &rewards(8), trigger)?;
            let receipt: MsgWithdrawDelegatorRewardResponse = decode(&result)?;
            assert_eq!(
                receipt.amount,
                [Coin {
                    denom: "uosmo".into(),
                    amount: "5".into()
                }]
            );
            let state = writes.overlay(&parent);
            assert_eq!(read(&state, "bank", &account)?, b"6");
            assert_eq!(read(&state, "bank", &module)?, b"5");
            let after: ValidatorOutstandingRewards = decode(&read(&state, STORE, &pending)?)?;
            assert!(after.rewards.is_empty());
            let pool: FeePool = decode(&read(&state, STORE, &[0])?)?;
            assert_eq!(
                from_proto(&pool.community_pool)?,
                vec![DecCoin::new("uosmo", LegacyDec::from_str_go("2.125")?)]
            );
        }
        Ok(())
    }

    #[test]
    fn slash_closes_a_period_before_reducing_the_stake() -> Result<()> {
        let start = DelegatorStartingInfo {
            previous_period: 1,
            height: 40,
            stake: "10000000000000000000".into(),
        };
        let end = Period {
            number: 3,
            ratio: rewards(4),
        };
        let calculate = |stake, height| earned(&Periods, &[7; 20], &start, &end, &stake, height);
        // 10 * (2 - 1) before the slash, then 5 * (4 - 2).
        assert_eq!(calculate(LegacyDec::new(5), 50)?, rewards(20));
        assert!(calculate(LegacyDec::new(4), 50).is_err());
        assert_eq!(calculate(LegacyDec::new(10), 40)?, Vec::<DecCoin>::new());
        Ok(())
    }

    #[test]
    fn closing_a_period_reserves_only_the_validator_reference() -> Result<()> {
        let val = [7; 20];
        let mut initial = Changes::default();
        initial.set(
            STORE,
            key(keys::CURRENT_REWARDS, &val)?,
            ValidatorCurrentRewards {
                period: 2,
                rewards: Vec::new(),
            }
            .encode_to_vec(),
        );
        let base = initial.overlay(&Periods);
        let mut changes = Changes::default();
        let rate = ExchangeRate {
            tokens: &Int::from_u64(2),
            shares: &LegacyDec::new(3),
        };
        let period = close(&base, &mut changes, &val, rate.tokens)?;
        let history = historical(&val, period.number)?;
        let references = |staged: &Changes| -> Result<u32> {
            let saved: ValidatorHistoricalRewards =
                decode(&read(&staged.overlay(&base), STORE, &history)?)?;
            Ok(saved.reference_count)
        };
        assert_eq!(references(&changes)?, 1);
        let owner = [8; 20];
        let delegator = Delegator {
            owner: &owner,
            operator: &val,
            height: 23,
        };
        delegator.initialize(&base, &mut changes, period.number, rate, &LegacyDec::one())?;
        assert_eq!(references(&changes)?, 2);
        let saved: DelegatorStartingInfo =
            decode(&read(&changes.overlay(&base), STORE, &delegator.key()?)?)?;
        assert_eq!(saved.height, 23);
        assert_eq!(saved.previous_period, period.number);
        assert_eq!(saved.stake, "666666666666666666");
        Ok(())
    }

    #[test]
    fn a_slash_rejects_an_invalid_fraction_before_closing_a_period() -> Result<()> {
        let val = [7; 20];
        let mut initial = Changes::default();
        initial.set(
            STORE,
            key(keys::CURRENT_REWARDS, &val)?,
            ValidatorCurrentRewards {
                period: 2,
                rewards: Vec::new(),
            }
            .encode_to_vec(),
        );
        let base = initial.overlay(&Periods);
        let mut changes = Changes::default();
        for invalid in [LegacyDec::new(-1), LegacyDec::new(2)] {
            assert!(
                record_slash(&base, &mut changes, &val, &Int::from_u64(2), 23, &invalid).is_err()
            );
            assert_eq!(changes.iter().count(), 0);
        }
        record_slash(
            &base,
            &mut changes,
            &val,
            &Int::from_u64(2),
            23,
            &LegacyDec::one(),
        )?;
        let after = changes.overlay(&base);
        let history: ValidatorHistoricalRewards =
            decode(&read(&after, STORE, &historical(&val, 2)?)?)?;
        assert_eq!(history.reference_count, 2);
        let slash = keys::slash_event(&length_prefixed(&val)?, 23, 2);
        let event: ValidatorSlashEvent = decode(&read(&after, STORE, &slash)?)?;
        assert_eq!(event.validator_period, 2);
        assert_eq!(event.fraction, "1000000000000000000");
        Ok(())
    }

    #[test]
    fn validator_and_delegator_can_release_the_same_period() -> Result<()> {
        let val = [7; 20];
        let mut writes = Changes::default();
        let k = historical(&val, 1)?;
        release(&Periods, &mut writes, &val, 1)?;
        let saved: ValidatorHistoricalRewards = decode(
            &writes
                .get(&Periods, STORE, &k)?
                .context("period released early")?,
        )?;
        assert_eq!(saved.reference_count, 1);
        release(&Periods, &mut writes, &val, 1)?;
        assert!(writes.get(&Periods, STORE, &k)?.is_none());
        assert!(release(&Periods, &mut writes, &val, 1).is_err());
        Ok(())
    }

    #[test]
    fn release_errors_precede_reward_ratio_overflow() -> Result<()> {
        let val = [7; 20];
        let amount = LegacyDec::from_str_go(
            "57896044618658097711785492504343953926634992332820282019728792003956564819968",
        )?;
        let large = to_proto(&[DecCoin::new("uosmo", amount)]);
        let mut input = Changes::default();
        let current = ValidatorCurrentRewards {
            rewards: large.clone(),
            period: 2,
        };
        input.set(
            STORE,
            key(keys::CURRENT_REWARDS, &val)?,
            current.encode_to_vec(),
        );
        for refs in [0, 1, 2] {
            let prior = ValidatorHistoricalRewards {
                cumulative_reward_ratio: large.clone(),
                reference_count: refs,
            };
            input.set(STORE, historical(&val, 1)?, prior.encode_to_vec());
            let mut writes = Changes::default();
            let result = close(
                &input.overlay(&Periods),
                &mut writes,
                &val,
                &Int::from_u64(1),
            );
            let error = result.err().context("expected reward period failure")?;
            if refs == 0 {
                assert!(
                    error.to_string().contains("unreferenced reward period"),
                    "{error}"
                );
            } else {
                assert!(error.to_string().contains("overflow"), "{error}");
            }
            assert_eq!(writes.iter().count(), 0);
        }
        Ok(())
    }

    #[test]
    fn zero_tokens_redirect_rewards_before_the_withdrawal_reads_outstanding() -> Result<()> {
        let val = [7; 20];
        let owner = [8; 20];
        let decimal = |s: &str| -> Result<Vec<DecCoin>> {
            Ok(vec![DecCoin::new("uosmo", LegacyDec::from_str_go(s)?)])
        };
        let pending = key(keys::OUTSTANDING_REWARDS, &val)?;
        let mut setup = Changes::default();
        setup.set(
            STORE,
            key(keys::CURRENT_REWARDS, &val)?,
            ValidatorCurrentRewards {
                rewards: to_proto(&decimal("1.875")?),
                period: 2,
            }
            .encode_to_vec(),
        );
        setup.set(
            STORE,
            vec![0],
            FeePool {
                community_pool: to_proto(&rewards(1)),
            }
            .encode_to_vec(),
        );
        for (balance, valid) in [("1.874", false), ("2.125", true)] {
            setup.set(
                STORE,
                pending.clone(),
                ValidatorOutstandingRewards {
                    rewards: to_proto(&decimal(balance)?),
                }
                .encode_to_vec(),
            );
            let parent = setup.overlay(&Periods);
            let mut changes = Changes::default();
            let end = close(&parent, &mut changes, &val, &Int::zero());
            if !valid {
                assert!(end.is_err());
                assert_eq!(changes.iter().count(), 0);
                continue;
            }
            assert_eq!(end?.ratio, rewards(1));
            let after = changes.overlay(&parent);
            let a: ValidatorOutstandingRewards = decode(&read(&after, STORE, &pending)?)?;
            assert_eq!(from_proto(&a.rewards)?, decimal("0.25")?);
            let pool: FeePool = decode(&read(&after, STORE, &[0])?)?;
            assert_eq!(from_proto(&pool.community_pool)?, decimal("2.875")?);

            // A withdrawal immediately following close can claim at most
            // the remaining quarter. Move that dust to the updated pool.
            pay(
                &parent,
                &mut changes,
                &val,
                &owner,
                &rewards(3),
                Trigger::Explicit,
            )?;
            let after = changes.overlay(&parent);
            let a: ValidatorOutstandingRewards = decode(&read(&after, STORE, &pending)?)?;
            assert!(a.rewards.is_empty());
            let pool: FeePool = decode(&read(&after, STORE, &[0])?)?;
            assert_eq!(from_proto(&pool.community_pool)?, decimal("3.125")?);
        }
        Ok(())
    }
}
