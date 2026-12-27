# osmosis-rs

An early, read-only Rust port of [Osmosis v33.0.0](https://github.com/osmosis-labs/osmosis/tree/v33.0.0).
It follows `osmosis-1` from a trusted header, verifies state proofs, and reads
pool and fee data. It cannot execute blocks, sign transactions, join the P2P
network, or run as a validator.

## Try the recorded blocks

With Rustup installed, run the conformance tests from the repository root.

```sh
cargo test --locked --workspace
```

The tests read captured mainnet replies without contacting an RPC provider.
They check blocks 79,256,001 and 79,256,002, rebuild the app hash from all 39
v33 stores at height 79,256,000, and compare three pools and two fee queries
with the Go service at the same height. The recording includes a block with
two transactions followed by an empty block. The second header commits to
the results of both transactions.

## Read live data

Build with `cargo build --locked`. HTTPS requests use the system `curl`.
Choose a recent height **H** and obtain its 32-byte header hash from an
independent source you trust. Set `HEIGHT` and `HASH` to those values.
Use an RPC that retains H and has committed at least H + 1. The default
trust period is seven days with ten seconds of clock drift.

```sh
osmo() {
  ./target/debug/osmosis-rs --rpc https://rpc.osmosis.zone \
    --trust-height "${HEIGHT:?set HEIGHT}" --trust-hash "${HASH:?set HASH}" "$@"
}

osmo follow --blocks 2
osmo stores
osmo pool --id 1
osmo pool --id 833
osmo pool --id 1136
osmo fee --token-in uosmo --token-out uion --amount 1000000
```

Each command emits JSON. `follow` checks adjacent validator sets and commits,
block part sets, transaction and evidence roots, previous results and consensus
parameters. It emits one line per verified block. State commands read at H
using the app hash in header H + 1. Invalid proofs stop the read.

- `stores` verifies each store root and recomputes the multistore commitment.
  The store list is specific to [v33](https://github.com/osmosis-labs/osmosis/blob/v33.0.0/app/keepers/keepers.go).
- `pool` returns the number of allocated IDs and selected fields from Balancer,
  Stableswap, or concentrated liquidity pools. Weights reflect stored state
  before any time adjustment. CosmWasm pools expose only their route and ID.
- `fee` reads the [directional taker fee](https://github.com/osmosis-labs/osmosis/blob/v33.0.0/x/poolmanager/taker_fee.go).
  A proven missing pair selects the default. The amount is gross input in base
  units. With `--exact-out`, supply the net input the pool must receive.
  The calculation assumes a non-exempt sender and excludes swap pricing,
  pool spreads and transaction fees. It does not check that a trading route exists.

## Crates and reference data

| Crate | Responsibility |
| --- | --- |
| `osmosis-rs` | Command line and JSON output |
| `osmosis-verify` | Osmosis block follower, store inventory and authenticated reads |
| `osmosis-app` | Storage keys, protobuf projections and fixed-point fee arithmetic |

The verifier uses [gaia-rs](https://github.com/iqlusioninc/gaia-rs) for RPC
decoding and state proofs. Its block follower adapts Gaia's chain-specific
checks. [celestia-rs](https://github.com/celestiaorg/celestia-rs) supplies
CometBFT types, light verification and SDK integer and decimal arithmetic.
The workspace pins matching revisions.

The fixture checkpoint hash is
`D49153E2734C40806855958E4AD94D1D2E9863355794B268CBF12BF42BA3E8EA`.
It matched both `rpc.osmosis.zone` and `osmosis-rpc.publicnode.com` at capture.
Only the offline tests use a fixed clock. The Go JSON responses are comparison
data and never supply inputs to the verifier.

To re-record, use Python 3 and curl 7.84 or newer with providers that retain
the historical blocks, proofs and Go queries.

```sh
python3 scripts/record.py https://rpc.osmosis.zone https://lcd.osmosis.zone
```

## License

Apache-2.0 OR MIT. See [NOTICE](NOTICE) for attribution.
