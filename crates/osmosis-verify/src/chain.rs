//! The shared CometBFT follower with Osmosis mainnet trust parameters.

use anyhow::Result;
use cosmos_sdk_comet::chain::{self, Network};
pub use cosmos_sdk_comet::chain::{Time, now};
use ctypes::proto::abci::ExecTxResult;
use ctypes::{Block, Header, ValidatorSet};

use crate::{CHAIN_ID, source::Source};

const SECOND_NS: i64 = 1_000_000_000;
const DAY_NS: i64 = 24 * 3600 * SECOND_NS;
const OSMOSIS: Network<'static> = Network {
    chain_id: CHAIN_ID,
    unbonding_period_ns: 14 * DAY_NS,
};

/// Local trust policy. The chain identity and its upper bound are fixed.
#[derive(Debug, Clone, Copy)]
pub struct Config {
    /// Positive and strictly shorter than Osmosis's 14-day unbonding period.
    pub trusting_period_ns: i64,
    /// How far the next header may be ahead of the local clock.
    pub max_clock_drift_ns: i64,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            trusting_period_ns: 7 * DAY_NS,
            max_clock_drift_ns: 10 * SECOND_NS,
        }
    }
}

impl From<Config> for chain::Config {
    fn from(config: Config) -> Self {
        Self {
            trusting_period_ns: config.trusting_period_ns,
            max_clock_drift_ns: config.max_clock_drift_ns,
        }
    }
}

/// A block checked against an Osmosis checkpoint. The state root and
/// validator set remain read-only, including for callers of the library.
#[derive(Debug, Clone, PartialEq)]
pub struct Verified {
    /// Header hash for display.
    pub hash: Vec<u8>,
    /// Number of transactions.
    pub txs: usize,
    checked: chain::Verified,
}

impl Verified {
    /// The block that matched the signed header and part set.
    pub fn block(&self) -> &Block {
        &self.checked.block
    }

    /// The previous block's results. Only deterministic fields are signed.
    pub fn previous_results(&self) -> &[ExecTxResult] {
        self.checked.previous_results()
    }

    /// Previous validators in last-commit order. Replay leaves
    /// uncommitted proposer priorities at zero.
    pub fn previous_validators(&self) -> &ValidatorSet {
        &self.checked.last_validators
    }

    /// Height of the signed block.
    pub fn height(&self) -> i64 {
        self.checked.height
    }

    /// Root committed for the previous height.
    pub fn app_hash(&self) -> &[u8] {
        &self.checked.app_hash
    }
}

/// Follows osmosis-1 one verified block at a time.
#[derive(Debug)]
pub struct Follower(chain::Follower);

impl Follower {
    /// Start from an independently acquired header hash at this height.
    pub fn new(
        source: &dyn Source,
        height: i64,
        trusted_hash: &[u8],
        config: Config,
    ) -> Result<Self> {
        chain::Follower::for_network(OSMOSIS, source, height, trusted_hash, config.into()).map(Self)
    }

    /// Check the same signed transitions without fetching diagnostic events
    /// or refreshing proposer priorities that replay never uses.
    pub fn for_replay(
        source: &dyn Source,
        height: i64,
        trusted_hash: &[u8],
        config: Config,
    ) -> Result<Self> {
        chain::Follower::for_replay(OSMOSIS, source, height, trusted_hash, config.into()).map(Self)
    }

    /// The last verified header.
    pub fn trusted_header(&self) -> Result<&Header> {
        self.0.trusted_header()
    }

    /// Current signed set, including the power before delayed staking updates.
    pub fn trusted_validators(&self) -> &ValidatorSet {
        self.0.trusted_validators()
    }

    /// Verify one block, leaving the checkpoint unchanged on error.
    pub fn advance(&mut self, source: &dyn Source, now: Time) -> Result<Verified> {
        let checked = self.0.advance(source, now)?;
        Ok(Verified {
            hash: checked.hash.clone(),
            txs: checked.block.data.txs.len(),
            checked,
        })
    }
}
