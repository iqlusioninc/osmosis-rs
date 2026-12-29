//! Osmosis v33 x/valset-pref. Preference order determines the recipient
//! of any remainder after truncating the preceding delegations.

use super::super::{MAX_BYTES, MAX_RECORDS};
use super::*;
use crate::fixed::sig_fig_round;
use crate::replay::Any;
use celestia_proto::cosmos::base::v1beta1::Coin;
use cosmos_sdk_store::prefix_end;
use std::collections::BTreeSet;

#[cfg(test)]
mod tests;

pub(in crate::replay) const SET: &str = "/osmosis.valsetpref.v1beta1.MsgSetValidatorSetPreference";
pub(in crate::replay) const DELEGATE_SET: &str =
    "/osmosis.valsetpref.v1beta1.MsgDelegateToValidatorSet";
const MODULE: &str = "valsetpref";

#[derive(Clone, Message, PartialEq, Eq)]
struct Preference {
    #[prost(string, tag = "1")]
    val_oper_address: String,
    #[prost(bytes, tag = "2")]
    weight: Vec<u8>,
}

impl Preference {
    fn weight(&self) -> Result<LegacyDec> {
        let weight = LegacyDec::unmarshal(&self.weight)?;
        ensure!(
            weight.marshal() == self.weight,
            "noncanonical validator weight"
        );
        Ok(weight)
    }
}

#[derive(Clone, Message)]
struct SetPreferences {
    #[prost(string, tag = "1")]
    delegator: String,
    #[prost(message, repeated, tag = "2")]
    preferences: Vec<Preference>,
}

#[derive(Clone, Message)]
struct Preferences {
    #[prost(message, repeated, tag = "2")]
    preferences: Vec<Preference>,
}

#[derive(Clone, Message)]
struct DelegateToSet {
    #[prost(string, tag = "1")]
    delegator: String,
    #[prost(message, optional, tag = "2")]
    coin: Option<Coin>,
}

pub(in crate::replay) fn legacy(entry: &Any) -> Result<Value> {
    match entry.type_url.as_str() {
        SET => {
            let msg: SetPreferences = decode(&entry.value)?;
            let values=msg.preferences.iter().map(|p| -> Result<_> {
                Ok(json!({"val_oper_address":p.val_oper_address,"weight":p.weight()?.as_scaled().to_string()}))
            }).collect::<Result<Vec<_>>>()?;
            Ok(
                json!({"type":"osmosis/MsgSetValidatorSetPreference","value":{"delegator":msg.delegator,"preferences":values}}),
            )
        }
        DELEGATE_SET => {
            let msg: DelegateToSet = decode(&entry.value)?;
            let coin = msg.coin.context("missing validator set stake")?;
            Ok(
                json!({"type":"osmosis/MsgDelegateToValidatorSet","value":{"delegator":msg.delegator,"coin":{"denom":coin.denom,"amount":amount(coin.amount.as_bytes())?.to_string()}}}),
            )
        }
        _ => anyhow::bail!("unknown validator preference message"),
    }
}

fn saved(store: &impl Store, sender: &str) -> Result<Option<Preferences>> {
    store
        .get(MODULE, sender.as_bytes())?
        .map(|raw| {
            ensure!(raw.len() <= MAX_BYTES, "oversized preference record");
            decode(&raw)
        })
        .transpose()
}

fn validator(store: &impl Store, address: &str) -> Result<Validator> {
    let field = length_prefixed(&operator(address)?)?;
    let key = address_key(keys::VALIDATORS, &field);
    let v: Validator = decode(&read(store, STORE, &key)?)?;
    ensure!(
        v.operator_address == address,
        "preference validator mismatch"
    );
    Ok(v)
}

fn prepare(
    store: &impl Store,
    previous: Option<Preferences>,
    mut entries: Vec<Preference>,
) -> Result<Preferences> {
    ensure!(
        (1..=MAX_RECORDS).contains(&entries.len()),
        "unsupported preference count"
    );
    let mut total = LegacyDec::zero();
    let mut seen = BTreeSet::new();
    for entry in &entries {
        let weight = entry.weight()?;
        ensure!(weight.is_positive(), "nonpositive validator weight");
        ensure!(
            seen.insert(&entry.val_oper_address),
            "duplicate validator in preferences"
        );
        total = total.checked_add(&weight)?;
    }
    ensure!(
        sig_fig_round(total, 2)? == LegacyDec::one(),
        "invalid preference total"
    );

    // IsValidatorSetEqual sorts both slices in place only when lengths
    // match. The new order then survives into the stored protobuf.
    if let Some(mut old) = previous.filter(|prior| prior.preferences.len() == entries.len()) {
        let order = |a: &Preference, b: &Preference| a.val_oper_address.cmp(&b.val_oper_address);
        old.preferences.sort_by(order);
        entries.sort_by(order);
        ensure!(
            old.preferences != entries,
            "unchanged validator preferences"
        );
    }
    for entry in &mut entries {
        entry.weight = sig_fig_round(entry.weight()?, 2)?.marshal();
        ensure!(
            !validator(store, &entry.val_oper_address)?.jailed,
            "jailed preference validator"
        );
    }
    Ok(Preferences {
        preferences: entries,
    })
}

fn allocations(store: &impl Store, prefs: Preferences, amount: &Int) -> Result<Vec<(String, Int)>> {
    let count = prefs.preferences.len();
    ensure!(count <= MAX_RECORDS, "unsupported preference count");
    let mut eligible = Vec::new();
    let mut total = LegacyDec::zero();
    for p in prefs.preferences {
        let v = validator(store, &p.val_oper_address)?;
        let weight = p.weight()?;
        if v.jailed || v.status != BondStatus::Bonded as i32 || !weight.is_positive() {
            continue;
        }
        total = total.checked_add(&weight)?;
        eligible.push((p.val_oper_address, weight));
    }
    // A stored set can sum to slightly less or more than one. Only
    // renormalize when a validator was actually excluded.
    let size = eligible.len();
    let mut left = amount.clone();
    let mut calls = Vec::new();
    for (i, (operator, mut weight)) in eligible.into_iter().enumerate() {
        let tokens = if i + 1 == size {
            left.clone()
        } else {
            if size != count {
                weight = weight.checked_quo(&total)?;
            }
            let n = weight.checked_mul_int(amount)?.truncate_int();
            left = left.checked_sub(&n)?;
            ensure!(!left.is_negative(), "negative stake remainder");
            n
        };
        if tokens.is_positive() {
            calls.push((operator, tokens));
        }
    }
    Ok(calls)
}

// GetDelegationPreferences falls back to stake in SDK delegation key
// order. Keep fractional tokens until after the ratios are calculated.
fn existing(store: &impl OrderedStore, owner: Owner<'_>) -> Result<Preferences> {
    let prefix = address_key(keys::DELEGATION, &length_prefixed(owner.address)?);
    let end = prefix_end(&prefix).context("invalid delegator prefix")?;
    let mut seek = prefix;
    let mut stakes = Vec::new();
    let mut total = LegacyDec::zero();
    for n in 0..=MAX_RECORDS {
        let Some(row) = store.first_in_range(STORE, &seek, &end, false)? else {
            break;
        };
        ensure!(
            n < MAX_RECORDS && row.key > seek && row.key < end,
            "invalid delegation range"
        );
        let d: Delegation = decode(&row.value)?;
        let field = length_prefixed(&operator(&d.validator_address)?)?;
        ensure!(
            d.delegator_address == owner.sender
                && row.key == keys::delegation(&length_prefixed(owner.address)?, &field),
            "delegation key mismatch"
        );
        seek = row.key;
        seek.push(0);
        let shares = LegacyDec::unmarshal(d.shares.as_bytes())?;
        if shares.is_zero() {
            continue;
        }
        let v = validator(store, &d.validator_address)?;
        let tokens = amount(v.tokens.as_bytes())?;
        let supply = LegacyDec::unmarshal(v.delegator_shares.as_bytes())?;
        ensure!(
            shares.is_positive() && supply.is_positive(),
            "invalid delegation shares"
        );
        let stake = ExchangeRate {
            tokens: &tokens,
            shares: &supply,
        }
        .tokens_from_shares(&shares)?;
        total = total.checked_add(&stake)?;
        stakes.push((d.validator_address, stake));
    }
    ensure!(total.is_positive(), "missing positive delegation balance");
    let preferences = stakes
        .into_iter()
        .map(|(val_oper_address, stake)| -> Result<_> {
            Ok(Preference {
                val_oper_address,
                weight: stake.checked_quo(&total)?.marshal(),
            })
        })
        .collect::<Result<_>>()?;
    Ok(Preferences { preferences })
}

pub(in crate::replay) fn apply(
    store: &impl OrderedStore,
    height: i64,
    tx: &tx::Authenticated,
    entry: &Any,
    changes: &mut Changes,
) -> Result<Vec<u8>> {
    match entry.type_url.as_str() {
        SET => {
            let m: SetPreferences = decode(&entry.value)?;
            ensure!(
                m.delegator == tx.sender && tx.address.len() == 20,
                "preference signer mismatch"
            );
            let prefs = prepare(store, saved(store, &m.delegator)?, m.preferences)?;
            changes.set(MODULE, m.delegator.into_bytes(), prefs.encode_to_vec());
        }
        DELEGATE_SET => {
            let m: DelegateToSet = decode(&entry.value)?;
            let owner = Owner::from(tx);
            let (amount, _) = request(store, owner, &m.delegator, m.coin)?;
            let prefs = match saved(store, &m.delegator)? {
                Some(prefs) => prefs,
                None => existing(store, owner)?,
            };
            let calls = allocations(store, prefs, &amount)?;
            ensure!(!calls.is_empty(), "no eligible validators");
            let mut staged = Changes::default();
            for (operator, value) in calls {
                let mut writes = Changes::default();
                let current = staged.overlay(store);
                let stake = Position::load(&current, owner, &operator)?;
                stake.bond(
                    &current,
                    &mut writes,
                    height,
                    owner,
                    Funding::Account,
                    &value,
                )?;
                staged.extend(writes);
            }
            changes.extend(staged);
        }
        _ => anyhow::bail!("unknown validator preference message"),
    }
    Ok(Vec::new())
}
