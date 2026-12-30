//! Persistent state and state-sync snapshots for osmosis-1.

mod capabilities;
mod changes;
mod local;
mod restore;

pub use capabilities::MAX_OWNER_BYTES;
pub use changes::{Candidate, Changes, Overlay, Preview, Retained};
pub use local::Local;
pub use restore::{Restored, read_contract, restore};

use cosmos_sdk_version::{
    EvidenceVersion, IbcVersion, ModuleVersions, PacketForwardVersion, SdkVersion,
    TokenFactoryVersion, WasmdVersion,
};

/// Effective Go modules from the Osmosis v33.0.0 binary.
pub const MODULES: ModuleVersions = ModuleVersions {
    sdk: SdkVersion::OsmosisV0_50_14V30,
    ibc: IbcVersion::UpstreamV8_8_0,
    packet_forward: Some(PacketForwardVersion::UpstreamV8_2_0),
    evidence: EvidenceVersion::UpstreamV0_1_1,
    wasmd: Some(WasmdVersion::V0_54_12),
    token_factory: Some(TokenFactoryVersion::OsmosisV33_0_0),
};

/// SDK shared by state import and transaction execution.
pub const SDK_VERSION: SdkVersion = MODULES.sdk;

/// Token factory built into the v33 application.
pub const TOKEN_FACTORY_VERSION: TokenFactoryVersion = MODULES
    .token_factory
    .expect("Osmosis v33 requires a token factory");

/// Reads at one state height. Only a missing key returns Ok(None).
pub trait Store {
    /// A failed read or invalid proof must return an error.
    fn get(&self, store: &str, key: &[u8]) -> anyhow::Result<Option<Vec<u8>>>;

    /// Suggest a transfer capability index. Callers must verify both
    /// owners by reading the current record. Point proofs have no index.
    fn transfer_capability_hint(&self, _name: &str) -> anyhow::Result<Option<u64>> {
        Ok(None)
    }
}

/// A leaf in a committed IAVL tree.
#[derive(Debug, PartialEq, Eq)]
pub struct Leaf {
    /// Full store key.
    pub key: Vec<u8>,
    /// Stored bytes.
    pub value: Vec<u8>,
}

/// Adjacent leaves around an absent key.
#[derive(Debug, PartialEq, Eq)]
pub struct Neighbors {
    /// Greatest key strictly below the requested key.
    pub left: Option<Leaf>,
    /// Least key strictly above the requested key.
    pub right: Option<Leaf>,
}

/// Ordered reads used to find the next initialized tick in a pool.
pub trait OrderedStore: Store {
    /// First record in [start,end), or the last when reverse is true.
    /// A proof of absence at the lower bound also proves its immediate
    /// successor. An inclusive lookup at a present key or a reverse scan
    /// needs a backend implementing the more general operation.
    fn first_in_range(
        &self,
        store: &str,
        start: &[u8],
        end: &[u8],
        reverse: bool,
    ) -> anyhow::Result<Option<Leaf>> {
        if start >= end {
            return Ok(None);
        }
        anyhow::ensure!(!reverse, "reverse iteration requires a local database");
        let next = self.neighbors(store, start)?.right;
        if let Some(row) = &next {
            anyhow::ensure!(row.key.as_slice() > start, "invalid right neighbor");
        }
        Ok(next.filter(|row| row.key.as_slice() < end))
    }

    /// First record at or above a lower bound, without an upper bound.
    /// Only a local ordered view can continue beyond an erased leaf.
    fn first_at_or_after(&self, _store: &str, _start: &[u8]) -> anyhow::Result<Option<Leaf>> {
        anyhow::bail!("unbounded iteration requires a local database")
    }

    /// Return both neighbors of an absent key. Reject a present key.
    fn neighbors(&self, store: &str, key: &[u8]) -> anyhow::Result<Neighbors>;
}

/// A view of all persistent Osmosis stores at one height.
pub trait View: OrderedStore {
    /// Each store's committed IAVL root, keyed by store name.
    fn roots(&self) -> anyhow::Result<std::collections::BTreeMap<String, [u8; 32]>>;
}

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
