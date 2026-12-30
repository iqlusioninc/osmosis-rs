use super::*;
use osmosis_state::{Leaf, Neighbors, Store};
use std::collections::BTreeMap;

const TREE: &[u8] = b"\x20coin/node/";

#[derive(Default)]
struct Tree(BTreeMap<Vec<u8>, Vec<u8>>);

impl Store for Tree {
    fn get(&self, name: &str, key: &[u8]) -> Result<Option<Vec<u8>>> {
        assert_eq!(name, STORE);
        Ok(self.0.get(key).cloned())
    }
}

impl OrderedStore for Tree {
    fn neighbors(&self, name: &str, target: &[u8]) -> Result<Neighbors> {
        assert_eq!(name, STORE);
        assert!(!self.0.contains_key(target));
        let leaf = |(key, value): (&Vec<u8>, &Vec<u8>)| Leaf {
            key: key.clone(),
            value: value.clone(),
        };
        Ok(Neighbors {
            left: self.0.range(..target.to_vec()).next_back().map(leaf),
            right: self.0.range(target.to_vec()..).next().map(leaf),
        })
    }
}

fn node(rows: &[(&[u8], u64)]) -> Vec<u8> {
    Node {
        children: rows
            .iter()
            .map(|(index, total)| Child {
                index: index.to_vec(),
                total: total.to_string().into_bytes(),
            })
            .collect(),
    }
    .encode_to_vec()
}

#[test]
fn addition_replaces_only_the_selected_path() -> Result<()> {
    let (a, b, c) = (
        5_u64.to_be_bytes(),
        10_u64.to_be_bytes(),
        12_u64.to_be_bytes(),
    );
    let mut tree = Tree::default();
    let leaf = key(TREE, 0, &b);
    let parent = key(TREE, 1, &a);
    let root = key(TREE, 2, &[]);
    tree.0.insert(key(TREE, 0, &[]), node(&[(&[], 0)]));
    tree.0.insert(leaf.clone(), node(&[(&b, 20)]));
    tree.0
        .insert(parent.clone(), node(&[(&a, 10), (&b, 20), (&c, 30)]));
    tree.0.insert(root.clone(), node(&[(&[], 0), (&a, 60)]));

    let mut updates = Changes::default();
    increase(&tree, &mut updates, "coin", 10, &Int::from_u64(4))?;
    assert_eq!(updates.iter().count(), 3);
    let view = updates.overlay(&tree);
    assert_eq!(read(&view, STORE, &leaf)?, node(&[(&b, 24)]));
    assert_eq!(
        read(&view, STORE, &parent)?,
        node(&[(&a, 10), (&b, 24), (&c, 30)])
    );
    assert_eq!(read(&view, STORE, &root)?, node(&[(&[], 0), (&a, 64)]));

    // A leaf that starts its own branch selects the exact parent key.
    tree.0.insert(key(TREE, 0, &a), node(&[(&a, 10)]));
    let mut exact = Changes::default();
    increase(&tree, &mut exact, "coin", 5, &Int::one())?;
    assert_eq!(
        read(&exact.overlay(&tree), STORE, &parent)?,
        node(&[(&a, 11), (&b, 20), (&c, 30)])
    );
    tree.0.insert(root, node(&[(&[], 0), (&a, 59)]));
    assert!(increase(&tree, &mut Changes::default(), "coin", 10, &Int::one()).is_err());
    Ok(())
}

#[test]
fn accumulation_nodes_require_bounded_ordered_children() {
    let a = 5_u64.to_be_bytes();
    let b = 10_u64.to_be_bytes();
    assert!(Node::parse(&node(&[])).is_err());
    assert!(Node::parse(&node(&[(&b, 1), (&a, 2)])).is_err());
    assert!(Node::parse(&node(&[(&a, 1), (&a, 2)])).is_err());
    assert!(Node::parse(&node(&[(&[1], 1)])).is_err());
    assert!(Node::parse(&node(&[(&[][..], 0); FANOUT + 1])).is_err());
}

#[test]
fn signed_duration_insertion_splits_a_full_root_like_go() -> Result<()> {
    use crate::replay::recorded::{Empty, Rows, records, store_delta};
    #[derive(serde::Deserialize)]
    #[serde(rename_all = "PascalCase")]
    struct Fixture {
        parent: Rows,
        #[serde(rename = "Final")]
        expected: Rows,
    }
    let fixture: Fixture = serde_json::from_str(include_str!("split.json"))?;
    let before = records(&fixture.parent)?;
    let store = before.overlay(&Empty);
    let mut changes = Changes::default();
    for ns in [127, 1, 127, 3, 129] {
        let mut update = Changes::default();
        increase(
            &changes.overlay(&store),
            &mut update,
            "synthetic/test",
            ns,
            &Int::from_u64(90).neg(),
        )?;
        changes.extend(update);
    }
    assert_eq!(store_delta(&store, &changes, true)?, fixture.expected);
    Ok(())
}
