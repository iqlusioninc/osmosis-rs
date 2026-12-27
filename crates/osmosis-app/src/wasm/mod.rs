//! Contract execution and local queries against authenticated Osmosis state.
//! The VM reads only checksum-matched code. Limits are client safeguards,
//! not a simulation of the SDK's transaction gas meter.

mod bridge;
mod calls;
mod host;
pub(crate) use calls::Runtime;

use std::fs::File;
use std::io::Read as _;
use std::path::Path;
use std::sync::mpsc::channel;
use std::thread;

use anyhow::{Context as _, Result, anyhow, bail, ensure};
use cosmwasm_std::{Addr, BlockInfo, ContractInfo, ContractResult, Env, Timestamp};
use cosmwasm_vm::internals::{compile_module, instance_from_module};
use cosmwasm_vm::{Backend, Instance, Size, call_query};
use osmosis_state::{Local, OrderedStore, Store};
use prost::Message;
use sha2::{Digest as _, Sha256};
use wasmer::{Engine, Module};

use crate::replay::balances::address;
use bridge::{Api, Bridge, Finished, Request};
use host::Host;

const MAX_CODE_BYTES: u64 = 8 << 20;
const MEMORY_LIMIT: Size = Size::mebi(32);
const VM_GAS: u64 = 140_000_000_000;
const MAX_QUERY_BYTES: usize = 64 << 10;

type ContractInstance = Instance<Api, Bridge, Bridge>;

#[derive(Clone, Message)]
struct Contract {
    #[prost(uint64, tag = "1")]
    code_id: u64,
}

#[derive(Clone, Message)]
struct Code {
    #[prost(bytes, tag = "1")]
    checksum: Vec<u8>,
}

#[derive(Clone, Message)]
struct History {
    #[prost(message, optional, tag = "1")]
    header: Option<ctypes::proto::types::Header>,
}

fn block_info(store: &impl Store, height: i64) -> Result<BlockInfo> {
    let key = [&[0x50][..], &height.to_be_bytes()].concat();
    let info = store
        .get("staking", &key)?
        .context("missing historical block context")?;
    let raw = History::decode(info.as_slice())?
        .header
        .context("missing historical header")?;
    ensure!(
        raw.height == height && raw.chain_id == "osmosis-1",
        "wrong contract query height or chain"
    );
    let time =
        ctypes::Time::from_proto(raw.time.as_ref()).map_err(|e| anyhow!("historical time: {e}"))?;
    Ok(BlockInfo {
        height: u64::try_from(height)?,
        time: Timestamp::from_nanos(u64::try_from(time.unix_nanos())?),
        chain_id: raw.chain_id,
    })
}

fn checksum(store: &impl Store, addr: &[u8]) -> Result<[u8; 32]> {
    let contract = store
        .get("wasm", &[&[2][..], addr].concat())?
        .context("contract not found")?;
    let id = Contract::decode(contract.as_slice())?.code_id;
    ensure!(id > 0, "missing contract code ID");
    let raw = store
        .get("wasm", &[&[1][..], &id.to_be_bytes()].concat())?
        .context("missing contract code record")?;
    let code = Code::decode(raw.as_slice())?;
    code.checksum
        .try_into()
        .map_err(|_| anyhow!("invalid code checksum"))
}

fn load(dir: &Path, digest: [u8; 32]) -> Result<(Module, Engine)> {
    let path = dir.join("wasm").join(hex::encode(digest));
    ensure!(path.symlink_metadata()?.is_file(), "invalid Wasm code file");
    let mut code = Vec::new();
    File::open(&path)?
        .take(MAX_CODE_BYTES + 1)
        .read_to_end(&mut code)?;
    ensure!(
        code.len() as u64 <= MAX_CODE_BYTES,
        "contract exceeds local code size limit"
    );
    ensure!(
        <[u8; 32]>::from(Sha256::digest(&code)) == digest,
        "contract checksum mismatch"
    );
    compile_module(&code, Some(MEMORY_LIMIT)).map_err(|err| anyhow!("compiling Wasm code: {err}"))
}

fn run<T: Send>(
    host: &mut Host<'_>,
    compiled: (Module, Engine),
    call: impl FnOnce(&mut ContractInstance) -> Result<T> + Send,
) -> Result<T> {
    let (send, receive) = channel();
    let result = thread::scope(|scope| -> Result<T> {
        let worker = thread::Builder::new()
            .name("osmosis-wasm".into())
            .stack_size(8 << 20)
            .spawn_scoped(scope, move || -> Result<T> {
                let _done = Finished(send.clone());
                let backend = Backend {
                    api: Api,
                    storage: Bridge(send.clone()),
                    querier: Bridge(send),
                };
                let (module, engine) = compiled;
                let mut instance = instance_from_module(
                    wasmer::Store::new(engine),
                    &module,
                    backend,
                    VM_GAS,
                    None,
                )
                .map_err(|err| anyhow!("instantiating Wasm code: {err}"))?;
                call(&mut instance)
            })?;
        while let Ok(Request::Access(access)) = receive.recv() {
            access(host);
        }
        worker
            .join()
            .map_err(|_| anyhow!("contract VM worker panicked"))?
    });
    if let Some(error) = host.failed.take() {
        return Err(error);
    }
    result
}

fn query_at(
    store: &impl OrderedStore,
    dir: &Path,
    height: i64,
    contract: &str,
    msg: &[u8],
) -> Result<Vec<u8>> {
    ensure!(
        (1..=MAX_QUERY_BYTES).contains(&msg.len()),
        "invalid query length"
    );
    let _: serde_json::Value = serde_json::from_slice(msg).context("expected a JSON query")?;
    let addr = address(contract)?;
    let env = Env {
        block: block_info(store, height)?,
        transaction: None,
        contract: ContractInfo {
            address: Addr::unchecked(contract),
        },
    };
    let compiled = load(dir, checksum(store, &addr)?)?;
    let mut host = Host::new(store, &addr, false);
    run(&mut host, compiled, |instance| {
        match call_query(instance, &env, msg).map_err(|err| anyhow!("contract VM: {err}"))? {
            ContractResult::Ok(data) => Ok(data.to_vec()),
            ContractResult::Err(msg) => bail!("contract query failed: {msg}"),
        }
    })
}

/// Run a read-only CosmWasm smart query. Supply the restored database's
/// directory, which also holds the code referenced by the latest state.
pub fn smart_query(store: &Local, dir: &Path, contract: &str, msg: &[u8]) -> Result<Vec<u8>> {
    query_at(store, dir, store.commit_id()?.version, contract, msg)
}

#[cfg(test)]
mod tests;
