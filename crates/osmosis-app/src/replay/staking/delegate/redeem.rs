//! Stake removal settles the source before issuing any destination shares.
//! All writes remain local until both keepers and the bank have succeeded.

use super::*;
use celestia_proto::cosmos::staking::v1beta1::{MsgBeginRedelegateResponse, Redelegation};
use cosmos_sdk_types::time::GO_ZERO_UNIX_SECONDS;
use ctypes::Time;

impl Position {
    pub(super) fn redeem(
        self,
        store: &impl OrderedStore,
        changes: &mut Changes,
        height: i64,
        sender: &tx::Authenticated,
        amount: &Int,
    ) -> Result<Int> {
        ensure!(
            self.operator != sender.address,
            "validator self-delegation unsupported"
        );
        let held = self.held.as_ref().context("missing source delegation")?;
        let rate = self.rate();
        let redeem = rate.unbond_shares(amount, held)?;
        ensure!(redeem.is_positive(), "empty share redemption");
        let remaining = held.checked_sub(&redeem)?;
        let next = rate.remove_shares(&redeem)?;
        ensure!(
            next.tokens.is_positive() && next.shares.is_positive(),
            "validator removal unsupported"
        );
        ensure!(next.payout.is_positive(), "empty stake payout");
        let delegator = Delegator {
            owner: &sender.address,
            operator: &self.operator,
            height: u64::try_from(height)?,
        };
        let (period, _) = delegator.settle(
            store,
            changes,
            rate,
            Some(held),
            Trigger::BeforeSharesChange,
        )?;
        if remaining.is_zero() {
            delegator.remove(store, changes, period)?;
        } else {
            // AfterDelegationModified runs before RemoveValidatorTokensAndShares.
            delegator.initialize(changes, period, rate, &remaining)?;
        }
        self.write(
            changes,
            &sender.sender,
            ExchangeRate {
                tokens: &next.tokens,
                shares: &next.shares,
            },
            &remaining,
        );
        Ok(next.payout)
    }
}

fn check_redelegation(
    store: &impl OrderedStore,
    sender: &tx::Authenticated,
    source: &Position,
    target: &Position,
    params: &Params,
) -> Result<()> {
    ensure!(
        source.operator != target.operator,
        "same redelegation validator"
    );
    let owner = length_prefixed(&sender.address)?;
    let src = length_prefixed(&source.operator)?;
    let dst = length_prefixed(&target.operator)?;
    let receiving = keys::receiving_redelegations(&owner, &src);
    let next = store.neighbors(STORE, &receiving)?.right;
    ensure!(
        !next.is_some_and(|leaf| leaf.key.starts_with(&receiving)),
        "transitive redelegation"
    );
    let record = keys::redelegation(&owner, &src, &dst);
    if let Some(bytes) = store.get(STORE, &record)? {
        ensure!(
            bytes.len() <= super::super::MAX_BYTES,
            "redelegation record too large"
        );
        let existing: Redelegation = decode(&bytes)?;
        ensure!(
            existing.delegator_address == sender.sender
                && existing.validator_src_address == source.validator.operator_address
                && existing.validator_dst_address == target.validator.operator_address,
            "redelegation address mismatch"
        );
        ensure!(
            existing.entries.len() < usize::try_from(params.max_entries)?,
            "too many redelegations"
        );
    }
    Ok(())
}

pub(in crate::replay) fn redelegate(
    store: &impl OrderedStore,
    height: i64,
    sender: &tx::Authenticated,
    bytes: &[u8],
    changes: &mut Changes,
) -> Result<Vec<u8>> {
    let msg: MsgBeginRedelegate = decode(bytes)?;
    let (value, params) = request(store, sender.into(), &msg.delegator_address, msg.amount)?;
    let source = Position::load(store, sender.into(), &msg.validator_src_address)?;
    let target = Position::load(store, sender.into(), &msg.validator_dst_address)?;
    ensure!(
        source.validator.status == BondStatus::Unbonded as i32 && source.validator.jailed,
        "expected a jailed unbonded source"
    );
    check_redelegation(store, sender, &source, &target, &params)?;
    let mut debit = Changes::default();
    let payout = source.redeem(store, &mut debit, height, sender, &value)?;
    let mut credit = Changes::default();
    target.bond(
        &debit.overlay(store),
        &mut credit,
        height,
        sender.into(),
        &balances::module("not_bonded_tokens_pool"),
        &payout,
    )?;
    changes.extend(debit);
    changes.extend(credit);
    // An already unbonded source completes immediately without a queue entry.
    Ok(MsgBeginRedelegateResponse {
        completion_time: Some(Time::from_unix(GO_ZERO_UNIX_SECONDS, 0).to_proto()),
    }
    .encode_to_vec())
}
