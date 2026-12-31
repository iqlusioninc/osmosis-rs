//! A loopback validator for the four-node Osmosis v33 interoperability test.
//! Use the fresh homes created by testdata/mixed. Never supply a live key.

use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use anyhow::{Context as _, Result, anyhow, ensure};
use clap::Parser;
use consensus::{FileWal, ticker::system_now};
use cosmos_sdk_comet_execution::{
    Application, BlockContext, CheckTx, Config, Executor, Queries, Stores, at_genesis,
};
use cosmos_sdk_comet_network::{Mempool, MempoolLimits, Node, NodeKey, Role};
use cosmos_sdk_comet_rpc::{Index, Server};
use ctypes::Time;
use ctypes::proto::abci::{
    RequestFinalizeBlock, RequestPrepareProposal, RequestProcessProposal, RequestQuery,
    ResponseCheckTx, ResponseFinalizeBlock, ResponseInfo, ResponseQuery,
};
use nodestore::GenesisDoc;
use osmosis_app::execution::{CHAIN_ID, INITIAL_HEIGHT, Osmosis};
use osmosis_state::Local;
use privval::{FilePv, PrivValidator as _};

#[derive(Parser)]
struct Args {
    /// Home prepared by the Go fixture generator.
    #[arg(long)]
    home: PathBuf,
    /// The SDK snapshot of height one. Supply only on first startup.
    #[arg(long)]
    snapshot: Option<PathBuf>,
    /// Numeric loopback address and port for CometBFT peers.
    #[arg(long, value_parser = loopback)]
    listen: SocketAddr,
    /// Numeric loopback address and port for the test harness.
    #[arg(long, value_parser = loopback)]
    rpc: SocketAddr,
    /// Node ID and loopback address of each other validator.
    #[arg(long, required = true, value_parser = peer)]
    peer: Vec<String>,
}

fn loopback(value: &str) -> Result<SocketAddr> {
    let address: SocketAddr = value.parse()?;
    ensure!(address.ip().is_loopback(), "expected a loopback address");
    ensure!(address.port() != 0, "expected a nonzero port");
    Ok(address)
}

fn peer(value: &str) -> Result<String> {
    let (id, address) = value.split_once('@').context("expected id@ip:port")?;
    ensure!(
        id.len() == 40 && id.bytes().all(|b| b.is_ascii_hexdigit()),
        "invalid node ID"
    );
    let address = loopback(address)?;
    Ok(format!("{id}@{address}"))
}

fn check_genesis(doc: &GenesisDoc) -> Result<()> {
    ensure!(doc.chain_id == CHAIN_ID, "expected {CHAIN_ID}");
    ensure!(doc.initial_height == INITIAL_HEIGHT, "wrong initial height");
    ensure!(doc.app_hash.len() == 32, "missing seed app hash");
    ensure!(doc.validators.len() == 4, "expected four validators");
    let mut addresses = std::collections::HashSet::new();
    for validator in &doc.validators {
        ensure!(validator.power == 1, "expected equal fixture voting power");
        ensure!(
            matches!(validator.pub_key, ctypes::PubKey::Ed25519(_)),
            "expected an Ed25519 validator"
        );
        ensure!(
            addresses.insert(&validator.address),
            "duplicate fixture validator"
        );
    }
    Ok(())
}

fn reason(error: impl std::fmt::Display) -> String {
    format!("{error:#}")
}

#[derive(Clone)]
struct App(Arc<Mutex<Osmosis>>);

impl App {
    fn lock(&self) -> Result<MutexGuard<'_, Osmosis>, String> {
        self.0
            .lock()
            .map_err(|_| "application lock poisoned".into())
    }
}

impl CheckTx for App {
    fn check_tx(&self, tx: &[u8], _again: bool) -> Result<ResponseCheckTx, String> {
        self.lock()?.check_tx(tx).map_err(reason)
    }
}

// A batch can conflict on a sequence even if each transaction was accepted
// separately. Scan the bounded mempool once for an independent transaction
// instead of repeatedly dry-running every prefix of a conflicting batch.
fn select_txs(
    txs: Vec<Vec<u8>>,
    mut accepts: impl FnMut(&[Vec<u8>]) -> Result<bool>,
) -> Result<Vec<Vec<u8>>> {
    if accepts(&txs)? {
        return Ok(txs);
    }
    if txs.len() > 1 {
        for tx in txs {
            if accepts(std::slice::from_ref(&tx))? {
                return Ok(vec![tx]);
            }
        }
    }
    Ok(Vec::new())
}

impl Queries for App {
    fn info(&self) -> Result<ResponseInfo, String> {
        let (height, hash) = self.lock()?.last_block().map_err(reason)?;
        Ok(ResponseInfo {
            last_block_height: height,
            last_block_app_hash: hash,
            ..Default::default()
        })
    }

    fn query(&self, _: RequestQuery) -> Result<ResponseQuery, String> {
        Err("the local fixture supports only ABCI Info".into())
    }
}

impl Application for App {
    fn last_block(&mut self) -> Result<(i64, Vec<u8>), String> {
        self.lock()?.last_block().map_err(reason)
    }

    fn prepare_proposal(
        &mut self,
        request: RequestPrepareProposal,
    ) -> Result<Vec<Vec<u8>>, String> {
        let time = Time::from_proto(request.time.as_ref()).map_err(reason)?;
        let app = self.lock()?;
        select_txs(request.txs, |txs| {
            app.validate_proposal(request.height, time, txs)
        })
        .map_err(reason)
    }

    fn process_proposal(&mut self, request: RequestProcessProposal) -> Result<bool, String> {
        let time = Time::from_proto(request.time.as_ref()).map_err(reason)?;
        if !request.misbehavior.is_empty() {
            return Ok(false);
        }
        self.lock()?
            .validate_proposal(request.height, time, &request.txs)
            .map_err(reason)
    }

    fn finalize_block(
        &mut self,
        _: RequestFinalizeBlock,
        context: BlockContext<'_>,
    ) -> Result<ResponseFinalizeBlock, String> {
        self.lock()?
            .finalize_block(context.block, context.last_validators, context.validators)
            .map_err(reason)
    }

    fn commit(&mut self) -> Result<i64, String> {
        self.lock()?.commit().map_err(reason)
    }

    fn checks(&mut self) -> Result<Arc<dyn CheckTx>, String> {
        Ok(Arc::new(self.clone()))
    }

    fn queries(&mut self) -> Arc<dyn Queries> {
        Arc::new(self.clone())
    }
}

fn main() -> Result<()> {
    let args = Args::parse();
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| "warn".into()),
        )
        .with_writer(std::io::stderr)
        .init();
    let config = args.home.join("config");
    let data = args.home.join("data");
    let state = data.join("state");
    let node_dir = data.join("node");
    let json = std::fs::read(config.join("genesis.json"))?;
    let doc = GenesisDoc::from_json(&json, system_now())?;
    check_genesis(&doc)?;
    let key = NodeKey::load(&config.join("node_key.json"))?;
    let signer = FilePv::load(
        config.join("priv_validator_key.json"),
        data.join("priv_validator_state.json"),
    )?;
    let public_key = signer.pub_key()?;
    ensure!(
        doc.validators.iter().any(|v| v.pub_key == public_key),
        "signer absent from genesis"
    );
    if let Some(snapshot) = args.snapshot {
        osmosis_state::restore(&snapshot, INITIAL_HEIGHT - 1, &doc.app_hash, &state)?;
    }
    let osmosis = Osmosis::new(Local::open(&state)?, doc.chain_id.clone())?;
    let stores = Stores::open(&node_dir).map_err(anyhow::Error::msg)?;
    let initial = at_genesis(&doc).map_err(anyhow::Error::msg)?;
    match stores.state().map_err(anyhow::Error::msg)? {
        None => {
            let (height, hash) = osmosis.last_block()?;
            ensure!(
                height == INITIAL_HEIGHT - 1 && hash == doc.app_hash,
                "wrong seed commit"
            );
            stores.start(&initial, None).map_err(anyhow::Error::msg)?;
        }
        Some(saved) => {
            ensure!(saved.chain_id == doc.chain_id, "wrong stored chain");
            ensure!(
                saved.initial_height == INITIAL_HEIGHT,
                "wrong stored initial height"
            );
            ensure!(
                saved.validators.hash() == initial.validators.hash(),
                "different validators on disk"
            );
        }
    }
    let app = App(Arc::new(Mutex::new(osmosis)));
    let mempool = Mempool::new(MempoolLimits {
        txs: 128,
        bytes: 8 << 20,
        ..MempoolLimits::default()
    });
    let mut executor = Executor::open(app, mempool, stores, Config::new(system_now))?;
    let queries = executor.app().queries();
    let wal = node_dir.join("consensus");
    std::fs::create_dir_all(&wal)?;
    let role = Role {
        config: cosmos_sdk_comet_consensus::Config::default(),
        log: Box::new(FileWal::open(wal.join("wal"), system_now()).map_err(|e| anyhow!("{e}"))?),
        signer: Some(Box::new(signer)),
    };
    let network = cosmos_sdk_comet_network::Config {
        chain_id: doc.chain_id,
        node_version: concat!("osmosis-rs-", env!("CARGO_PKG_VERSION")).into(),
        app_version: executor.state().version.app,
        key,
        moniker: "osmosis-rs-local".into(),
        listen: Some(format!("tcp://{}", args.listen)),
        peers: args.peer,
        allow_duplicate_ip: true,
        discovery: None,
        external: None,
        rpc: Some(format!("tcp://{}", args.rpc)),
    };
    let mut node = Node::start(executor, role, network)?;
    let index = Index::open(&node_dir).map_err(anyhow::Error::msg)?;
    let mut config = cosmos_sdk_comet_rpc::Config::new(args.rpc);
    config.max_connections = 16;
    let server = Server::start(config, node.view(), queries, public_key, index)?;
    node.listen(server.listener());
    loop {
        if node.step(Duration::from_secs(1))? {
            let state = node.executor().context("node halted")?.state();
            server.publish(state.last_block_height);
            println!(
                "committed {} {}",
                state.last_block_height,
                hex::encode_upper(&state.app_hash)
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn genesis_is_limited_to_the_fixture() -> Result<()> {
        let validators = (1..=4)
            .map(|i| {
                let pub_key = ctypes::PubKey::Ed25519([i; 32]);
                nodestore::genesis::GenesisValidator {
                    address: pub_key.address(),
                    pub_key,
                    power: 1,
                    name: String::new(),
                }
            })
            .collect();
        let mut doc = GenesisDoc {
            genesis_time: Time::from_unix(1, 0),
            chain_id: CHAIN_ID.into(),
            initial_height: INITIAL_HEIGHT,
            consensus_params: ctypes::ConsensusParams::default_params(),
            validators,
            app_hash: vec![7; 32],
            app_state: Vec::new(),
        };
        check_genesis(&doc)?;
        doc.chain_id = "osmosis-1".into();
        assert!(check_genesis(&doc).is_err());
        doc.chain_id = CHAIN_ID.into();
        doc.initial_height += 1;
        assert!(check_genesis(&doc).is_err());
        doc.initial_height = INITIAL_HEIGHT;
        doc.validators[2].power = 2;
        assert!(check_genesis(&doc).is_err());
        doc.validators[2] = doc.validators[1].clone();
        assert!(check_genesis(&doc).is_err());
        Ok(())
    }

    #[test]
    fn stale_first_transaction_leaves_later_sends_eligible() -> Result<()> {
        let candidates = vec![vec![1], vec![2], vec![3]];
        let selected = select_txs(candidates.clone(), |txs| Ok(txs == [vec![2]]))?;
        assert_eq!(selected, vec![vec![2]]);
        assert_eq!(select_txs(candidates.clone(), |_| Ok(true))?, candidates);
        assert!(select_txs(candidates.clone(), |_| Ok(false))?.is_empty());
        assert!(select_txs(candidates, |_| Err(anyhow!("read failed"))).is_err());
        Ok(())
    }

    #[test]
    fn local_connections_only() {
        let id = "ab".repeat(20);
        assert!(peer(&format!("{id}@127.0.0.1:1234")).is_ok());
        for address in [
            "localhost:80",
            "0.0.0.0:80",
            "192.0.2.1:80",
            "[::]:80",
            "127.0.0.1:0",
        ] {
            assert!(loopback(address).is_err());
            assert!(peer(&format!("{id}@{address}")).is_err());
        }
        assert!(peer("invalid@127.0.0.1:80").is_err());
        assert!(peer(&format!("{id}@127.0.0.1:80@192.0.2.1:80")).is_err());
    }
}
