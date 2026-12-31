# Run a mixed Osmosis testnet

Two Rust processes and two Go processes propose blocks, gossip transactions
and vote over loopback. The Rust processes run the Osmosis application in
this workspace with the CometBFT node crates from
[cosmos-sdk-rs](https://github.com/iqlusioninc/cosmos-sdk-rs). The Go processes run
[Osmosis v33.0.0](https://github.com/osmosis-labs/osmosis/tree/v33.0.0)
with its CometBFT implementation.

Use a disposable development machine with Rustup, Python 3, Go with CGO
enabled, and a C compiler. Run the commands from the root of this repository.
The Go checkout supplies Osmosis's module replacements. If you already have
the pinned checkout, set `osmosis` to its absolute path and skip the clone.

```sh
root=$PWD
osmosis="$root/target/osmosis-v33"
mkdir -p target
git clone --branch v33.0.0 --depth 1 https://github.com/osmosis-labs/osmosis.git "$osmosis"
(
  set -e
  cd "$osmosis"
  test "$(git rev-parse HEAD)" = da679e44f2442a5e34a07687f96c4e3369fb2347
  GOWORK=off go build -mod=readonly -o "$root/target/osmosis-fixture" \
    "$root"/crates/osmosis-rs/testdata/mixed/*.go
)
cargo build --locked -p osmosis-rs --features localnet,wasm --bin mixed-validator
python3 -B scripts/mixed.py --go target/osmosis-fixture \
  --rust target/debug/mixed-validator --swaps
```

For a smaller build, use `--features localnet` and omit `--swaps`. The
`wasm` feature includes the keeper gas meter for swaps. Both pools are
native concentrated-liquidity pools. The test does not run a contract.

The default run uses a private temporary directory under `target/`. To
inspect the snapshot, signed transactions, node homes and logs afterwards,
pass `--dir target/my-new-run` with a path that does not exist. Each run
creates fresh private keys. Never publish a run directory or supply real
keys. Use `--batches 32` for a longer run. The default is four bank
batches and the accepted range is 2 through 128.

CI builds the Go helper from the pinned v33.0.0 module and runs two bank
batches with both swap directions.

## What the test checks

The Go fixture creates four equal validators, four funded user accounts
and a committed seed at height 1 on `osmosis-rs-local-1`. The Go nodes
start with copies of the closed database. Each Rust node imports the SDK
snapshot, checks its root against genesis and persists its own state.
The first block agreed over P2P is height 2. Go signs user transactions
offline. Each validator signs its own votes and proposals.

- Each bank batch sends one signed transfer through each node. The test
  submits transactions with bad signatures and stale sequences and
  requires all four nodes to reject them. It also requires the Rust
  nodes to reject a delegation that would change voting power.
- The harness kills and restarts a Rust process and then a Go process.
  In each case the other three must advance and the restarted node must
  catch up from its existing home. The harness then stops one validator
  of each kind together, checks that the remaining two stop committing,
  and requires progress when quorum returns.
- A user creates a token, mints and burns it, sets its metadata and
  changes its administrator. A small delegation exercises staking while
  keeping the voting powers fixed. With `--swaps`, two funded pools
  route `uosmo` through `uatom` to `uusdc`, then route part of the
  proceeds back to `uosmo`.
- The comparison covers every height from 2 through at least 51, including
  the header committing the first block-50 fee distribution. All four RPC
  servers must agree on block IDs, application and results hashes,
  proposers, commit signers, transactions and each result's code, data
  and gas. Each sampled ABCI application root must match the following
  header. Every submitted valid transaction must occur exactly once,
  every validator must propose and sign, and each noninitial last commit
  must include at least three distinct validators.

## Scope

The test validator accepts only the fixture chain and numeric loopback addresses.
Peer discovery is off. The seed uses native `uosmo` fees, omits the hourly
epoch and disables ProtoRev backrunning for the swap fixture. Rust checks
one directly signed message per transaction, requires metered success,
and conservatively counts requested gas against the block limit. It
rejects unsupported transactions, evidence, upgrades and validator changes.
The test validator exposes CometBFT RPC and ABCI Info. It does not implement
general SDK queries or compare uncommitted event and log fields. This is
a local interoperability test. It cannot operate a mainnet validator.
