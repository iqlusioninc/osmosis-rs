//! Per-block Wasm instances. Only compiled code is shared. Each call
//! borrows a fresh overlay and returns the writes it produced.

use std::cell::Cell;
use std::collections::BTreeMap;
use std::path::Path;
use std::rc::Rc;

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

// Each nested query suspends a VM and its worker until the answer
// arrives. Limit live instances independently of the cumulative budget.
const MAX_QUERY_DEPTH: usize = 4;
const MAX_CODES: usize = 8;
const MAX_BLOCK_CALLS: usize = 128;
const MAX_TX_CALLS: usize = 32;
// Preserve the previous worst case of 32 full VM executions per block.
// This is a local replay bound, separate from SDK transaction gas.
const BLOCK_GAS: u64 = 32 * super::VM_GAS;
const MAX_HOST_BYTES: usize = 64 << 20;

struct CallBudget {
    remaining: usize,
    // EndBlock queries share the None entry. At most one new entry per call.
    by_tx: BTreeMap<Option<u32>, usize>,
    gas: u64,
}

impl CallBudget {
    fn new() -> Self {
        Self {
            remaining: MAX_BLOCK_CALLS,
            by_tx: BTreeMap::new(),
            gas: BLOCK_GAS,
        }
    }

    fn reserve(&mut self, index: Option<u32>) -> Result<u64> {
        ensure!(self.gas > 0, "block exceeds VM gas limit");
        self.remaining = self
            .remaining
            .checked_sub(1)
            .context("block exceeds VM call limit")?;
        let calls = self.by_tx.entry(index).or_insert(MAX_TX_CALLS);
        *calls = calls
            .checked_sub(1)
            .context("transaction exceeds VM call limit")?;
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

pub(crate) struct Runtime<'a> {
    dir: &'a Path,
    block: BlockInfo,
    code: BTreeMap<[u8; 32], (Module, Engine)>,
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
            code: BTreeMap::new(),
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
        writable: bool,
        index: Option<u32>,
        depth: usize,
        call: impl FnOnce(&mut ContractInstance) -> Result<T> + Send,
    ) -> Result<(Changes, T)> {
        let limit = self.budget.reserve(index)?;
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
        host.time = Some(self.block.time);
        host.shared_bytes = Some(Rc::clone(&self.host_bytes));
        let mut nested = |state: &dyn OrderedStore, target: &str, msg: &[u8]| {
            ensure!(depth < MAX_QUERY_DEPTH, "smart query depth exceeded");
            self.query_at_depth(state, index, target, msg, depth + 1)
        };
        host.smart = Some(&mut nested);
        // A VM error stops replay. A contract-level rejection is still a
        // completed call and must pay for the work it actually performed.
        let (result, left) = run(&mut host, compiled, limit, |instance| {
            let result = call(instance)?;
            Ok((result, instance.get_gas_left()))
        })
        .with_context(|| format!("calling {contract}"))?;
        let changes = host.changes;
        self.budget.refund(limit, left)?;
        Ok((changes, result))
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
        ensure!(
            (1..=MAX_QUERY_BYTES).contains(&msg.len()),
            "invalid contract query size"
        );
        let env = self.env(contract, index);
        let (_, response) =
            self.invoke(
                store,
                contract,
                false,
                index,
                depth,
                |instance| match call_query(instance, &env, msg)
                    .map_err(|e| anyhow!("VM query: {e}"))?
                {
                    ContractResult::Ok(data) => Ok(data.to_vec()),
                    ContractResult::Err(msg) => bail!("contract query failed: {msg}"),
                },
            )?;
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
        self.invoke(store, contract, true, Some(index), 0, |instance| {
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
            Some(index),
            0,
            |instance| match cosmwasm_vm::call_reply(instance, &env, msg)
                .map_err(|e| anyhow!("VM reply: {e}"))?
            {
                ContractResult::Ok(response) => Ok(response),
                ContractResult::Err(msg) => bail!("contract reply failed: {msg}"),
            },
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::wasm::VM_GAS;

    #[test]
    fn cheap_calls_share_block_gas_but_have_separate_transaction_limits() -> Result<()> {
        let mut budget = CallBudget::new();
        for index in [Some(0), Some(1), Some(2), None] {
            for _ in 0..MAX_TX_CALLS {
                let limit = budget.reserve(index)?;
                assert_eq!(limit, VM_GAS);
                budget.refund(limit, limit - 1)?;
            }
        }
        assert_eq!(budget.gas, BLOCK_GAS - 128);
        assert!(budget.reserve(Some(3)).is_err());
        assert_eq!(budget.by_tx.len(), 4);
        Ok(())
    }

    #[test]
    fn interleaving_cannot_reset_transaction_limits() -> Result<()> {
        let mut budget = CallBudget::new();
        for _ in 0..MAX_TX_CALLS {
            for index in [Some(3), None] {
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
