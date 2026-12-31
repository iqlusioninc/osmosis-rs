//! Native staking and redemptions. Reward hooks and the staking bank transfer
//! use one message cache, so only the original stake earns past rewards.

use anyhow::{Context as _, Result, ensure};
use celestia_proto::cosmos::staking::v1beta1::{
    Delegation, MsgBeginRedelegate, MsgCancelUnbondingDelegation, MsgDelegate, MsgUndelegate,
    Params, Validator,
};
use cosmos_sdk_coins::{
    distribution::Trigger,
    staking::{
        BONDED_POOL, BondStatus, DelegationTransfer, ExchangeRate, NOT_BONDED_POOL,
        delegation_transfer,
    },
};
use cosmos_sdk_math::{Int, LegacyDec};
use cosmos_sdk_store::{address_key, length_prefixed, staking as keys};
use osmosis_state::{Changes, OrderedStore, Store};
use prost::Message;
use serde_json::{Value, json};

use super::{STORE, operator, save_record};
use crate::replay::rewards::withdraw::Delegator;
use crate::replay::{amount, balances, decode, read, tx};

pub(in crate::replay) mod create;
pub(in crate::replay) mod preferences;
mod redeem;
#[cfg(test)]
mod self_delegation;
mod unbond;
pub(in crate::replay) mod unjail;
pub(super) use redeem::slash_destination;
pub(in crate::replay) use redeem::{RemovedSource, redelegate};
pub(super) use unbond::completion;
pub(in crate::replay) use unbond::{cancel, undelegate};

pub(in crate::replay) const DELEGATE: &str = "/cosmos.staking.v1beta1.MsgDelegate";

pub(in crate::replay) const REDELEGATE: &str = "/cosmos.staking.v1beta1.MsgBeginRedelegate";
pub(in crate::replay) const CANCEL: &str = "/cosmos.staking.v1beta1.MsgCancelUnbondingDelegation";
pub(in crate::replay) const UNDELEGATE: &str = "/cosmos.staking.v1beta1.MsgUndelegate";

pub(in crate::replay) fn legacy(entry: &crate::replay::Any) -> Result<Value> {
    let (name, mut value, coin) = match entry.type_url.as_str() {
        DELEGATE => {
            let m: MsgDelegate = decode(&entry.value)?;
            (
                "cosmos-sdk/MsgDelegate",
                json!({
                    "delegator_address":m.delegator_address,"validator_address":m.validator_address,
                }),
                m.amount,
            )
        }
        REDELEGATE => {
            let m: MsgBeginRedelegate = decode(&entry.value)?;
            (
                "cosmos-sdk/MsgBeginRedelegate",
                json!({
                    "delegator_address":m.delegator_address,
                    "validator_src_address":m.validator_src_address,
                    "validator_dst_address":m.validator_dst_address,
                }),
                m.amount,
            )
        }
        CANCEL => {
            let m: MsgCancelUnbondingDelegation = decode(&entry.value)?;
            (
                "cosmos-sdk/MsgCancelUnbondingDelegation",
                json!({
                    "delegator_address":m.delegator_address,"validator_address":m.validator_address,
                    "creation_height":m.creation_height.to_string(),
                }),
                m.amount,
            )
        }
        UNDELEGATE => {
            let m: MsgUndelegate = decode(&entry.value)?;
            (
                "cosmos-sdk/MsgUndelegate",
                json!({
                    "delegator_address":m.delegator_address,"validator_address":m.validator_address,
                }),
                m.amount,
            )
        }
        _ => anyhow::bail!("unknown staking message"),
    };
    let coin = coin.context("missing stake amount")?;
    value["amount"] = json!({
        "amount":amount(coin.amount.as_bytes())?.to_string(),
        "denom":coin.denom,
    });
    Ok(json!({"type":name,"value":value}))
}

/// Visit one account's delegation records in ascending SDK key order.
pub(in crate::replay) fn visit_delegations(
    store: &impl OrderedStore,
    sender: &str,
    address: &[u8],
    mut visit: impl FnMut(Delegation) -> Result<()>,
) -> Result<()> {
    let prefix = address_key(keys::DELEGATION, &length_prefixed(address)?);
    let end = cosmos_sdk_store::prefix_end(&prefix).context("invalid delegator prefix")?;
    let mut seek = prefix;
    for n in 0..=super::MAX_RECORDS {
        let Some(row) = store.first_in_range(STORE, &seek, &end, false)? else {
            break;
        };
        ensure!(
            n < super::MAX_RECORDS && row.key > seek && row.key < end,
            "invalid delegation range"
        );
        let d: Delegation = decode(&row.value)?;
        let field = length_prefixed(&operator(&d.validator_address)?)?;
        ensure!(
            d.delegator_address == sender
                && row.key == keys::delegation(&length_prefixed(address)?, &field),
            "delegation key mismatch"
        );
        seek = row.key;
        seek.push(0);
        visit(d)?;
    }
    Ok(())
}

/// A signed direct message and a checked grant identify the same
/// position by its owner. The grantee's fee account is separate.
#[derive(Clone, Copy)]
struct Owner<'a> {
    sender: &'a str,
    address: &'a [u8],
}

impl<'a> From<&'a tx::Authenticated> for Owner<'a> {
    fn from(tx: &'a tx::Authenticated) -> Self {
        Self {
            sender: &tx.sender,
            address: &tx.address,
        }
    }
}

// Only a failed account debit maps to insufficient funds here. In
// particular, a distribution payout failure must still stop replay.
#[derive(Debug)]
pub(in crate::replay) struct InsufficientStake;

impl std::fmt::Display for InsufficientStake {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("insufficient funds for delegation")
    }
}

pub(in crate::replay) fn apply(
    store: &impl OrderedStore,
    height: i64,
    sender: &tx::Authenticated,
    bytes: &[u8],
    changes: &mut Changes,
) -> Result<Int> {
    let msg: MsgDelegate = decode(bytes)?;
    delegate(store, height, sender.into(), &msg, changes)
}

#[cfg(feature = "wasm-runtime")]
pub(in crate::replay) fn authorized(
    store: &impl OrderedStore,
    height: i64,
    msg: &MsgDelegate,
    changes: &mut Changes,
) -> Result<Vec<u8>> {
    let address = balances::address(&msg.delegator_address)?;
    let owner = Owner {
        sender: &msg.delegator_address,
        address: &address,
    };
    delegate(store, height, owner, msg, changes)?;
    Ok(Vec::new())
}

fn delegate(
    store: &impl OrderedStore,
    height: i64,
    sender: Owner<'_>,
    msg: &MsgDelegate,
    changes: &mut Changes,
) -> Result<Int> {
    let (value, _) = request(store, sender, &msg.delegator_address, msg.amount.clone())?;
    let stake = Position::load(store, sender, &msg.validator_address)?;
    stake.bond(store, changes, height, sender, Funding::Account, &value)?;
    Ok(value)
}

fn request(
    store: &impl Store,
    sender: Owner<'_>,
    delegator: &str,
    coin: Option<celestia_proto::cosmos::base::v1beta1::Coin>,
) -> Result<(Int, Params)> {
    ensure!(
        delegator == sender.sender && sender.address.len() == 20,
        "delegator signer mismatch"
    );
    let coin = coin.context("missing staking amount")?;
    let params: Params = decode(&read(store, STORE, keys::PARAMS)?)?;
    ensure!(
        coin.denom == "uosmo" && coin.denom == params.bond_denom,
        "wrong bond denom"
    );
    let value = amount(coin.amount.as_bytes())?;
    ensure!(value.is_positive(), "expected positive stake");
    Ok((value, params))
}

struct Position {
    operator: Vec<u8>,
    validator: Validator,
    validator_key: Vec<u8>,
    tokens: Int,
    supply: LegacyDec,
    held: Option<LegacyDec>,
    keys: keys::DelegationKeys,
}

enum Funding {
    Account,
    Pool(BondStatus),
}

impl Funding {
    fn apply(
        self,
        store: &impl Store,
        changes: &mut Changes,
        owner: &[u8],
        destination: BondStatus,
        value: &Int,
    ) -> Result<()> {
        let transfer = match self {
            Self::Account => delegation_transfer(BondStatus::Unbonded, destination, true),
            Self::Pool(source) => delegation_transfer(source, destination, false),
        }
        .map_err(|err| anyhow::anyhow!(err.message()))?;
        let mut send = |from: &[u8], to: &str| {
            balances::transfer(store, changes, from, &balances::module(to), "uosmo", value)
        };
        match transfer {
            DelegationTransfer::Stay => Ok(()),
            DelegationTransfer::FromAccount(pool) => match send(owner, pool) {
                Err(err) if err.is::<balances::InsufficientBalance>() => {
                    Err(err.context(InsufficientStake))
                }
                result => result,
            },
            DelegationTransfer::Bond => send(&balances::module(NOT_BONDED_POOL), BONDED_POOL),
            DelegationTransfer::Unbond => send(&balances::module(BONDED_POOL), NOT_BONDED_POOL),
        }
    }
}

impl Position {
    // The pool follows the status. An operator jailed during this
    // block remains bonded until the validator selection pass.
    fn status(&self) -> Result<BondStatus> {
        let status = BondStatus::from_i32(self.validator.status);
        ensure!(
            status != BondStatus::Unspecified,
            "unsupported staking validator status"
        );
        Ok(status)
    }

    fn load(store: &impl Store, sender: Owner<'_>, address: &str) -> Result<Self> {
        Self::lookup(store, sender, address)?.context("missing validator")
    }

    fn lookup(store: &impl Store, sender: Owner<'_>, address: &str) -> Result<Option<Self>> {
        let position = Self::read_position(store, sender, address)?;
        if let Some(stake) = &position {
            ensure!(
                stake.tokens.is_positive() && stake.supply.is_positive(),
                "invalid exchange rate"
            );
        }
        Ok(position)
    }

    // After the last shares are withdrawn, an unbonding validator can
    // still be indexed with zero tokens and no delegation.
    fn read_position(store: &impl Store, sender: Owner<'_>, address: &str) -> Result<Option<Self>> {
        let op = operator(address)?;
        let field = length_prefixed(&op)?;
        let validator_key = address_key(keys::VALIDATORS, &field);
        let Some(raw) = store.get(STORE, &validator_key)? else {
            return Ok(None);
        };
        let validator: Validator = decode(&raw)?;
        ensure!(
            validator.operator_address == address,
            "validator address mismatch"
        );
        let tokens = amount(validator.tokens.as_bytes())?;
        let supply = LegacyDec::unmarshal(validator.delegator_shares.as_bytes())?;
        let keys = keys::delegation_keys(
            crate::SDK_VERSION.store_layout(),
            &length_prefixed(sender.address)?,
            &field,
        );
        let held = store
            .get(STORE, &keys.primary)?
            .map(|bytes| -> Result<_> {
                let old: Delegation = decode(&bytes)?;
                ensure!(
                    old.validator_address == address && old.delegator_address == sender.sender,
                    "staking address mismatch"
                );
                Ok(LegacyDec::unmarshal(old.shares.as_bytes())?)
            })
            .transpose()?;
        Ok(Some(Self {
            operator: op,
            validator,
            validator_key,
            tokens,
            supply,
            held,
            keys,
        }))
    }

    fn rate(&self) -> ExchangeRate<'_> {
        ExchangeRate {
            tokens: &self.tokens,
            shares: &self.supply,
        }
    }

    fn write(
        mut self,
        changes: &mut Changes,
        owner: &str,
        rate: ExchangeRate<'_>,
        held: &LegacyDec,
    ) -> (Validator, Vec<u8>) {
        self.validator.tokens = rate.tokens.to_string();
        self.validator.delegator_shares = rate.shares.as_scaled().to_string();
        changes.set(STORE, self.validator_key, self.validator.encode_to_vec());
        if held.is_zero() {
            for key in self.keys.into_keys() {
                changes.remove(STORE, key);
            }
            return (self.validator, self.operator);
        }
        let delegation = Delegation {
            validator_address: self.validator.operator_address.clone(),
            delegator_address: owner.to_owned(),
            shares: held.as_scaled().to_string(),
        };
        for (key, value) in self.keys.into_writes(delegation.encode_to_vec()) {
            changes.set(STORE, key, value);
        }
        (self.validator, self.operator)
    }

    fn bond(
        self,
        store: &impl OrderedStore,
        changes: &mut Changes,
        height: i64,
        sender: Owner<'_>,
        funding: Funding,
        value: &Int,
    ) -> Result<LegacyDec> {
        let status = self.status()?;
        let delegator = Delegator {
            owner: sender.address,
            operator: &self.operator,
            height: u64::try_from(height)?,
        };
        let rate = self.rate();
        let (period, _) = delegator.settle(
            store,
            changes,
            rate,
            self.held.as_ref(),
            Trigger::BeforeSharesChange,
        )?;
        funding.apply(store, changes, sender.address, status, value)?;
        let bonded = rate.add_tokens_from_delegation(value)?;
        ensure!(bonded.issued.is_positive(), "delegation issues no shares");
        let held = if let Some(old) = &self.held {
            old.checked_add(&bonded.issued)?
        } else {
            bonded.issued.clone()
        };
        let next = ExchangeRate {
            tokens: &bonded.tokens,
            shares: &bonded.shares,
        };
        delegator.initialize(store, changes, period, next, &held)?;
        self.write(changes, sender.sender, next, &held);
        Ok(bonded.issued)
    }
}

pub(super) fn allocate_id(store: &impl Store, changes: &mut Changes) -> Result<keys::UnbondingId> {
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
    Ok(id)
}

#[cfg(test)]
mod tests;
