//! Local accelerator for the transfer keeper's reverse capability index.
//! The caller must still authenticate the current owner record by index.

use std::collections::BTreeMap;
use std::sync::{Arc, OnceLock};

use anyhow::{Context as _, Result, ensure};
use celestia_proto::capability::v1::CapabilityOwners;
use cosmos_sdk_capability::{KEY_PREFIX_INDEX_CAPABILITY, STORE_KEY, owners_index};
use prost::Message as _;

use crate::Local;

// Bound the work by records visited and bytes decoded, even if indices
// are sparse or the next index in the store is very large.
const MAX_RECORDS: usize = 262_144;
const MAX_BYTES: usize = 64 << 20;

/// Largest encoded owner record accepted during transfer replay.
pub const MAX_OWNER_BYTES: usize = 16 << 10;

#[derive(Clone, Default)]
pub(crate) struct Transfers(Arc<OnceLock<BTreeMap<String, u64>>>);

impl Transfers {
    pub(crate) fn lookup(&self, db: &Local, name: &str) -> Result<Option<u64>> {
        if let Some(index) = self.0.get() {
            return Ok(index.get(name).copied());
        }
        let tree = db.store.get_store(STORE_KEY)?.tree();
        let mut index = BTreeMap::new();
        let mut remaining = MAX_BYTES;
        let entries = tree.iter(Some(KEY_PREFIX_INDEX_CAPABILITY), None);
        for (i, entry) in entries.enumerate() {
            let entry = entry?;
            if !entry.key.starts_with(KEY_PREFIX_INDEX_CAPABILITY) {
                break;
            }
            ensure!(i < MAX_RECORDS, "capability index exceeds replay limit");
            let id = owners_index(&entry.key).context("invalid capability owner key")?;
            ensure!(id > 0, "zero capability owner index");
            ensure!(
                entry.value.len() <= MAX_OWNER_BYTES,
                "oversized capability record"
            );
            remaining = remaining
                .checked_sub(entry.value.len())
                .context("capability records exceed replay budget")?;
            let owners = CapabilityOwners::decode(&*entry.value)?;
            for owner in owners.owners {
                if owner.module == "transfer" {
                    ensure!(index.len() < MAX_RECORDS, "too many transfer capabilities");
                    ensure!(
                        index.insert(owner.name, id).is_none(),
                        "ambiguous transfer capability"
                    );
                }
            }
        }
        // A failed read must never publish a partial index.
        Ok(self.0.get_or_init(|| index).get(name).copied())
    }
}
