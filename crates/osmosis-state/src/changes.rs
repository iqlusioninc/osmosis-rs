//! Apply a block's final key writes in SDK cache-store order.

use std::collections::BTreeMap;

use anyhow::{Result, ensure};
use multistore::CommitId;

use crate::Leaf;
use crate::{Local, Neighbors, OrderedStore, Store};

type Writes = BTreeMap<Vec<u8>, Option<Vec<u8>>>;

/// Pending values for one height. The last update to a key wins.
#[derive(Debug, Default)]
pub struct Changes(BTreeMap<String, Writes>);

impl Changes {
    /// Set a value. An empty value and a deleted key are different.
    pub fn set(&mut self, store: &str, key: Vec<u8>, value: Vec<u8>) {
        self.0
            .entry(store.to_owned())
            .or_default()
            .insert(key, Some(value));
    }

    /// Delete a key.
    pub fn remove(&mut self, store: &str, key: Vec<u8>) {
        self.0
            .entry(store.to_owned())
            .or_default()
            .insert(key, None);
    }

    /// Read pending writes first, then the base state.
    pub fn get(
        &self,
        base: &(impl Store + ?Sized),
        store: &str,
        key: &[u8],
    ) -> Result<Option<Vec<u8>>> {
        match self.0.get(store).and_then(|entries| entries.get(key)) {
            Some(value) => Ok(value.clone()),
            None => base.get(store, key),
        }
    }

    /// Merge a completed transaction into this block.
    pub fn extend(&mut self, next: Changes) {
        for (name, writes) in next.0 {
            self.0.entry(name).or_default().extend(writes);
        }
    }

    /// A view that reads the latest pending values first. An ordered
    /// lookup can replace a neighbor's value. It rejects changes to the
    /// keys delimiting the authenticated gap or writes inside that gap.
    #[must_use]
    pub fn overlay<'a, S: Store + ?Sized>(&'a self, parent: &'a S) -> Overlay<'a, S> {
        Overlay {
            changes: self,
            parent,
        }
    }

    /// Pending entries in the half-open interval, including tombstones.
    /// An inverted interval is empty. No committed state is loaded.
    pub fn pending_range<'a>(
        &'a self,
        store: &str,
        start: &'a [u8],
        end: &'a [u8],
    ) -> impl Iterator<Item = (&'a [u8], Option<&'a [u8]>)> + 'a {
        use std::ops::Bound::{Excluded, Included};

        self.0
            .get(store)
            .into_iter()
            .flat_map(move |writes| {
                writes.range::<[u8], _>((Included(start), Excluded(end.max(start))))
            })
            .map(|(key, value)| (key.as_slice(), value.as_deref()))
    }

    /// The final set of changed keys, including deletions.
    pub fn iter(&self) -> impl Iterator<Item = (&str, &[u8], Option<&[u8]>)> {
        self.0.iter().flat_map(|(name, entries)| {
            entries
                .iter()
                .map(move |(key, value)| (name.as_str(), key.as_slice(), value.as_deref()))
        })
    }
}

/// Uncommitted IAVL writes on a copy of the current trees. Dropping this
/// value leaves the original store and its last commit untouched.
pub struct Candidate<'a> {
    parent: &'a mut Local,
    working: Local,
    height: i64,
}

impl Local {
    /// Prepare one consecutive transition on a copy of the trusted local
    /// state. Check the parent before touching any IAVL trees.
    pub fn prepare(
        &mut self,
        height: i64,
        parent_hash: &[u8],
        changes: &Changes,
    ) -> Result<Candidate<'_>> {
        let current = self.commit_id()?;
        ensure!(
            current.version.checked_add(1) == Some(height),
            "nonconsecutive state height {height}"
        );
        ensure!(
            current.hash == parent_hash,
            "local state differs from verified parent root"
        );
        let mut working = Local {
            store: self.store.clone(),
            transfers: if changes.0.contains_key(cosmos_sdk_capability::STORE_KEY) {
                Default::default()
            } else {
                self.transfers.clone()
            },
        };
        for (store, key, value) in changes.iter() {
            ensure!(!key.is_empty(), "empty store key");
            let tree = working.store.get_store_mut(store)?.tree_mut();
            match value {
                Some(bytes) => {
                    tree.set(key.to_vec(), bytes.to_vec())?;
                }
                None => {
                    tree.remove(key)?;
                }
            }
        }
        Ok(Candidate {
            parent: self,
            working,
            height,
        })
    }
}

impl Candidate<'_> {
    /// Recompute the app hash from all working IAVL trees.
    pub fn hash(&self) -> Result<[u8; 32]> {
        Ok(self.working.store.working_hash()?)
    }

    /// Read the proposed next state before writing it to disk.
    pub fn view(&self) -> &impl crate::View {
        &self.working
    }

    /// Persist the block only after comparing its root to the one from
    /// the next verified header.
    pub fn commit(mut self, expected: &[u8]) -> Result<CommitId> {
        let hash = self.hash()?;
        ensure!(
            hash == expected,
            "app hash mismatch at {}: computed {}, expected {}",
            self.height,
            hex::encode_upper(hash),
            hex::encode_upper(expected)
        );
        let id = self.working.store.commit()?;
        ensure!(
            id.version == self.height && id.hash == hash,
            "unexpected local commit"
        );
        *self.parent = self.working;
        Ok(id)
    }
}

/// A retained parent for a one-block replay. Holding the source borrow
/// prevents local commits and pruning while the older trees are in use.
pub struct Retained<'db> {
    _source: &'db Local,
    local: Local,
}

/// An isolated calculation on a retained parent. The only way to commit
/// writes is to prepare a candidate directly on the latest database.
pub struct Preview<'a>(Candidate<'a>);

impl Local {
    /// Select the retained version matching a verified parent root.
    /// A missing or pruned version is an error.
    pub fn retained(&self, version: i64, expected: &[u8]) -> Result<Retained<'_>> {
        ensure!(
            version > 0 && version <= self.commit_id()?.version,
            "invalid retained height {version}"
        );
        let local = Local {
            store: self.store.view_at(version)?,
            // The transfer capability index is specific to the selected root.
            transfers: Default::default(),
        };
        let id = local.commit_id()?;
        ensure!(
            id.version == version && id.hash == expected && local.store.working_hash()? == expected,
            "retained roots differ from verified parent at {version}"
        );
        Ok(Retained {
            _source: self,
            local,
        })
    }
}

impl Retained<'_> {
    /// Read the selected parent. The mutable store stays private.
    pub fn view(&self) -> &Local {
        &self.local
    }

    /// Compute the next working roots without exposing a commit operation.
    pub fn preview(&mut self, changes: &Changes) -> Result<Preview<'_>> {
        let id = self.local.commit_id()?;
        let next = id
            .version
            .checked_add(1)
            .ok_or_else(|| anyhow::anyhow!("height overflow"))?;
        self.local.prepare(next, &id.hash, changes).map(Preview)
    }
}

impl Preview<'_> {
    /// Recompute the proposed app hash from the working trees.
    pub fn hash(&self) -> Result<[u8; 32]> {
        self.0.hash()
    }

    /// Inspect the proposed state without persisting any writes.
    pub fn view(&self) -> &impl crate::View {
        self.0.view()
    }
}

/// An overlay always supports point reads. It supports ordered lookups
/// only when the parent can authenticate the neighboring keys.
pub struct Overlay<'a, S: ?Sized> {
    changes: &'a Changes,
    parent: &'a S,
}

impl<S: Store + ?Sized> Store for Overlay<'_, S> {
    fn get(&self, store: &str, key: &[u8]) -> Result<Option<Vec<u8>>> {
        self.changes.get(self.parent, store, key)
    }

    fn transfer_capability_hint(&self, name: &str) -> Result<Option<u64>> {
        if self
            .changes
            .0
            .contains_key(cosmos_sdk_capability::STORE_KEY)
        {
            return Ok(None);
        }
        self.parent.transfer_capability_hint(name)
    }
}

impl<S: OrderedStore + ?Sized> Overlay<'_, S> {
    // Merge the nearest parent and pending records in the same interval.
    // A missing upper bound includes every possible extension of a key.
    fn scan(
        &self,
        store: &str,
        start: &[u8],
        end: Option<&[u8]>,
        reverse: bool,
    ) -> Result<Option<Leaf>> {
        use std::ops::Bound::{Excluded, Included, Unbounded};

        let first = |start: &[u8], end: Option<&[u8]>| match end {
            Some(limit) => self.parent.first_in_range(store, start, limit, reverse),
            None => self.parent.first_at_or_after(store, start),
        };
        let Some(writes) = self.changes.0.get(store) else {
            return first(start, end);
        };
        let mut start = start.to_vec();
        let mut end = end.map(<[u8]>::to_vec);
        for _ in 0..=writes.len() {
            if end.as_ref().is_some_and(|limit| &start >= limit) {
                return Ok(None);
            }
            let base = first(&start, end.as_deref())?;
            let upper = end.as_deref().map_or(Unbounded, Excluded);
            let mut pending = writes.range::<[u8], _>((Included(start.as_slice()), upper));
            let Some((key, value)) = (if reverse {
                pending.next_back()
            } else {
                pending.next()
            }) else {
                return Ok(base);
            };
            if base.as_ref().is_some_and(|row| {
                if reverse {
                    row.key > *key
                } else {
                    row.key < *key
                }
            }) {
                return Ok(base);
            }
            if let Some(bytes) = value {
                return Ok(Some(Leaf {
                    key: key.clone(),
                    value: bytes.clone(),
                }));
            }
            // A deleted key masks its parent entry. Skip it even if the
            // deletion did not have a matching key in the parent.
            if reverse {
                end = Some(key.clone());
            } else {
                start.clone_from(key);
                start.push(0);
            }
        }
        anyhow::bail!("ordered scan failed to advance")
    }

    // A single non-membership proof cannot establish both neighbors
    // once a boundary changes. Re-seek on a backend with ordered scans.
    fn edited_neighbors(&self, store: &str, key: &[u8]) -> Result<Neighbors> {
        ensure!(!key.is_empty(), "expected a nonempty key");
        let left = self.first_in_range(store, &[], key, true)?;
        // The first strictly greater byte string is key followed by 0.
        let mut next = key.to_vec();
        next.push(0);
        let right = self.first_at_or_after(store, &next)?;
        Ok(Neighbors { left, right })
    }
}

impl<S: OrderedStore + ?Sized> OrderedStore for Overlay<'_, S> {
    fn first_in_range(
        &self,
        store: &str,
        start: &[u8],
        end: &[u8],
        reverse: bool,
    ) -> Result<Option<Leaf>> {
        self.scan(store, start, Some(end), reverse)
    }

    fn first_at_or_after(&self, store: &str, start: &[u8]) -> Result<Option<Leaf>> {
        self.scan(store, start, None, false)
    }

    fn neighbors(&self, store: &str, key: &[u8]) -> Result<Neighbors> {
        use std::ops::Bound::{Excluded, Unbounded};

        let Some(pending) = self.changes.0.get(store) else {
            return self.parent.neighbors(store, key);
        };
        if let Some(value) = pending.get(key) {
            ensure!(value.is_none(), "expected an absent key");
            return self.edited_neighbors(store, key);
        }
        let mut gap = self.parent.neighbors(store, key)?;
        let left = gap.left.as_ref().map(|leaf| leaf.key.as_slice());
        let right = gap.right.as_ref().map(|leaf| leaf.key.as_slice());
        ensure!(
            left.is_none_or(|k| k < key) && right.is_none_or(|k| k > key),
            "invalid parent gap"
        );
        let interior = (
            left.map_or(Unbounded, Excluded),
            right.map_or(Unbounded, Excluded),
        );
        if pending.range::<[u8], _>(interior).next().is_some() {
            return self.edited_neighbors(store, key);
        }
        // Crossing a tick changes its trackers without moving the
        // boundary. Reuse the proven keys for value-only changes.
        for leaf in [&mut gap.left, &mut gap.right].into_iter().flatten() {
            if let Some(update) = pending.get(&leaf.key) {
                let Some(bytes) = update else {
                    return self.edited_neighbors(store, key);
                };
                leaf.value.clone_from(bytes);
            }
        }
        Ok(gap)
    }
}
