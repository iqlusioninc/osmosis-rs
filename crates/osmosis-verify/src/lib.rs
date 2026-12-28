//! Verified Osmosis mainnet blocks and state queries.

pub use cosmos_sdk_comet::source;
pub mod chain;
pub mod state;

/// Osmosis mainnet.
pub const CHAIN_ID: &str = "osmosis-1";

pub use osmosis_state::STORES_V33;
