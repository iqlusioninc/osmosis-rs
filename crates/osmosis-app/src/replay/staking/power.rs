//! Apply power changes to existing bonded validators at EndBlock. The
//! header at H + 1 commits the new set for H + 2 in next_validators_hash.

use std::collections::BTreeMap;

use anyhow::{Context as _, Result, ensure};
use celestia_proto::cosmos::base::v1beta1::IntProto;
use celestia_proto::cosmos::staking::v1beta1::{Validator, ValidatorUpdates};
use cosmos_sdk_coins::staking::{BondStatus, LastPower, PowerDelta, PowerReduction};
use cosmos_sdk_store::{address_key, length_prefixed, staking as keys};
use ctypes::{Header, PubKey, ValidatorSet, proto::abci::ValidatorUpdate};
use osmosis_state::{Changes, Store};
use prost::Message;

use super::{STORE, operator};
use crate::replay::{amount, decode, read};

pub(super) fn consensus_key(val: &Validator) -> Result<PubKey> {
    let key = val
        .consensus_pubkey
        .as_ref()
        .context("missing consensus key")?;
    ensure!(
        key.type_url == "/cosmos.crypto.ed25519.PubKey",
        "unsupported consensus key"
    );
    let raw: Vec<u8> = decode(&key.value)?;
    Ok(PubKey::Ed25519(raw.as_slice().try_into()?))
}

fn consensus(val: &Validator) -> Result<ctypes::Validator> {
    ensure!(
        val.status == BondStatus::Bonded as i32 && !val.jailed,
        "expected a bonded validator"
    );
    let key = consensus_key(val)?;
    let power = PowerReduction::default()
        .potential(&amount(val.tokens.as_bytes())?)
        .context("validator power overflow")?;
    ensure!(power > 0, "expected positive validator power");
    Ok(ctypes::Validator::new(key, power))
}

pub(in crate::replay) fn finish(store: &impl Store, changes: &mut Changes) -> Result<()> {
    // Several transactions can change the stake of the same validator. Compare
    // only the final record against the committed parent, once per operator.
    let mut writes = Changes::default();
    let mut ranked = BTreeMap::new();
    let mut powers = PowerDelta::default();
    for (name, key, value) in changes.iter() {
        if name != STORE || key.first() != Some(&keys::VALIDATORS) {
            continue;
        }
        let old: Validator = decode(&read(store, STORE, key)?)?;
        let op = operator(&old.operator_address)?;
        let field = length_prefixed(&op)?;
        ensure!(
            key == address_key(keys::VALIDATORS, &field),
            "wrong validator key"
        );
        let new = value.map(decode::<Validator>).transpose()?;
        if let Some(updated) = &new {
            ensure!(
                old.operator_address == updated.operator_address
                    && old.consensus_pubkey == updated.consensus_pubkey,
                "validator identity change"
            );
        }
        let last_key = keys::last_validator_power(&field);
        if old.jailed
            && matches!(
                BondStatus::from_i32(old.status),
                BondStatus::Unbonded | BondStatus::Unbonding
            )
        {
            // A jailed validator leaves no consensus or power-index entry.
            ensure!(
                match &new {
                    Some(updated) => updated.jailed && updated.status == old.status,
                    None => old.status == BondStatus::Unbonded as i32,
                },
                "unsupported validator transition"
            );
            ensure!(
                store.get(STORE, &last_key)?.is_none(),
                "jailed validator has voting power"
            );
            let power = PowerReduction::default()
                .potential(&amount(old.tokens.as_bytes())?)
                .context("validator power overflow")?;
            let rank = keys::power_index(power, &field);
            ensure!(
                store.get(STORE, &rank)?.is_none(),
                "jailed validator is ranked"
            );
            writes.remove(STORE, rank);
            continue;
        }
        let new = new.context("cannot remove an active validator")?;
        let previous =
            LastPower::from_store(crate::SDK_VERSION, read(store, STORE, &last_key)?)?.indexed()?;
        let last = previous.value();
        ensure!(
            last == consensus(&old)?.voting_power,
            "inconsistent last validator power"
        );
        let old_rank = keys::power_index(last, &field);
        ensure!(
            read(store, STORE, &old_rank)? == op,
            "wrong validator in power index"
        );
        let validator = consensus(&new)?;
        let power = validator.voting_power;
        let rank = keys::power_index(power, &field);
        if power != last {
            ensure!(
                store.get(STORE, &rank)?.is_none(),
                "duplicate validator in power index"
            );
            writes.remove(STORE, old_rank);
        }
        // Even an unchanged rank is reinserted. The SDK separately
        // compares the previous record bytes before emitting an update.
        writes.set(STORE, rank.clone(), op);
        let Some(encoded) = powers.replace(&previous, power)? else {
            continue;
        };
        writes.set(STORE, last_key, encoded);
        ranked.insert(
            rank,
            ValidatorUpdate {
                pub_key: Some(validator.pub_key.to_proto()),
                power,
            },
        );
    }
    if let Some(delta) = powers.finish() {
        let mut total: IntProto = decode(&read(store, STORE, keys::LAST_TOTAL_POWER)?)?;
        total.int = amount(total.int.as_bytes())?
            .checked_add(&delta)?
            .to_string();
        writes.set(
            STORE,
            keys::LAST_TOTAL_POWER.to_vec(),
            total.encode_to_vec(),
        );
    }
    // SDK iterates the power index in reverse, including complemented
    // operator bytes for ties. Even an empty update is stored.
    let updates = ValidatorUpdates {
        updates: ranked.into_values().rev().collect(),
    };
    writes.set(
        STORE,
        keys::VALIDATOR_UPDATES.to_vec(),
        updates.encode_to_vec(),
    );
    changes.extend(writes);
    Ok(())
}

enum HistoryUpdate {
    Active(Vec<u8>),
    Remove(PubKey),
}

fn replacements(store: &impl Store) -> Result<BTreeMap<Vec<u8>, HistoryUpdate>> {
    let updates: ValidatorUpdates = decode(&read(store, STORE, keys::VALIDATOR_UPDATES)?)?;
    let mut replacements = BTreeMap::new();
    for update in updates.updates {
        let public = PubKey::from_proto(update.pub_key.as_ref().context("missing update key")?)?;
        let address = public.address();
        ensure!(update.power >= 0, "negative validator update");
        if update.power == 0 {
            // A removal is identified by the prior key. The validator
            // can already be absent from the live operator index.
            ensure!(
                replacements
                    .insert(address, HistoryUpdate::Remove(public))
                    .is_none(),
                "duplicate validator update"
            );
            continue;
        }
        let index = address_key(keys::VALIDATORS_BY_CONS_ADDR, &length_prefixed(&address)?);
        let op = read(store, STORE, &index)?;
        let key = address_key(keys::VALIDATORS, &length_prefixed(&op)?);
        let bytes = read(store, STORE, &key)?;
        let record: Validator = decode(&bytes)?;
        let val = consensus(&record)?;
        ensure!(
            operator(&record.operator_address)? == op
                && val.pub_key == public
                && val.voting_power == update.power,
            "inconsistent validator update"
        );
        ensure!(
            replacements
                .insert(address, HistoryUpdate::Active(bytes))
                .is_none(),
            "duplicate validator update"
        );
    }
    Ok(replacements)
}

pub(in crate::replay) fn refresh(
    store: &impl Store,
    header: &Header,
    history: &mut Vec<Vec<u8>>,
) -> Result<()> {
    let mut updates = if header.validators_hash == header.next_validators_hash {
        BTreeMap::new()
    } else {
        replacements(store)?
    };
    let mut prior = Vec::with_capacity(history.len());
    let mut next = Vec::with_capacity(history.len());
    for bytes in history.iter() {
        let old: Validator = decode(bytes)?;
        let previous = consensus(&old)?;
        // GetLastValidators reads each current operator record. The signed
        // set only commits to keys and power, so ValidatorUpdates alone
        // cannot tell us which token or share balances have changed.
        let (current, record) = match updates.remove(&previous.address) {
            Some(HistoryUpdate::Remove(key)) => {
                ensure!(previous.pub_key == key, "removed validator key mismatch");
                let op = operator(&old.operator_address)?;
                let last = keys::last_validator_power(&length_prefixed(&op)?);
                ensure!(
                    store.get(STORE, &last)?.is_none(),
                    "removed validator retains power"
                );
                prior.push(previous);
                continue;
            }
            Some(HistoryUpdate::Active(record)) => {
                let updated: Validator = decode(&record)?;
                ensure!(
                    updated.operator_address == old.operator_address,
                    "validator operator changed"
                );
                (consensus(&updated)?, record)
            }
            None => {
                let op = operator(&old.operator_address)?;
                let key = address_key(keys::VALIDATORS, &length_prefixed(&op)?);
                let record = read(store, STORE, &key)?;
                if record != *bytes {
                    let updated: Validator = decode(&record)?;
                    let current = consensus(&updated)?;
                    ensure!(
                        updated.operator_address == old.operator_address
                            && current.pub_key == previous.pub_key
                            && current.voting_power == previous.voting_power,
                        "validator changed without a power update"
                    );
                }
                (previous.clone(), record)
            }
        };
        next.push((current, record));
        prior.push(previous);
    }
    // Positive updates left after matching prior members are new bonds.
    // Every removal must have matched an actual member of the old set.
    for update in updates.into_values() {
        let HistoryUpdate::Active(record) = update else {
            anyhow::bail!("removal outside the prior validator set");
        };
        let joining: Validator = decode(&record)?;
        let current = consensus(&joining)?;
        let op = operator(&joining.operator_address)?;
        let last = keys::last_validator_power(&length_prefixed(&op)?);
        let power =
            LastPower::from_store(crate::SDK_VERSION, read(store, STORE, &last)?)?.indexed()?;
        ensure!(
            power.value() == current.voting_power,
            "joining validator power mismatch"
        );
        next.push((current, record));
    }
    ensure!(
        ValidatorSet::new(&prior)?.hash() == header.validators_hash,
        "prior staking history does not match the current set"
    );
    // SDK HistoricalInfo uses the consensus address (not the operator)
    // as the tie breaker for equal voting powers.
    cosmos_sdk_store::staking::sort_historical_validators(&mut next, |(v, _)| {
        (v.voting_power, &v.address)
    });
    let (set, records) = next.into_iter().unzip::<_, _, Vec<_>, Vec<_>>();
    ensure!(
        ValidatorSet::new(&set)?.hash() == header.next_validators_hash,
        "staking updates do not match the next set"
    );
    *history = records;
    Ok(())
}
