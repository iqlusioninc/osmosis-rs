//! Extract IAVL inputs for the first transition, authz queue, uosmo policy or Balancer route.
//! Run on a trusted local database. The source is read-only.

use std::{collections::BTreeMap, path::PathBuf, sync::Arc};

use anyhow::{Context as _, Result, ensure};
use kvdb::{DbOptions, KvBackend, KvIter, MemBackend, WriteBatch};
use osmosis_app::replay;
use osmosis_state::Local;
use osmosis_verify::chain::{Config, Follower, Time};
use osmosis_verify::source::Source;
use serde_json::Value;

#[derive(Debug)]
struct Trace {
    base: Arc<dyn KvBackend>,
    reads: MemBackend,
}

fn remember(reads: &MemBackend, key: &[u8], value: &[u8]) -> kvdb::Result<()> {
    let mut batch = WriteBatch::new();
    batch.put(key, value);
    reads.write(batch)
}

impl KvBackend for Trace {
    fn get(&self, key: &[u8]) -> kvdb::Result<Option<Vec<u8>>> {
        let value = self.base.get(key)?;
        if let Some(bytes) = &value {
            remember(&self.reads, key, bytes)?;
        }
        Ok(value)
    }

    fn range(
        &self,
        start: Option<&[u8]>,
        end: Option<&[u8]>,
        reverse: bool,
    ) -> kvdb::Result<KvIter> {
        let iter = self.base.range(start, end, reverse)?;
        let reads = self.reads.clone();
        Ok(Box::new(iter.map(move |pair| {
            let (key, value) = pair?;
            remember(&reads, &key, &value)?;
            Ok((key, value))
        })))
    }

    fn write(&self, _: WriteBatch) -> kvdb::Result<()> {
        Err(kvdb::Error::new("read-only replay input"))
    }

    fn sync(&self) -> kvdb::Result<()> {
        Ok(())
    }
}

struct Blocks(Value);

impl Source for Blocks {
    fn get(&self, path: &str) -> Result<Value> {
        ensure!(
            !path.starts_with("/abci_query"),
            "no remote state during replay"
        );
        self.0
            .get(path)
            .cloned()
            .with_context(|| format!("missing recording for {path}"))
    }
}

fn main() -> Result<()> {
    let mut args = std::env::args_os().skip(1);
    let dir = PathBuf::from(args.next().context("supply the local database path")?);
    let lookup = match args.next() {
        None => None,
        Some(option) => {
            ensure!(
                option == "--authz" || option == "--uosmo-send" || option == "--balancer",
                "usage: record_parent DIR [--authz HEIGHT | --uosmo-send HEIGHT | --balancer HEIGHT POOL]"
            );
            let raw = args.next().context("supply a retained store height")?;
            let h = raw.to_str().context("invalid height")?.parse::<i64>()?;
            let (name, route) = if option == "--balancer" {
                let pool = args.next().context("supply a pool id")?;
                let id = pool.to_str().context("invalid pool id")?.parse::<u64>()?;
                ensure!(id > 0, "expected a positive pool id");
                ("poolmanager", Some(format!("\x02{id}")))
            } else if option == "--authz" {
                ("authz", None)
            } else {
                ("bank", None)
            };
            ensure!(
                h > 0 && args.next().is_none(),
                "expected a positive height and no extra arguments"
            );
            Some((name, h, route))
        }
    };
    let options = DbOptions::default();
    ensure!(
        options.backend.db_path(&dir, "application").exists(),
        "missing application database for the selected backend"
    );
    let trace = Arc::new(Trace {
        base: kvdb::open_backend(&dir, "application", &options)?,
        reads: MemBackend::new(),
    });
    let filter = match lookup {
        Some((name, h, route)) => {
            use iavl::{NodeCache, NodeDb, Tree};
            let prefix = format!("s/k:{name}/");
            let db = NodeDb::new(
                trace.clone(),
                prefix.as_bytes().to_vec(),
                NodeCache::new(64),
            );
            let tree = Tree::open(db)?.at_version(h)?;
            if name == "authz" {
                queue(&tree)?;
            } else if let Some(route) = route {
                let key = route.as_bytes();
                let proof = tree.get_with_proof(key)?.context("missing pool route")?;
                Tree::verify_membership(tree.root_hash(), &proof, key, b"")?;
            } else {
                let key = b"\x04uosmo";
                let gap = tree.get_with_proof(key)?.context("missing bank proof")?;
                Tree::verify_non_membership(tree.root_hash(), &gap, key)?;
            }
            Some((format!("{prefix}r").into_bytes(), h))
        }
        None => {
            transition(trace.clone())?;
            None
        }
    };
    let mut entries = BTreeMap::new();
    for item in trace.reads.range(None, None, false)? {
        let (key, value) = item?;
        // Tree::open enumerates all roots. Retain only the selected
        // version so recording from a newer tip gives the same fixture.
        if let Some((prefix, h)) = &filter
            && let Some(version) = key.strip_prefix(prefix.as_slice())
            && version != h.to_be_bytes()
        {
            continue;
        }
        entries.insert(hex::encode(key), hex::encode(value));
    }
    eprintln!("{} records", entries.len());
    println!("{}", serde_json::to_string_pretty(&entries)?);
    Ok(())
}

fn transition(trace: Arc<Trace>) -> Result<()> {
    let mut local = Local::load(trace)?;
    let blocks = Blocks(serde_json::from_str(include_str!(
        "../tests/fixtures/osmosis-79255001.json"
    ))?);
    let hash = hex::decode("F4E4400B99D87B4A9B3821EDDEB27558AAADCBA48A5C55EFC1300B204FAB229A")?;
    let mut follower = Follower::new(&blocks, 79_255_001, &hash, Config::default())?;
    let now = Time::from_unix(1_798_380_060, 0);
    let block = follower.advance(&blocks, now)?;
    let next = follower.advance(&blocks, now)?;
    let prior = local.commit_id()?;
    ensure!(
        prior.version == block.height() - 1 && prior.hash == block.app_hash(),
        "wrong parent"
    );
    let transition = replay::execute(&local, block.block(), block.previous_validators())?;
    transition.check_results(next.previous_results())?;
    let working = local.prepare(block.height(), block.app_hash(), &transition.changes)?;
    ensure!(
        working.hash()? == next.app_hash(),
        "computed the wrong post-state"
    );
    Ok(())
}

fn queue(tree: &iavl::Tree) -> Result<()> {
    use iavl::Tree;

    let head = tree
        .iter(Some(&[2]), Some(&[3]))
        .next()
        .transpose()?
        .context("empty queue")?;
    ensure!(
        head.value.is_empty(),
        "use RPC proofs for nonempty queue values"
    );
    let entry = tree
        .get_with_proof(&head.key)?
        .context("missing queue head")?;
    Tree::verify_membership(tree.root_hash(), &entry, &head.key, &head.value)?;
    let gap = tree.get_with_proof(&[2])?.context("missing queue prefix")?;
    Tree::verify_non_membership(tree.root_hash(), &gap, &[2])?;
    Ok(())
}
