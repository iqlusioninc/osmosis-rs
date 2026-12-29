//! Stake removal settles the source before issuing any destination shares.
//! All writes remain local until both keepers and the bank have succeeded.

use super::super::{MAX_BYTES, MAX_RECORDS, begin};
use super::*;
use celestia_proto::cosmos::staking::v1beta1::{
    DvvTriplet, DvvTriplets, MsgBeginRedelegateResponse, Redelegation, RedelegationEntry,
};
use cosmos_sdk_types::time::GO_ZERO_UNIX_SECONDS;
use ctypes::{Header, Time};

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

struct RedelegationRecord {
    keys: keys::RecordKeys<2>,
    record: Redelegation,
}

impl RedelegationRecord {
    fn load(
        store: &impl OrderedStore,
        sender: &tx::Authenticated,
        source: &Position,
        target: &Position,
        params: &Params,
    ) -> Result<Self> {
        ensure!(
            source.operator != target.operator,
            "same redelegation validator"
        );
        let owner = length_prefixed(&sender.address)?;
        let src = length_prefixed(&source.operator)?;
        let dst = length_prefixed(&target.operator)?;
        let receiving = keys::receiving_redelegations(&owner, &src);
        // HasReceivingRedelegation only inspects the first key in this
        // prefix. Pending moves elsewhere need no reverse iteration.
        let end = cosmos_sdk_store::prefix_end(&receiving).context("invalid receiving prefix")?;
        ensure!(
            store
                .first_in_range(STORE, &receiving, &end, false)?
                .is_none(),
            "transitive redelegation"
        );
        let keys = keys::redelegation_keys(&owner, &src, &dst);
        let record = if let Some(bytes) = store.get(STORE, &keys.primary)? {
            ensure!(bytes.len() <= MAX_BYTES, "redelegation record too large");
            let existing: Redelegation = decode(&bytes)?;
            ensure!(
                existing.delegator_address == sender.sender
                    && existing.validator_src_address == source.validator.operator_address
                    && existing.validator_dst_address == target.validator.operator_address,
                "redelegation address mismatch"
            );
            existing
        } else {
            Redelegation {
                delegator_address: sender.sender.clone(),
                validator_src_address: source.validator.operator_address.clone(),
                validator_dst_address: target.validator.operator_address.clone(),
                entries: Vec::new(),
            }
        };
        ensure!(
            record.entries.len() < usize::try_from(params.max_entries)?
                && record.entries.len() < MAX_RECORDS,
            "too many redelegations"
        );
        Ok(Self { keys, record })
    }

    fn enqueue(
        mut self,
        store: &impl Store,
        changes: &mut Changes,
        height: i64,
        end: Time,
        payout: &Int,
        issued: &LegacyDec,
    ) -> Result<()> {
        let id = allocate_id(store, changes)?;
        self.record.entries.push(RedelegationEntry {
            creation_height: height,
            completion_time: Some(end.to_proto()),
            initial_balance: payout.to_string(),
            shares_dst: issued.as_scaled().to_string(),
            unbonding_id: id.value(),
            unbonding_on_hold_ref_count: 0,
        });
        ensure!(
            self.record.encoded_len() <= MAX_BYTES,
            "redelegation record too large"
        );
        let primary = self.keys.primary.clone();
        save_record(changes, self.keys, Some(self.record.encode_to_vec()));
        id.write_indexes(
            keys::UnbondingKind::Redelegation,
            primary,
            |k, v| -> Result<()> {
                changes.set(STORE, k, v);
                Ok(())
            },
        )?;
        let queue = keys::redelegation_queue(begin::timestamp(end)?.as_bytes());
        let mut batch = match store.get(STORE, &queue)? {
            Some(bytes) => {
                ensure!(bytes.len() <= MAX_BYTES, "redelegation queue too large");
                decode::<DvvTriplets>(&bytes)?
            }
            None => DvvTriplets::default(),
        };
        ensure!(
            batch.triplets.len() < MAX_RECORDS,
            "too many queued redelegations"
        );
        batch.triplets.push(DvvTriplet {
            delegator_address: self.record.delegator_address,
            validator_src_address: self.record.validator_src_address,
            validator_dst_address: self.record.validator_dst_address,
        });
        ensure!(
            batch.encoded_len() <= MAX_BYTES,
            "redelegation queue too large"
        );
        changes.set(STORE, queue, batch.encode_to_vec());
        Ok(())
    }
}

pub(in crate::replay) fn redelegate(
    store: &impl OrderedStore,
    header: &Header,
    sender: &tx::Authenticated,
    bytes: &[u8],
    changes: &mut Changes,
) -> Result<Vec<u8>> {
    use keys::{RedelegationSource as Source, RedelegationTiming as Timing};

    let msg: MsgBeginRedelegate = decode(bytes)?;
    let (value, params) = request(store, sender.into(), &msg.delegator_address, msg.amount)?;
    let source = Position::load(store, sender.into(), &msg.validator_src_address)?;
    let target = Position::load(store, sender.into(), &msg.validator_dst_address)?;
    // Position::redeem rejects removal of the validator, so its status
    // is unchanged when getBeginInfo looks it up after the share transfer.
    let (status, pool) = match (source.validator.status(), source.validator.jailed) {
        (BondStatus::Bonded, false) => (Source::Bonded, None),
        (BondStatus::Unbonded, true) => (
            Source::Unbonded,
            Some(balances::module("not_bonded_tokens_pool")),
        ),
        _ => anyhow::bail!("unsupported redelegation source"),
    };
    let movement = RedelegationRecord::load(store, sender, &source, &target, &params)?;
    let mut debit = Changes::default();
    let payout = source.redeem(store, &mut debit, header.height, sender, &value)?;
    let mut credit = Changes::default();
    let issued = target.bond(
        &debit.overlay(store),
        &mut credit,
        header.height,
        sender.into(),
        pool.as_ref().map(|a| a.as_slice()),
        &payout,
    )?;
    let end = match keys::redelegation_timing(
        crate::SDK_VERSION,
        status,
        || unbond::completion(header.time, &params),
        |time| (time, header.height),
    )? {
        Timing::Queue { time, height } => {
            movement.enqueue(store, &mut credit, height, time, &payout, &issued)?;
            time
        }
        Timing::Immediate => Time::from_unix(GO_ZERO_UNIX_SECONDS, 0),
        Timing::MissingValidator | Timing::UnknownStatus => {
            anyhow::bail!("invalid redelegation source")
        }
    };
    changes.extend(debit);
    changes.extend(credit);
    Ok(MsgBeginRedelegateResponse {
        completion_time: Some(end.to_proto()),
    }
    .encode_to_vec())
}
