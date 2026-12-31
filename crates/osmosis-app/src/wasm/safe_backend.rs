//! Safe CosmWasm execution backend powered by `safe-cosmwasm`.
//!
//! Runs contracts inside `cw-jail`-sandboxed proved `wasm-engine` workers
//! ([`BackendMode::Inside`], default) or proved `wasmc` + `host`
//! ([`BackendMode::TwoProcess`]) with zero `wasmer` or `cosmwasm-vm` dependencies.

use std::cell::Cell;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::Arc;

use anyhow::{Context as _, Result, anyhow, bail, ensure};
use cosmos_sdk_gas::{ChargeError, TransactionGas};
use cosmos_sdk_store::wasmd::{self, StorageRange};
use cosmos_sdk_wasmd::{GAS_MULTIPLIER as MULTIPLIER, runtime};
use cosmwasm_std::{
    Addr, Binary, BlockInfo, ContractInfo, ContractResult, Env, MessageInfo, Timestamp,
    TransactionInfo,
};
use ctypes::Header;
use osmosis_state::{Changes, OrderedStore};
use safe_cosmwasm::{
    AddressAnswer, AddressOp, Answer, BackendMode, Chain, Config, Engine, Entries, Entry, Fault,
    Gas, GasReport, Hash, Job, LastAccess, Order, Outcome, Prices, RunError, StoreError,
};
use sha2::{Digest as _, Sha256};

use super::calls::{CallBudget, ContractRejection, SudoGas, settle};
use super::{HOST, Host, MAX_QUERY_BYTES, address, checksum};

const MAX_QUERY_DEPTH: usize = 4;
const MAX_HOST_BYTES: usize = 64 << 20;
const MAX_REPLY_BYTES: usize = 256 * 1024;
const MAX_MSG_BYTES: usize = 128 * 1024;

fn env_flag(name: &str) -> Result<Option<bool>> {
    match std::env::var(name) {
        Ok(val) => match val.trim().to_ascii_lowercase().as_str() {
            "1" | "true" | "yes" => Ok(Some(true)),
            "0" | "false" | "no" => Ok(Some(false)),
            _ => bail!("invalid boolean value for {name}: {val:?}"),
        },
        Err(std::env::VarError::NotPresent) => Ok(None),
        Err(e) => Err(anyhow!("reading {name}: {e}")),
    }
}

fn env_path(name: &str) -> Result<PathBuf> {
    let val = std::env::var_os(name).with_context(|| format!("missing required env var {name}"))?;
    ensure!(!val.is_empty(), "env var {name} must not be empty");
    Ok(PathBuf::from(val))
}

fn parse_hash_hex(name: &str, text: &str) -> Result<Hash> {
    let bytes = hex::decode(text.trim()).with_context(|| format!("invalid hex in {name}"))?;
    Hash::try_from(bytes).map_err(|_| anyhow!("{name} must be a 32-byte (64-hex-char) SHA-256"))
}

fn binary_with_hash(path_var: &str, hash_var: &str) -> Result<(PathBuf, Hash)> {
    let path = env_path(path_var)?;
    let hash = match std::env::var(hash_var) {
        Ok(text) if !text.trim().is_empty() => parse_hash_hex(hash_var, &text)?,
        Ok(_) | Err(std::env::VarError::NotPresent) => {
            let bytes = std::fs::read(&path)
                .with_context(|| format!("reading binary {} from {path_var}", path.display()))?;
            Sha256::digest(&bytes).into()
        }
        Err(e) => return Err(anyhow!("reading {hash_var}: {e}")),
    };
    Ok((path, hash))
}

fn config_from_env() -> Result<Config> {
    let two_process = env_flag("SAFE_COSMWASM_TWO_PROCESS")?.unwrap_or(false);
    let jail = env_path("SAFE_COSMWASM_JAIL")?;
    let cache = env_path("SAFE_COSMWASM_CACHE_DIR")?;
    let mut config = if two_process {
        let wasmc = binary_with_hash("SAFE_COSMWASM_WASMC", "SAFE_COSMWASM_WASMC_SHA256")?;
        let host = binary_with_hash("SAFE_COSMWASM_HOST", "SAFE_COSMWASM_HOST_SHA256")?;
        Config::new(wasmc, host, jail, cache)
    } else {
        let engine = binary_with_hash("SAFE_COSMWASM_ENGINE", "SAFE_COSMWASM_ENGINE_SHA256")?;
        Config::inside(engine, jail, cache)
    };
    config.backend = if two_process {
        BackendMode::TwoProcess
    } else {
        BackendMode::Inside
    };
    if let Some(seccomp) = env_flag("SAFE_COSMWASM_SECCOMP")? {
        config.seccomp = seccomp;
    }
    config.address_prefix = "osmo".to_owned();
    config.prices = Prices {
        legacy_ed25519_batch: true,
        ..Prices::WASMD
    };
    config.max_pages = 512;
    Ok(config)
}

fn map_fault(err: Fault) -> anyhow::Error {
    anyhow!("safe-cosmwasm engine fault: {err}")
}

fn charge_sdk(meter: &mut TransactionGas, amount: u64, label: &'static str) -> Result<()> {
    match meter.consume(amount, label) {
        Ok(()) => Ok(()),
        Err(ChargeError::OutOfGas { .. }) => Err(super::TransferOutOfGas(None).into()),
        Err(ChargeError::Overflow) => bail!("Wasm storage gas overflow"),
    }
}

fn settle_storage(
    meter: &mut TransactionGas,
    last: Option<&LastAccess>,
    gas: GasReport,
    query_external_gas: u64,
) -> Result<()> {
    if let Some(access) = last {
        let before = access
            .external
            .saturating_sub(query_external_gas)
            .div_ceil(MULTIPLIER);
        if before > 0 {
            charge_sdk(meter, before, "wasm storage")?;
        }
        for &piece in &access.pieces {
            let sdk = piece.div_ceil(MULTIPLIER);
            if sdk > 0 {
                charge_sdk(meter, sdk, "wasm storage")?;
            }
        }
        return Ok(());
    }
    let storage_sdk = gas
        .used_externally
        .saturating_sub(query_external_gas)
        .div_ceil(MULTIPLIER);
    if storage_sdk > 0 {
        charge_sdk(meter, storage_sdk, "wasm storage")?;
    }
    Ok(())
}

struct SafeChain<'a, 'b> {
    host: &'a mut Host<'b>,
    prefix: Vec<u8>,
    query_external_gas: u64,
}

impl SafeChain<'_, '_> {
    fn record_failure(&mut self, err: anyhow::Error) -> String {
        let text = err.to_string();
        if self.host.failed.is_none() {
            self.host.failed = Some(err);
        }
        text
    }
}

impl Chain for SafeChain<'_, '_> {
    fn get(&mut self, keys: &[Vec<u8>]) -> Result<Vec<Option<Vec<u8>>>, Fault> {
        let mut out = Vec::with_capacity(keys.len());
        for key in keys {
            match self.host.raw_get(key) {
                Ok(val) => out.push(val),
                Err(err) => {
                    let msg = self.record_failure(err);
                    return Err(Fault::Client(msg));
                }
            }
        }
        Ok(out)
    }

    fn range(
        &mut self,
        start: Option<&[u8]>,
        end: Option<&[u8]>,
        order: Order,
        limit: u32,
    ) -> Result<Entries, Fault> {
        let reverse = order == Order::Down;
        let mut range = StorageRange::new(&self.prefix, start, end);
        let mut out = Vec::new();
        for _ in 0..limit {
            let s = range.start();
            let Some(e) = range.end() else {
                let msg = self.record_failure(anyhow!("unbounded store prefix"));
                return Err(Fault::Client(msg));
            };
            if s >= e {
                break;
            }
            match self.host.raw_first_in_range(s, e, reverse) {
                Ok(Some(row)) => {
                    if let Err(err) = range
                        .advance(&row.key, reverse)
                        .context("contract iterator escaped its bounds")
                    {
                        let msg = self.record_failure(err);
                        return Err(Fault::Client(msg));
                    }
                    out.push((row.key[self.prefix.len()..].to_vec(), row.value));
                }
                Ok(None) => break,
                Err(err) => {
                    let msg = self.record_failure(err);
                    return Err(Fault::Client(msg));
                }
            }
        }
        Ok(out)
    }

    fn query(
        &mut self,
        request: &[u8],
        gas_left: u64,
        so_far: &safe_cosmwasm::Changes,
    ) -> Result<Answer, Fault> {
        let mut pending = Changes::default();
        for (key, value) in so_far {
            let full = [self.prefix.as_slice(), key.as_slice()].concat();
            match value {
                Some(bytes) => pending.set(wasmd::STORE, full, bytes.clone()),
                None => pending.remove(wasmd::STORE, full),
            }
        }
        let saved = self.host.replace_changes(pending);
        let before = self.host.storage_meter.as_ref().map(|gas| gas.consumed());
        let outcome = self
            .host
            .charge(request.len())
            .and_then(|()| self.host.query_with_limit(request, gas_left));
        self.host.replace_changes(saved);
        match outcome {
            Ok(sys_result) => {
                let encoded = match serde_json::to_vec(&sys_result) {
                    Ok(bytes) => bytes,
                    Err(err) => {
                        let msg = self.record_failure(err.into());
                        return Ok(Answer::Fatal(msg, Gas::default()));
                    }
                };
                let external = match (before, &self.host.storage_meter) {
                    (Some(start), Some(meter)) => {
                        let delta = meter
                            .consumed()
                            .saturating_sub(start)
                            .saturating_mul(MULTIPLIER);
                        self.query_external_gas = self.query_external_gas.saturating_add(delta);
                        delta
                    }
                    _ => 1_000 * MULTIPLIER,
                };
                Ok(Answer::Ok(
                    encoded,
                    Gas {
                        internal: 0,
                        external,
                    },
                ))
            }
            Err(err) => {
                let msg = self.record_failure(err);
                Ok(Answer::Fatal(msg, Gas::default()))
            }
        }
    }

    fn address(&mut self, op: AddressOp, input: &[u8]) -> Result<AddressAnswer, Fault> {
        match op {
            AddressOp::Validate => {
                let (result, gas) = HOST.validate(input);
                let gas = Gas {
                    internal: gas,
                    external: 0,
                };
                Ok(match result {
                    Ok(()) => AddressAnswer::Ok(Vec::new(), gas),
                    Err(msg) => AddressAnswer::Text(msg.into_bytes(), gas),
                })
            }
            AddressOp::Canonicalize => {
                let (result, gas) = HOST.canonicalize(input);
                let gas = Gas {
                    internal: gas,
                    external: 0,
                };
                Ok(match result {
                    Ok(bytes) => AddressAnswer::Ok(bytes, gas),
                    Err(msg) => AddressAnswer::Text(msg.into_bytes(), gas),
                })
            }
            AddressOp::Humanize => {
                let (result, gas) = HOST.humanize(input);
                let gas = Gas {
                    internal: gas,
                    external: 0,
                };
                Ok(match result {
                    Ok(text) => AddressAnswer::Ok(text.into_bytes(), gas),
                    Err(msg) => AddressAnswer::Text(msg.into_bytes(), gas),
                })
            }
        }
    }
}

fn decode_reply<T: serde::de::DeserializeOwned>(reply: &[u8]) -> Result<T> {
    ensure!(
        reply.len() <= MAX_REPLY_BYTES,
        "contract response exceeds {MAX_REPLY_BYTES} bytes"
    );
    serde_json::from_slice(reply).context("decoding contract response")
}

fn apply_prefix(prefix: &[u8], changes: safe_cosmwasm::Changes) -> Changes {
    let mut out = Changes::default();
    for (key, value) in changes {
        let full = [prefix, key.as_slice()].concat();
        match value {
            Some(bytes) => out.set(wasmd::STORE, full, bytes),
            None => out.remove(wasmd::STORE, full),
        }
    }
    out
}

pub(crate) struct Runtime<'a> {
    dir: &'a Path,
    block: BlockInfo,
    engine: Option<Arc<Engine>>,
    stored: BTreeMap<[u8; 32], Hash>,
    budget: CallBudget,
    host_bytes: Rc<Cell<usize>>,
}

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
            engine: None,
            stored: BTreeMap::new(),
            budget: CallBudget::new(),
            host_bytes: Rc::new(Cell::new(MAX_HOST_BYTES)),
        }
    }

    fn ensure_engine(&mut self) -> Result<Arc<Engine>> {
        if let Some(engine) = &self.engine {
            return Ok(Arc::clone(engine));
        }
        let config = config_from_env()?;
        let engine = Arc::new(Engine::open(config).map_err(map_fault)?);
        self.engine = Some(Arc::clone(&engine));
        Ok(engine)
    }

    fn ensure_code(&mut self, engine: &Engine, digest: [u8; 32]) -> Result<Hash> {
        if let Some(hash) = self.stored.get(&digest) {
            return Ok(*hash);
        }
        let code = self.budget.read_code(self.dir, digest)?;
        let stored = engine.store(&code, false).map_err(|err| match err {
            StoreError::Refused(refusal) => {
                anyhow!("safe-cosmwasm refused contract: {} ({})", refusal.text, refusal.reason)
            }
            StoreError::Fault(fault) => map_fault(fault),
        })?;
        self.stored.insert(digest, stored.code);
        Ok(stored.code)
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

    #[allow(clippy::too_many_arguments)]
    fn invoke(
        &mut self,
        store: &dyn OrderedStore,
        contract: &str,
        entry: Entry,
        args: Vec<Vec<u8>>,
        depth: usize,
        index: Option<u32>,
        gas: Option<&mut SudoGas>,
    ) -> Result<(Changes, Vec<u8>)> {
        let writable = !entry.read_only();
        let metered = gas.is_some();
        let limit = self.budget.reserve_call(index, metered)?;
        let addr = address(contract)?;
        let digest = checksum(store, &addr)?;
        let engine = self.ensure_engine()?;
        let code = self.ensure_code(&engine, digest)?;
        let prefix = wasmd::storage_prefix(&addr);
        let prefix_len = u32::try_from(prefix.len())?;

        let vm_limit = gas
            .as_ref()
            .map(|meter| {
                runtime::budget(HOST.version, meter.meter.limit(), meter.meter.consumed())
                    .map_err(|e| anyhow!("Wasm gas conversion: {e:?}"))
            })
            .transpose()?;
        let allowance = vm_limit.map_or(limit, |budget| budget.min(limit));
        let job = Job::new(code, entry, args, allowance, prefix_len);

        let mut host = Host::new(store, &addr, writable);
        host.storage_meter = gas.as_ref().map(|g| g.meter.clone());
        host.time = Some(self.block.time);
        host.height = Some(self.block.height);
        host.shared_bytes = Some(Rc::clone(&self.host_bytes));
        let mut nested = |state: &dyn OrderedStore, target: &str, msg: &[u8]| {
            ensure!(depth < MAX_QUERY_DEPTH, "smart query depth exceeded");
            self.query_at_depth(state, index, target, msg, depth + 1)
        };
        host.smart = Some(&mut nested);

        let mut chain = SafeChain {
            host: &mut host,
            prefix: prefix.clone(),
            query_external_gas: 0,
        };
        let run_outcome = engine.run(&job, &mut chain).map_err(map_fault);
        let query_external_gas = chain.query_external_gas;
        let Host {
            failed,
            mut storage_meter,
            unmetered_query,
            ..
        } = host;

        let outcome = run_outcome.with_context(|| format!("calling {contract}"))?;
        let (report, last_access, result) = match outcome {
            Outcome::Ok {
                reply,
                changes,
                gas: report,
                ..
            } => (
                report,
                None,
                Ok((apply_prefix(&prefix, changes), reply)),
            ),
            Outcome::Failed {
                error,
                last,
                gas: report,
                ..
            } => {
                let err = match error {
                    RunError::OutOfGas => anyhow!("contract out of gas"),
                    RunError::Aborted(msg) => {
                        anyhow!("contract aborted: {}", String::from_utf8_lossy(&msg))
                    }
                    RunError::Trap => anyhow!("contract trapped"),
                    RunError::Refused(why) => anyhow!("contract refused: {why}"),
                    RunError::StackFull => anyhow!("contract call stack full"),
                    RunError::NoSuchEntry => anyhow!("contract missing entry point"),
                    RunError::Chain(why) => anyhow!("contract chain error: {why}"),
                };
                (report, last, Err(err))
            }
        };

        self.budget.finish_call(
            limit,
            limit - allowance + report.remaining,
            report.used_internally,
        )?;

        let mut final_result = (|| {
            if let Some(error) = failed {
                if error.is::<super::TransferOutOfGas>()
                    && let (Some(meter), Some(budget)) = (&mut storage_meter, vm_limit)
                {
                    let _ = settle_storage(meter, last_access.as_ref(), report, query_external_gas);
                    settle(meter, budget, report.used_internally, 0)?;
                }
                return Err(error);
            }
            if let (Some(meter), Some(budget)) = (&mut storage_meter, vm_limit) {
                match &result {
                    Ok((_, reply)) => {
                        settle_storage(meter, None, report, query_external_gas)?;
                        settle(
                            meter,
                            budget,
                            report.used_internally,
                            u64::try_from(reply.len())?,
                        )?;
                    }
                    Err(_) if report.remaining == 0 && allowance == budget => {
                        settle_storage(meter, last_access.as_ref(), report, query_external_gas)?;
                        settle(meter, budget, report.used_internally, 0)?;
                    }
                    Err(_) => {}
                }
            }
            result
        })();

        if let (Some(output), Some(meter)) = (gas, storage_meter) {
            output.meter = meter;
            output.complete &= !unmetered_query;
            if let Err(err) = &mut final_result
                && let Some(exhausted) = err.downcast_mut::<super::TransferOutOfGas>()
            {
                exhausted.0 = output.total();
            }
        }
        final_result.with_context(|| format!("calling {contract}"))
    }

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
        let env = serde_json::to_vec(&self.env(contract, index))?;
        let (_, raw) = self.invoke(
            store,
            contract,
            Entry::Query,
            vec![env, msg.to_vec()],
            depth,
            index,
            None,
        )?;
        decode_reply(&raw)
    }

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
        let env = serde_json::to_vec(&self.env(contract, Some(index)))?;
        let (_, raw) = self.invoke(
            store,
            contract,
            Entry::Query,
            vec![env, msg.to_vec()],
            0,
            Some(index),
            Some(gas),
        )?;
        let result: ContractResult<Binary> = decode_reply(&raw)?;
        match result {
            ContractResult::Ok(data) => {
                serde_json::from_slice::<serde_json::Value>(&data)?;
                Ok(data.to_vec())
            }
            ContractResult::Err(reason) => bail!("contract query failed: {reason}"),
        }
    }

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
            (1..=MAX_MSG_BYTES).contains(&msg.len()),
            "invalid contract message length"
        );
        let env = serde_json::to_vec(&self.env(contract, Some(index)))?;
        let (entry, args) = match info {
            Some(info) => {
                let info = serde_json::to_vec(&info)?;
                (Entry::Execute, vec![env, info, msg.to_vec()])
            }
            None => (Entry::Sudo, vec![env, msg.to_vec()]),
        };
        let (changes, raw) = self.invoke(store, contract, entry, args, 0, Some(index), gas)?;
        Ok((changes, decode_reply(&raw)?))
    }

    pub(crate) fn reply(
        &mut self,
        store: &impl OrderedStore,
        index: u32,
        contract: &str,
        msg: &cosmwasm_std::Reply,
    ) -> Result<(Changes, super::WireResponse)> {
        ensure!(msg.payload.len() <= MAX_MSG_BYTES, "reply payload too large");
        let env = serde_json::to_vec(&self.env(contract, Some(index)))?;
        let msg = serde_json::to_vec(msg)?;
        let (changes, raw) = self.invoke(
            store,
            contract,
            Entry::Reply,
            vec![env, msg],
            0,
            Some(index),
            None,
        )?;
        let result: ContractResult<super::WireResponse> = decode_reply(&raw)?;
        Ok((changes, ContractRejection::response("reply", result)?))
    }
}
