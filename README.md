# osmosis-rs

An early, read-only Rust port of [Osmosis v33.0.0](https://github.com/osmosis-labs/osmosis/tree/v33.0.0).
It follows `osmosis-1` from a trusted header, verifies state proofs, and reads
pool and fee data over RPC or from a restored database. It can also quote
concentrated liquidity swaps. It cannot execute blocks, sign transactions,
join the P2P network, or run as a validator.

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

A second recording checks 12 Go quotes against pool 1092 at height 79,255,001.
It covers both swap directions, exact inputs and outputs, and four orders
that cross an initialized tick. The next block executed a single swap.
The tests compare the computed price, tick and active liquidity to proofs
of the resulting pool state under the following header.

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

## Quote a concentrated liquidity swap

Specify amounts as integers in the smallest token units. The same command
works with a local database in place of the RPC checkpoint.

```sh
asset=ibc/E6931F78057F7CC5DA0FD6CEF82FF39373A6E0452BF1FD76910B93292CF356C1
osmo quote --id 1092 --token-in "$asset" --token-out uosmo --amount 17841464150
osmo quote --id 1092 --token-in "$asset" --token-out uosmo --amount 252609623 --exact-out
```

By default `--amount` is gross input, including the directional taker fee.
With `--exact-out`, it is the desired output. The JSON includes the fee,
net input, pool spread, output and projected pool state. Quotes assume a
non-exempt sender and exclude transaction fees, contract hooks and other
transactions. They are read-only estimates at the stated height.

The calculation uses 36-place square root prices and 18-place liquidity.
Each range uses adjacent IAVL leaves to locate its next initialized tick.
A quote fails if any required proof is missing, if the full amount cannot
be filled, or if it needs more than 256 steps. This work limit belongs to
the client.

## Restore a snapshot and query it offline

Use an unpacked Cosmos SDK format-3 snapshot for the same height as your
trusted header. A dump contains a protobuf file named `_snapshot` and
numbered chunks beginning at `0`. A provider's archive of a Go node home
contains a different database format. For a stopped local Go node that
retains height H, export the state with the matching version of osmosisd.

```sh
osmosisd snapshots export --height "$HEIGHT"
osmosisd snapshots dump "$HEIGHT" 3 --output snapshot.tar.gz
mkdir snapshot
tar -xzf snapshot.tar.gz -C snapshot
osmo restore --snapshot snapshot --output osmosis-state
./target/debug/osmosis-rs --state osmosis-state stores
./target/debug/osmosis-rs --state osmosis-state pool --id 1136
```

The restore command verifies the header at H + 1 over HTTPS. It streams the
snapshot into a temporary directory beside the requested output, checks
chunk and stream digests, imports all 39 IAVL stores and compares their app
hash to that header. It also checks the Wasm and IBC client binaries against
checksums in the restored state. The output path must be new. Keep enough
disk space for both the input dump and the resulting database.

Subsequent `--state` queries use a trusted local directory and make no
network requests. Opening the database checks the root metadata. It does
not reverify every stored byte. Protect this directory from modification.
The default backend is redb. To create RocksDB databases, build with
`cargo build --locked --release --features rocksdb` and use the binary in
`target/release` for both restore and queries. This requires a C++ compiler
and libclang.

## Crates and reference data

| Crate | Responsibility |
| --- | --- |
| `osmosis-rs` | Command line and JSON output |
| `osmosis-verify` | Osmosis block follower, store inventory and authenticated reads |
| `osmosis-state` | Store names, point and neighboring reads, snapshot import and local databases |
| `osmosis-app` | Storage keys, protobuf projections and fixed-point fees and concentrated liquidity swaps |

The verifier uses [gaia-rs](https://github.com/iqlusioninc/gaia-rs) for RPC
decoding and state proofs. Its block follower adapts Gaia's chain-specific
checks. [celestia-rs](https://github.com/celestiaorg/celestia-rs) supplies
CometBFT types, light verification and SDK integer and decimal arithmetic.
The verifier shares a pinned Celestia revision with Gaia. Persistent storage
and arithmetic use a newer pinned Celestia revision.

The offline checkpoints matched both `rpc.osmosis.zone` and
`osmosis-rpc.publicnode.com` at capture.

| Height | Header hash |
| --- | --- |
| 79,255,001 | `F4E4400B99D87B4A9B3821EDDEB27558AAADCBA48A5C55EFC1300B204FAB229A` |
| 79,256,000 | `D49153E2734C40806855958E4AD94D1D2E9863355794B268CBF12BF42BA3E8EA` |

Only the offline tests use a fixed clock. The Go JSON responses are comparison
data and never supply inputs to the verifier.

To re-record, use Python 3 and curl 7.84 or newer with providers that retain
the historical blocks, proofs and Go queries.

```sh
python3 scripts/record.py https://rpc.osmosis.zone https://lcd.osmosis.zone
python3 scripts/record.py https://rpc.osmosis.zone https://lcd.osmosis.zone --swaps
```

## License

Apache-2.0 OR MIT. See [NOTICE](NOTICE) for attribution.
