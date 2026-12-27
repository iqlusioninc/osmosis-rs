//! Osmosis v33 module logic over committed state.

pub mod bank;
mod codec;
pub mod concentrated;
pub mod fees;
mod fixed;
pub mod pools;
pub mod protorev;
pub mod replay;
#[cfg(feature = "wasm")]
pub mod wasm;

pub use osmosis_state::Store;

/// The SDK replacement pinned by Osmosis v33.0.0.
pub const SDK_VERSION: cosmos_sdk_version::SdkVersion =
    cosmos_sdk_version::SdkVersion::OsmosisV0_50_14V30;
