//! A bounded view of one contract's storage. All VM requests are handled
//! on the caller's thread, which owns the borrowed block state.

mod staking;

use anyhow::{Context as _, Result, bail, ensure};
use celestia_proto::cosmos::bank::v1beta1::QuerySupplyOfRequest;
use cosmos_sdk_gas::{ChargeError, GasConfig, StoreCharge, TransactionGas};
use cosmos_sdk_store::wasmd;
use cosmos_sdk_wasmd::bank::{AllBalances, single_coin};
use cosmwasm_std::{
    BankQuery, Binary, ContractResult, Empty, Order, QueryRequest, Record, SystemResult, WasmQuery,
};
use osmosis_state::{Changes, OrderedStore};

use crate::{bank, codec};

const MAX_OPERATIONS: usize = 32_768;
const MAX_HOST_BYTES: usize = 32 << 20;
const MAX_CURSORS: usize = 1024;

// A transfer can run out of SDK gas before, during or after sudo. Keep
// this separate from VM traps, missing proofs and local replay limits.
#[derive(Debug)]
pub(crate) struct TransferOutOfGas;

impl std::fmt::Display for TransferOutOfGas {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("SDK gas exhausted during a transfer")
    }
}
impl std::error::Error for TransferOutOfGas {}

fn charge_storage(gas: &mut TransactionGas, charge: StoreCharge) -> Result<()> {
    storage_result(gas.consume_store(charge))
}

fn storage_result(result: Result<(), ChargeError>) -> Result<()> {
    match result {
        Ok(()) => Ok(()),
        Err(ChargeError::OutOfGas { .. }) => Err(TransferOutOfGas.into()),
        Err(ChargeError::Overflow) => bail!("contract storage charge overflow"),
    }
}

struct Cursor {
    start: Vec<u8>,
    end: Vec<u8>,
    reverse: bool,
}

type SmartQuery<'a> = dyn FnMut(&dyn OrderedStore, &str, &[u8]) -> Result<Vec<u8>> + 'a;

pub(super) struct Host<'a> {
    pub(super) storage_meter: Option<TransactionGas>,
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
            storage_meter: None,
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
        let full = self.key(key);
        let lookup = || self.changes.get(self.base, wasmd::STORE, &full);
        let value = if let Some(gas) = &mut self.storage_meter {
            GasConfig::kv().read(full.len(), lookup, |op| charge_storage(gas, op))?
        } else {
            lookup()?
        };
        self.charge(value.as_ref().map_or(0, Vec::len))?;
        Ok(value)
    }

    pub(super) fn set(&mut self, key: &[u8], value: Option<Vec<u8>>) -> Result<()> {
        ensure!(self.writable, "write during a read-only contract query");
        ensure!(!key.is_empty(), "empty contract key");
        let full = self.key(key);
        if let Some(gas) = &mut self.storage_meter {
            let kv = GasConfig::kv();
            match &value {
                Some(bytes) => kv.write(full.len(), bytes.len(), |op| charge_storage(gas, op))?,
                None => charge_storage(gas, kv.delete())?,
            }
        }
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

    // AllBalances has no pagination. Each row costs a host operation
    // and its key and value bytes. The final query charge covers the
    // complete encoded response, including nested calls' shared limit.
    fn all_balances(&mut self, owner: &str) -> Result<Vec<u8>> {
        let prefix = bank::prefix(&bank::address(owner)?)?;
        let end = cosmos_sdk_store::prefix_end(&prefix).context("unbounded bank prefix")?;
        let mut key = prefix.clone();
        let budget = self
            .shared_bytes
            .as_ref()
            .map_or(self.remaining_bytes, |shared| {
                shared.get().min(self.remaining_bytes)
            });
        let mut balances = AllBalances::new(budget)?;
        for _ in 0..self.remaining_calls {
            let Some(row) = self.base.first_in_range("bank", &key, &end, false)? else {
                return Ok(balances.finish());
            };
            self.charge(row.key.len() + row.value.len())?;
            ensure!(
                row.key.starts_with(&prefix) && row.key >= key && row.key < end,
                "invalid bank iterator"
            );
            let denom = &row.key[prefix.len()..];
            ensure!(!denom.is_empty(), "empty bank denomination");
            let amount = bank::stored_amount(&row.value)?;
            balances.push(denom, &amount.to_string())?;
            key = row.key;
            key.push(0);
        }
        bail!("bank query exceeds host operation budget")
    }

    fn stargate_supply(&mut self, denom: &str, vm_limit: u64) -> Result<Vec<u8>> {
        let read = |key: &[u8]| self.base.get("bank", key);
        let value = if let Some(parent) = &mut self.storage_meter {
            cosmos_sdk_wasmd::runtime::subquery(
                parent,
                vm_limit,
                |_, limit| {
                    // The VM allowance is a local safeguard. Only the
                    // parent tracks the SDK transaction's lower bound.
                    let mut child = TransactionGas::new(limit);
                    let result = bank::supply_of(denom, |key| {
                        GasConfig::kv().read(
                            key.len(),
                            || read(key),
                            |op| {
                                child
                                    .consume_store(op)
                                    .map_err(|_| anyhow::anyhow!("local VM query budget exhausted"))
                            },
                        )
                    });
                    (result, child.consumed())
                },
                |gas, amount, label| storage_result(gas.consume(amount, label)),
            )??
        } else {
            bank::supply_of(denom, read)?
        };
        Ok(single_coin(denom.as_bytes(), &value.to_string()))
    }

    #[cfg(test)]
    pub(super) fn query(&mut self, request: &[u8]) -> Result<SystemResult<ContractResult<Binary>>> {
        self.query_with_limit(request, u64::MAX)
    }

    #[allow(
        deprecated,
        reason = "Osmosis v33 supports AllBalances and whitelisted Stargate queries"
    )]
    pub(super) fn query_with_limit(
        &mut self,
        request: &[u8],
        vm_limit: u64,
    ) -> Result<SystemResult<ContractResult<Binary>>> {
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
                single_coin(denom.as_bytes(), &value.to_string())
            }
            QueryRequest::Bank(BankQuery::Supply { denom }) => {
                let value = bank::supply(self.base, &denom)?;
                single_coin(denom.as_bytes(), &value.to_string())
            }
            QueryRequest::Stargate { path, data }
                if path == "/osmosis.poolmanager.v1beta1.Query/Pool" =>
            {
                crate::pools::stargate_pool(&self.changes.overlay(self.base), &data)?
            }
            QueryRequest::Stargate { path, data }
                if path == "/osmosis.poolmanager.v1beta1.Query/EstimateSwapExactAmountIn" =>
            {
                crate::pools::stargate_estimate(
                    &self.changes.overlay(self.base),
                    &data,
                    crate::pools::Kind::ExactIn,
                )?
            }
            QueryRequest::Stargate { path, data }
                if path == "/osmosis.poolmanager.v1beta1.Query/EstimateSwapExactAmountOut" =>
            {
                crate::pools::stargate_estimate(
                    &self.changes.overlay(self.base),
                    &data,
                    crate::pools::Kind::ExactOut,
                )?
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
                self.stargate_supply(&request.denom, vm_limit)?
            }
            QueryRequest::Staking(cosmwasm_std::StakingQuery::Delegation {
                delegator,
                validator,
            }) => self.delegation(&delegator, &validator)?,
            QueryRequest::Staking(cosmwasm_std::StakingQuery::AllDelegations { delegator }) => {
                self.all_delegations(&delegator)?
            }
            QueryRequest::Bank(BankQuery::AllBalances { address: owner }) => {
                self.all_balances(&owner)?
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

#[cfg(test)]
mod tests {
    use super::*;
    use osmosis_state::{Neighbors, Store};

    struct EmptyBank;

    impl Store for EmptyBank {
        fn get(&self, _: &str, _: &[u8]) -> Result<Option<Vec<u8>>> {
            Ok(None)
        }
    }

    impl OrderedStore for EmptyBank {
        fn neighbors(&self, _: &str, _: &[u8]) -> Result<Neighbors> {
            Ok(Neighbors {
                left: None,
                right: None,
            })
        }
    }

    #[test]
    fn all_balances_returns_the_entire_account_within_host_budgets() -> Result<()> {
        const OWNER: &str = "osmo1terperqs85x46axyye3k533894m8ute577tnju";
        let prefix = bank::prefix(&bank::address(OWNER)?)?;
        let request = serde_json::to_vec(&serde_json::json!({
            "bank":{"all_balances":{"address":OWNER}}
        }))?;
        let mut rows = Changes::default();
        let mut read_bytes = 0;
        let mut expected = Vec::new();
        // The account queried by the tracking hook at 79,259,660
        // holds 481 balances. Insert in reverse to check store order.
        for i in (0..481).rev() {
            let denom = format!("u{i:04}");
            let key = [prefix.as_slice(), denom.as_bytes()].concat();
            let amount = (i + 1).to_string();
            read_bytes += key.len() + amount.len();
            rows.set("bank", key, amount.as_bytes().to_vec());
            expected.push(serde_json::json!({"denom":denom,"amount":amount}));
        }
        expected.reverse();
        let state = rows.overlay(&EmptyBank);
        let mut host = Host::new(&state, &[7; 32], false);
        let result = host.query(&request)?;
        let SystemResult::Ok(ContractResult::Ok(data)) = result else {
            bail!("all balances query failed");
        };
        assert_eq!(
            serde_json::from_slice::<serde_json::Value>(&data)?,
            serde_json::json!({"amount":expected})
        );
        assert_eq!(host.remaining_calls, MAX_OPERATIONS - 482);
        assert_eq!(
            host.remaining_bytes,
            MAX_HOST_BYTES - read_bytes - data.len()
        );
        for (calls, bytes) in [(481, MAX_HOST_BYTES), (482, read_bytes + data.len() - 1)] {
            let mut host = Host::new(&state, &[7; 32], false);
            host.remaining_calls = calls;
            host.remaining_bytes = bytes;
            assert!(host.query(&request).is_err());
            assert_eq!(host.changes.iter().count(), 0);
        }
        let shared = std::rc::Rc::new(std::cell::Cell::new(read_bytes + data.len() - 1));
        let mut limited = Host::new(&state, &[7; 32], false);
        limited.shared_bytes = Some(shared);
        assert!(limited.query(&request).is_err());
        assert_eq!(limited.changes.iter().count(), 0);
        Ok(())
    }
}
