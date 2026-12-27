//! Extract just the IAVL records read by one known mainnet transition.
//! Run on a freshly restored, trusted database. The source is read-only.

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
    let dir = PathBuf::from(
        std::env::args_os()
            .nth(1)
            .context("supply the database at height 79255001")?,
    );
    let options = DbOptions::default();
    ensure!(
        options.backend.db_path(&dir, "application").exists(),
        "missing application database for the selected backend"
    );
    let trace = Arc::new(Trace {
        base: kvdb::open_backend(&dir, "application", &options)?,
        reads: MemBackend::new(),
    });
    let mut local = Local::load(trace.clone())?;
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
    let mut entries = BTreeMap::new();
    for item in trace.reads.range(None, None, false)? {
        let (key, value) = item?;
        entries.insert(hex::encode(key), hex::encode(value));
    }
    eprintln!(
        "{} records, {} bytes",
        entries.len(),
        trace.reads.byte_size()
    );
    println!("{}", serde_json::to_string_pretty(&entries)?);
    Ok(())
}
