//! Osmosis app/distrmodule invokes SDK allocation every 50 blocks.
//! Use the SDK decimal coin operations for consensus rounding.

#[cfg(test)]
mod commission_tests;
pub(super) mod community;
pub(super) mod removal;
pub(super) mod withdraw;

use anyhow::{Context as _, Result, ensure};
use celestia_proto::cosmos::base::v1beta1 as pb;
use celestia_proto::cosmos::distribution::v1beta1::{
    FeePool, Params, ValidatorAccumulatedCommission, ValidatorCurrentRewards,
    ValidatorOutstandingRewards,
};
use celestia_proto::cosmos::staking::v1beta1::Validator;
use cosmos_sdk_coins::{
    self as coins, DecCoin,
    distribution::{self, Allocation, BlockAllocation},
};
use cosmos_sdk_math::LegacyDec;
use cosmos_sdk_store::{address_key, distribution as keys, length_prefixed, staking};
use ctypes::ValidatorSet;
use osmosis_state::{Changes, OrderedStore, Store};
use prost::Message;

use super::{balances, decode, read};

const STORE: &str = "distribution";
const MAX_FEE_DENOMS: usize = 32;

fn from_proto(raw: &[pb::DecCoin]) -> Result<Vec<DecCoin>> {
    raw.iter()
        .map(|coin| {
            Ok(DecCoin::new(
                &coin.denom,
                LegacyDec::unmarshal(coin.amount.as_bytes())?,
            ))
        })
        .collect()
}

fn to_proto(amounts: &[DecCoin]) -> Vec<pb::DecCoin> {
    amounts
        .iter()
        .map(|coin| pb::DecCoin {
            denom: coin.denom.clone(),
            amount: coin.amount.as_scaled().to_string(),
        })
        .collect()
}

fn accrue(prior: &[pb::DecCoin], earned: &[DecCoin]) -> Result<Vec<pb::DecCoin>> {
    Ok(to_proto(&coins::add(&from_proto(prior)?, earned)?))
}

fn subtract(total: &[DecCoin], credited: &[DecCoin]) -> Result<Vec<DecCoin>> {
    let (remaining, negative) = coins::safe_sub(total, credited)?;
    ensure!(!negative, "negative coin amount");
    Ok(remaining)
}

fn fraction(raw: &str) -> Result<LegacyDec> {
    let rate = LegacyDec::unmarshal(raw.as_bytes())?;
    ensure!(
        !rate.is_negative() && rate <= LegacyDec::one(),
        "invalid distribution rate"
    );
    Ok(rate)
}

// Read the whole fee collector balance from the parent. A gap at the
// bare address prefix authenticates the first entry. Appending a NUL
// to each valid denomination proves the next entry or end of the range.
fn collect(store: &impl OrderedStore, changes: &mut Changes) -> Result<Vec<DecCoin>> {
    let collector = balances::module("fee_collector");
    let distribution = balances::module(STORE);
    let prefix = balances::prefix(&collector)?;
    let mut seek = prefix.clone();
    let mut fees = Vec::new();
    for _ in 0..=MAX_FEE_DENOMS {
        let Some(leaf) = store.neighbors("bank", &seek)?.right else {
            return Ok(fees);
        };
        ensure!(leaf.key > seek, "nonincreasing bank balance key");
        let Some(suffix) = leaf.key.strip_prefix(prefix.as_slice()) else {
            return Ok(fees);
        };
        ensure!(fees.len() < MAX_FEE_DENOMS, "too many fee tokens");
        let denom = std::str::from_utf8(suffix)?;
        crate::fees::validate_denom(denom)?;
        let value = balances::stored_amount(&leaf.value)?;
        ensure!(!value.is_zero(), "zero fee collector balance");
        balances::transfer(store, changes, &collector, &distribution, denom, &value)?;
        fees.push(DecCoin::new(denom, LegacyDec::from_int(&value)));
        seek = leaf.key;
        seek.push(0);
    }
    anyhow::bail!("fee collector scan did not terminate")
}

fn validator(store: &impl Store, cons: &[u8]) -> Result<(Vec<u8>, LegacyDec)> {
    ensure!(cons.len() == 20, "unexpected consensus address length");
    let index = address_key(staking::VALIDATORS_BY_CONS_ADDR, &length_prefixed(cons)?);
    let operator = read(store, "staking", &index)?;
    ensure!(operator.len() == 20, "unexpected operator address length");
    let key = address_key(staking::VALIDATORS, &length_prefixed(&operator)?);
    let val = Validator::decode(read(store, "staking", &key)?.as_slice())?;
    ensure!(
        super::staking::operator(&val.operator_address)? == operator,
        "staking operator mismatch"
    );
    let commission = val
        .commission
        .and_then(|c| c.commission_rates)
        .context("missing commission")?;
    Ok((operator, fraction(&commission.rate)?))
}

fn credit(
    store: &impl Store,
    changes: &mut Changes,
    operator: &[u8],
    rate: &LegacyDec,
    reward: &[DecCoin],
) -> Result<()> {
    // Commission uses SDK rounding, unlike the truncated power share.
    let distribution::Split { commission, shared } =
        distribution::split_commission(reward, rate)?.context("negative coin amount")?;
    let field = length_prefixed(operator)?;
    let key = |prefix| address_key(prefix, &field);
    let prior =
        |prefix| -> Result<Vec<u8>> { Ok(store.get(STORE, &key(prefix))?.unwrap_or_default()) };
    let mut accrued: ValidatorAccumulatedCommission =
        decode(&prior(keys::ACCUMULATED_COMMISSION)?)?;
    accrued.commission = accrue(&accrued.commission, &commission)?;
    changes.set(
        STORE,
        key(keys::ACCUMULATED_COMMISSION),
        accrued.encode_to_vec(),
    );

    let mut current: ValidatorCurrentRewards = decode(&prior(keys::CURRENT_REWARDS)?)?;
    current.rewards = accrue(&current.rewards, &shared)?;
    changes.set(STORE, key(keys::CURRENT_REWARDS), current.encode_to_vec());

    let mut outstanding: ValidatorOutstandingRewards = decode(&prior(keys::OUTSTANDING_REWARDS)?)?;
    outstanding.rewards = accrue(&outstanding.rewards, reward)?;
    changes.set(
        STORE,
        key(keys::OUTSTANDING_REWARDS),
        outstanding.encode_to_vec(),
    );
    Ok(())
}

pub(super) fn allocate(
    store: &impl OrderedStore,
    changes: &mut Changes,
    height: i64,
    previous: &ValidatorSet,
) -> Result<()> {
    if BlockAllocation::for_height(crate::SDK_VERSION, height) == BlockAllocation::Deferred {
        return Ok(());
    }
    // Allocate by previous voting power, including absent votes. The
    // validator set comes from the already verified previous header.
    let mut total = 0_i64;
    for v in &previous.validators {
        ensure!(v.voting_power > 0, "nonpositive validator power");
        total = total
            .checked_add(v.voting_power)
            .context("voting power overflow")?;
    }
    ensure!(total > 0, "allocation with no voting power");
    let fees = collect(store, changes)?;
    let params = Params::decode(read(store, STORE, &[9])?.as_slice())?;
    let tax = fraction(&params.community_tax)?;
    let allocation = Allocation::new(&fees, &tax, total)?;
    let mut operators = std::collections::BTreeSet::new();
    let votes = previous
        .validators
        .iter()
        .map(|v| (v.address.as_slice(), v.voting_power));
    let remaining = allocation
        .distribute(
            changes,
            fees,
            votes,
            |_, address| validator(store, address),
            |changes, (operator, rate), reward| {
                credit(store, changes, &operator, &rate, reward)?;
                ensure!(operators.insert(operator), "duplicate validator operator");
                Ok(())
            },
        )
        .map_err(|error| match error {
            distribution::AllocationError::Keeper(source) => source,
            other => anyhow::Error::new(other),
        })?;
    let mut pool: FeePool = decode(&read(store, STORE, &[0])?)?;
    pool.community_pool = accrue(&pool.community_pool, &remaining)?;
    changes.set(STORE, vec![0], pool.encode_to_vec());
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Empty;
    impl Store for Empty {
        fn get(&self, _: &str, _: &[u8]) -> Result<Option<Vec<u8>>> {
            Ok(None)
        }
    }

    #[test]
    fn split_rounds_commission_once_and_conserves_atoms() -> Result<()> {
        let mut changes = Changes::default();
        let operator = [7; 20];
        let commission = fraction("100000000000000000")?;
        let rewards = vec![
            DecCoin::new("uabc", LegacyDec::unmarshal(b"25")?),
            DecCoin::new("uosmo", LegacyDec::unmarshal(b"35")?),
        ];
        credit(&Empty, &mut changes, &operator, &commission, &rewards)?;
        let get = |prefix| {
            let key = [&[prefix, 20][..], &operator].concat();
            changes.get(&Empty, STORE, &key)?.context("missing record")
        };
        let earned: ValidatorAccumulatedCommission = decode(&get(7)?)?;
        assert_eq!(earned.commission[0].amount, "2");
        assert_eq!(earned.commission[1].amount, "4");
        let current: ValidatorCurrentRewards = decode(&get(6)?)?;
        let total: ValidatorOutstandingRewards = decode(&get(2)?)?;
        let sum = coins::add(
            &from_proto(&current.rewards)?,
            &from_proto(&earned.commission)?,
        )?;
        assert_eq!(sum, rewards);
        assert_eq!(total.rewards, to_proto(&rewards));
        Ok(())
    }
}
