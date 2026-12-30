//! Offline RPC responses used by the signed replay tests.

use anyhow::{Context as _, Result, ensure};
use cosmos_sdk_store::bank;
use osmosis_state::{Changes, Leaf, Neighbors, OrderedStore, Store};
use osmosis_verify::source::Source;
use serde_json::Value;
use std::collections::BTreeSet;

pub(crate) struct Recording(pub(crate) serde_json::Map<String, Value>);

impl Source for Recording {
    fn get(&self, path: &str) -> Result<Value> {
        self.0
            .get(path)
            .cloned()
            .with_context(|| format!("missing proof {path}"))
    }
}

/// Authenticate each supply and balance write or deletion. The SDK's reverse index has
/// empty values, so derive its keys from the authenticated primary keys.
pub(super) fn check_balances(after: &impl Store, changes: &Changes, count: usize) -> Result<()> {
    let mut reverse = BTreeSet::new();
    let mut expected = BTreeSet::new();
    for (name, key, value) in changes.iter().filter(|(name, _, _)| *name == "bank") {
        match key[0] {
            bank::DENOM_ADDRESS => {
                reverse.insert((key.to_vec(), value));
            }
            bank::BALANCES | bank::SUPPLY => {
                let actual = after
                    .get(name, key)
                    .with_context(|| format!("prove bank/{}", hex::encode(key)))?;
                assert_eq!(value, actual.as_deref(), "bank/{}", hex::encode(key));
                if key[0] == bank::SUPPLY {
                    continue;
                }
                let (owner, denom) = key[1..].split_at(1 + usize::from(key[1]));
                // A zero balance removes both keys. A retained balance
                // requires a present, empty reverse index entry.
                let marker = value.map(|_| [].as_slice());
                expected.insert((bank::reverse_key(owner, denom), marker));
            }
            _ => anyhow::bail!("unexpected bank write"),
        }
    }
    assert_eq!(expected.len(), count);
    assert_eq!(reverse, expected);
    Ok(())
}

// The left neighbor of the missing override is an empty bank index
// value. Authenticate missing overrides using the local IAVL trace.
pub(super) fn send_policy(
    source: &Recording,
    block: &osmosis_verify::chain::Verified,
    raw: &str,
    denoms: &[&str],
) -> Result<Changes> {
    let tree = recorded_tree(source, block, raw, "bank")?;
    let root = tree.root_hash();
    let mut policy = Changes::default();
    for denom in denoms {
        let key = bank::denom_key(bank::SEND_ENABLED, denom.as_bytes());
        let proof = tree.get_with_proof(&key)?.context("missing bank proof")?;
        iavl::Tree::verify_non_membership(root, &proof, &key)?;
        policy.remove("bank", key);
    }
    Ok(policy)
}

// An empty protobuf record selects the Balancer module. The local proof
// distinguishes that value from absence against the signed store root.
pub(super) fn balancer_route(
    source: &Recording,
    block: &osmosis_verify::chain::Verified,
    raw: &str,
    id: u64,
) -> Result<Changes> {
    let tree = recorded_tree(source, block, raw, "poolmanager")?;
    let key = format!("\x02{id}").into_bytes();
    let proof = tree.get_with_proof(&key)?.context("missing module route")?;
    iavl::Tree::verify_membership(tree.root_hash(), &proof, &key, b"")?;
    let mut route = Changes::default();
    route.set("poolmanager", key, Vec::new());
    Ok(route)
}

fn recorded_tree(
    source: &Recording,
    block: &osmosis_verify::chain::Verified,
    raw: &str,
    name: &str,
) -> Result<iavl::Tree> {
    use iavl::{NodeCache, NodeDb, Tree};
    use kvdb::{KvBackend as _, MemBackend, WriteBatch};
    use std::{collections::BTreeMap, sync::Arc};

    let encoded: BTreeMap<String, String> = serde_json::from_str(raw)?;
    let db = Arc::new(MemBackend::new());
    let mut batch = WriteBatch::new();
    for (key, value) in encoded {
        batch.put(hex::decode(key)?, hex::decode(value)?);
    }
    db.write(batch)?;
    let tree = Tree::open(NodeDb::new(
        db,
        format!("s/k:{name}/").into_bytes(),
        NodeCache::new(64),
    ))?;
    let height = block.height() - 1;
    let root = cosmos_sdk_query::store_root(source, name, height, block.app_hash())?;
    ensure!(tree.version() == height, "wrong {name} parent");
    ensure!(tree.root_hash() == root, "{name} root mismatch");
    Ok(tree)
}

/// Empty base for a complete keeper fixture.
pub(crate) struct Empty;
impl Store for Empty {
    fn get(&self, _: &str, _: &[u8]) -> Result<Option<Vec<u8>>> {
        Ok(None)
    }
}
impl OrderedStore for Empty {
    fn first_at_or_after(&self, _: &str, _: &[u8]) -> Result<Option<Leaf>> {
        Ok(None)
    }
    fn neighbors(&self, _: &str, _: &[u8]) -> Result<Neighbors> {
        Ok(Neighbors {
            left: None,
            right: None,
        })
    }
    fn first_in_range(&self, _: &str, _: &[u8], _: &[u8], _: bool) -> Result<Option<Leaf>> {
        Ok(None)
    }
}

/// Serialized keeper snapshots use 'store/hex-key' paths and hex values.
/// '-' denotes deletion, distinct from a stored empty byte string.
pub(crate) type Rows = std::collections::BTreeMap<String, String>;

pub(crate) fn records(rows: &Rows) -> Result<Changes> {
    let mut writes = Changes::default();
    for (path, value) in rows {
        let (name, raw) = path.split_once('/').context("invalid keeper path")?;
        if value == "-" {
            writes.remove(name, hex::decode(raw)?);
        } else {
            writes.set(name, hex::decode(raw)?, hex::decode(value)?);
        }
    }
    Ok(writes)
}

/// Older staking fixtures aggregate transfers at the bank boundary.
pub(crate) fn store_delta(base: &impl Store, writes: &Changes, with_bank: bool) -> Result<Rows> {
    let mut net = Rows::new();
    for (name, key, value) in writes.iter() {
        if (!with_bank && name == "bank") || base.get(name, key)?.as_deref() == value {
            continue;
        }
        net.insert(
            format!("{name}/{}", hex::encode(key)),
            value.map(hex::encode).unwrap_or_else(|| "-".into()),
        );
    }
    Ok(net)
}
