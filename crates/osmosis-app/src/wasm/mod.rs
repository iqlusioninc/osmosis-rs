//! Contract execution and local queries against authenticated Osmosis state.
//! The VM reads only checksum-matched code. Limits are client safeguards,
//! not a simulation of the SDK's transaction gas meter.

#[cfg(all(feature = "wasm", not(feature = "safe-wasm")))]
mod bridge;
mod calls;
mod host;
#[cfg(feature = "safe-wasm")]
mod safe_backend;
pub(crate) use calls::{ContractRejection, SudoGas};
#[cfg(all(feature = "wasm", not(feature = "safe-wasm")))]
pub(crate) use calls::Runtime;
#[cfg(feature = "safe-wasm")]
pub(crate) use safe_backend::Runtime;

pub(crate) type RawCustom = Box<serde_json::value::RawValue>;
pub(crate) type WireResponse = cosmwasm_std::Response<RawCustom>;

use cosmos_sdk_store::wasmd;
use cosmos_sdk_wasmd::{AddressApi, Verifier};
use std::path::Path;
#[cfg(all(feature = "wasm", not(feature = "safe-wasm")))]
use std::sync::mpsc::channel;
#[cfg(all(feature = "wasm", not(feature = "safe-wasm")))]
use std::thread;

use anyhow::{Context as _, Result, anyhow, ensure};
use cosmwasm_std::{BlockInfo, Timestamp};
#[cfg(all(feature = "wasm", not(feature = "safe-wasm")))]
use cosmwasm_vm::internals::instance_from_module;
#[cfg(all(feature = "wasm", not(feature = "safe-wasm")))]
use cosmwasm_vm::{Backend, Instance, Size};
use osmosis_state::{Local, OrderedStore, Store};
use prost::Message;
#[cfg(all(feature = "wasm", not(feature = "safe-wasm")))]
use wasmer::{Engine, Module};

use crate::bank::address;
#[cfg(all(feature = "wasm", not(feature = "safe-wasm")))]
use bridge::{Api, Bridge, Finished, Request};
use host::Host;
pub(crate) use host::TransferOutOfGas;

pub(super) const HOST: AddressApi<'static> = AddressApi {
    prefix: "osmo",
    version: crate::MODULES.wasmd.expect("v33 requires wasmd"),
    verifier: Verifier::Osmosis,
};

const MAX_CODE_BYTES: usize = 8 << 20;
#[cfg(all(feature = "wasm", not(feature = "safe-wasm")))]
const MEMORY_LIMIT: Size = Size::mebi(32);
const VM_GAS: u64 = 140_000_000_000;
const MAX_QUERY_BYTES: usize = 64 << 10;

#[cfg(all(feature = "wasm", not(feature = "safe-wasm")))]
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
    let key = cosmos_sdk_store::staking::historical_info(crate::SDK_VERSION.store_layout(), height);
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

pub(crate) fn contract_code_id(store: &(impl Store + ?Sized), addr: &[u8]) -> Result<u64> {
    let contract = store
        .get(wasmd::STORE, &wasmd::contract_key(addr))?
        .context("contract not found")?;
    let id = Contract::decode(contract.as_slice())?.code_id;
    ensure!(id > 0, "missing contract code ID");
    Ok(id)
}

fn checksum(store: &(impl Store + ?Sized), addr: &[u8]) -> Result<[u8; 32]> {
    let id = contract_code_id(store, addr)?;
    let raw = store
        .get(wasmd::STORE, &wasmd::code_key(id))?
        .context("missing contract code record")?;
    let code = Code::decode(raw.as_slice())?;
    code.checksum
        .try_into()
        .map_err(|_| anyhow!("invalid code checksum"))
}

#[cfg(all(feature = "wasm", not(feature = "safe-wasm")))]
fn run<T: Send>(
    host: &mut Host<'_>,
    compiled: (Module, Engine),
    gas_limit: u64,
    call: impl FnOnce(&mut ContractInstance) -> Result<T> + Send,
) -> Result<T> {
    let (send, receive) = channel();
    thread::scope(|scope| -> Result<T> {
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
                    gas_limit,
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
    })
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
    Runtime::at_block(dir, block_info(store, height)?).query(store, None, contract, msg)
}

/// Run a read-only CosmWasm smart query. Supply the restored database's
/// directory, which also holds the code referenced by the latest state.
pub fn smart_query(store: &Local, dir: &Path, contract: &str, msg: &[u8]) -> Result<Vec<u8>> {
    query_at(store, dir, store.commit_id()?.version, contract, msg)
}

#[cfg(test)]
mod tests;
