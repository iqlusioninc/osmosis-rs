//! Existing leaves in osmoutils' lock-duration sum tree. Replacing a
//! leaf updates one child total at each ancestor, without a node split.

use anyhow::{Context as _, Result, ensure};
use cosmos_sdk_math::Int;
use osmosis_state::{Changes, OrderedStore};
use prost::Message;

use super::{STORE, amount, decode, read};

// The lockup keeper calls NewTree with m=10. Even a binary tree of
// distinct eight-byte durations cannot require more than 64 branches.
const FANOUT: usize = 10;
const MAX_LEVEL: u16 = 64;
const MAX_BYTES: usize = 1_024;

#[derive(Clone, Message)]
struct Child {
    #[prost(bytes, tag = "1")]
    index: Vec<u8>,
    #[prost(bytes, tag = "2")]
    total: Vec<u8>,
}

// A Leaf wraps a single Child on field 1. Internal Nodes repeat it.
#[derive(Clone, Message)]
struct Node {
    #[prost(message, repeated, tag = "1")]
    children: Vec<Child>,
}

impl Node {
    fn parse(raw: &[u8]) -> Result<Self> {
        ensure!(raw.len() <= MAX_BYTES, "oversized accumulation node");
        let node: Self = decode(raw)?;
        ensure!(
            (1..=FANOUT).contains(&node.children.len()),
            "invalid accumulation node size"
        );
        ensure!(
            node.children.iter().all(|c| matches!(c.index.len(), 0 | 8)),
            "invalid accumulation index"
        );
        ensure!(
            node.children.windows(2).all(|w| w[0].index < w[1].index),
            "unordered accumulation children"
        );
        Ok(node)
    }

    // Return the previous subtree total to verify the next parent's
    // link. The amount being added is the same on every level.
    fn increase(&mut self, index: &[u8], expected: Option<&Int>, add: &Int) -> Result<Int> {
        let mut sum = Int::zero();
        let mut found = false;
        for c in &mut self.children {
            let old = amount(&c.total)?;
            sum = sum.checked_add(&old)?;
            if c.index == index {
                ensure!(
                    expected.is_none_or(|n| *n == old),
                    "inconsistent accumulation parent"
                );
                c.total = old.checked_add(add)?.to_string().into_bytes();
                found = true;
            }
        }
        ensure!(found, "missing duration in accumulation node");
        Ok(sum)
    }
}

fn key(tree: &[u8], level: u16, index: &[u8]) -> Vec<u8> {
    [tree, &level.to_be_bytes(), index].concat()
}

// The branch with an equal index wins. Otherwise the nearest predecessor
// in the same level owns the child, including the empty leftmost index.
fn parent(
    store: &impl OrderedStore,
    tree: &[u8],
    level: u16,
    index: &[u8],
) -> Result<Option<(Vec<u8>, Node)>> {
    let target = key(tree, level, index);
    if let Some(raw) = store.get(STORE, &target)? {
        return Ok(Some((index.to_vec(), Node::parse(&raw)?)));
    }
    if index.is_empty() {
        return Ok(None);
    }
    let left = store
        .neighbors(STORE, &target)?
        .left
        .context("missing accumulation parent")?;
    let start = key(tree, level, &[]);
    let prefix = left
        .key
        .strip_prefix(start.as_slice())
        .context("wrong accumulation level")?;
    ensure!(prefix < index, "invalid parent ordering");
    Ok(Some((prefix.to_vec(), Node::parse(&left.value)?)))
}

pub(super) fn increase(
    store: &impl OrderedStore,
    changes: &mut Changes,
    denom: &str,
    duration: u64,
    add: &Int,
) -> Result<()> {
    let tree = [b"\x20".as_slice(), denom.as_bytes(), b"/node/"].concat();
    // NewTree would create a zero sentinel in an empty store. This path
    // only updates a pre-existing tree.
    let zero = Node::parse(&read(store, STORE, &key(&tree, 0, &[]))?)?;
    ensure!(
        matches!(zero.children.as_slice(), [c] if c.index.is_empty() && c.total == b"0"),
        "invalid accumulation sentinel"
    );
    let mut index = duration.to_be_bytes().to_vec();
    let leaf_key = key(&tree, 0, &index);
    let mut leaf = Node::parse(&read(store, STORE, &leaf_key)?)?;
    ensure!(leaf.children.len() == 1, "invalid accumulation leaf");
    let mut old = leaf.increase(&index, None, add)?;
    changes.set(STORE, leaf_key, leaf.encode_to_vec());

    for level in 1..=MAX_LEVEL {
        let Some((start, mut branch)) = parent(store, &tree, level, &index)? else {
            ensure!(level > 1, "missing accumulation root");
            return Ok(());
        };
        ensure!(
            branch.children[0].index == start,
            "accumulation branch key mismatch"
        );
        old = branch.increase(&index, Some(&old), add)?;
        changes.set(STORE, key(&tree, level, &start), branch.encode_to_vec());
        index = start;
    }
    anyhow::bail!("accumulation tree too deep")
}

#[cfg(test)]
mod tests;
