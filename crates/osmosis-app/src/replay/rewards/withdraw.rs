//! F1 accounting over a proven parent, following Osmosis SDK v0.50.14-v30-osmo.
//! Historical periods are little-endian. The slash index sorts by big-endian
//! height and period. Read it from the same parent as the delegation.

use anyhow::{Context as _, Result, ensure};
use bech32::{FromBase32 as _, Variant};
use celestia_proto::cosmos::{
    distribution::v1beta1::{
        DelegatorStartingInfo, FeePool, MsgWithdrawDelegatorReward,
        MsgWithdrawDelegatorRewardResponse, ValidatorCurrentRewards, ValidatorHistoricalRewards,
        ValidatorOutstandingRewards, ValidatorSlashEvent,
    },
    staking::v1beta1::{Delegation, Validator},
};
use cosmos_sdk_store::{address_key, distribution as keys, length_prefixed, staking};
use math::{Int, LegacyDec};
use osmosis_state::{Changes, OrderedStore, Store};
use prost::Message;
use sdk::{coins::Coin, dec_coins::DecCoins};

use super::{STORE, fraction};
use crate::replay::{amount, balances, decode, read, tx};

pub(in crate::replay) const WITHDRAW: &str =
    "/cosmos.distribution.v1beta1.MsgWithdrawDelegatorReward";
const MAX_SLASH_EVENTS: usize = 128;

fn operator(s: &str) -> Result<Vec<u8>> {
    let (prefix, digits, variant) = bech32::decode(s)?;
    let bytes = Vec::from_base32(&digits)?;
    ensure!(
        prefix == "osmovaloper" && variant == Variant::Bech32 && bytes.len() == 20,
        "invalid validator operator"
    );
    Ok(bytes)
}

fn key(prefix: u8, address: &[u8]) -> Result<Vec<u8>> {
    Ok(address_key(prefix, &length_prefixed(address)?))
}

fn historical(val: &[u8], period: u64) -> Result<Vec<u8>> {
    Ok(keys::historical(&length_prefixed(val)?, period))
}

fn ratio(store: &impl Store, val: &[u8], period: u64) -> Result<DecCoins> {
    let history: ValidatorHistoricalRewards =
        decode(&read(store, STORE, &historical(val, period)?)?)?;
    Ok(DecCoins::from_proto(&history.cumulative_reward_ratio)?)
}

fn release(store: &impl Store, changes: &mut Changes, val: &[u8], period: u64) -> Result<()> {
    let k = historical(val, period)?;
    let bytes = changes
        .get(store, STORE, &k)?
        .context("missing historical rewards")?;
    let mut history: ValidatorHistoricalRewards = decode(&bytes)?;
    history.reference_count = history
        .reference_count
        .checked_sub(1)
        .context("unreferenced reward period")?;
    if history.reference_count == 0 {
        changes.remove(STORE, k);
    } else {
        changes.set(STORE, k, history.encode_to_vec());
    }
    Ok(())
}

struct Period {
    number: u64,
    ratio: DecCoins,
}

// Close the current period before calculating the delegator's share. The
// new history is retained by the validator and the reinitialized delegation.
fn close(store: &impl Store, changes: &mut Changes, val: &[u8], tokens: &Int) -> Result<Period> {
    let current_key = key(keys::CURRENT_REWARDS, val)?;
    let current: ValidatorCurrentRewards = decode(&read(store, STORE, &current_key)?)?;
    let previous = current
        .period
        .checked_sub(1)
        .context("zero current period")?;
    ensure!(
        tokens.is_positive(),
        "withdrawal from empty validator unsupported"
    );
    let increase =
        DecCoins::from_proto(&current.rewards)?.quo_dec_truncate(&LegacyDec::from_int(tokens))?;
    let sum = ratio(store, val, previous)?.add(&increase)?;
    release(store, changes, val, previous)?;
    let history = ValidatorHistoricalRewards {
        cumulative_reward_ratio: sum.to_proto(),
        reference_count: 2,
    };
    changes.set(
        STORE,
        historical(val, current.period)?,
        history.encode_to_vec(),
    );
    let next = ValidatorCurrentRewards {
        rewards: Vec::new(),
        period: current
            .period
            .checked_add(1)
            .context("reward period overflow")?,
    };
    changes.set(STORE, current_key, next.encode_to_vec());
    Ok(Period {
        number: current.period,
        ratio: sum,
    })
}

fn between(start: &DecCoins, end: &DecCoins, stake: &LegacyDec) -> Result<DecCoins> {
    let (delta, negative) = end.safe_sub(start)?;
    ensure!(
        !negative && !stake.is_negative(),
        "negative reward or stake"
    );
    Ok(delta.mul_dec_truncate(stake)?)
}

fn earned(
    store: &impl OrderedStore,
    val: &[u8],
    start: &DelegatorStartingInfo,
    end: &Period,
    current_stake: &LegacyDec,
    height: u64,
) -> Result<DecCoins> {
    ensure!(
        start.height <= height && start.previous_period < end.number,
        "invalid reward interval"
    );
    if start.height == height {
        return Ok(DecCoins::new());
    }
    let mut stake = LegacyDec::unmarshal(start.stake.as_bytes())?;
    let mut period = start.previous_period;
    let mut prior = ratio(store, val, period)?;
    let mut total = DecCoins::new();
    let prefix = key(keys::SLASH_EVENT, val)?;
    let mut seek = keys::slash_height(&length_prefixed(val)?, start.height);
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
                && event.validator_period < end.number,
            "invalid slash period"
        );
        if event.validator_period > period {
            period = event.validator_period;
            let next = ratio(store, val, period)?;
            total = total.add(&between(&prior, &next, &stake)?)?;
            stake = stake.checked_mul_truncate(
                &LegacyDec::one().checked_sub(&fraction(&event.fraction)?)?,
            )?;
            prior = next;
        }
        seek = leaf.key;
        seek.push(0);
    }
    // The SDK permits at most three 10^-18 units of accumulated rounding.
    if stake > *current_stake {
        let margin = LegacyDec::smallest().checked_mul_int64(3)?;
        ensure!(
            stake <= current_stake.checked_add(&margin)?,
            "delegation stake mismatch"
        );
        stake = current_stake.clone();
    }
    Ok(total.add(&between(&prior, &end.ratio, &stake)?)?)
}

fn pay(
    store: &impl Store,
    changes: &mut Changes,
    val: &[u8],
    delegator: &[u8],
    earned: &DecCoins,
) -> Result<Vec<u8>> {
    let k = key(keys::OUTSTANDING_REWARDS, val)?;
    let mut outstanding: ValidatorOutstandingRewards = decode(&read(store, STORE, &k)?)?;
    let total = DecCoins::from_proto(&outstanding.rewards)?;
    let rewards = earned.intersect(&total);
    let (mut paid, remainder) = rewards.truncate_decimal()?;
    if !paid.is_empty() {
        let address = store.get(STORE, &key(keys::WITHDRAW_ADDR, delegator)?)?;
        let recipient = address.as_deref().unwrap_or(delegator);
        if recipient != delegator {
            tx::existing_recipient(store, recipient)?;
        }
        for coin in paid.iter() {
            ensure!(
                coin.denom == "uosmo",
                "non-native reward transfer unsupported"
            );
            balances::transfer(
                store,
                changes,
                &balances::module(STORE),
                recipient,
                &coin.denom,
                &coin.amount,
            )?;
        }
    } else {
        // The SDK response retains the zero coin even with no bank send.
        paid.0.push(Coin::new("uosmo", 0));
    }
    outstanding.rewards = total.sub(&rewards)?.to_proto();
    changes.set(STORE, k, outstanding.encode_to_vec());
    let mut pool: FeePool = decode(&read(store, STORE, &[0])?)?;
    pool.community_pool = DecCoins::from_proto(&pool.community_pool)?
        .add(&remainder)?
        .to_proto();
    changes.set(STORE, vec![0], pool.encode_to_vec());
    Ok(MsgWithdrawDelegatorRewardResponse {
        amount: paid.to_proto(),
    }
    .encode_to_vec())
}

pub(in crate::replay) fn apply(
    store: &impl OrderedStore,
    height: i64,
    sender: &tx::Authenticated,
    bytes: &[u8],
    changes: &mut Changes,
) -> Result<Vec<u8>> {
    let msg: MsgWithdrawDelegatorReward = decode(bytes)?;
    ensure!(
        msg.delegator_address == sender.sender && sender.address.len() == 20,
        "delegator signer mismatch"
    );
    let height = u64::try_from(height)?;
    let val = operator(&msg.validator_address)?;
    let del = sender.address.as_slice();
    let validator =
        Validator::decode(read(store, "staking", &key(staking::VALIDATORS, &val)?)?.as_slice())?;
    let delegation_key = staking::delegation(&length_prefixed(del)?, &length_prefixed(&val)?);
    let delegation = Delegation::decode(read(store, "staking", &delegation_key)?.as_slice())?;
    ensure!(
        validator.operator_address == msg.validator_address
            && delegation.validator_address == msg.validator_address
            && delegation.delegator_address == msg.delegator_address,
        "staking address mismatch"
    );
    let tokens = amount(validator.tokens.as_bytes())?;
    let shares = LegacyDec::unmarshal(delegation.shares.as_bytes())?;
    let supply = LegacyDec::unmarshal(validator.delegator_shares.as_bytes())?;
    ensure!(
        shares.is_positive() && shares <= supply,
        "invalid delegation shares"
    );
    let numerator = shares.checked_mul_int(&tokens)?;
    let current_stake = numerator.checked_quo(&supply)?;
    let starting_key = keys::starting_info(&length_prefixed(&val)?, &length_prefixed(del)?);
    let start: DelegatorStartingInfo = decode(&read(store, STORE, &starting_key)?)?;
    let end = close(store, changes, &val, &tokens)?;
    let rewards = earned(store, &val, &start, &end, &current_stake, height)?;
    let response = pay(store, changes, &val, del, &rewards)?;
    release(store, changes, &val, start.previous_period)?;
    let next = DelegatorStartingInfo {
        previous_period: end.number,
        stake: String::from_utf8(numerator.checked_quo_truncate(&supply)?.marshal())?,
        height,
    };
    changes.set(STORE, starting_key, next.encode_to_vec());
    Ok(response)
}

#[cfg(test)]
mod tests {
    use super::*;
    use osmosis_state::{Leaf, Neighbors};
    use sdk::dec_coins::DecCoin;

    struct Periods;
    fn rewards(n: i64) -> DecCoins {
        DecCoins(vec![DecCoin::new("uosmo", LegacyDec::new(n))])
    }

    impl Store for Periods {
        fn get(&self, name: &str, k: &[u8]) -> Result<Option<Vec<u8>>> {
            ensure!(name == STORE, "wrong store");
            for i in 1..=2 {
                if k == historical(&[7; 20], i)? {
                    return Ok(Some(
                        ValidatorHistoricalRewards {
                            cumulative_reward_ratio: rewards(i64::try_from(i)?).to_proto(),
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
        assert_eq!(calculate(LegacyDec::new(10), 40)?, DecCoins::new());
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
}
