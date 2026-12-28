//! Per-block Wasm instances. Only compiled code is shared. Each call
//! borrows a fresh overlay and returns the writes it produced.

use std::collections::BTreeMap;
use std::path::Path;

use anyhow::{Context as _, Result, anyhow, bail, ensure};
use cosmwasm_std::{
    Addr, BlockInfo, ContractInfo, ContractResult, Env, MessageInfo, Response, Timestamp,
    TransactionInfo,
};
use cosmwasm_vm::{call_execute, call_query, call_sudo};
use ctypes::Header;
use osmosis_state::{Changes, OrderedStore};
use wasmer::{Engine, Module};

use super::{ContractInstance, Host, MAX_QUERY_BYTES, address, checksum, load, run};

const MAX_CODES: usize = 8;
const MAX_CALLS: usize = 32;
const MAX_HOST_BYTES: usize = 64 << 20;

pub(crate) struct Runtime<'a> {
    dir: &'a Path,
    block: BlockInfo,
    code: BTreeMap<[u8; 32], (Module, Engine)>,
    calls: usize,
    host_bytes: usize,
}

impl<'a> Runtime<'a> {
    pub(crate) fn new(dir: &'a Path, header: &Header) -> Result<Self> {
        Ok(Self {
            dir,
            block: BlockInfo {
                height: u64::try_from(header.height)?,
                time: Timestamp::from_nanos(u64::try_from(header.time.unix_nanos())?),
                chain_id: header.chain_id.clone(),
            },
            code: BTreeMap::new(),
            calls: MAX_CALLS,
            host_bytes: MAX_HOST_BYTES,
        })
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
        store: &impl OrderedStore,
        contract: &str,
        writable: bool,
        call: impl FnOnce(&mut ContractInstance) -> Result<T> + Send,
    ) -> Result<(Changes, T)> {
        self.calls = self
            .calls
            .checked_sub(1)
            .context("block exceeds VM call limit")?;
        let addr = address(contract)?;
        let digest = checksum(store, &addr)?;
        let compiled = match self.code.get(&digest) {
            Some(compiled) => compiled.clone(),
            None => {
                ensure!(
                    self.code.len() < MAX_CODES,
                    "too many distinct contract codes"
                );
                let compiled = load(self.dir, digest)?;
                self.code.insert(digest, compiled.clone());
                compiled
            }
        };
        let mut host = Host::new(store, &addr, writable);
        let result =
            run(&mut host, compiled, call).with_context(|| format!("calling {contract}"))?;
        self.host_bytes = self
            .host_bytes
            .checked_sub(host.bytes_used())
            .context("block exceeds VM host byte limit")?;
        Ok((host.changes, result))
    }

    // EndBlock has no transaction counter.
    pub(crate) fn query(
        &mut self,
        store: &impl OrderedStore,
        index: Option<u32>,
        contract: &str,
        msg: &[u8],
    ) -> Result<Vec<u8>> {
        ensure!(
            (1..=MAX_QUERY_BYTES).contains(&msg.len()),
            "invalid contract query size"
        );
        let env = self.env(contract, index);
        let (_, response) = self.invoke(store, contract, false, |instance| {
            match call_query(instance, &env, msg).map_err(|e| anyhow!("VM query: {e}"))? {
                ContractResult::Ok(data) => Ok(data.to_vec()),
                ContractResult::Err(msg) => bail!("contract query failed: {msg}"),
            }
        })?;
        Ok(response)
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
    ) -> Result<(Changes, Response)> {
        let (changes, result) = self.dispatch_result(store, index, contract, info, msg)?;
        match result {
            ContractResult::Ok(response) => Ok((changes, response)),
            ContractResult::Err(msg) => bail!("contract execution failed: {msg}"),
        }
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
    ) -> Result<(Changes, ContractResult<Response>)> {
        ensure!(
            (1..=128 * 1024).contains(&msg.len()),
            "invalid contract message length"
        );
        let env = self.env(contract, Some(index));
        self.invoke(store, contract, true, |instance| {
            match info {
                Some(info) => call_execute(instance, &env, &info, msg),
                None => call_sudo(instance, &env, msg),
            }
            .map_err(|e| anyhow!("contract VM: {e}"))
        })
    }

    /// Deliver a successful submessage result to the contract that issued
    /// it, with a fresh host over the post-send overlay.
    pub(crate) fn reply(
        &mut self,
        store: &impl OrderedStore,
        index: u32,
        contract: &str,
        msg: &cosmwasm_std::Reply,
    ) -> Result<(Changes, Response)> {
        ensure!(msg.payload.len() <= 128 * 1024, "reply payload too large");
        let env = self.env(contract, Some(index));
        self.invoke(
            store,
            contract,
            true,
            |instance| match cosmwasm_vm::call_reply(instance, &env, msg)
                .map_err(|e| anyhow!("VM reply: {e}"))?
            {
                ContractResult::Ok(response) => Ok(response),
                ContractResult::Err(msg) => bail!("contract reply failed: {msg}"),
            },
        )
    }
}
