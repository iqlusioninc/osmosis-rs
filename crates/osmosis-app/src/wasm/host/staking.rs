//! The two wasmd staking queries share delegation checks and validator
//! exchange rates. All reads use the verified view at contract entry.
use std::cell::RefCell;

use anyhow::{Context as _, Result, ensure};
use celestia_proto::cosmos::staking::v1beta1::{Delegation, Params, Validator};
use cosmos_sdk_coins::staking::ExchangeRate;
use cosmos_sdk_math::{Int, LegacyDec};
use cosmos_sdk_store::{address_key, length_prefixed, prefix_end, staking as keys};
use cosmos_sdk_wasmd::staking::{self, DelegationKeeper, Error};
use osmosis_state::{Neighbors, OrderedStore, Store};

use super::super::bridge::HOST;
use super::Host;
use crate::replay::staking::operator;
use crate::{bank, codec};

const STORE: &str = "staking";
const MAX_DELEGATIONS: usize = 256;
const MAX_RECORD_BYTES: usize = 64 * 1024;

fn lookup_error(err: Error<anyhow::Error>) -> anyhow::Error {
    match err {
        Error::Lookup(err) => err,
        Error::Delegator(msg) | Error::Validator(msg) => anyhow::anyhow!("{msg}"),
    }
}

fn decode_delegation(key: &[u8], value: &[u8]) -> Result<staking::Delegation<LegacyDec>> {
    ensure!(value.len() <= MAX_RECORD_BYTES, "oversized delegation");
    let d: Delegation = codec::decode(value)?;
    let account = bank::address(&d.delegator_address)?;
    let op = operator(&d.validator_address)?;
    ensure!(
        key == keys::delegation(&length_prefixed(&account)?, &length_prefixed(&op)?),
        "delegation key mismatch"
    );
    let shares = LegacyDec::unmarshal(d.shares.as_bytes())?;
    ensure!(shares.is_positive(), "invalid delegation shares");
    Ok(staking::Delegation {
        delegator: d.delegator_address,
        validator: d.validator_address,
        shares,
    })
}

impl Host<'_> {
    fn staking_record(&mut self, key: &[u8]) -> Result<Vec<u8>> {
        let value = self
            .base
            .get(STORE, key)?
            .context("missing staking record")?;
        self.charge(key.len() + value.len())?;
        ensure!(value.len() <= MAX_RECORD_BYTES, "oversized staking record");
        Ok(value)
    }

    fn delegations(&mut self, account: &[u8]) -> Result<Vec<staking::Delegation<LegacyDec>>> {
        let field = length_prefixed(account)?;
        let prefix = address_key(keys::DELEGATION, &field);
        let end = prefix_end(&prefix).context("unbounded delegation prefix")?;
        let mut seek = prefix.clone();
        let mut rows = Vec::new();
        for _ in 0..=MAX_DELEGATIONS {
            let Some(row) = self.base.first_in_range(STORE, &seek, &end, false)? else {
                break;
            };
            self.charge(row.key.len() + row.value.len())?;
            ensure!(
                rows.len() < MAX_DELEGATIONS,
                "too many delegations in staking query"
            );
            ensure!(
                row.key >= seek && row.key < end && row.key.starts_with(&prefix),
                "invalid staking iterator"
            );
            rows.push(decode_delegation(&row.key, &row.value)?);
            seek = row.key;
            seek.push(0);
        }
        Ok(rows)
    }

    pub(super) fn all_delegations(&mut self, owner: &str) -> Result<Vec<u8>> {
        let rows = self.delegations(&bank::address(owner)?)?;
        let denom = self.bond_denom()?;
        let data = staking::all_delegations(HOST, &denom, rows, |op, shares| {
            Self::tokens(&self.validator(op)?, &shares)
        })
        .map_err(lookup_error)?;
        Ok(serde_json::to_vec(&data)?)
    }

    pub(super) fn delegation(&mut self, owner: &str, validator: &str) -> Result<Vec<u8>> {
        let account = bank::address(owner)?;
        let op = operator(validator)?;
        let data = staking::delegation(HOST, &account, &op, self).map_err(lookup_error)?;
        Ok(serde_json::to_vec(&data)?)
    }
}

pub(in crate::wasm) struct Rate {
    tokens: Int,
    supply: LegacyDec,
}

impl Rate {
    fn exchange(&self) -> ExchangeRate<'_> {
        ExchangeRate {
            tokens: &self.tokens,
            shares: &self.supply,
        }
    }
}

impl DelegationKeeper for Host<'_> {
    type Shares = LegacyDec;
    type Validator = Rate;
    type Error = anyhow::Error;

    fn get_delegation(
        &mut self,
        account: &[u8],
        op: &[u8],
    ) -> Result<Option<staking::Delegation<LegacyDec>>> {
        let key = keys::delegation(&length_prefixed(account)?, &length_prefixed(op)?);
        let value = self.base.get(STORE, &key)?;
        self.charge(key.len() + value.as_ref().map_or(0, Vec::len))?;
        value
            .map(|bytes| decode_delegation(&key, &bytes))
            .transpose()
    }

    fn validator(&mut self, op: &[u8]) -> Result<Rate> {
        let key = address_key(keys::VALIDATORS, &length_prefixed(op)?);
        let val: Validator = codec::decode(&self.staking_record(&key)?)?;
        ensure!(
            operator(&val.operator_address)? == op,
            "validator address mismatch"
        );
        let tokens = codec::amount(val.tokens.as_bytes())?;
        let supply = LegacyDec::unmarshal(val.delegator_shares.as_bytes())?;
        ensure!(supply.is_positive(), "invalid validator share supply");
        Ok(Rate { tokens, supply })
    }

    fn bond_denom(&mut self) -> Result<String> {
        let params: Params = codec::decode(&self.staking_record(keys::PARAMS)?)?;
        ensure!(params.bond_denom == "uosmo", "unexpected staking token");
        Ok(params.bond_denom)
    }

    fn tokens(rate: &Rate, shares: &LegacyDec) -> Result<String> {
        // Go rounds TokensFromShares to decimal precision before TruncateInt.
        Ok(rate
            .exchange()
            .tokens_from_shares(shares)?
            .truncate_int()
            .to_string())
    }

    fn receiving(&mut self, owner: &[u8], op: &[u8]) -> Result<bool> {
        let prefix = keys::receiving_redelegations(&length_prefixed(owner)?, &length_prefixed(op)?);
        let end = prefix_end(&prefix).context("unbounded redelegation prefix")?;
        let entry = self.base.first_in_range(STORE, &prefix, &end, false)?;
        self.charge(prefix.len() + entry.as_ref().map_or(0, |r| r.key.len() + r.value.len()))?;
        if let Some(row) = entry {
            ensure!(row.key.starts_with(&prefix), "invalid redelegation index");
            return Ok(true);
        }
        Ok(false)
    }

    fn rewards(
        &mut self,
        owner: &[u8],
        op: &[u8],
        rate: &Rate,
        shares: &LegacyDec,
    ) -> Result<Vec<staking::Coin>> {
        let height = self.height.context("missing block height for rewards")?;
        let view = RewardStore(RefCell::new(self));
        let rewards =
            crate::replay::delegation_rewards(&view, owner, op, height, rate.exchange(), shares)?;
        Ok(rewards
            .into_iter()
            .map(|c| staking::Coin {
                denom: c.denom,
                amount: c.amount.truncate_int().to_string(),
            })
            .collect())
    }
}

// Distribution reads through a shared Store reference. Charge each record
// and each slash lookup to the invoking VM, including nested queries.
struct RewardStore<'a, 'b>(RefCell<&'a mut Host<'b>>);

impl Store for RewardStore<'_, '_> {
    fn get(&self, store: &str, key: &[u8]) -> Result<Option<Vec<u8>>> {
        let mut host = self.0.try_borrow_mut()?;
        let value = host.base.get(store, key)?;
        let len = value.as_ref().map_or(0, Vec::len);
        host.charge(key.len() + len)?;
        ensure!(len <= MAX_RECORD_BYTES, "oversized distribution record");
        Ok(value)
    }
}

impl OrderedStore for RewardStore<'_, '_> {
    fn neighbors(&self, store: &str, key: &[u8]) -> Result<Neighbors> {
        let mut host = self.0.try_borrow_mut()?;
        let pair = host.base.neighbors(store, key)?;
        host.charge(key.len())?;
        for row in pair.left.iter().chain(&pair.right) {
            host.charge(row.key.len() + row.value.len())?;
            ensure!(
                row.value.len() <= MAX_RECORD_BYTES,
                "oversized distribution neighbor"
            );
        }
        Ok(pair)
    }
}
