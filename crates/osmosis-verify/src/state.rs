//! Read pinned IAVL state using the app hash signed at the next height.

use std::collections::BTreeMap;

use anyhow::{Context as _, Result, ensure};
use cosmos_sdk_query as state;
use osmosis_state::{Leaf, Neighbors, OrderedStore, Store, View};
use prost::Message as _;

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
            self.source,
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
            self.source,
            store,
            key,
            self.height(),
            self.block.app_hash(),
        )
    }
}

impl View for State<'_> {
    fn roots(&self) -> Result<BTreeMap<String, [u8; 32]>> {
        State::roots(self)
    }
}

impl OrderedStore for State<'_> {
    fn neighbors(&self, store: &str, key: &[u8]) -> Result<Neighbors> {
        ensure!(STORES_V33.contains(&store), "unknown v33 store {store}");
        // Consume the exact proof the shared verifier checked. No second
        // query can substitute different neighbors between these steps.
        let op = state::absence_proof(
            self.source,
            store,
            key,
            self.height(),
            self.block.app_hash(),
        )?;
        let proof = ics23::CommitmentProof::decode(op.proof().as_proto_bytes())?;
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
