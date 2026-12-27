//! Verified Osmosis mainnet blocks and state queries.

pub use gaia_verify::source;
pub mod chain;
pub mod state;

/// Osmosis mainnet.
pub const CHAIN_ID: &str = "osmosis-1";

/// Persistent stores in v33, sorted as in the commitment tree.
/// The spelling of packetfowardmiddleware is part of the on-chain key.
pub const STORES_V33: [&str; 39] = [
    "08-wasm",
    "acc",
    "auction",
    "authz",
    "bank",
    "capability",
    "concentratedliquidity",
    "consensus",
    "cosmwasmpool",
    "distribution",
    "downtimedetector",
    "epochs",
    "evidence",
    "gamm",
    "gov",
    "hooks-for-ibc",
    "ibc",
    "icacontroller",
    "icahost",
    "incentives",
    "interchainquery",
    "lockup",
    "mint",
    "packetfowardmiddleware",
    "params",
    "poolincentives",
    "poolmanager",
    "protorev",
    "slashing",
    "smartaccount",
    "staking",
    "superfluid",
    "tokenfactory",
    "transfer",
    "twap",
    "txfees",
    "upgrade",
    "valsetpref",
    "wasm",
];
