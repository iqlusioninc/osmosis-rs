//! A bounded view of one contract's storage. All VM requests are handled
//! on the caller's thread, which owns the borrowed block state.

mod staking;

use anyhow::{Context as _, Result, bail, ensure};
use celestia_proto::cosmos::bank::v1beta1::QuerySupplyOfRequest;
use cosmos_sdk_store::wasmd;
use cosmwasm_std::{
    BankQuery, Binary, ContractResult, Empty, Order, QueryRequest, Record, SystemResult, WasmQuery,
};
use osmosis_state::{Changes, OrderedStore};
use serde::Serialize;

use crate::{bank, codec};

const MAX_OPERATIONS: usize = 32_768;
const MAX_HOST_BYTES: usize = 32 << 20;
const MAX_BALANCES: usize = 256;
const MAX_CURSORS: usize = 1024;

// Go's bank and Stargate JSON codecs emit the fields of a coin in
// declaration order. Preserve it when returning the raw response bytes.
#[derive(Serialize)]
struct Coin {
    denom: String,
    amount: String,
}

#[derive(Serialize)]
struct Amount<T> {
    amount: T,
}

fn single_coin(denom: String, amount: &cosmos_sdk_math::Int) -> Result<Vec<u8>> {
    Ok(serde_json::to_vec(&Amount {
        amount: Coin {
            denom,
            amount: amount.to_string(),
        },
    })?)
}

struct Cursor {
    start: Vec<u8>,
    end: Vec<u8>,
    reverse: bool,
}

type SmartQuery<'a> = dyn FnMut(&dyn OrderedStore, &str, &[u8]) -> Result<Vec<u8>> + 'a;

pub(super) struct Host<'a> {
    pub(super) height: Option<u64>,
    pub(super) time: Option<cosmwasm_std::Timestamp>,
    pub(super) smart: Option<&'a mut SmartQuery<'a>>,
    pub(super) shared_bytes: Option<std::rc::Rc<std::cell::Cell<usize>>>,
    base: &'a dyn OrderedStore,
    prefix: Vec<u8>,
    cursors: Vec<Cursor>,
    remaining_calls: usize,
    remaining_bytes: usize,
    pub(super) failed: Option<anyhow::Error>,
    pub(super) changes: Changes,
    writable: bool,
}

impl<'a> Host<'a> {
    pub(super) fn new(base: &'a dyn OrderedStore, contract: &[u8], writable: bool) -> Self {
        Self {
            base,
            height: None,
            time: None,
            smart: None,
            shared_bytes: None,
            prefix: wasmd::storage_prefix(contract),
            cursors: Vec::new(),
            remaining_calls: MAX_OPERATIONS,
            remaining_bytes: MAX_HOST_BYTES,
            failed: None,
            changes: Changes::default(),
            writable,
        }
    }

    pub(super) fn charge(&mut self, bytes: usize) -> Result<()> {
        ensure!(self.failed.is_none(), "contract host already failed");
        // A nested VM can start while the caller is suspended. Charge
        // host traffic as it arrives, including across those nested calls.
        if let Some(shared) = &self.shared_bytes {
            shared.set(
                shared
                    .get()
                    .checked_sub(bytes)
                    .context("block exceeds VM host byte limit")?,
            );
        }
        self.remaining_calls = self
            .remaining_calls
            .checked_sub(1)
            .context("too many contract calls")?;
        self.remaining_bytes = self
            .remaining_bytes
            .checked_sub(bytes)
            .context("contract storage byte budget exhausted")?;
        Ok(())
    }

    fn key(&self, key: &[u8]) -> Vec<u8> {
        [self.prefix.as_slice(), key].concat()
    }

    pub(super) fn get(&mut self, key: &[u8]) -> Result<Option<Vec<u8>>> {
        let value = self.changes.get(self.base, wasmd::STORE, &self.key(key))?;
        self.charge(value.as_ref().map_or(0, Vec::len))?;
        Ok(value)
    }

    pub(super) fn set(&mut self, key: &[u8], value: Option<Vec<u8>>) -> Result<()> {
        ensure!(self.writable, "write during a read-only contract query");
        ensure!(!key.is_empty(), "empty contract key");
        let full = self.key(key);
        match value {
            Some(bytes) => self.changes.set(wasmd::STORE, full, bytes),
            None => self.changes.remove(wasmd::STORE, full),
        }
        Ok(())
    }

    pub(super) fn scan(
        &mut self,
        start: Option<&[u8]>,
        end: Option<&[u8]>,
        order: Order,
    ) -> Result<u32> {
        ensure!(
            self.cursors.len() < MAX_CURSORS,
            "too many contract iterators"
        );
        let lower = self.key(start.unwrap_or_default());
        let upper = match end {
            Some(bound) => self.key(bound),
            None => cosmos_sdk_store::prefix_end(&self.prefix).context("unbounded store prefix")?,
        };
        self.cursors.push(Cursor {
            start: lower,
            end: upper,
            reverse: order == Order::Descending,
        });
        Ok(u32::try_from(self.cursors.len())?)
    }

    pub(super) fn next(&mut self, id: u32) -> Result<Option<Record>> {
        let index = usize::try_from(id.checked_sub(1).context("bad iterator ID")?)?;
        let cursor = self
            .cursors
            .get_mut(index)
            .context("unknown contract iterator")?;
        if cursor.start >= cursor.end {
            return Ok(None);
        }
        let row = self.changes.overlay(self.base).first_in_range(
            wasmd::STORE,
            &cursor.start,
            &cursor.end,
            cursor.reverse,
        )?;
        let Some(row) = row else {
            cursor.start.clone_from(&cursor.end);
            return Ok(None);
        };
        ensure!(
            row.key.starts_with(&self.prefix) && row.key >= cursor.start && row.key < cursor.end,
            "contract iterator escaped its bounds"
        );
        if cursor.reverse {
            cursor.end.clone_from(&row.key);
        } else {
            cursor.start.clone_from(&row.key);
            cursor.start.push(0);
        }
        self.charge(row.key.len() + row.value.len())?;
        Ok(Some((row.key[self.prefix.len()..].to_vec(), row.value)))
    }

    // The legacy AllBalances call is used by deployed adapters. Limit the
    // list here because the legacy API has no pagination.
    #[allow(
        deprecated,
        reason = "Osmosis v33 supports AllBalances and whitelisted Stargate queries"
    )]
    pub(super) fn query(&mut self, request: &[u8]) -> Result<SystemResult<ContractResult<Binary>>> {
        let query: QueryRequest<Empty> = serde_json::from_slice(request)?;
        let data = match query {
            QueryRequest::Wasm(WasmQuery::Smart { contract_addr, msg }) => {
                let query = self.smart.as_mut().context("smart query outside runtime")?;
                // The target sees writes made by the caller before this
                // query but receives a fresh read-only host of its own.
                let state = self.changes.overlay(self.base);
                query(&state, &contract_addr, &msg)?
            }
            QueryRequest::Bank(BankQuery::Balance {
                address: owner,
                denom,
            }) => {
                let value = bank::balance(self.base, &owner, &denom)?;
                single_coin(denom, &value)?
            }
            QueryRequest::Bank(BankQuery::Supply { denom }) => {
                let value = bank::supply(self.base, &denom)?;
                single_coin(denom, &value)?
            }
            QueryRequest::Stargate { path, data }
                if path == "/osmosis.poolmanager.v1beta1.Query/Pool" =>
            {
                crate::pools::stargate_pool(&self.changes.overlay(self.base), &data)?
            }
            QueryRequest::Stargate { path, data }
                if path == "/osmosis.poolmanager.v1beta1.Query/EstimateSwapExactAmountIn" =>
            {
                crate::pools::stargate_estimate(&self.changes.overlay(self.base), &data)?
            }
            QueryRequest::Stargate { path, data }
                if path == "/osmosis.twap.v1beta1.Query/ArithmeticTwapToNow" =>
            {
                let now = self.time.context("missing block time for TWAP")?;
                let time = ctypes::Time::from_unix(
                    i64::try_from(now.seconds())?,
                    i32::try_from(now.subsec_nanos())?,
                );
                crate::replay::arithmetic_to_now(&self.changes.overlay(self.base), time, &data)?
            }
            // The v33 IBC rate limiter uses this exact path through
            // wasmbinding.StargateQuerier, which returns JSON.
            QueryRequest::Stargate { path, data }
                if path == "/cosmos.bank.v1beta1.Query/SupplyOf" =>
            {
                ensure!(data.len() <= 131, "oversized SupplyOf request");
                let request: QuerySupplyOfRequest = codec::decode(&data)?;
                let value = bank::supply(self.base, &request.denom)?;
                single_coin(request.denom, &value)?
            }
            QueryRequest::Staking(cosmwasm_std::StakingQuery::Delegation {
                delegator,
                validator,
            }) => self.delegation(&delegator, &validator)?,
            QueryRequest::Staking(cosmwasm_std::StakingQuery::AllDelegations { delegator }) => {
                self.all_delegations(&delegator)?
            }
            QueryRequest::Bank(BankQuery::AllBalances { address: owner }) => {
                let prefix = bank::prefix(&bank::address(&owner)?)?;
                let end = cosmos_sdk_store::prefix_end(&prefix).context("unbounded bank prefix")?;
                let mut key = prefix.clone();
                let mut balances = Vec::new();
                for _ in 0..=MAX_BALANCES {
                    let Some(row) = self.base.first_in_range("bank", &key, &end, false)? else {
                        break;
                    };
                    self.charge(row.key.len() + row.value.len())?;
                    ensure!(
                        balances.len() < MAX_BALANCES,
                        "too many balances in bank query"
                    );
                    ensure!(
                        row.key.starts_with(&prefix) && row.key >= key,
                        "invalid bank iterator"
                    );
                    let denom = std::str::from_utf8(&row.key[prefix.len()..])?;
                    balances.push(Coin {
                        denom: denom.to_owned(),
                        amount: bank::stored_amount(&row.value)?.to_string(),
                    });
                    key = row.key;
                    key.push(0);
                }
                serde_json::to_vec(&Amount { amount: balances })?
            }
            _ => bail!(
                "unsupported contract query {}",
                String::from_utf8_lossy(&request[..request.len().min(200)])
            ),
        };
        self.charge(data.len())?;
        Ok(SystemResult::Ok(ContractResult::Ok(Binary::from(data))))
    }
}
