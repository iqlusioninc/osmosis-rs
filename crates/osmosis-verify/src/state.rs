//! Read pinned IAVL state using the app hash signed at the next height.

use std::collections::BTreeMap;

use anyhow::{Context as _, Result, ensure};
use gaia_verify::state;
use osmosis_app::Store;
use serde_json::Value;

use crate::{STORES_V33, chain::Verified, source::Source};

/// A read-only view bound to one verified header.
pub struct State<'a> {
    source: &'a dyn Source,
    block: &'a Verified,
}

impl<'a> State<'a> {
    /// Bind all reads to the state immediately before this block.
    pub fn new(source: &'a dyn Source, block: &'a Verified) -> Self {
        Self { source, block }
    }

    /// Height of the committed state.
    pub fn height(&self) -> i64 {
        self.block.height() - 1
    }

    /// Verify all v33 store roots and recompute the multistore app hash.
    pub fn roots(&self) -> Result<BTreeMap<String, [u8; 32]>> {
        state::store_roots(
            &CheckedQuery(self),
            &STORES_V33,
            self.height(),
            self.block.app_hash(),
        )?
        .into_iter()
        .map(|info| {
            Ok((
                info.name,
                info.commit_id.context("missing store commitment")?.hash,
            ))
        })
        .collect()
    }
}

impl Store for State<'_> {
    fn get(&self, store: &str, key: &[u8]) -> Result<Option<Vec<u8>>> {
        ensure!(STORES_V33.contains(&store), "unknown v33 store {store}");
        state::get(
            &CheckedQuery(self),
            store,
            key,
            self.height(),
            self.block.app_hash(),
        )
    }
}

// Check the ABCI envelope here. Gaia checks both proof keys, membership or
// absence, and the computed root against the signed app hash.
struct CheckedQuery<'a>(&'a State<'a>);

impl Source for CheckedQuery<'_> {
    fn get(&self, path: &str) -> Result<Value> {
        let answer = self.0.source.get(path)?;
        let response = &answer["response"];
        ensure!(
            response["code"] == 0,
            "ABCI query failed at {}",
            self.0.height()
        );
        ensure!(
            response["height"]
                .as_str()
                .and_then(|h| h.parse::<i64>().ok())
                == Some(self.0.height()),
            "wrong ABCI response height"
        );
        let ops = &response["proofOps"]["ops"];
        ensure!(ops[0]["type"] == "ics23:iavl", "expected IAVL proof");
        ensure!(
            ops[1]["type"] == "ics23:simple",
            "expected multistore proof"
        );
        Ok(answer)
    }
}
