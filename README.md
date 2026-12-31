# osmosis-rs

An experimental Rust implementation of [Osmosis v33.0.0](https://github.com/osmosis-labs/osmosis/tree/v33.0.0).
The `osmosis-rs` CLI verifies `osmosis-1` blocks and state proofs, quotes
swaps, restores snapshots and replays finalized blocks. A separate
[local test network](#mixed-validator-test) runs Rust and Go validators
together using the [CometBFT implementation](https://github.com/iqlusioninc/cosmos-sdk-rs#running-a-cometbft-node)
shared with [gaia-rs](https://github.com/iqlusioninc/gaia-rs).

**The validator is limited to a disposable loopback network.** It cannot
validate mainnet. Keep production keys and funds off the test network.

## Current coverage

| Mode | What you can do |
| --- | --- |
| [Verify and query](#read-live-data) | Follow signed blocks, prove all 39 store roots and read balances, supply, pools and taker fees. |
| [Quote swaps](#quote-a-swap) | Estimate exact input or output for Balancer, Stableswap and concentrated liquidity, including [multi-hop routes](#quote-a-route). |
| [Use local state](#restore-a-snapshot-and-query-it-offline) | Restore a format-3 snapshot against a verified header. Query or export the local state offline and run [smart queries](#query-a-restored-contract) with `wasm`. |
| [Replay](#replay-a-finalized-block) | Execute supported transactions and block handlers, check the resulting state against the next signed header and optionally commit it. |
| [Test consensus](#mixed-validator-test) | Build `mixed-validator` with `localnet` and compare two Rust validators with two Go validators on a fixed test chain. |

### What we have verified

- **Mainnet replay.** From verified state at 79,255,001, Rust replayed
  **56,000 consecutive blocks** through 79,311,001. The run covered 15,030
  transactions and 767,649 writes. Every app hash matched the next signed
  header. A second archive confirmed all 39 store roots at the
  [recorded checkpoints](docs/replay.md#mainnet-replay).
- **Gas accounting is partial.** In the final 1,000 blocks of that run,
  Rust independently reproduced gas used for 115 of 225 transactions.
  Weekly epoch transitions, active minting, active superfluid state
  and some incentive schedules still [stop replay](docs/replay.md#epochs-and-twap).
- **Mixed validators.** In an extended [local run](docs/mixed-testnet.md),
  all four nodes agreed on **407 blocks and 520 successful transactions**.
  Each validator proposed and signed blocks. The chain stopped committing
  when two went offline and resumed when quorum returned.

## Try the recorded blocks

Use Rustup with the [pinned toolchain](rust-toolchain.toml) from the
repository root. The first command checks recorded blocks and state
proofs without a live RPC server. The second runs the default workspace
suite, including swap quotes and replay fixtures.

```sh
cargo test --locked -p osmosis-verify --test recorded
cargo test --locked --workspace
```

See [the fixture guide](docs/fixtures.md) for the captured heights, Go
comparisons and instructions for regenerating the recordings.

## Read live data

```sh
cargo build --locked -p osmosis-rs
./target/debug/osmosis-rs --help
```

HTTPS requests use the system `curl`. Choose a recent height H and set
`HEIGHT` and `HASH` to that height and its 32-byte header hash in hex.
Obtain the hash independently of the RPC server. The default trust period
is seven days with ten seconds of clock drift. Historical test checkpoints
use a fixed clock and should stay in the tests.

The server must retain H and the signed successor at H + 1. The two-block
`follow` example also needs H + 2. Set `OSMOSIS_RPC` to use another HTTPS
archive. To space requests by 1.5 seconds, put `--rpc-interval-ms 1500`
before the subcommand. Local `--state` queries take no RPC options.

```sh
osmosis_at_checkpoint() {
  ./target/debug/osmosis-rs --rpc "${OSMOSIS_RPC:-https://rpc.osmosis.zone}" \
    --trust-height "${HEIGHT:?set HEIGHT}" --trust-hash "${HASH:?set HASH}" "$@"
}

osmosis_at_checkpoint follow --blocks 2
osmosis_at_checkpoint stores
osmosis_at_checkpoint supply --denom uosmo
osmosis_at_checkpoint balance --address osmo1ykzdxdwpudgy4lew7mpae9cfayk4m9lrzz3kqc --denom uosmo
osmosis_at_checkpoint pool --id 1
osmosis_at_checkpoint pool --id 833
osmosis_at_checkpoint pool --id 1136
osmosis_at_checkpoint fee --token-in uosmo --token-out uion --amount 1000000
```

Each command emits JSON. `follow` checks adjacent validator sets and commits,
block part sets, transaction and evidence roots, previous results and consensus
parameters. It emits one line per verified block. State commands read at H
using the app hash in header H + 1. Invalid proofs stop the read.

- `stores` verifies each store root and recomputes the multistore commitment.
  The store list is specific to [v33](https://github.com/osmosis-labs/osmosis/blob/v33.0.0/app/keepers/keepers.go).
- `supply` reads the total bank supply of one denomination.
- `balance` returns a decimal string in base units for an account or
  contract. The RPC path requires a proof even for a missing balance.
  Add `--spendable` to include a `spendable` coin alongside `balance`.
  This reads the account record at the same height. For continuous,
  delayed, periodic and permanent vesting it uses the committed
  `downtimedetector/last_block_timestamp` and subtracts the remaining
  locked amount after delegated vesting. Missing time data, an unknown
  account type or an invalid proof stops the query.
- `pool` returns the number of allocated IDs and selected fields from Balancer,
  Stableswap, or concentrated liquidity pools. Weights reflect stored state
  before any time adjustment. CosmWasm pools expose only their route and ID.
- `fee` reads the [directional taker fee](https://github.com/osmosis-labs/osmosis/blob/v33.0.0/x/poolmanager/taker_fee.go).
  A proven missing pair selects the default. The amount is gross input in base
  units. With `--exact-out`, supply the net input the pool must receive.
  The calculation assumes a non-exempt sender and excludes swap pricing,
  pool spreads and transaction fees. It does not check that a trading route exists.

## Quote a swap

Specify amounts as integers in the smallest token units. The same command
works with a local database in place of the RPC checkpoint.

```sh
osmosis_at_checkpoint quote --id 2 --token-in uosmo --token-out uion --amount 1000000
asset=ibc/E6931F78057F7CC5DA0FD6CEF82FF39373A6E0452BF1FD76910B93292CF356C1
osmosis_at_checkpoint quote --id 1092 --token-in "$asset" --token-out uosmo --amount 17841464150
osmosis_at_checkpoint quote --id 1092 --token-in "$asset" --token-out uosmo --amount 252609623 --exact-out
```

By default `--amount` is gross input, including the directional taker fee.
With `--exact-out`, it is the desired output. The JSON includes the fee,
net input, output and pool-specific details. Quotes assume a
non-exempt sender and exclude transaction fees, contract hooks and other
transactions. They are read-only estimates at the stated height.

Balancer quotes use the stored weights and reject pools with a smooth
weight change schedule. Stableswap uses the stored scaling factors and a
36-place reserve solver. Both report the pool spread factor.

Concentrated liquidity quotes include the projected pool state and the
spread charged across all ranges. They use 36-place square root prices and
18-place liquidity.
Each range uses adjacent IAVL leaves to locate its next initialized tick.
A quote fails if any required proof is missing, if the full amount cannot
be filled, or if it needs more than 256 steps. This work limit belongs to
the client.

## Quote a route

Supply one `--hop ID:DENOM` per pool in trading order. The first hop
takes the input token, then each hop spends the entire output of the
previous one. Here the intermediate token is uosmo.

```sh
atom=ibc/27394FB092D2ECCD56123C74F36E4C1F926001CEADA9CA97EA622B25F41E5EB2
osmosis_at_checkpoint route --token-in uion --hop 2:uosmo --hop "1:$atom" --amount 1000000
osmosis_at_checkpoint route --token-in uion --hop 2:uosmo --hop "1:$atom" --amount 1000000 --exact-out
```

For `--exact-out`, the calculation starts at the final output and works
backward. JSON always lists hops in trading order, including each fee in
that hop's input denomination. Quotes are limited to eight distinct pools.
Reusing a pool would require simulating its changed state.

## Restore a snapshot and query it offline

Use a Cosmos SDK format-3 snapshot for the same height as your
trusted header. A dump contains a protobuf file named `_snapshot` and
numbered chunks beginning at `0`. A provider's archive of a Go node home
contains a different database format. For a stopped local Go node that
retains height H, export the state with the matching version of osmosisd.

```sh
osmosisd snapshots export --height "$HEIGHT"
osmosisd snapshots dump "$HEIGHT" 3 --output snapshot.tar.gz
osmosis_at_checkpoint restore --snapshot snapshot.tar.gz --output osmosis-state
./target/debug/osmosis-rs --state osmosis-state stores
./target/debug/osmosis-rs --state osmosis-state pool --id 1136
```

Pass the original archive from the dump command or its unpacked directory.
For an archive, allow temporary disk space for the numbered chunks beside
the new database. Restore removes these files when the import ends.

The restore command verifies the header at H + 1 over HTTPS. It streams the
snapshot into a private directory beside the requested output, checks
chunk and stream digests, imports all 39 IAVL stores and compares their app
hash to that header. It also checks the Wasm and IBC client binaries against
checksums in the restored state. The output path must be new. Keep enough
disk space for both the input dump and the resulting database.

Restore publishes the checked directory on Linux, macOS and Android.
If another process creates the destination first, restore leaves it
untouched. [Snapshot checks](docs/fixtures.md#snapshot-verification)
include reopening the staged database and checking its persisted root.

Local `--state` queries make no network requests. Protect this directory.
Opening it checks root metadata without rechecking every stored byte.
The default backend is redb. For RocksDB, add `--features rocksdb` to
the build before restoring. It needs a C++ compiler and libclang. Use
the same backend for every command that opens the database.

## Export a committed local snapshot

Run the same build that opens your trusted database. Choose a new output
directory on a filesystem with enough room for the complete dump.

```sh
./target/debug/osmosis-rs --state osmosis-state export --output snapshot-copy
```

Export pins the latest committed version and streams the 39 IAVL stores
through the shared SDK writer. It checks the Wasm and IBC client binaries
against their on-chain checksums, then publishes the directory containing
`_snapshot` and numbered files. A missing or changed binary stops publication.
The JSON output gives the state height, app hash, format, chunk count and
digest of the compressed stream. That digest can change with compression.
To authenticate the exported state, restore it into a fresh directory using
a trusted checkpoint at the exported height.

### Cross-check the exported state

A Rust export at height 79,255,600 went through the Go snapshot store and
back into Rust. All 39 roots and 1,759 Wasm binaries matched.
[Repeat the comparison](docs/fixtures.md#cross-check-the-exported-state).

## Query a restored contract

Build with `wasm` to query an existing CosmWasm contract or replay blocks
that call contracts. The pinned toolchain meets the VM's Rust 1.99
minimum. For a RocksDB restore use `--features rocksdb,wasm` instead.
This example asks pool 3497 for its reserves.

```sh
cargo build --locked -p osmosis-rs --features wasm
./target/debug/osmosis-rs --state osmosis-state smart \
  --contract osmo147h5x9pcj7lm0cttlaefx6sqq5vdfnmwfcqxkmjd7exqm9gc7grqhr75m0 \
  --msg '{"get_total_pool_liquidity":{}}'
```

The VM checks the contract code against its on-chain checksum and runs
with bounded memory and host calls. Unsupported queries stop execution.
See [contract queries and limits](docs/replay.md#contract-queries).

## Replay a finalized block

Use a database retaining H, the trusted header at H and an archive
serving blocks through H + 2. Enable `wasm` for contract execution.
The first command previews H + 1 and
discards the writes after checking the results and app hash against
H + 2. The second saves the verified block.

```sh
osmosis_at_checkpoint replay --database osmosis-state
osmosis_at_checkpoint replay --database osmosis-state --commit
```

A preview can use a retained earlier height. For `--commit`, H must
match the latest database state. Use `--commit --blocks N` for a batch
of up to 1,000 blocks. Earlier commits survive a later failure. Resume
with a new trusted checkpoint at the last committed height. Add
`--trace-roots` to print proposed per-store roots to stderr.

Check `metered_txs` against `txs` in each JSON line to see how many gas
charges Rust recomputed. Replay checks result codes, response data and
gas wanted. Full transaction admission and independent verification of
proposed evidence remain outside its scope. See [replay coverage and
limits](docs/replay.md) for the supported paths.

## Mixed validator test

Follow the [testnet guide](docs/mixed-testnet.md) to build the Go fixture
from the pinned v33.0.0 checkout. With `target/osmosis-fixture` in place,
run the same scenario as CI.

```sh
cargo build --locked -p osmosis-rs --features localnet,wasm --bin mixed-validator
python3 -B scripts/mixed.py --go target/osmosis-fixture \
  --rust target/debug/mixed-validator --swaps --batches 2
```

The test covers signed transfers, token factory operations, delegation,
two-way native concentrated liquidity swaps, transaction rejection,
restarts and quorum recovery. The extended run used `--batches 128`.
Swaps use the gas meter enabled by `wasm`. Neither swap invokes a contract.
The fixture uses fixed voting power, omits the hourly epoch and disables
ProtoRev backrunning for the swaps. The Rust validator rejects upgrades,
evidence and changes to the validator set.

## Crates and reference data

| Crate | Responsibility |
| --- | --- |
| [`osmosis-rs`](crates/osmosis-rs) | CLI, JSON output and the optional `mixed-validator` binary |
| [`osmosis-verify`](crates/osmosis-verify) | Block verification, store inventory and authenticated reads |
| [`osmosis-state`](crates/osmosis-state) | Persistent state, snapshot import and export, guarded commits |
| [`osmosis-app`](crates/osmosis-app) | Pool math, fees, application execution and the test network adapter |

[`osmosis_state::MODULES`](crates/osmosis-state/src/lib.rs) selects the
Osmosis SDK fork at `v0.50.14-v30-osmo`, IBC-Go v8.8.0, packet forwarding
v8.2.0, x/evidence v0.1.1, wasmd v0.54.12 and the v33 token factory.
[cosmos-sdk-rs](https://github.com/iqlusioninc/cosmos-sdk-rs) supplies
the common SDK rules, verifier and CometBFT node. Only `localnet` adds
the node to the build. [celestia-rs](https://github.com/celestiaorg/celestia-rs)
supplies protocol types and IAVL storage. [go-compat-rs](https://github.com/iqlusioninc/go-compat-rs)
provides Go-compatible decoding and Unicode rules.

See the [replay reference](docs/replay.md), [recordings and checkpoints](docs/fixtures.md)
and [Go/Rust testnet guide](docs/mixed-testnet.md).

## License

Apache-2.0 OR MIT. See [NOTICE](NOTICE) for attribution.
