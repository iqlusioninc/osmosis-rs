//! Offline RPC responses used by the signed replay tests.

use anyhow::{Context as _, Result};
use cosmos_sdk_store::bank;
use osmosis_state::{Changes, Store};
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
