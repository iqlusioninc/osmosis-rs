//! A bounded view of one contract's storage. All VM requests are handled
//! on the caller's thread, which owns the borrowed block state.

mod bank_query;
mod custom_query;
#[cfg(any(test, all(feature = "wasm", not(feature = "safe-wasm"))))]
mod scan;
mod staking;

#[cfg(any(test, all(feature = "wasm", not(feature = "safe-wasm"))))]
use scan::Cursor;

use anyhow::{Context as _, Result, bail, ensure};
use celestia_proto::cosmos::bank::v1beta1::QuerySupplyOfRequest;
use cosmos_sdk_gas::{ChargeError, GasConfig, StoreCharge, TransactionGas};
use cosmos_sdk_store::wasmd;
use cosmwasm_std::{BankQuery, Binary, ContractResult, QueryRequest, SystemResult, WasmQuery};
use osmosis_state::{Changes, OrderedStore};

use crate::{bank, codec};

const SUPPLY_OF: &str = "/cosmos.bank.v1beta1.Query/SupplyOf";
const MAX_OPERATIONS: usize = 32_768;
const MAX_HOST_BYTES: usize = 32 << 20;

// A transfer can run out of SDK gas before, during or after sudo. Keep
// this separate from VM traps, missing proofs and local replay limits.
// A host failure gets its final total only after the VM has settled.
#[derive(Debug)]
pub(crate) struct TransferOutOfGas(pub(crate) Option<u64>);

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
        Err(ChargeError::OutOfGas { .. }) => Err(TransferOutOfGas(None).into()),
        Err(ChargeError::Overflow) => bail!("contract storage charge overflow"),
    }
}

type SmartQuery<'a> = dyn FnMut(&dyn OrderedStore, &str, &[u8]) -> Result<Vec<u8>> + 'a;

pub(super) struct Host<'a> {
    pub(super) storage_meter: Option<TransactionGas>,
    pub(super) unmetered_query: bool,
    pub(super) height: Option<u64>,
    pub(super) time: Option<cosmwasm_std::Timestamp>,
    pub(super) smart: Option<&'a mut SmartQuery<'a>>,
    pub(super) shared_bytes: Option<std::rc::Rc<std::cell::Cell<usize>>>,
    base: &'a dyn OrderedStore,
    prefix: Vec<u8>,
    #[cfg(any(test, all(feature = "wasm", not(feature = "safe-wasm"))))]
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
            unmetered_query: false,
            height: None,
            time: None,
            smart: None,
            shared_bytes: None,
            prefix: wasmd::storage_prefix(contract),
            #[cfg(any(test, all(feature = "wasm", not(feature = "safe-wasm"))))]
            cursors: Vec::new(),
            remaining_calls: MAX_OPERATIONS,
            remaining_bytes: MAX_HOST_BYTES,
            failed: None,
            changes: Changes::default(),
            writable,
        }
    }

    pub(super) fn charge(&mut self, bytes: usize) -> Result<()> {
        self.reserve(1, bytes)
    }

    fn reserve(&mut self, calls: usize, bytes: usize) -> Result<()> {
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
            .checked_sub(calls)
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

    #[cfg(feature = "safe-wasm")]
    pub(super) fn raw_get(&self, key: &[u8]) -> Result<Option<Vec<u8>>> {
        self.base.get(wasmd::STORE, &self.key(key))
    }

    #[cfg(feature = "safe-wasm")]
    pub(super) fn raw_first_in_range(
        &self,
        start: &[u8],
        end: &[u8],
        reverse: bool,
    ) -> Result<Option<osmosis_state::Leaf>> {
        self.base.first_in_range(wasmd::STORE, start, end, reverse)
    }

    #[cfg(feature = "safe-wasm")]
    pub(super) fn replace_changes(&mut self, changes: Changes) -> Changes {
        std::mem::replace(&mut self.changes, changes)
    }

    #[cfg_attr(feature = "safe-wasm", allow(dead_code))]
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

    #[cfg_attr(feature = "safe-wasm", allow(dead_code))]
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
        // Keep the original custom object, including repeated fields.
        let query: QueryRequest<&serde_json::value::RawValue> = serde_json::from_slice(request)?;
        // Keep the lower bound for unpriced queries. Later metered
        // queries must never restore a partial total.
        self.unmetered_query |= match &query {
            QueryRequest::Bank(
                BankQuery::Balance { .. }
                | BankQuery::Supply { .. }
                | BankQuery::AllBalances { .. },
            ) => false,
            QueryRequest::Stargate { path, .. } => path != SUPPLY_OF,
            QueryRequest::Custom(_) => false,
            _ => true,
        };
        let data = match query {
            QueryRequest::Custom(raw) => return self.custom_query(raw.get().as_bytes(), vm_limit),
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
                let address = bank::address(&owner)?;
                self.bank_coin(&denom, vm_limit, |read| {
                    bank::balance_of(&address, &denom, read)
                })?
            }
            QueryRequest::Bank(BankQuery::Supply { denom }) => {
                self.bank_coin(&denom, vm_limit, |read| bank::native_supply(&denom, read))?
            }
            QueryRequest::Stargate { path, data }
                if path == "/osmosis.poolmanager.v1beta1.Query/TotalPoolLiquidity"
                    || path == "/osmosis.gamm.v1beta1.Query/TotalPoolLiquidity" =>
            {
                crate::pools::stargate_liquidity(
                    &self.changes.overlay(self.base),
                    &data,
                    path == "/osmosis.gamm.v1beta1.Query/TotalPoolLiquidity",
                )?
            }
            QueryRequest::Stargate { path, data }
                if path == "/osmosis.poolmanager.v1beta1.Query/Pool" =>
            {
                crate::pools::stargate_pool(&self.changes.overlay(self.base), &data)?
            }
            QueryRequest::Stargate { path, data }
                if path == "/osmosis.poolmanager.v1beta1.Query/EstimateSwapExactAmountIn"
                    || path == "/osmosis.poolmanager.v1beta1.Query/EstimateSwapExactAmountOut" =>
            {
                let kind = if path.ends_with("AmountIn") {
                    crate::pools::Kind::ExactIn
                } else {
                    crate::pools::Kind::ExactOut
                };
                let state = self.changes.overlay(self.base);
                crate::pools::stargate_estimate(&state, &data, kind, |contract, msg| {
                    let query = self.smart.as_mut().context("smart query outside runtime")?;
                    query(&state, contract, msg)
                })?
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
            QueryRequest::Stargate { path, data } if path == SUPPLY_OF => {
                ensure!(data.len() <= 131, "oversized SupplyOf request");
                let request: QuerySupplyOfRequest = codec::decode(&data)?;
                self.bank_coin(&request.denom, vm_limit, |read| {
                    bank::supply_of(&request.denom, read)
                })?
            }
            QueryRequest::Staking(cosmwasm_std::StakingQuery::Delegation {
                delegator,
                validator,
            }) => self.delegation(&delegator, &validator)?,
            QueryRequest::Staking(cosmwasm_std::StakingQuery::AllDelegations { delegator }) => {
                self.all_delegations(&delegator)?
            }
            QueryRequest::Bank(BankQuery::AllBalances { address: owner }) => {
                self.all_balances(&owner, vm_limit)?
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
    fn native_supply_charges_only_the_total_in_the_current_overlay() -> Result<()> {
        let query = br#"{"bank":{"supply":{"denom":"utest"}}}"#;
        for (raw, total, gas) in [(None, "0", 1018), (Some("103"), "103", 1027)] {
            let mut pending = Changes::default();
            pending.set("bank", b"\x58utest".to_vec(), b"-3".to_vec());
            if let Some(value) = raw {
                pending.set("bank", b"\x00utest".to_vec(), value.as_bytes().to_vec());
            }
            let state = pending.overlay(&EmptyBank);
            let mut host = Host::new(&state, &[5; 32], true);
            host.storage_meter = Some(TransactionGas::new(gas));
            let SystemResult::Ok(ContractResult::Ok(reply)) = host.query(query)? else {
                bail!("expected native supply")
            };
            assert_eq!(
                serde_json::from_slice::<serde_json::Value>(&reply)?["amount"]["amount"],
                total
            );
            assert_eq!(
                host.storage_meter.as_ref().context("meter")?.consumed(),
                gas
            );
            assert!(!host.unmetered_query);
            assert!(host.query(query).is_err_and(|e| e.is::<TransferOutOfGas>()));
        }
        Ok(())
    }

    #[test]
    fn all_balances_charges_for_a_legacy_first_row_and_a_final_advance() -> Result<()> {
        use bech32::{ToBase32 as _, Variant};
        // Compare the two address sizes with the native Go bank keeper.
        for (size, gas) in [(20, 519), (32, 663)] {
            let owner = vec![7; size];
            let address = bech32::encode("osmo", owner.to_base32(), Variant::Bech32)?;
            let request = serde_json::to_vec(
                &serde_json::json!({"bank":{"all_balances":{"address":address}}}),
            )?;
            let mut rows = Changes::default();
            let prefix = bank::prefix(&owner)?;
            for (denom, value) in [
                (&b"utest"[..], &b"7"[..]),
                (b"uabc", b"\x0a\x04uabc\x12\x0241"),
                (b"uzzzz", b"100000"),
            ] {
                rows.set("bank", [prefix.as_slice(), denom].concat(), value.to_vec());
            }
            let state = rows.overlay(&EmptyBank);
            let mut host = Host::new(&state, &[5; 32], true);
            host.storage_meter = Some(TransactionGas::new(gas));
            let SystemResult::Ok(ContractResult::Ok(reply)) = host.query(&request)? else {
                bail!("missing balances")
            };
            let result: serde_json::Value = serde_json::from_slice(&reply)?;
            assert_eq!(result["amount"][0]["amount"], "41");
            assert_eq!(
                host.storage_meter.as_ref().context("meter")?.consumed(),
                gas
            );
            assert!(!host.unmetered_query);

            host.storage_meter = Some(TransactionGas::new(gas - 1));
            assert!(
                host.query(&request)
                    .is_err_and(|e| e.is::<TransferOutOfGas>())
            );
            assert_eq!(
                host.storage_meter.as_ref().context("meter")?.consumed(),
                gas
            );

            let mut empty = Host::new(&EmptyBank, &[5; 32], true);
            empty.storage_meter = Some(TransactionGas::new(30));
            empty.query(&request)?;
            assert_eq!(
                empty.storage_meter.as_ref().context("meter")?.consumed(),
                30
            );
            assert!(!empty.unmetered_query);
        }
        Ok(())
    }

    #[test]
    fn all_balances_local_gas_failure_keeps_the_parent_meter() -> Result<()> {
        let state = Changes::default();
        let store = state.overlay(&EmptyBank);
        let mut host = Host::new(&store, &[4; 32], true);
        host.storage_meter = Some(TransactionGas::new(100));
        let request=br#"{"bank":{"all_balances":{"address":"osmo1terperqs85x46axyye3k533894m8ute577tnju"}}}"#;
        let err = host
            .query_with_limit(request, 29 * cosmos_sdk_wasmd::GAS_MULTIPLIER)
            .err()
            .context("child gas")?;
        assert!(!err.is::<TransferOutOfGas>());
        assert!(err.to_string().contains("local VM query budget"));
        assert_eq!(host.storage_meter.as_ref().context("meter")?.consumed(), 30);
        Ok(())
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
