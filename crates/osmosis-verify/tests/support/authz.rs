//! Two recordings have a present, empty `GrantQueueItem`. Verify those
//! fixture reads with the native IAVL tree and a signed store commitment.
//! The production RPC reader still requires an ICS-23 proof for every key.

use std::{collections::BTreeMap, sync::Arc};

use anyhow::{Context as _, Result, ensure};
use iavl::{NodeCache, NodeDb, Tree};
use kvdb::{KvBackend as _, MemBackend, WriteBatch};
use osmosis_state::{Leaf, Neighbors, OrderedStore, Store};
use osmosis_verify::{chain::Verified, source::Source, state::State};

pub(super) struct NativeQueue<'a> {
    state: State<'a>,
    tree: Tree,
}

impl<'a> NativeQueue<'a> {
    pub(super) fn new(source: &'a dyn Source, block: &'a Verified, json: &str) -> Result<Self> {
        let state = State::new(source, block);
        let expected =
            cosmos_sdk_query::store_root(source, "authz", state.height(), block.app_hash())?;
        let nodes: BTreeMap<String, String> = serde_json::from_str(json)?;
        let db = Arc::new(MemBackend::new());
        let mut batch = WriteBatch::new();
        for (key, value) in nodes {
            batch.put(hex::decode(key)?, hex::decode(value)?);
        }
        db.write(batch)?;
        let tree = Tree::open(NodeDb::new(db, b"s/k:authz/".to_vec(), NodeCache::new(64)))?;
        ensure!(tree.version() == state.height(), "wrong authz parent");
        ensure!(tree.root_hash() == expected, "authz commitment mismatch");
        Ok(Self { state, tree })
    }
}

impl Store for NativeQueue<'_> {
    fn get(&self, store: &str, key: &[u8]) -> Result<Option<Vec<u8>>> {
        self.state.get(store, key)
    }
}

impl OrderedStore for NativeQueue<'_> {
    fn neighbors(&self, store: &str, key: &[u8]) -> Result<Neighbors> {
        if store != "authz" || key != [2] {
            return self.state.neighbors(store, key);
        }
        let gap = self
            .tree
            .get_with_proof(key)?
            .context("missing queue proof")?;
        Tree::verify_non_membership(self.tree.root_hash(), &gap, key)?;
        let to_leaf = |item: iavl::Entry| Leaf {
            key: item.key,
            value: item.value,
        };
        let left = self
            .tree
            .reverse_iter(None, Some(key))
            .next()
            .transpose()?
            .map(to_leaf);
        let right = self
            .tree
            .iter(Some(key), None)
            .next()
            .transpose()?
            .context("missing next expiration")?;
        let proof = self
            .tree
            .get_with_proof(&right.key)?
            .context("missing expiry proof")?;
        Tree::verify_membership(self.tree.root_hash(), &proof, &right.key, &right.value)?;
        ensure!(right.value.is_empty(), "expected an empty expiry entry");
        Ok(Neighbors {
            left,
            right: Some(to_leaf(right)),
        })
    }
}
