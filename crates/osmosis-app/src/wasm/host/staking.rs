//! wasmd AllDelegations reads the account's prefix, the bond denomination,
//! then one validator per row. Each seek and lookup uses the same verified
//! block view, including any staking writes already applied by the caller.

use anyhow::{Context as _, Result, ensure};
use celestia_proto::cosmos::staking::v1beta1::{Delegation, Params, Validator};
use cosmos_sdk_coins::staking::ExchangeRate;
use cosmos_sdk_math::{Int, LegacyDec};
use cosmos_sdk_store::{address_key, length_prefixed, prefix_end, staking as keys};
use cosmos_sdk_wasmd::staking::{self, Error};

use super::super::bridge::HOST;
use super::Host;
use crate::replay::staking::operator;
use crate::{bank, codec};

const STORE: &str = "staking";
const MAX_DELEGATIONS: usize = 256;
const MAX_RECORD_BYTES: usize = 64 * 1024;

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
            ensure!(row.value.len() <= MAX_RECORD_BYTES, "oversized delegation");
            ensure!(
                row.key >= seek && row.key < end && row.key.starts_with(&prefix),
                "invalid staking iterator"
            );
            let d: Delegation = codec::decode(&row.value)?;
            let op = operator(&d.validator_address)?;
            ensure!(
                bank::address(&d.delegator_address)? == account,
                "delegator address mismatch"
            );
            ensure!(
                row.key == keys::delegation(&field, &length_prefixed(&op)?),
                "delegation key mismatch"
            );
            let shares = LegacyDec::unmarshal(d.shares.as_bytes())?;
            ensure!(shares.is_positive(), "invalid delegation shares");
            rows.push(staking::Delegation {
                delegator: d.delegator_address,
                validator: d.validator_address,
                shares,
            });
            seek = row.key;
            seek.push(0);
        }
        Ok(rows)
    }

    fn delegated_tokens(&mut self, op: &[u8], shares: LegacyDec) -> Result<Int> {
        let key = address_key(keys::VALIDATORS, &length_prefixed(op)?);
        let val: Validator = codec::decode(&self.staking_record(&key)?)?;
        ensure!(
            operator(&val.operator_address)? == op,
            "validator address mismatch"
        );
        let tokens = codec::amount(val.tokens.as_bytes())?;
        let supply = LegacyDec::unmarshal(val.delegator_shares.as_bytes())?;
        ensure!(supply.is_positive(), "invalid validator share supply");
        let rate = ExchangeRate {
            tokens: &tokens,
            shares: &supply,
        };
        // Go rounds TokensFromShares to decimal precision before TruncateInt.
        Ok(rate.tokens_from_shares(&shares)?.truncate_int())
    }

    pub(super) fn all_delegations(&mut self, owner: &str) -> Result<Vec<u8>> {
        let rows = self.delegations(&bank::address(owner)?)?;
        let params: Params = codec::decode(&self.staking_record(keys::PARAMS)?)?;
        ensure!(params.bond_denom == "uosmo", "unexpected staking token");
        let data = staking::all_delegations(HOST, &params.bond_denom, rows, |op, shares| {
            self.delegated_tokens(op, shares)
        })
        .map_err(|err| match err {
            Error::Lookup(err) => err,
            Error::Delegator(msg) | Error::Validator(msg) => anyhow::anyhow!("{msg}"),
        })?;
        Ok(serde_json::to_vec(&data)?)
    }
}
