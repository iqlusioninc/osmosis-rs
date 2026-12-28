//! Local v33 database. Only snapshot restoration may initialize a directory.

use std::collections::BTreeMap;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;

use anyhow::{Result, ensure};
use kvdb::{BackendKind, DbOptions, KvBackend};
use multistore::{CommitId, PruningOptions, Store as MultiStore, StoreKind, StoreOptions};

use crate::{Leaf, Neighbors, OrderedStore, STORES_V33, Store, View};

const NAME: &str = "application";

/// A persistent copy of the 39 Osmosis IAVL stores.
pub struct Local {
    pub(crate) store: MultiStore,
    pub(crate) transfers: crate::capabilities::Transfers,
}

impl Local {
    pub(crate) fn store_options() -> StoreOptions {
        StoreOptions {
            pruning: PruningOptions::sdk_default(),
            node_cache_size: 256_000,
            value_cache_size: 0,
            ..StoreOptions::default()
        }
    }

    fn database(dir: &Path, backend: BackendKind) -> Result<Arc<dyn KvBackend>> {
        let db = kvdb::open_backend(
            dir,
            NAME,
            &DbOptions {
                backend,
                ..DbOptions::default()
            },
        )?;
        Ok(db)
    }

    fn mount(db: Arc<dyn KvBackend>) -> Result<Self> {
        let mut store = MultiStore::open(db, Self::store_options());
        for name in STORES_V33 {
            store.mount_store(name, StoreKind::Iavl)?;
        }
        Ok(Self {
            store,
            transfers: Default::default(),
        })
    }

    /// Open an existing, trusted local database and check its root metadata.
    /// This does not download data or authenticate an arbitrary database.
    pub fn open(dir: &Path) -> Result<Self> {
        let mut backends = BackendKind::ALL
            .iter()
            .filter(|kind| kind.db_path(dir, NAME).exists());
        let Some(&backend) = backends.next() else {
            anyhow::bail!("no supported application database in {}", dir.display());
        };
        ensure!(backends.next().is_none(), "multiple application databases");
        Self::load(Self::database(dir, backend)?)
    }

    /// Load the latest commit from an already open, trusted database.
    /// This checks the root metadata, not every stored key and value.
    pub fn load(db: Arc<dyn KvBackend>) -> Result<Self> {
        let mut local = Self::mount(db)?;
        let commit = local.store.load_latest_version()?;
        ensure!(commit.version > 0, "empty application database");
        ensure!(
            local.store.working_hash()? == commit.hash,
            "local store roots disagree with commit"
        );
        Ok(local)
    }

    /// Export the latest committed version as an unpacked SDK snapshot.
    /// Supply the database directory containing the code inventories. All
    /// referenced binaries are checked against the committed state. The
    /// destination must be new. Cancelling leaves the destination absent.
    pub fn export(
        &self,
        state: &Path,
        output: &Path,
        cancel: &AtomicBool,
    ) -> Result<cosmos_sdk_snapshots::wire::Snapshot> {
        let source = cosmos_sdk_restore::export::Source::new(crate::SDK_VERSION, &self.store)?;
        source.write(state, output, cancel)
    }

    /// The latest persisted height and its app hash.
    pub fn commit_id(&self) -> Result<CommitId> {
        Ok(self.store.last_commit_id()?)
    }
}

impl View for Local {
    /// The root hash of each mounted IAVL store.
    fn roots(&self) -> Result<BTreeMap<String, [u8; 32]>> {
        STORES_V33
            .into_iter()
            .map(|name| Ok((name.to_owned(), self.store.get_store(name)?.root_hash())))
            .collect()
    }
}

impl Store for Local {
    fn transfer_capability_hint(&self, name: &str) -> Result<Option<u64>> {
        self.transfers.lookup(self, name)
    }

    fn get(&self, store: &str, key: &[u8]) -> Result<Option<Vec<u8>>> {
        Ok(self.store.get_store(store)?.get(key)?)
    }
}

impl OrderedStore for Local {
    fn first_in_range(
        &self,
        store: &str,
        start: &[u8],
        end: &[u8],
        reverse: bool,
    ) -> Result<Option<Leaf>> {
        if start >= end {
            return Ok(None);
        }
        let tree = self.store.get_store(store)?.tree();
        let mut iter = if reverse {
            tree.reverse_iter(Some(start), Some(end))
        } else {
            tree.iter(Some(start), Some(end))
        };
        Ok(iter.next().transpose()?.map(|e| Leaf {
            key: e.key,
            value: e.value,
        }))
    }

    fn first_at_or_after(&self, store: &str, start: &[u8]) -> Result<Option<Leaf>> {
        let tree = self.store.get_store(store)?.tree();
        let first = tree.iter(Some(start), None).next().transpose()?;
        Ok(first.map(|e| Leaf {
            key: e.key,
            value: e.value,
        }))
    }

    fn neighbors(&self, store: &str, key: &[u8]) -> Result<Neighbors> {
        let tree = self.store.get_store(store)?.tree();
        ensure!(
            !key.is_empty() && tree.get(key)?.is_none(),
            "expected an absent key"
        );
        let left = tree.reverse_iter(None, Some(key)).next().transpose()?;
        let right = tree.iter(Some(key), None).next().transpose()?;
        Ok(Neighbors {
            left: left.map(|e| Leaf {
                key: e.key,
                value: e.value,
            }),
            right: right.map(|e| Leaf {
                key: e.key,
                value: e.value,
            }),
        })
    }
}
