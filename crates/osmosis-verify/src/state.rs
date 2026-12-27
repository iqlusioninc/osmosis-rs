//! Read pinned IAVL state using the app hash signed at the next height.

use std::{cell::OnceCell, collections::BTreeMap};

use anyhow::{Context as _, Result, ensure};
use base64::{Engine as _, engine::general_purpose::STANDARD};
use gaia_verify::state;
use osmosis_state::{Leaf, Neighbors, OrderedStore, Store, View};
use prost::Message as _;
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

impl View for State<'_> {
    fn roots(&self) -> Result<BTreeMap<String, [u8; 32]>> {
        State::roots(self)
    }
}

// Capture the very same response verified by Gaia. Asking the server a
// second time would make the returned neighbors unauthenticated.
struct Point<'a> {
    source: CheckedQuery<'a>,
    proof: OnceCell<String>,
}

impl Source for Point<'_> {
    fn get(&self, path: &str) -> Result<Value> {
        let response = self.source.get(path)?;
        let data = response["response"]["proofOps"]["ops"][0]["data"]
            .as_str()
            .context("missing IAVL proof")?;
        ensure!(
            self.proof.set(data.to_owned()).is_ok(),
            "unexpected second point query"
        );
        Ok(response)
    }
}

impl OrderedStore for State<'_> {
    fn neighbors(&self, store: &str, key: &[u8]) -> Result<Neighbors> {
        ensure!(STORES_V33.contains(&store), "unknown v33 store {store}");
        ensure!(!key.is_empty(), "expected a nonempty key");
        let point = Point {
            source: CheckedQuery(self),
            proof: OnceCell::new(),
        };
        let value = state::get(&point, store, key, self.height(), self.block.app_hash())?;
        ensure!(value.is_none(), "expected an absent key");
        let raw = STANDARD.decode(point.proof.into_inner().context("missing proof")?)?;
        let proof = ics23::CommitmentProof::decode(raw.as_slice())?;
        let Some(ics23::commitment_proof::Proof::Nonexist(gap)) = proof.proof else {
            anyhow::bail!("expected a non-membership proof")
        };
        ensure!(gap.key == key, "proof for the wrong gap");
        let leaf = |entry: ics23::ExistenceProof| Leaf {
            key: entry.key,
            value: entry.value,
        };
        Ok(Neighbors {
            left: gap.left.map(leaf),
            right: gap.right.map(leaf),
        })
    }
}
