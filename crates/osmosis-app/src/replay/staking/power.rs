//! Stage the final power index and settle validator updates at EndBlock. The
//! header at H + 1 commits the new set for H + 2 in next_validators_hash.

use std::collections::BTreeMap;

use anyhow::{Context as _, Result, ensure};
use celestia_proto::cosmos::base::v1beta1::IntProto;
use celestia_proto::cosmos::staking::v1beta1::{Validator, ValidatorUpdates};
use cosmos_sdk_coins::staking::{BondStatus, LastPower, PowerDelta, PowerReduction};
use cosmos_sdk_store::{address_key, length_prefixed, staking as keys};
use ctypes::{Header, PubKey, ValidatorSet, proto::abci::ValidatorUpdate};
use osmosis_state::{Changes, OrderedStore, Store};
use prost::Message;

use super::{STORE, operator};
use crate::replay::{amount, decode, read};

pub(in crate::replay) fn consensus_key(val: &Validator) -> Result<PubKey> {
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

// The SDK updates the power index on each stake change. Replay stages
// the final rank of each touched validator once, before selecting the set.
#[derive(Default)]
struct Index {
    ranks: Changes,
    stable: Changes,
    updates: BTreeMap<Vec<u8>, ValidatorUpdate>,
    powers: PowerDelta,
    rescan: bool,
}

impl Index {
    fn stage(store: &impl Store, changes: &Changes) -> Result<Self> {
        let mut index = Self::default();
        for (name, key, value) in changes.iter() {
            if name == STORE && key.first() == Some(&keys::VALIDATORS) {
                index.replace(store, changes, key, value)?;
            }
        }
        Ok(index)
    }

    // A self-bond can insert a new operator. Its zero-token rank never
    // reached the parent store. Rank only its final stake for the block.
    fn insert(
        &mut self,
        store: &impl Store,
        changes: &Changes,
        key: &[u8],
        value: &[u8],
    ) -> Result<()> {
        let validator: Validator = decode(value)?;
        let op = operator(&validator.operator_address)?;
        let field = length_prefixed(&op)?;
        ensure!(
            key == address_key(keys::VALIDATORS, &field),
            "wrong new validator key"
        );
        ensure!(
            validator.status == BondStatus::Unbonded as i32,
            "new validator was already active"
        );
        ensure!(
            store
                .get(STORE, &keys::last_validator_power(&field))?
                .is_none(),
            "new operator has last power"
        );
        // A new record must come from a complete registration. Check both
        // indexes even if the operator will stay outside the active set.
        let cons = length_prefixed(&consensus_key(&validator)?.address())?;
        let operator_key = address_key(keys::VALIDATORS_BY_CONS_ADDR, &cons);
        let pubkey_key = address_key(cosmos_sdk_store::slashing::ADDR_PUBKEY, &cons);
        let pubkey = validator
            .consensus_pubkey
            .as_ref()
            .context("missing validator key")?;
        ensure!(
            changes.get(store, STORE, &operator_key)?.as_ref() == Some(&op),
            "wrong new validator index in staking"
        );
        ensure!(
            changes.get(store, "slashing", &pubkey_key)? == Some(pubkey.encode_to_vec()),
            "wrong new validator index in slashing"
        );
        if validator.jailed {
            return Ok(());
        }
        let power = PowerReduction::default()
            .potential(&amount(validator.tokens.as_bytes())?)
            .context("validator power overflow")?;
        let rank = keys::power_index(power, &field);
        ensure!(
            store.get(STORE, &rank)?.is_none(),
            "new operator already ranked"
        );
        self.ranks.set(STORE, rank, op);
        self.rescan |= power > 0;
        Ok(())
    }

    fn replace(
        &mut self,
        store: &impl Store,
        changes: &Changes,
        key: &[u8],
        value: Option<&[u8]>,
    ) -> Result<()> {
        let Some(prior) = store.get(STORE, key)? else {
            if let Some(next) = value {
                self.insert(store, changes, key, next)?;
            }
            return Ok(());
        };
        let old: Validator = decode(&prior)?;
        let op = operator(&old.operator_address)?;
        let field = length_prefixed(&op)?;
        ensure!(
            key == address_key(keys::VALIDATORS, &field),
            "wrong validator key"
        );
        let status = BondStatus::from_i32(old.status);
        ensure!(
            status != BondStatus::Unspecified,
            "unexpected validator status"
        );
        let last_key = keys::last_validator_power(&field);
        let previous = store.get(STORE, &last_key)?;
        let reduction = PowerReduction::default();
        let power = reduction.potential(&amount(old.tokens.as_bytes())?)?;
        let rank = keys::power_index(power, &field);
        if old.jailed {
            ensure!(previous.is_none(), "jailed validator has voting power");
            ensure!(
                store.get(STORE, &rank)?.is_none(),
                "jailed validator is ranked"
            );
        } else {
            ensure!(
                read(store, STORE, &rank)? == op,
                "wrong validator in power index"
            );
        }
        ensure!(
            previous.is_some() == (status == BondStatus::Bonded),
            "inconsistent previous validator set"
        );
        self.ranks.remove(STORE, rank.clone());
        let Some(value) = value else {
            ensure!(
                status == BondStatus::Unbonded,
                "cannot remove an active validator"
            );
            return Ok(());
        };
        let new: Validator = decode(value)?;
        ensure!(
            new.operator_address == old.operator_address
                && new.consensus_pubkey == old.consensus_pubkey,
            "validator identity change"
        );
        ensure!(
            new.status == old.status,
            "status changed before validator selection"
        );
        if new.jailed {
            // A newly jailed member keeps its last power until the keeper
            // starts unbonding it in the removal pass.
            self.rescan |= previous.is_some();
            return Ok(());
        }
        let next = reduction.potential(&amount(new.tokens.as_bytes())?)?;
        let next_rank = keys::power_index(next, &field);
        if old.jailed || next_rank != rank {
            ensure!(
                store.get(STORE, &next_rank)?.is_none(),
                "duplicate validator in power index"
            );
        }
        self.ranks.set(STORE, next_rank.clone(), op);
        let Some(bytes) = previous else {
            // Only a standby whose power rose or whose jail ended can
            // displace an incumbent when no member lost power.
            self.rescan |= next > 0 && (old.jailed || next > power);
            return Ok(());
        };
        let previous = LastPower::from_store(crate::SDK_VERSION, bytes)?.indexed()?;
        ensure!(
            previous.value() == power && power > 0,
            "inconsistent last validator power"
        );
        self.rescan |= next < power;
        if let Some(encoded) = self.powers.replace(&previous, next)? {
            self.stable.set(STORE, last_key, encoded);
            self.updates.insert(
                next_rank,
                ValidatorUpdate {
                    pub_key: Some(consensus_key(&new)?.to_proto()),
                    power: next,
                },
            );
        }
        Ok(())
    }

    // When membership is fixed, only the changed operators contribute
    // to the delta. Even offsetting changes require a total-power write.
    fn fixed(mut self, store: &impl Store) -> Result<Changes> {
        if let Some(delta) = self.powers.finish() {
            let mut total: IntProto = decode(&read(store, STORE, keys::LAST_TOTAL_POWER)?)?;
            total.int = amount(total.int.as_bytes())?
                .checked_add(&delta)?
                .to_string();
            self.stable.set(
                STORE,
                keys::LAST_TOTAL_POWER.to_vec(),
                total.encode_to_vec(),
            );
        }
        let updates = ValidatorUpdates {
            updates: self.updates.into_values().rev().collect(),
        };
        self.stable.set(
            STORE,
            keys::VALIDATOR_UPDATES.to_vec(),
            updates.encode_to_vec(),
        );
        self.ranks.extend(self.stable);
        Ok(self.ranks)
    }
}

/// Governance runs before rotation, after all messages have updated
/// the power index. Replay defers those rank writes until end block.
pub(in crate::replay) fn voting_ranks(store: &impl Store, changes: &Changes) -> Result<Changes> {
    Ok(Index::stage(store, changes)?.ranks)
}

pub(in crate::replay) fn finish_block(
    store: &impl OrderedStore,
    header: &Header,
    changes: &mut Changes,
) -> Result<()> {
    let mut index = Index::stage(store, changes)?;
    let writes = if index.rescan {
        let state = changes.overlay(store);
        let ranked = index.ranks.overlay(&state);
        let selected = super::rotation::apply(&ranked, header)?;
        index.ranks.extend(selected);
        index.ranks
    } else {
        index.fixed(store)?
    };
    changes.extend(writes);
    Ok(())
}

// Sparse signed message fixtures establish unchanged membership separately.
// They contain point proofs for touched operators, without a full index.
#[cfg(test)]
pub(super) fn finish(store: &impl Store, changes: &mut Changes) -> Result<()> {
    changes.extend(Index::stage(store, changes)?.fixed(store)?);
    Ok(())
}

enum HistoryUpdate {
    Active(Vec<u8>),
    Remove(PubKey),
}

// A validator outside the next signed set may still appear in the
// previous commit. Check both indexes before using its jail flag.
pub(in crate::replay) fn by_consensus(
    store: &impl Store,
    address: &[u8],
) -> Result<(Vec<u8>, Validator)> {
    find_by_consensus(store, address)?.context("missing validator consensus index")
}

pub(in crate::replay) fn find_by_consensus(
    store: &impl Store,
    address: &[u8],
) -> Result<Option<(Vec<u8>, Validator)>> {
    let index = address_key(keys::VALIDATORS_BY_CONS_ADDR, &length_prefixed(address)?);
    let Some(op) = store.get(STORE, &index)? else {
        return Ok(None);
    };
    let key = address_key(keys::VALIDATORS, &length_prefixed(&op)?);
    let record: Validator = decode(&read(store, STORE, &key)?)?;
    ensure!(
        operator(&record.operator_address)? == op && consensus_key(&record)?.address() == address,
        "inconsistent validator index"
    );
    Ok(Some((key, record)))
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
        let (_, record) = by_consensus(store, &address)?;
        let val = consensus(&record)?;
        ensure!(
            val.pub_key == public && val.voting_power == update.power,
            "inconsistent validator update"
        );
        ensure!(
            replacements
                .insert(address, HistoryUpdate::Active(record.encode_to_vec()))
                .is_none(),
            "duplicate validator update"
        );
    }
    Ok(replacements)
}

// The last-power index still contains a member jailed during BeginBlock.
// Only the records changed by the penalty hooks need another decode.
pub(in crate::replay) fn apply_penalties(
    history: &mut Vec<Vec<u8>>,
    changes: &Changes,
) -> Result<()> {
    let touched: BTreeMap<_, _> = changes
        .iter()
        .filter(|(store, key, _)| *store == STORE && key.first() == Some(&keys::VALIDATORS))
        .map(|(_, key, value)| (key, value))
        .collect();
    if touched.is_empty() {
        return Ok(());
    }
    let mut rows = Vec::with_capacity(history.len());
    for original in history.iter() {
        let old: Validator = decode(original)?;
        let op = length_prefixed(&operator(&old.operator_address)?)?;
        let key = address_key(keys::VALIDATORS, &op);
        let public = consensus_key(&old)?;
        let (power, raw) = if let Some(updated) = touched.get(key.as_slice()) {
            let raw = updated.context("missing historical validator")?;
            let new: Validator = decode(raw)?;
            ensure!(
                new.status == BondStatus::Bonded as i32,
                "invalid historical penalty status"
            );
            ensure!(
                new.operator_address == old.operator_address && consensus_key(&new)? == public,
                "historical validator identity changed"
            );
            // Slashing the source of a redelegation can also redeem shares
            // at its destination. That operator need not be jailed.
            if !new.jailed {
                let before =
                    cosmos_sdk_math::LegacyDec::unmarshal(old.delegator_shares.as_bytes())?;
                let after = cosmos_sdk_math::LegacyDec::unmarshal(new.delegator_shares.as_bytes())?;
                ensure!(
                    !after.is_negative() && after < before,
                    "historical penalty left shares unchanged"
                );
            }
            let tokens = amount(new.tokens.as_bytes())?;
            ensure!(
                tokens <= amount(old.tokens.as_bytes())?,
                "historical penalty increased tokens"
            );
            let power = PowerReduction::default()
                .potential(&tokens)
                .context("invalid historical power")?;
            (power, raw)
        } else {
            (consensus(&old)?.voting_power, original.as_slice())
        };
        rows.push((power, public.address(), raw));
    }
    cosmos_sdk_store::staking::sort_historical_validators(&mut rows, |(power, address, _)| {
        (*power, address)
    });
    *history = rows
        .into_iter()
        .map(|(_, _, record)| record.to_vec())
        .collect();
    Ok(())
}

pub(in crate::replay) fn refresh(
    store: &impl Store,
    header: &Header,
    history: &mut Vec<Vec<u8>>,
    current: Option<&ValidatorSet>,
) -> Result<Vec<ctypes::Validator>> {
    // A penalty may also reduce the power of a destination that remains
    // active. Bind every historical operator to the pre-penalty signed set.
    let signed = current.map(|set| {
        set.validators
            .iter()
            .map(|v| (v.address.as_slice(), v))
            .collect::<BTreeMap<_, _>>()
    });
    let mut updates = if header.validators_hash == header.next_validators_hash {
        BTreeMap::new()
    } else {
        replacements(store)?
    };
    let mut prior = Vec::with_capacity(history.len());
    let mut next = Vec::with_capacity(history.len());
    for bytes in history.iter() {
        let old: Validator = decode(bytes)?;
        ensure!(
            old.status == BondStatus::Bonded as i32,
            "unbonded member in historical set"
        );
        let public = consensus_key(&old)?;
        let remaining = PowerReduction::default()
            .potential(&amount(old.tokens.as_bytes())?)
            .context("invalid historical power")?;
        let power = if let Some(members) = &signed {
            let member = members
                .get(public.address().as_slice())
                .context("missing prior signer")?;
            ensure!(
                member.pub_key == public && member.voting_power >= remaining,
                "wrong pre-penalty validator"
            );
            member.voting_power
        } else {
            // The reconstructed set hash below must match even when a
            // library caller supplies no separate authenticated powers.
            remaining
        };
        ensure!(power > 0, "nonpositive historical power");
        let previous = ctypes::Validator::new(public, power);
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
                if record != *bytes || old.jailed || remaining != previous.voting_power {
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
    if let Some(current) = current {
        ensure!(
            current.validators.len() == prior.len(),
            "wrong signed validator count"
        );
    }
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
    Ok(set)
}
