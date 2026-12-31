//! Per-block Wasm instances. Only compiled code is shared. Each call
//! borrows a fresh overlay and returns the writes it produced.

#[cfg(all(feature = "wasm", not(feature = "safe-wasm")))]
use std::cell::Cell;
use std::collections::BTreeMap;
use std::path::Path;
#[cfg(all(feature = "wasm", not(feature = "safe-wasm")))]
use std::rc::Rc;

use anyhow::{Context as _, Result, bail, ensure};
#[cfg(all(feature = "wasm", not(feature = "safe-wasm")))]
use anyhow::anyhow;
use cosmos_sdk_wasmd::runtime;
#[cfg(all(feature = "wasm", not(feature = "safe-wasm")))]
use cosmos_sdk_wasmd::ModuleCache;
use cosmwasm_std::{ContractResult, Response};
#[cfg(all(feature = "wasm", not(feature = "safe-wasm")))]
use cosmwasm_std::{
    Addr, Binary, BlockInfo, ContractInfo, Env, MessageInfo, Timestamp, TransactionInfo,
};
#[cfg(all(feature = "wasm", not(feature = "safe-wasm")))]
use cosmwasm_vm::call_query;
#[cfg(all(feature = "wasm", not(feature = "safe-wasm")))]
use cosmwasm_vm::internals::compile_module;
#[cfg(all(feature = "wasm", not(feature = "safe-wasm")))]
use ctypes::Header;
#[cfg(all(feature = "wasm", not(feature = "safe-wasm")))]
use osmosis_state::{Changes, OrderedStore};
#[cfg(all(feature = "wasm", not(feature = "safe-wasm")))]
use wasmer::{Engine, Module};

#[cfg(all(feature = "wasm", not(feature = "safe-wasm")))]
use super::{ContractInstance, Host, MAX_QUERY_BYTES, address, checksum, run};
use cosmos_sdk_gas::TransactionGas;

// Each nested query suspends a VM and its worker until the answer
// arrives. Limit live instances independently of the cumulative budget.
#[cfg(all(feature = "wasm", not(feature = "safe-wasm")))]
const MAX_QUERY_DEPTH: usize = 4;
#[cfg(all(feature = "wasm", not(feature = "safe-wasm")))]
const MAX_RESIDENT_CODES: usize = 8;
const MAX_COMPILATIONS: usize = 32;
const MAX_COMPILE_BYTES: usize = 64 << 20;
const MAX_BLOCK_CALLS: usize = 256;
const MAX_TX_CALLS: usize = 64;
const MAX_END_BLOCK_CALLS: usize = 32;
// Preserve the previous worst case of 32 full VM executions per block.
// This is a local replay bound, separate from SDK transaction gas.
const BLOCK_GAS: u64 = 32 * super::VM_GAS;
#[cfg(all(feature = "wasm", not(feature = "safe-wasm")))]
const MAX_HOST_BYTES: usize = 64 << 20;

/// A completed call that returned an explicit contract error. Host
/// failures, VM traps and local replay limits never produce this marker.
#[derive(Debug)]
pub(crate) struct ContractRejection {
    entry: &'static str,
    reason: String,
}

impl std::fmt::Display for ContractRejection {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "contract {} failed: {}", self.entry, self.reason)
    }
}

impl std::error::Error for ContractRejection {}

impl ContractRejection {
    /// A direct execute error retains its deterministic marker. The
    /// dispatcher wraps a failure from the reply entry point first.
    pub(crate) fn reply_text(&self) -> Option<String> {
        use cosmos_sdk_wasmd::{errors, submessage::ReplyError};
        let error = match self.entry {
            "execution" => {
                ReplyError::Deterministic(errors::log(errors::EXECUTE_FAILED, &self.reason)?)
            }
            "reply" => ReplyError::Redacted {
                codespace: errors::CODESPACE,
                code: errors::EXECUTE_FAILED,
            },
            _ => return None,
        };
        Some(error.into_text())
    }

    pub(crate) fn response(
        entry: &'static str,
        result: ContractResult<super::WireResponse>,
    ) -> Result<super::WireResponse> {
        match result {
            ContractResult::Ok(response) => Ok(response),
            // wasmd treats an empty error with no success payload as
            // an invalid VM response. It cannot prove a contract failure.
            ContractResult::Err(reason) if reason.is_empty() => {
                bail!("missing contract {entry} response")
            }
            ContractResult::Err(reason) => Err(Self { entry, reason }.into()),
        }
    }
}

pub(super) struct CallBudget {
    remaining: usize,
    compilations: usize,
    code_bytes: usize,
    // EndBlock queries share the None entry. At most one new entry per call.
    by_tx: BTreeMap<Option<u32>, usize>,
    gas: u64,
}

impl CallBudget {
    pub(super) fn new() -> Self {
        Self {
            remaining: MAX_BLOCK_CALLS,
            compilations: MAX_COMPILATIONS,
            code_bytes: MAX_COMPILE_BYTES,
            by_tx: BTreeMap::new(),
            gas: BLOCK_GAS,
        }
    }

    // Reloads after eviction count too. Bound the read by the remaining
    // byte budget before allocating the input buffer.
    pub(super) fn read_code(&mut self, dir: &Path, digest: [u8; 32]) -> Result<Vec<u8>> {
        self.compilations = self
            .compilations
            .checked_sub(1)
            .context("block exceeds VM compilation limit")?;
        let limit = self.code_bytes.min(super::MAX_CODE_BYTES);
        let code = osmosis_state::read_contract(dir, &digest, limit)?;
        self.code_bytes = self
            .code_bytes
            .checked_sub(code.len())
            .context("block exceeds VM bytecode limit")?;
        Ok(code)
    }

    #[cfg(all(feature = "wasm", not(feature = "safe-wasm")))]
    fn compile(&mut self, dir: &Path, digest: [u8; 32]) -> Result<(Module, Engine)> {
        let code = self.read_code(dir, digest)?;
        compile_module(&code, Some(super::MEMORY_LIMIT))
            .map_err(|err| anyhow!("compiling Wasm code: {err}"))
    }

    // Metered host callbacks report their SDK costs to the VM. Give
    // them a second reservation from the same block budget. The sum
    // bounds execution up front, including nested calls. A completed
    // instance must still fit the original internal gas limit.
    pub(super) fn reserve_call(&mut self, index: Option<u32>, metered: bool) -> Result<u64> {
        let base = self.reserve(index)?;
        let extra = if metered {
            self.gas.min(super::VM_GAS)
        } else {
            0
        };
        self.gas -= extra;
        Ok(base + extra)
    }

    pub(super) fn finish_call(&mut self, reserved: u64, unused: u64, internal: u64) -> Result<()> {
        ensure!(
            internal <= super::VM_GAS,
            "call exceeds local VM instruction budget"
        );
        self.refund(reserved, unused)
    }

    fn reserve(&mut self, index: Option<u32>) -> Result<u64> {
        ensure!(self.gas > 0, "block exceeds VM gas limit");
        ensure!(self.remaining > 0, "block exceeds VM call limit");
        let per_tx = if index.is_some() {
            MAX_TX_CALLS
        } else {
            MAX_END_BLOCK_CALLS
        };
        let calls = self.by_tx.entry(index).or_insert(per_tx);
        *calls = calls.checked_sub(1).with_context(|| match index {
            Some(i) => format!("transaction {i} exceeds VM call limit"),
            None => "EndBlock exceeds VM call limit".to_owned(),
        })?;
        self.remaining -= 1;
        let limit = self.gas.min(super::VM_GAS);
        self.gas -= limit;
        Ok(limit)
    }

    fn refund(&mut self, limit: u64, left: u64) -> Result<()> {
        ensure!(left <= limit, "invalid VM gas remainder");
        self.gas = self.gas.checked_add(left).context("VM gas overflow")?;
        Ok(())
    }
}

#[cfg(all(feature = "wasm", not(feature = "safe-wasm")))]
pub(crate) struct Runtime<'a> {
    dir: &'a Path,
    block: BlockInfo,
    code: ModuleCache<[u8; 32], (Module, Engine), MAX_RESIDENT_CODES>,
    budget: CallBudget,
    host_bytes: Rc<Cell<usize>>,
}

/// SDK gas carried through one VM call. A partial meter can still
/// detect exhaustion, but it cannot attest to the final amount.
pub(crate) struct SudoGas {
    pub(crate) meter: TransactionGas,
    pub(crate) complete: bool,
}

impl SudoGas {
    pub(crate) fn new(meter: TransactionGas) -> Self {
        Self {
            meter,
            complete: true,
        }
    }

    pub(super) fn total(&self) -> Option<u64> {
        self.complete.then(|| self.meter.consumed())
    }

    // wasmd charges raw attributes before normalizing them or adding
    // the contract address. These charges also apply without reply events.
    pub(super) fn charge_events<T>(&mut self, response: &Response<T>) -> Result<()> {
        fn fields(attrs: &[cosmwasm_std::Attribute]) -> impl Iterator<Item = (&str, &str)> {
            attrs.iter().map(|a| (a.key.as_str(), a.value.as_str()))
        }

        let cost = cosmos_sdk_wasmd::events::event_costs(
            fields(&response.attributes),
            response
                .events
                .iter()
                .map(|event| (event.ty.as_str(), fields(&event.attributes))),
        );
        match self.meter.consume(cost, "Custom contract event attributes") {
            Ok(()) => Ok(()),
            Err(cosmos_sdk_gas::ChargeError::OutOfGas { .. }) => {
                Err(super::TransferOutOfGas(self.total()).into())
            }
            Err(cosmos_sdk_gas::ChargeError::Overflow) => bail!("Wasm event gas overflow"),
        }
    }
}

#[cfg(all(feature = "wasm", not(feature = "safe-wasm")))]
enum Access<'a> {
    Query(usize, Option<&'a mut SudoGas>),
    Write(Option<&'a mut SudoGas>),
}

// The keeper charges VM instructions and deserialization after host
// calls. External gas is already charged by the storage and query adapters.
pub(super) fn settle(
    meter: &mut TransactionGas,
    vm_limit: u64,
    internal: u64,
    response_bytes: u64,
) -> Result<()> {
    let total = runtime::response_gas(vm_limit, internal, response_bytes);
    let usage = runtime::charge(total.unwrap_or(internal), meter.remaining());
    match meter.consume(usage.sdk_gas, runtime::CONTRACT) {
        Ok(()) if !usage.at_limit => (),
        Ok(()) | Err(cosmos_sdk_gas::ChargeError::OutOfGas { .. }) => {
            return Err(super::TransferOutOfGas(None).into());
        }
        Err(cosmos_sdk_gas::ChargeError::Overflow) => bail!("Wasm runtime gas overflow"),
    }
    ensure!(
        total.is_some(),
        "insufficient VM gas to decode the response"
    );
    Ok(())
}

#[cfg(all(feature = "wasm", not(feature = "safe-wasm")))]
impl<'a> Runtime<'a> {
    pub(crate) fn new(dir: &'a Path, header: &Header) -> Result<Self> {
        Ok(Self::at_block(
            dir,
            BlockInfo {
                height: u64::try_from(header.height)?,
                time: Timestamp::from_nanos(u64::try_from(header.time.unix_nanos())?),
                chain_id: header.chain_id.clone(),
            },
        ))
    }

    pub(super) fn at_block(dir: &'a Path, block: BlockInfo) -> Self {
        Self {
            dir,
            block,
            code: ModuleCache::default(),
            budget: CallBudget::new(),
            host_bytes: Rc::new(Cell::new(MAX_HOST_BYTES)),
        }
    }

    fn env(&self, contract: &str, index: Option<u32>) -> Env {
        Env {
            block: self.block.clone(),
            transaction: index.map(|index| TransactionInfo { index }),
            contract: ContractInfo {
                address: Addr::unchecked(contract),
            },
        }
    }

    fn invoke<T: Send>(
        &mut self,
        store: &dyn OrderedStore,
        contract: &str,
        access: Access<'_>,
        index: Option<u32>,
        call: impl FnOnce(&mut ContractInstance) -> Result<(T, u64)> + Send,
    ) -> Result<(Changes, T)> {
        let metered = matches!(&access, Access::Write(Some(_)) | Access::Query(_, Some(_)));
        let limit = self.budget.reserve_call(index, metered)?;
        let addr = address(contract)?;
        let digest = checksum(store, &addr)?;
        let compiled = self
            .code
            .get_or_load(digest, || self.budget.compile(self.dir, digest))?
            .context("all compiled modules are in use")?;
        let (writable, depth, meter) = match access {
            Access::Query(depth, meter) => (false, depth, meter),
            Access::Write(meter) => (true, 0, meter),
        };
        let mut host = Host::new(store, &addr, writable);
        // Reserve local VM capacity independently of the SDK meter.
        let vm_limit = meter
            .as_ref()
            .map(|gas| {
                runtime::budget(
                    super::HOST.version,
                    gas.meter.limit(),
                    gas.meter.consumed(),
                )
                .map_err(|e| anyhow!("Wasm gas conversion: {e:?}"))
            })
            .transpose()?;
        host.storage_meter = meter.as_ref().map(|gas| gas.meter.clone());
        host.time = Some(self.block.time);
        host.height = Some(self.block.height);
        host.shared_bytes = Some(Rc::clone(&self.host_bytes));
        let mut nested = |state: &dyn OrderedStore, target: &str, msg: &[u8]| {
            ensure!(depth < MAX_QUERY_DEPTH, "smart query depth exceeded");
            self.query_at_depth(state, index, target, msg, depth + 1)
        };
        host.smart = Some(&mut nested);
        // A VM error stops replay. A contract-level rejection is still a
        // completed call and must pay for the work it actually performed.
        // A local reservation can be larger or smaller than the SDK budget.
        // Only exhaustion of the latter can establish transaction failure.
        let allowance = vm_limit.map_or(limit, |budget| budget.min(limit));
        let (result, report) = run(
            &mut host,
            compiled.as_ref().clone(),
            allowance,
            |instance| {
                let result = call(instance);
                Ok((result, instance.create_gas_report()))
            },
        )
        .with_context(|| format!("calling {contract}"))?;
        // The call and all nested queries have released this module.
        drop(compiled);
        let Host {
            failed,
            changes,
            mut storage_meter,
            unmetered_query,
            ..
        } = host;
        self.budget.finish_call(
            limit,
            limit - allowance + report.remaining,
            report.used_internally,
        )?;
        let mut outcome = (|| {
            if let Some(error) = failed {
                if error.is::<super::TransferOutOfGas>()
                    && let (Some(meter), Some(budget)) = (&mut storage_meter, vm_limit)
                {
                    settle(meter, budget, report.used_internally, 0)?;
                }
                return Err(error);
            }
            if result.is_err()
                && report.remaining == 0
                && let (Some(meter), Some(budget)) = (&mut storage_meter, vm_limit)
                && allowance == budget
            {
                // consumeRuntimeGas runs before wasmd inspects the VM error.
                // Both the instruction counter and a callback can exhaust
                // the allowance. Only the gas report covers both paths.
                settle(meter, budget, report.used_internally, 0)?;
            }
            let (value, bytes) = result?;
            if let (Some(meter), Some(budget)) = (&mut storage_meter, vm_limit) {
                settle(meter, budget, report.used_internally, bytes)?;
            }
            Ok((changes, value))
        })();
        if let (Some(output), Some(gas)) = (meter, storage_meter) {
            output.meter = gas;
            output.complete &= !unmetered_query;
            // The keeper consumes the final VM charge even on a host
            // failure. Preserve the full overrun for the ABCI receipt.
            if let Err(err) = &mut outcome
                && let Some(exhausted) = err.downcast_mut::<super::TransferOutOfGas>()
            {
                exhausted.0 = output.total();
            }
        }
        outcome.with_context(|| format!("calling {contract}"))
    }

    // EndBlock has no transaction counter.
    pub(crate) fn query(
        &mut self,
        store: &impl OrderedStore,
        index: Option<u32>,
        contract: &str,
        msg: &[u8],
    ) -> Result<Vec<u8>> {
        self.query_at_depth(store, index, contract, msg, 0)
    }

    fn query_at_depth(
        &mut self,
        store: &dyn OrderedStore,
        index: Option<u32>,
        contract: &str,
        msg: &[u8],
        depth: usize,
    ) -> Result<Vec<u8>> {
        match self.run_query(store, index, contract, msg, depth)? {
            ContractResult::Ok(data) => Ok(data.to_vec()),
            ContractResult::Err(reason) => Err(anyhow!("contract query failed: {reason}"))
                .with_context(|| format!("calling {contract}")),
        }
    }

    /// Preserve the contract's response for pool quotes. A VM or host
    /// error still leaves through the outer Result.
    pub(crate) fn query_result(
        &mut self,
        store: &impl OrderedStore,
        index: u32,
        contract: &str,
        msg: &[u8],
    ) -> Result<ContractResult<Binary>> {
        self.run_query(store, Some(index), contract, msg, 0)
    }

    fn run_query(
        &mut self,
        store: &dyn OrderedStore,
        index: Option<u32>,
        contract: &str,
        msg: &[u8],
        depth: usize,
    ) -> Result<ContractResult<Binary>> {
        ensure!(
            (1..=MAX_QUERY_BYTES).contains(&msg.len()),
            "invalid contract query size"
        );
        let env = self.env(contract, index);
        let (_, response) = self.invoke(
            store,
            contract,
            Access::Query(depth, None),
            index,
            |instance| {
                let result =
                    call_query(instance, &env, msg).map_err(|e| anyhow!("VM query: {e}"))?;
                Ok((result, 0))
            },
        )?;
        Ok(response)
    }

    /// Keep the read-only VM boundary and the same decode limit as
    /// call_query. The SDK charges the original JSON envelope, including
    /// base64 overhead, before the pool module decodes the result.
    pub(crate) fn metered_query(
        &mut self,
        store: &impl OrderedStore,
        index: u32,
        contract: &str,
        msg: &[u8],
        gas: &mut SudoGas,
    ) -> Result<Vec<u8>> {
        ensure!(
            (1..=MAX_QUERY_BYTES).contains(&msg.len()),
            "invalid contract query size"
        );
        let env = cosmwasm_vm::to_vec(&self.env(contract, Some(index)))?;
        let (_, result) = self.invoke(
            store,
            contract,
            Access::Query(0, Some(gas)),
            Some(index),
            |instance| {
                let raw = cosmwasm_vm::call_query_raw(instance, &env, msg)?;
                let result: ContractResult<Binary> = cosmwasm_vm::from_slice(&raw, 256 * 1024)?;
                Ok((result, u64::try_from(raw.len())?))
            },
        )?;
        match result {
            ContractResult::Ok(data) => {
                serde_json::from_slice::<serde_json::Value>(&data)?;
                Ok(data.to_vec())
            }
            ContractResult::Err(reason) => bail!("contract query failed: {reason}"),
        }
    }

    /// The pool module uses sudo after transferring the swap input.
    /// Ordinary messages always carry a sender and their attached funds.
    pub(crate) fn dispatch(
        &mut self,
        store: &impl OrderedStore,
        index: u32,
        contract: &str,
        info: Option<MessageInfo>,
        msg: &[u8],
    ) -> Result<(Changes, super::WireResponse)> {
        let (changes, result) = self.dispatch_result(store, index, contract, info, msg)?;
        Ok((changes, ContractRejection::response("execution", result)?))
    }

    pub(crate) fn metered_execute(
        &mut self,
        store: &impl OrderedStore,
        index: u32,
        contract: &str,
        info: MessageInfo,
        msg: &[u8],
        gas: &mut SudoGas,
    ) -> Result<(Changes, super::WireResponse)> {
        let (writes, result) =
            self.dispatch_inner(store, index, contract, Some(info), msg, Some(gas))?;
        let response = ContractRejection::response("execution", result)?;
        gas.charge_events(&response)?;
        Ok((writes, response))
    }

    /// Keep the contract's explicit rejection separate from host errors,
    /// traps and replay limits. Only the former can prove a failed swap.
    pub(crate) fn dispatch_result(
        &mut self,
        store: &impl OrderedStore,
        index: u32,
        contract: &str,
        info: Option<MessageInfo>,
        msg: &[u8],
    ) -> Result<(Changes, ContractResult<super::WireResponse>)> {
        self.dispatch_inner(store, index, contract, info, msg, None)
    }

    pub(crate) fn rate_limit(
        &mut self,
        store: &impl OrderedStore,
        index: u32,
        contract: &str,
        msg: &[u8],
        gas: Option<&mut SudoGas>,
    ) -> Result<(Changes, super::WireResponse)> {
        let (writes, result) = match gas {
            Some(gas) => self.metered_sudo(store, index, contract, msg, gas)?,
            None => self.dispatch_result(store, index, contract, None, msg)?,
        };
        Ok((writes, ContractRejection::response("execution", result)?))
    }

    pub(crate) fn metered_sudo(
        &mut self,
        store: &impl OrderedStore,
        index: u32,
        contract: &str,
        msg: &[u8],
        gas: &mut SudoGas,
    ) -> Result<(Changes, ContractResult<super::WireResponse>)> {
        let (writes, result) = self.dispatch_inner(store, index, contract, None, msg, Some(gas))?;
        if let ContractResult::Ok(response) = &result {
            gas.charge_events(response)?;
        }
        Ok((writes, result))
    }

    fn dispatch_inner(
        &mut self,
        store: &impl OrderedStore,
        index: u32,
        contract: &str,
        info: Option<MessageInfo>,
        msg: &[u8],
        gas: Option<&mut SudoGas>,
    ) -> Result<(Changes, ContractResult<super::WireResponse>)> {
        ensure!(
            (1..=128 * 1024).contains(&msg.len()),
            "invalid contract message length"
        );
        let env = self.env(contract, Some(index));
        let metered = gas.is_some();
        self.invoke(
            store,
            contract,
            Access::Write(gas),
            Some(index),
            |instance| {
                // wasmd passes through the exact custom JSON. Decode the
                // same 256 KiB wire result used by the typed VM calls.
                let env = cosmwasm_vm::to_vec(&env)?;
                let raw = match info {
                    Some(info) => {
                        let info = cosmwasm_vm::to_vec(&info)?;
                        cosmwasm_vm::call_execute_raw(instance, &env, &info, msg)
                    }
                    None => cosmwasm_vm::call_sudo_raw(instance, &env, msg),
                };
                if metered {
                    let raw = raw?;
                    let value = cosmwasm_vm::from_slice(&raw, 256 * 1024)?;
                    Ok((value, u64::try_from(raw.len())?))
                } else {
                    raw.and_then(|raw| cosmwasm_vm::from_slice(&raw, 256 * 1024))
                        .map(|value| (value, 0))
                        .map_err(|e| anyhow!("contract VM: {e}"))
                }
            },
        )
    }

    /// Deliver a successful submessage result to the contract that issued
    /// it, with a fresh host over the post-send overlay.
    pub(crate) fn reply(
        &mut self,
        store: &impl OrderedStore,
        index: u32,
        contract: &str,
        msg: &cosmwasm_std::Reply,
    ) -> Result<(Changes, super::WireResponse)> {
        ensure!(msg.payload.len() <= 128 * 1024, "reply payload too large");
        let env = self.env(contract, Some(index));
        let (changes, result) = self.invoke(
            store,
            contract,
            Access::Write(None),
            Some(index),
            |instance| {
                let env = cosmwasm_vm::to_vec(&env)?;
                let msg = cosmwasm_vm::to_vec(msg)?;
                cosmwasm_vm::call_reply_raw(instance, &env, &msg)
                    .and_then(|raw| cosmwasm_vm::from_slice(&raw, 256 * 1024))
                    .map(|result| (result, 0))
                    .map_err(|e| anyhow!("VM reply: {e}"))
            },
        )?;
        Ok((changes, ContractRejection::response("reply", result)?))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::wasm::VM_GAS;

    #[cfg(all(feature = "wasm", not(feature = "safe-wasm")))]
    #[test]
    fn reloading_a_module_must_fit_the_remaining_byte_budget() -> Result<()> {
        use sha2::{Digest as _, Sha256};
        let temp = tempfile::tempdir()?;
        let dir = temp.path().join("wasm");
        std::fs::create_dir(&dir)?;
        let code = wat::parse_str(include_str!("../../tests/fixtures/abi.wat"))?;
        let digest: [u8; 32] = Sha256::digest(&code).into();
        std::fs::write(dir.join(hex::encode(digest)), &code)?;
        let mut budget = CallBudget::new();
        budget.code_bytes = code.len() * 2 - 1;
        budget.compile(temp.path(), digest)?;
        assert_eq!(budget.code_bytes, code.len() - 1);
        let error = budget
            .compile(temp.path(), digest)
            .err()
            .context("loaded oversized code")?;
        assert!(error.to_string().contains("file size"));
        Ok(())
    }
    #[test]
    fn cheap_calls_share_block_gas_but_have_separate_transaction_limits() -> Result<()> {
        let mut budget = CallBudget::new();
        for index in (0..7).map(Some).chain([None]) {
            for _ in 0..32 {
                let limit = budget.reserve(index)?;
                assert_eq!(limit, VM_GAS);
                budget.refund(limit, limit - 1)?;
            }
        }
        assert_eq!(budget.gas, BLOCK_GAS - 256);
        assert!(budget.reserve(Some(7)).is_err());
        assert_eq!(budget.by_tx.len(), 8);
        Ok(())
    }

    #[test]
    fn metered_calls_reserve_host_gas_from_the_same_block_budget() -> Result<()> {
        let mut budget = CallBudget::new();
        let limit = budget.reserve_call(Some(0), true)?;
        assert_eq!(limit, 2 * VM_GAS);
        assert_eq!(budget.gas, BLOCK_GAS - 2 * VM_GAS);
        budget.finish_call(limit, VM_GAS - 1, VM_GAS)?;
        assert_eq!(budget.gas, BLOCK_GAS - VM_GAS - 1);
        let regular = budget.reserve_call(Some(0), false)?;
        assert_eq!(regular, VM_GAS);
        let nested = budget.reserve_call(Some(1), true)?;
        assert!(budget.finish_call(nested, 0, VM_GAS + 1).is_err());
        assert_eq!(budget.gas, BLOCK_GAS - 4 * VM_GAS - 1);
        budget.gas = VM_GAS + 1;
        assert_eq!(budget.reserve_call(Some(2), true)?, VM_GAS + 1);
        assert_eq!(budget.gas, 0);
        assert!(budget.reserve_call(Some(3), true).is_err());
        Ok(())
    }

    #[test]
    fn one_transaction_is_limited_to_64_calls() -> Result<()> {
        let mut budget = CallBudget::new();
        for _ in 0..64 {
            let limit = budget.reserve(Some(0))?;
            budget.refund(limit, limit - 1)?;
        }
        assert!(budget.reserve(Some(0)).is_err());
        assert_eq!(budget.remaining, MAX_BLOCK_CALLS - 64);
        assert_eq!(budget.gas, BLOCK_GAS - 64);
        Ok(())
    }

    #[test]
    fn interleaving_cannot_reset_transaction_limits() -> Result<()> {
        let mut budget = CallBudget::new();
        for _ in 0..MAX_END_BLOCK_CALLS {
            for index in [Some(3), None, Some(3)] {
                let limit = budget.reserve(index)?;
                budget.refund(limit, limit)?;
            }
        }
        assert!(budget.reserve(Some(3)).is_err());
        assert!(budget.reserve(None).is_err());
        Ok(())
    }

    #[test]
    fn the_last_call_can_only_spend_the_remaining_gas() -> Result<()> {
        let mut budget = CallBudget::new();
        for index in 0..32 {
            assert_eq!(budget.reserve(Some(index))?, VM_GAS);
        }
        assert_eq!(budget.gas, 0);
        budget.refund(VM_GAS, 7)?;
        assert_eq!(budget.reserve(Some(32))?, 7);
        assert!(budget.refund(7, 8).is_err());
        assert!(budget.reserve(None).is_err());
        Ok(())
    }
}

#[cfg(test)]
mod settlement {
    use super::*;
    use cosmos_sdk_wasmd::GAS_MULTIPLIER as M;

    #[test]
    fn raw_contract_event_fees_can_exhaust_the_remaining_transaction_budget() -> Result<()> {
        use cosmwasm_std::Event;

        // One free byte allowance covers both the main and custom fields.
        let response: Response = Response::new()
            .add_attribute("a", "b".repeat(99))
            .add_event(Event::new("swap").add_attribute("x", "é"));
        let mut exact = SudoGas::new(TransactionGas::new(47));
        exact.charge_events(&response)?;
        assert_eq!(exact.meter.consumed(), 47);
        let mut short = SudoGas::new(TransactionGas::new(46));
        assert!(
            short
                .charge_events(&response)
                .is_err_and(|e| e.is::<super::super::TransferOutOfGas>())
        );
        Ok(())
    }

    #[test]
    fn response_gas_follows_internal_usage_and_respects_exact_exhaustion() -> Result<()> {
        let mut meter = TransactionGas::new(10);
        assert_eq!(meter.consume(4, "storage"), Ok(()));
        settle(&mut meter, 10 * M, 2 * M - 1, 3)?;
        assert_eq!(meter.consumed(), 8);

        let mut meter = TransactionGas::new(10);
        assert_eq!(meter.consume(6, "storage"), Ok(()));
        assert!(
            settle(&mut meter, 10 * M, 2 * M - 1, 3)
                .is_err_and(|e| e.is::<super::super::TransferOutOfGas>())
        );
        assert_eq!(meter.consumed(), 10);
        Ok(())
    }

    #[test]
    fn a_storage_failure_still_pays_the_internal_runtime_charge() {
        // The retained 79,270,125 VM report. The keeper truncates the
        // fractional SDK unit after settling the host writes.
        let mut meter = TransactionGas::new(176_171);
        assert_eq!(meter.consume(138_609, "setup"), Ok(()));
        assert!(meter.consume(41_340, "WritePerByte").is_err());
        assert!(
            settle(&mut meter, 54_889 * M, 193_573_295, 0)
                .is_err_and(|e| e.is::<super::super::TransferOutOfGas>())
        );
        assert_eq!(meter.consumed(), 181_331);
    }

    #[test]
    fn insufficient_deserialization_budget_does_not_prove_transaction_exhaustion() {
        let mut meter = TransactionGas::new(10);
        let result = settle(&mut meter, 10 * M, 5 * M + 1, 5);
        assert!(result.is_err_and(|e| !e.is::<super::super::TransferOutOfGas>()));
        assert_eq!(meter.consumed(), 5);
    }
}
