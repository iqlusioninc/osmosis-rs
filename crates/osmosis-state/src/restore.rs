//! Adapt v33's store list and SDK version to the shared IAVL snapshot importer.

use std::collections::BTreeMap;
use std::path::Path;

use anyhow::Result;
use multistore::CommitId;

use crate::{Local, STORES_V33};

/// Contents installed by a successful restore.
#[derive(Debug)]
pub struct Restored {
    /// The height and app hash authenticated by the caller.
    pub commit: CommitId,
    /// Counts include inner nodes and leaves.
    pub nodes: BTreeMap<String, u64>,
    /// Number of distinct binaries in each code extension.
    pub codes: BTreeMap<String, usize>,
}

/// Restore an SDK format-3 archive or directory. Supply the app hash from a
/// verified height + 1 header. Only publish the database after checking
/// the entire snapshot, the app hash and the associated code files.
pub fn restore(snapshot: &Path, height: i64, app_hash: &[u8], state: &Path) -> Result<Restored> {
    let restored = cosmos_sdk_restore::restore_for_sdk(
        crate::SDK_VERSION,
        snapshot,
        height,
        app_hash,
        &STORES_V33,
        state,
        Local::store_options(),
    )?;
    Ok(Restored {
        commit: restored.commit,
        nodes: restored.nodes,
        codes: restored
            .codes
            .into_iter()
            .map(|(name, hashes)| (name, hashes.len()))
            .collect(),
    })
}

/// Read the bytecode for a contract referenced by the authenticated store.
/// The caller can require a smaller limit than the snapshot import limit.
pub fn read_contract(dir: &Path, digest: &[u8; 32], limit: usize) -> Result<Vec<u8>> {
    cosmos_sdk_snapshots::read_code_with_limit(dir, "wasm", digest, limit)
}
