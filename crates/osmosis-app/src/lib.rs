//! Osmosis v33 module logic over committed state.

pub mod bank;
mod clock;
mod codec;
pub mod concentrated;
#[cfg(feature = "localnet")]
pub mod execution;
pub mod fees;
mod fixed;
pub mod pools;
pub mod protorev;
pub mod replay;
mod vesting;
#[cfg(feature = "wasm-runtime")]
pub mod wasm;

pub use osmosis_state::{MODULES, SDK_VERSION, Store};

/// Classic packet and transfer rules for the v33 IBC dependency.
pub const IBC_HOST: cosmos_sdk_ibc::IbcGo =
    cosmos_sdk_ibc::IbcGo::for_release(MODULES.ibc).expect("v33 requires an IBC host");
