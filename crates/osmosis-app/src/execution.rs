//! Native ABCI execution for the four-validator Osmosis v33 local testnet.

#[cfg(test)]
mod tests;

use anyhow::{Context as _, Result, ensure};
use ctypes::proto::abci::{ExecTxResult, ResponseCheckTx, ResponseFinalizeBlock};
use ctypes::proto::types::ConsensusParams;
use ctypes::{Block, Header, Time, ValidatorSet};
use osmosis_state::{Changes, Local, Store};
use prost::Message;

use crate::{clock, replay::localnet};

/// Chain ID used by the loopback testnet.
pub const CHAIN_ID: &str = "osmosis-rs-local-1";

/// The first block on the local testnet, following the Go application's seed.
pub const INITIAL_HEIGHT: i64 = 2;

// x/consensus uses this collections item key in Cosmos SDK v0.50.
const CONSENSUS_PARAMS: &[u8] = b"Consensus";

/// A v33 application initialized from the Go testnet's committed seed state.
///
/// Supports direct native bank sends, delegations that preserve voting power,
/// and tokenfactory creation, supply, metadata, and admin changes. The `wasm`
/// feature also enables metered exact-input swaps in native concentrated pools.
pub struct Osmosis {
    state: Local,
    pending: Option<Pending>,
}

struct Pending {
    height: i64,
    parent_hash: Vec<u8>,
    app_hash: [u8; 32],
    changes: Changes,
}

impl Osmosis {
    /// Open an imported testnet state or resume an existing testnet application.
    pub fn new(state: Local, chain_id: String) -> Result<Self> {
        ensure!(
            chain_id == CHAIN_ID,
            "expected localnet chain ID {CHAIN_ID}"
        );
        let id = state.commit_id()?;
        ensure!(id.version >= INITIAL_HEIGHT - 1, "missing Go seed state");
        clock::last_block_time(&state)?;
        Ok(Self {
            state,
            pending: None,
        })
    }

    /// Latest committed application height and hash.
    pub fn last_block(&self) -> Result<(i64, Vec<u8>)> {
        let id = self.state.commit_id()?;
        Ok((id.version, id.hash.to_vec()))
    }

    /// Authenticate and dry-run a fixture transaction against committed state.
    pub fn check_tx(&self, tx: &[u8]) -> Result<ResponseCheckTx> {
        let (seconds, nanos) = clock::last_block_time(&self.state)?;
        let header = self.next_header(Time::from_unix(seconds, nanos))?;
        match localnet::validate_txs(&self.state, header, &[tx])? {
            localnet::Checks::Accepted(mut checks) => {
                checks.pop().context("missing transaction check")
            }
            localnet::Checks::Rejected(error) => Ok(ResponseCheckTx {
                code: 1,
                log: format!("{error:#}"),
                ..ResponseCheckTx::default()
            }),
        }
    }

    /// Dry-run a proposal's transactions in order with a shared scratch cache.
    ///
    /// This localnet also conservatively counts each transaction's full gas
    /// request against the block gas limit.
    /// Returns false for an invalid proposal and propagates application errors.
    pub fn validate_proposal(&self, height: i64, time: Time, txs: &[Vec<u8>]) -> Result<bool> {
        let header = self.next_header(time)?;
        let (seconds, nanos) = clock::last_block_time(&self.state)?;
        if height != header.height
            || time.unix_nanos() <= Time::from_unix(seconds, nanos).unix_nanos()
        {
            return Ok(false);
        }
        let localnet::Checks::Accepted(checks) = localnet::validate_txs(&self.state, header, txs)?
        else {
            return Ok(false);
        };
        let params = self.consensus_params()?;
        ensure!(params.block.is_some(), "missing block parameters");
        Ok(check_block_gas(&params, checks.iter().map(|check| check.gas_wanted)).is_ok())
    }

    /// Execute a block supplied by consensus and compute its application hash.
    /// The two validator sets are supplied from the local consensus state.
    pub fn finalize_block(
        &mut self,
        block: &Block,
        previous: &ValidatorSet,
        current: &ValidatorSet,
    ) -> Result<ResponseFinalizeBlock> {
        ensure!(
            self.pending.is_none(),
            "a finalized block is already pending"
        );
        let parent = self.next_header(block.header.time)?;
        ensure!(
            parent.chain_id == block.header.chain_id,
            "wrong block chain ID"
        );
        ensure!(
            parent.height == block.header.height,
            "nonconsecutive block height"
        );
        ensure!(
            parent.app_hash == block.header.app_hash,
            "block has a different parent"
        );

        let (changes, tx_results) = localnet::execute(&self.state, block, previous, current)?;
        let consensus_params = self.consensus_params()?;
        check_finalized_gas(&consensus_params, &tx_results)?;
        let app_hash = self
            .state
            .prepare(parent.height, &parent.app_hash, &changes)?
            .hash()?;
        self.pending = Some(Pending {
            height: parent.height,
            parent_hash: parent.app_hash,
            app_hash,
            changes,
        });

        Ok(ResponseFinalizeBlock {
            app_hash: app_hash.to_vec(),
            tx_results,
            consensus_param_updates: Some(consensus_params),
            ..ResponseFinalizeBlock::default()
        })
    }

    /// Persist the finalized block and return the earliest block to retain.
    pub fn commit(&mut self) -> Result<i64> {
        let pending = self
            .pending
            .as_ref()
            .context("no finalized block to commit")?;
        self.state
            .prepare(pending.height, &pending.parent_hash, &pending.changes)?
            .commit(&pending.app_hash)?;
        self.pending = None;
        Ok(0)
    }

    fn consensus_params(&self) -> Result<ConsensusParams> {
        let value = self
            .state
            .get("consensus", CONSENSUS_PARAMS)?
            .context("missing localnet consensus parameters")?;
        ConsensusParams::decode(value.as_slice()).context("invalid localnet consensus parameters")
    }

    fn next_header(&self, time: Time) -> Result<Header> {
        let (height, app_hash) = self.last_block()?;
        Ok(Header {
            chain_id: CHAIN_ID.to_owned(),
            height: height.checked_add(1).context("block height overflow")?,
            time,
            app_hash,
            ..Header::default()
        })
    }
}

fn check_block_gas(params: &ConsensusParams, mut gas: impl Iterator<Item = i64>) -> Result<()> {
    let max = params
        .block
        .as_ref()
        .context("missing block parameters")?
        .max_gas;
    if max > 0 {
        gas.try_fold(max, |remaining, used| {
            let next = remaining.checked_sub(used).context("block gas overflow")?;
            ensure!(next >= 0, "block gas limit exceeded");
            Ok(next)
        })?;
    }
    Ok(())
}

fn check_finalized_gas(params: &ConsensusParams, results: &[ExecTxResult]) -> Result<()> {
    check_block_gas(params, results.iter().map(|result| result.gas_wanted))?;
    check_block_gas(params, results.iter().map(|result| result.gas_used))
}
