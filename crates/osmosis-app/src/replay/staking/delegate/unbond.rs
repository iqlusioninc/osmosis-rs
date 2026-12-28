//! Withdraw shares into a timed unbonding entry. The queue keeps one
//! address pair per call, including calls that merge into an earlier entry.
use super::*;
use crate::replay::begin;
use crate::replay::staking::{MAX_BYTES, MAX_RECORDS};
use celestia_proto::cosmos::base::v1beta1::Coin;
use celestia_proto::cosmos::staking::v1beta1::{
    DvPair, DvPairs, MsgUndelegateResponse, UnbondingDelegation, UnbondingDelegationEntry,
};
use cosmos_sdk_types::time::unix_nanos;
use ctypes::{Header, Time};

fn completion(time: Time, params: &Params) -> Result<Time> {
    let duration = params
        .unbonding_time
        .as_ref()
        .context("missing unbonding duration")?;
    let delay = unix_nanos(duration.seconds, duration.nanos);
    ensure!(
        (0..1_000_000_000).contains(&duration.nanos) && delay > 0 && delay <= i128::from(i64::MAX),
        "unsupported unbonding duration"
    );
    let total = unix_nanos(time.seconds, time.nanos) + delay;
    Ok(Time::from_unix(
        i64::try_from(total.div_euclid(1_000_000_000))?,
        i32::try_from(total.rem_euclid(1_000_000_000))?,
    ))
}

struct Withdrawal {
    primary: Vec<u8>,
    reverse: Vec<u8>,
    record: UnbondingDelegation,
}

impl Withdrawal {
    fn load(
        store: &impl Store,
        sender: &tx::Authenticated,
        position: &Position,
        params: &Params,
    ) -> Result<Self> {
        let owner = length_prefixed(&sender.address)?;
        let op = length_prefixed(&position.operator)?;
        let primary = keys::unbonding(&owner, &op);
        let validator = &position.validator.operator_address;
        let record = if let Some(bytes) = store.get(STORE, &primary)? {
            ensure!(bytes.len() <= MAX_BYTES, "unbonding record too large");
            let existing: UnbondingDelegation = decode(&bytes)?;
            ensure!(
                existing.delegator_address == sender.sender
                    && existing.validator_address == *validator,
                "unbonding address mismatch"
            );
            existing
        } else {
            UnbondingDelegation {
                delegator_address: sender.sender.clone(),
                validator_address: validator.clone(),
                entries: Vec::new(),
            }
        };
        // Go checks the entry count even when the new amount could merge.
        ensure!(
            record.entries.len() < usize::try_from(params.max_entries)?,
            "too many unbondings"
        );
        Ok(Self {
            primary,
            reverse: keys::unbonding_by_validator(&owner, &op),
            record,
        })
    }

    fn append(
        &mut self,
        id: keys::UnbondingId,
        height: i64,
        end: Time,
        payout: &Int,
    ) -> Result<bool> {
        let entries = self
            .record
            .entries
            .iter()
            .map(|e| {
                let time = e
                    .completion_time
                    .as_ref()
                    .context("missing completion time")?;
                Ok((e.creation_height, unix_nanos(time.seconds, time.nanos)))
            })
            .collect::<Result<Vec<_>>>()?;
        if let Some(index) = id.merge_index(height, unix_nanos(end.seconds, end.nanos), entries) {
            let entry = &mut self.record.entries[index];
            entry.balance = amount(entry.balance.as_bytes())?
                .checked_add(payout)?
                .to_string();
            entry.initial_balance = amount(entry.initial_balance.as_bytes())?
                .checked_add(payout)?
                .to_string();
            return Ok(false);
        }
        self.record.entries.push(UnbondingDelegationEntry {
            creation_height: height,
            completion_time: Some(end.to_proto()),
            initial_balance: payout.to_string(),
            balance: payout.to_string(),
            unbonding_id: id.value(),
            unbonding_on_hold_ref_count: 0,
        });
        Ok(true)
    }

    fn enqueue(
        mut self,
        store: &impl Store,
        changes: &mut Changes,
        height: i64,
        end: Time,
        payout: &Int,
    ) -> Result<()> {
        let id = keys::UnbondingId::next(crate::SDK_VERSION.store_layout(), |key| -> Result<_> {
            store
                .get(STORE, key)?
                .map(|b| Ok(u64::from_be_bytes(b.as_slice().try_into()?)))
                .transpose()
        })?;
        let keys::UnbondingId::Indexed(counter) = id else {
            anyhow::bail!("expected indexed unbondings")
        };
        changes.set(
            STORE,
            keys::UNBONDING_ID.to_vec(),
            counter.to_be_bytes().to_vec(),
        );
        let added = self.append(id, height, end, payout)?;
        ensure!(
            self.record.encoded_len() <= MAX_BYTES,
            "unbonding record too large"
        );
        changes.set(STORE, self.primary.clone(), self.record.encode_to_vec());
        changes.set(STORE, self.reverse, Vec::new());
        if added {
            id.write_indexes(
                keys::UnbondingKind::Delegation,
                self.primary,
                |k, v| -> Result<()> {
                    changes.set(STORE, k, v);
                    Ok(())
                },
            )?;
        }
        let queue = keys::unbonding_queue(begin::timestamp(end)?.as_bytes());
        let mut batch = match store.get(STORE, &queue)? {
            Some(bytes) => {
                ensure!(bytes.len() <= MAX_BYTES, "unbonding queue too large");
                decode::<DvPairs>(&bytes)?
            }
            None => DvPairs::default(),
        };
        ensure!(
            batch.pairs.len() < MAX_RECORDS,
            "too many queued unbondings"
        );
        batch.pairs.push(DvPair {
            delegator_address: self.record.delegator_address,
            validator_address: self.record.validator_address,
        });
        ensure!(
            batch.encoded_len() <= MAX_BYTES,
            "unbonding queue too large"
        );
        changes.set(STORE, queue, batch.encode_to_vec());
        Ok(())
    }
}

pub(in crate::replay) fn undelegate(
    store: &impl OrderedStore,
    header: &Header,
    sender: &tx::Authenticated,
    bytes: &[u8],
    changes: &mut Changes,
) -> Result<Vec<u8>> {
    let msg: MsgUndelegate = decode(bytes)?;
    let (value, params) = request(store, sender, &msg.delegator_address, msg.amount)?;
    let source = Position::load(store, sender, &msg.validator_address)?;
    let bonded = source.validator.status == BondStatus::Bonded as i32 && !source.validator.jailed;
    let inactive =
        source.validator.status == BondStatus::Unbonded as i32 && source.validator.jailed;
    ensure!(bonded || inactive, "unsupported unbonding validator status");
    let withdrawal = Withdrawal::load(store, sender, &source, &params)?;
    let end = completion(header.time, &params)?;
    let mut staged = Changes::default();
    let payout = source.redeem(store, &mut staged, header.height, sender, &value)?;
    if bonded {
        balances::transfer(
            store,
            &mut staged,
            &balances::module("bonded_tokens_pool"),
            &balances::module("not_bonded_tokens_pool"),
            &params.bond_denom,
            &payout,
        )?;
    }
    withdrawal.enqueue(store, &mut staged, header.height, end, &payout)?;
    changes.extend(staged);
    Ok(MsgUndelegateResponse {
        completion_time: Some(end.to_proto()),
        amount: Some(Coin {
            denom: params.bond_denom,
            amount: payout.to_string(),
        }),
    }
    .encode_to_vec())
}
