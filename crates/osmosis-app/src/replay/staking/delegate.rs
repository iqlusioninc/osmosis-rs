//! Native bonded delegations. Reward hooks and the staking bank transfer
//! use one message cache, so only the original stake earns past rewards.

use anyhow::{Context as _, Result, ensure};
use celestia_proto::cosmos::staking::v1beta1::{
    BondStatus, Delegation, MsgDelegate, Params, Validator,
};
use cosmos_sdk_coins::{distribution::Trigger, staking::ExchangeRate};
use cosmos_sdk_math::LegacyDec;
use cosmos_sdk_store::{address_key, length_prefixed, staking as keys};
use osmosis_state::{Changes, OrderedStore};
use prost::Message;

use super::{STORE, operator};
use crate::replay::rewards::withdraw::Delegator;
use crate::replay::{amount, balances, decode, read, tx};

pub(in crate::replay) const DELEGATE: &str = "/cosmos.staking.v1beta1.MsgDelegate";

pub(in crate::replay) fn apply(
    store: &impl OrderedStore,
    height: i64,
    sender: &tx::Authenticated,
    bytes: &[u8],
    changes: &mut Changes,
) -> Result<Vec<u8>> {
    let msg: MsgDelegate = decode(bytes)?;
    ensure!(
        msg.delegator_address == sender.sender && sender.address.len() == 20,
        "delegator signer mismatch"
    );
    let coin = msg.amount.context("missing delegation amount")?;
    let params = Params::decode(read(store, STORE, keys::PARAMS)?.as_slice())?;
    ensure!(
        coin.denom == "uosmo" && coin.denom == params.bond_denom,
        "wrong bond denom"
    );
    let value = amount(coin.amount.as_bytes())?;
    ensure!(value.is_positive(), "expected a positive delegation");
    let op = operator(&msg.validator_address)?;
    let op_field = length_prefixed(&op)?;
    let validator_key = address_key(keys::VALIDATORS, &op_field);
    let mut val: Validator = decode(&read(store, STORE, &validator_key)?)?;
    ensure!(
        val.operator_address == msg.validator_address
            && val.status == BondStatus::Bonded as i32
            && !val.jailed,
        "expected a bonded validator"
    );
    let tokens = amount(val.tokens.as_bytes())?;
    let supply = LegacyDec::unmarshal(val.delegator_shares.as_bytes())?;
    ensure!(
        tokens.is_positive() && supply.is_positive(),
        "invalid exchange rate"
    );
    let rate = ExchangeRate {
        tokens: &tokens,
        shares: &supply,
    };
    let keys = keys::delegation_keys(
        crate::SDK_VERSION.store_layout(),
        &length_prefixed(&sender.address)?,
        &op_field,
    );
    let old_shares = store
        .get(STORE, &keys.primary)?
        .map(|bytes| -> Result<_> {
            let old: Delegation = decode(&bytes)?;
            ensure!(
                old.validator_address == msg.validator_address
                    && old.delegator_address == msg.delegator_address,
                "staking address mismatch"
            );
            Ok(LegacyDec::unmarshal(old.shares.as_bytes())?)
        })
        .transpose()?;
    let delegator = Delegator {
        owner: &sender.address,
        operator: &op,
        height: u64::try_from(height)?,
    };
    let (period, _) = delegator.settle(
        store,
        changes,
        rate,
        old_shares.as_ref(),
        Trigger::BeforeSharesChange,
    )?;
    balances::transfer(
        store,
        changes,
        &sender.address,
        &balances::module("bonded_tokens_pool"),
        &coin.denom,
        &value,
    )?;
    let issued = rate.issued(&value)?;
    ensure!(issued.is_positive(), "delegation issues no shares");
    let tokens = tokens.checked_add(&value)?;
    let supply = supply.checked_add(&issued)?;
    let shares = old_shares
        .unwrap_or_else(LegacyDec::zero)
        .checked_add(&issued)?;
    val.tokens = tokens.to_string();
    val.delegator_shares = supply.as_scaled().to_string();
    changes.set(STORE, validator_key, val.encode_to_vec());
    let delegation = Delegation {
        validator_address: msg.validator_address,
        delegator_address: msg.delegator_address,
        shares: shares.as_scaled().to_string(),
    };
    changes.set(STORE, keys.primary, delegation.encode_to_vec());
    if let Some(index) = keys.by_validator {
        changes.set(STORE, index, Vec::new());
    }
    delegator.initialize(
        changes,
        period,
        ExchangeRate {
            tokens: &tokens,
            shares: &supply,
        },
        &shares,
    )?;
    Ok(Vec::new())
}

#[cfg(test)]
mod tests;
