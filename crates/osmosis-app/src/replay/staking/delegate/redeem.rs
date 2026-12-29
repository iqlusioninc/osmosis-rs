//! Stake removal settles the source before issuing any destination shares.
//! All writes remain local until both keepers and the bank have succeeded.

use super::super::{MAX_BYTES, MAX_RECORDS, begin};
use super::*;
use crate::replay::BlockContext;
use celestia_proto::cosmos::staking::v1beta1::{
    DvvTriplet, DvvTriplets, MsgBeginRedelegateResponse, Redelegation, RedelegationEntry,
};
use cosmos_sdk_types::time::GO_ZERO_UNIX_SECONDS;
use ctypes::Time;

/// The Osmosis keeper reports ErrNoValidatorFound if getBeginInfo no
/// longer finds the source after the two share changes.
#[derive(Debug)]
pub(in crate::replay) struct RemovedSource;

impl std::fmt::Display for RemovedSource {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("redelegation source removed")
    }
}

impl std::error::Error for RemovedSource {}

enum Redemption<'a> {
    Tokens(&'a Int),
    Slash(LegacyDec),
}

impl Position {
    pub(super) fn redeem(
        self,
        store: &impl OrderedStore,
        changes: &mut Changes,
        context: &mut BlockContext<'_>,
        sender: &tx::Authenticated,
        amount: &Int,
    ) -> Result<Int> {
        self.redeem_shares(
            store,
            changes,
            context,
            sender.into(),
            Redemption::Tokens(amount),
        )
    }

    fn redeem_shares(
        self,
        store: &impl OrderedStore,
        changes: &mut Changes,
        context: &mut BlockContext<'_>,
        sender: Owner<'_>,
        request: Redemption<'_>,
    ) -> Result<Int> {
        let held = self.held.as_ref().context("missing source delegation")?;
        let rate = self.rate();
        let (redeem, require_payout) = match request {
            Redemption::Tokens(value) => (rate.unbond_shares(value, held)?, true),
            Redemption::Slash(shares) => (shares.min(held.clone()), false),
        };
        ensure!(redeem.is_positive(), "empty share redemption");
        let remaining = held.checked_sub(&redeem)?;
        let jailed = if self.operator == sender.address && !self.validator.jailed {
            let minimum = crate::codec::amount(self.validator.min_self_delegation.as_bytes())?;
            rate.should_jail_after_unbond(
                sender.address,
                &self.operator,
                self.validator.jailed,
                &remaining,
                &minimum,
            )?
        } else {
            self.validator.jailed
        };
        let next = rate.remove_shares(&redeem)?;
        let remove = self.status()?.remove_after_unbond(&next.shares);
        ensure!(
            (next.tokens.is_positive() && next.shares.is_positive())
                || (jailed && next.tokens.is_zero() && next.shares.is_zero()),
            "invalid final validator balance"
        );
        if require_payout {
            ensure!(next.payout.is_positive(), "empty stake payout");
        }
        let delegator = Delegator {
            owner: sender.address,
            operator: &self.operator,
            height: u64::try_from(context.header.height)?,
        };
        let (period, _) = delegator.settle(
            store,
            changes,
            rate,
            Some(held),
            Trigger::BeforeSharesChange,
        )?;
        if remaining.is_zero() {
            delegator.remove(changes)?;
        } else {
            // AfterDelegationModified runs before RemoveValidatorTokensAndShares.
            delegator.initialize(store, changes, period, rate, &remaining)?;
        }
        // JailValidator and the token update share one final record in
        // replay. The EndBlock index pass removes the previous rank.
        let mut position = self;
        position.validator.jailed = jailed;
        let (updated, operator) = position.write(
            changes,
            sender.sender,
            ExchangeRate {
                tokens: &next.tokens,
                shares: &next.shares,
            },
            &remaining,
        );
        if remove {
            // Reward settlement above can close the current period.
            // Removal hooks must see those writes and the zero balance.
            let mut hooks = Changes::default();
            super::super::validators::remove(
                &changes.overlay(store),
                &mut hooks,
                &updated,
                &operator,
                &mut context.removals,
            )?;
            changes.extend(hooks);
        }
        Ok(next.payout)
    }
}

// SlashRedelegation supplies shares directly. Converting them to tokens
// and back first would lose fractional shares at the destination rate.
pub(in crate::replay::staking) fn slash_destination(
    store: &impl OrderedStore,
    changes: &mut Changes,
    context: &mut BlockContext<'_>,
    delegator: &str,
    destination: &str,
    requested: LegacyDec,
) -> Result<Option<(BondStatus, Int)>> {
    let address = balances::address(delegator)?;
    let sender = Owner {
        sender: delegator,
        address: &address,
    };
    let field = length_prefixed(&operator(destination)?)?;
    let delegation = keys::delegation(&length_prefixed(&address)?, &field);
    if store.get(STORE, &delegation)?.is_none() {
        return Ok(None);
    }
    let position = Position::load(store, sender, destination)?;
    let payout = position.redeem_shares(
        store,
        changes,
        context,
        sender,
        Redemption::Slash(requested),
    )?;
    // v33 SlashRedelegation reads the destination after Unbond. Removing
    // an unbonded validator's last shares makes this lookup fail in Go.
    let key = address_key(keys::VALIDATORS, &field);
    let validator: Validator = decode(
        &changes
            .get(store, STORE, &key)?
            .context("missing redelegation destination after slash")?,
    )?;
    Ok(Some((BondStatus::from_i32(validator.status), payout)))
}

struct RedelegationRecord {
    keys: keys::RecordKeys<2>,
    record: Redelegation,
}

impl RedelegationRecord {
    fn prepare(
        store: &impl OrderedStore,
        sender: &tx::Authenticated,
        source: &str,
        target: &str,
        params: &Params,
    ) -> Result<(Position, Position, Self)> {
        use keys::{RedelegationCheck as Check, RedelegationError as Error};

        let owner = length_prefixed(&sender.address)?;
        let src = length_prefixed(&operator(source)?)?;
        let dst = length_prefixed(&operator(target)?)?;
        let keys = keys::redelegation_keys(&owner, &src, &dst);
        let checked = keys::check_redelegation(
            crate::SDK_VERSION,
            &mut (),
            [source, target],
            |(), address| Position::lookup(store, sender.into(), address),
            |()| {
                let prefix = keys::receiving_redelegations(&owner, &src);
                let end =
                    cosmos_sdk_store::prefix_end(&prefix).context("invalid receiving prefix")?;
                Ok(store.first_in_range(STORE, &prefix, &end, false)?.is_some())
            },
            |()| {
                let Some(bytes) = store.get(STORE, &keys.primary)? else {
                    return Ok(None);
                };
                ensure!(bytes.len() <= MAX_BYTES, "redelegation record too large");
                let record: Redelegation = decode(&bytes)?;
                ensure!(
                    record.delegator_address == sender.sender
                        && record.validator_src_address == source
                        && record.validator_dst_address == target,
                    "redelegation address mismatch"
                );
                let count = record.entries.len();
                ensure!(count < MAX_RECORDS, "redelegation replay limit");
                Ok(Some((record, count)))
            },
            |()| Ok(params.max_entries),
        )?;
        match checked {
            Check::Allowed {
                source,
                destination,
                existing,
            } => {
                let record = existing.unwrap_or_else(|| Redelegation {
                    delegator_address: sender.sender.clone(),
                    validator_src_address: source.validator.operator_address.clone(),
                    validator_dst_address: destination.validator.operator_address.clone(),
                    entries: Vec::new(),
                });
                Ok((source, destination, Self { keys, record }))
            }
            Check::Rejected(reason) => anyhow::bail!(match reason {
                Error::SameValidator => "same redelegation validator",
                Error::MissingDestination => "missing destination validator",
                Error::MissingSource => "missing source validator",
                Error::Transitive => "transitive redelegation",
                Error::TooManyEntries => "too many redelegations",
            }),
        }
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
    context: &mut BlockContext<'_>,
    sender: &tx::Authenticated,
    bytes: &[u8],
    changes: &mut Changes,
) -> Result<Vec<u8>> {
    use keys::{RedelegationSource as Source, RedelegationTiming as Timing};

    let header = context.header;
    let msg: MsgBeginRedelegate = decode(bytes)?;
    let (value, params) = request(store, sender.into(), &msg.delegator_address, msg.amount)?;
    let (source, target, movement) = RedelegationRecord::prepare(
        store,
        sender,
        &msg.validator_src_address,
        &msg.validator_dst_address,
        &params,
    )?;
    let source_key = source.validator_key.clone();
    let funding = source.status()?;
    let status = match funding {
        BondStatus::Bonded => Source::Bonded,
        BondStatus::Unbonded => Source::Unbonded,
        BondStatus::Unbonding => Source::Unbonding {
            time: Time::from_proto(source.validator.unbonding_time.as_ref())?,
            height: source.validator.unbonding_height,
        },
        BondStatus::Unspecified => anyhow::bail!("invalid redelegation status"),
    };
    let mut debit = Changes::default();
    let payout = source.redeem(store, &mut debit, context, sender, &value)?;
    let mut credit = Changes::default();
    let issued = target.bond(
        &debit.overlay(store),
        &mut credit,
        header.height,
        sender.into(),
        Funding::Pool(funding),
        &payout,
    )?;
    // BeginRedelegation determines the completion time after crediting
    // the destination. Removal at that point is version dependent.
    let status = if debit.get(store, STORE, &source_key)?.is_none() {
        Source::Removed
    } else {
        status
    };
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
        Timing::MissingValidator => return Err(RemovedSource.into()),
        Timing::UnknownStatus => {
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
