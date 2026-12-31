# osmosis-rs

An experimental Rust port of [Osmosis v33.0.0](https://github.com/osmosis-labs/osmosis/tree/v33.0.0).
It follows `osmosis-1` from a trusted header, verifies state proofs, restores
snapshots, and quotes swaps in all three native pool models. It can replay a limited
set of finalized blocks and compare its computed app hash with the next
signed header. The default binary is a verifier and replay tool.

A separate [mixed testnet](docs/mixed-testnet.md) runs two Rust validators
and two Go Osmosis v33 validators on loopback. It uses the shared SDK's CometBFT
consensus, networking, execution and RPC crates with Osmosis state and
transaction handlers. This experiment uses disposable keys and a fixed
validator set. Keep production keys and funds off it.

`osmosis_state::MODULES` selects the Osmosis SDK fork at `v0.50.14-v30-osmo`,
upstream ibc-go `v8.8.0`, wasmd `v0.54.12` and the token factory bundled
with Osmosis `v33.0.0`. State import, transfer handling and Wasm address
calls use this same release selection. Shared
[cosmos-sdk-rs](https://github.com/iqlusioninc/cosmos-sdk-rs) crates
supply integer and fixed-point arithmetic, delegation exchange rates, reward
allocation, denomination rules, store keys, bank index updates, commitment
proofs, missed-vote accounting and Wasmd event normalization. The SDK
uses [go-compat-rs](https://github.com/iqlusioninc/go-compat-rs) for
Go JSON and base64 decoding. Coin validation uses the Go 1.26 Unicode
15.0 tables selected for Osmosis v33. Both 18- and 36-place fixed-point
calculations use the same half-even rounding operation. Stableswap
ratios and concentrated liquidity spot prices use the SDK division
helper with 36 extra digits before rounding. The conversion to an
18-place spot price then drops the lower 18 digits.
Osmosis selects the vote position relative to the bonding height and
leaves the stored offset unchanged.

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

Another 28 quotes at height 79,256,000 compare the Rust Balancer and
Stableswap calculations with the Go service. They include uneven weights,
different scaling factors, both trade directions and large reserve changes.
Twelve multi-hop comparisons use the Go router, including a three-pool
route that uses every native model.

A signed transition at 79,261,677 covers taker fee sharing. Each swap
route combines fees by token, applies direct agreements in preference to
registered alloyed assets and rounds each accrual down separately. The
test checks all four new records against the following header.

The replay tests use parent state proofs to compute writes for blocks
79,255,002, 79,255,337, 79,256,001 and 79,256,002. The bank transfer sets
the sender’s key for the first time and credits a previously empty uosmo
balance. Transfers, reward distribution and contract queries read both
SDK integer balances and legacy protobuf coins. Transfers write the
current integer format. The tests check transaction responses,
new nonempty values, including the account-number index, and deletions
against the next signed commitment.
Empty bank index entries are checked against their corresponding balance
keys because ICS-23 membership verification requires a nonempty value.
The full transition test for block 79,255,002 uses the database records
read during replay on a restored snapshot. It computes the app hash from
all 39 IAVL trees, checks the next signed header and commits in memory.
The signed root is
`177426EEBC8D35BE4256F13EA31BA4EE528B6FCA9181E5111CE40DC3D6901200`.
Omitting the account-number index or empty validator updates changes the
root even when those values are unchanged. Altering an empty bank index
also prevents the candidate from being saved.

The four blocks from 79,255,658 through 79,255,661 provide another replay
case. Each transition reads the same proven parent at 79,255,657 plus the
preceding Rust writes. Pool 9 trades twice with a concentrated liquidity
trade in between, followed by a split-route message on Balancer pool 3.

## Read live data

Build with `cargo build --locked`. HTTPS requests use the system `curl`.
Choose a recent height **H** and obtain its 32-byte header hash from an
independent source you trust. Set `HEIGHT` and `HASH` to those values.
Use an RPC that retains H and has committed at least H + 1. The default
trust period is seven days with ten seconds of clock drift.

For archives that limit requests, pass `--rpc-interval-ms 1500` before
the command. The follower and proof queries then share a minimum interval
of 1.5 seconds between request starts. By default reads start immediately.
Local `--state` queries do not accept RPC options.

```sh
osmo() {
  ./target/debug/osmosis-rs --rpc https://rpc.osmosis.zone \
    --trust-height "${HEIGHT:?set HEIGHT}" --trust-hash "${HASH:?set HASH}" "$@"
}

osmo follow --blocks 2
osmo stores
osmo supply --denom uosmo
osmo balance --address osmo1ykzdxdwpudgy4lew7mpae9cfayk4m9lrzz3kqc --denom uosmo
osmo pool --id 1
osmo pool --id 833
osmo pool --id 1136
osmo fee --token-in uosmo --token-out uion --amount 1000000
```

Each command emits JSON. `follow` checks adjacent validator sets and commits,
block part sets, transaction and evidence roots, previous results and consensus
parameters. It emits one line per verified block. State commands read at H
using the app hash in header H + 1. Invalid proofs stop the read.

Replay always reads a fresh commit and block. It reuses the validator keys
and voting powers when the previous signed header commits to the same set
for the next height. If the authenticated results root is empty, replay can
also skip that results request. It ignores event logs and proposer priorities.
The recorded run from height 79,256,000 needs eight RPC requests for two
steps including the checkpoint, down from eleven.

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
osmo quote --id 2 --token-in uosmo --token-out uion --amount 1000000
asset=ibc/E6931F78057F7CC5DA0FD6CEF82FF39373A6E0452BF1FD76910B93292CF356C1
osmo quote --id 1092 --token-in "$asset" --token-out uosmo --amount 17841464150
osmo quote --id 1092 --token-in "$asset" --token-out uosmo --amount 252609623 --exact-out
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
osmo route --token-in uion --hop 2:uosmo --hop "1:$atom" --amount 1000000
osmo route --token-in uion --hop 2:uosmo --hop "1:$atom" --amount 1000000 --exact-out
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
osmo restore --snapshot snapshot.tar.gz --output osmosis-state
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

The shared `cosmos-sdk-snapshots` reader checks the format-3 descriptor,
chunk hashes and compressed stream. The `cosmos-sdk-restore` adapter
imports the verified items into IAVL. Osmosis supplies the SDK version from
the v33 application, its store names, cache settings and trusted root.
The importer checks both code inventories, the persisted commit and the
working hash after reopening the staged database.

For remote state, the shared CometBFT follower checks the headers and provides
the CometBFT transport. Osmosis supplies its list of 39 stores and the
app hash from the next verified header to `cosmos-sdk-query`. This
library checks the ABCI response and uses `cosmos-sdk-proofs` for
the IAVL and multistore operations. The importer
uses an exclusive rename to publish on Linux, macOS and Android. A
directory created during restore is preserved. Publication on other
platforms is unsupported.

Subsequent `--state` queries use a trusted local directory and make no
network requests. Opening the database checks the root metadata. It does
not reverify every stored byte. Protect this directory from modification.
The default backend is redb. To create RocksDB databases, build with
`cargo build --locked --release --features rocksdb` and use the binary in
`target/release` for both restore and queries. This requires a C++ compiler
and libclang.

## Export a committed local snapshot

Run the same build that opens your trusted database. Choose a new output
directory on a filesystem with enough room for the complete dump.

```sh
target/release/osmosis-rs --state osmosis-state export --output snapshot-copy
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

At osmosis-1 height 79,255,600, a Rust export produced 584 format-3
chunks. We stored those chunks through the Osmosis SDK
v0.50.14-v30-osmo snapshot store and repackaged them with its Go
`DumpArchiveCmd`. Rust imported 411,319,126 IAVL nodes from that archive.
The signed header at 79,255,601 committed to the restored application root
`0CF7EC0C7758585A0F6B5ED8139674E6020C4D64BDC4F8A857AE837F7280F3A0`.

To repeat the comparison, keep the source database at the exported
height. Run the restore command above on the archive with a fresh
destination and a trusted header. Compare `--state DIR stores` for both
databases, including the state height, app hash and individual roots. For each
code directory, compare the filenames and verify that every filename is the
SHA-256 digest of its contents.
The recorded run matched all 39 roots and 1,759 Wasm binaries
(895,784,539 bytes). Both `08-wasm` directories were empty.

## Query a restored contract

The VM dependency requires Rust 1.99 or newer. Build with the optional `wasm` feature and the backend used at restore.
The following read-only query asks pool 3497 for its reserves.

```sh
cargo build --release --locked --features rocksdb,wasm
target/release/osmosis-rs --state osmosis-state smart \
  --contract osmo147h5x9pcj7lm0cttlaefx6sqq5vdfnmwfcqxkmjd7exqm9gc7grqhr75m0 \
  --msg '{"get_total_pool_liquidity":{}}'
```

The Stargate pool query reads the CosmWasm pool record using the
poolmanager route and the big-endian pool ID. Pool 3497 is checked
against the signed state at 79,257,862 and the exact JSON produced by
the Osmosis v33 Go codec. This returns the original initialization
bytes and does not query the contract. Replay of the trigger at
79,257,863 matched all three receipts and 69 writes for the block.

Contracts can query native reserves through poolmanager's
`TotalPoolLiquidity` route. The GAMM route covers Balancer and
Stableswap pools. Both read stored assets. Concentrated pools use
the pool account's current balances for its two tokens, including
changes earlier in the same transaction. The signed bank and pool
proofs for pool 1922 at 79,291,531 can be recorded with
`scripts/record_pool_liquidity.py`. Tests compare the response bytes
with the v33 Go codec. Querying a CosmWasm pool through this route
still requires a nested smart query.

The VM uses the local staking history for the block height and time. It
checks the Wasm file against the checksum in the code record before
compiling it. The host supports contract storage, Osmosis addresses and
bounded bank balance and supply queries. Native Wasm bank queries and the
CLI report raw supply. Module mints and burns apply the shared SDK
arithmetic to that raw total. The last burn removes the supply key.
The v33 Stargate bank `SupplyOf` route adds the signed
supply offset and floors the result at zero. The IBC rate limiter uses this
route to refresh channel quotas. At 79,267,171 the daily OSMO quota used
793,680,965,763,634 uosmo. The parent proofs contain 845,203,111,893,063
uosmo of raw supply and an offset of −51,522,146,129,429 uosmo. Regenerate
the fixture with `scripts/record_supply_offset.py`. Contracts can also
read Balancer, Stableswap, concentrated and CosmWasm pool records, compute an
arithmetic TWAP to the current block time and estimate exact input or
exact output routes in base units. Estimates allow up to eight hops and
include each directional taker fee. Exact input estimates require distinct
native pools. Exact output estimates work backwards from the requested
coin and return the gross input. They can revisit a pool and mix native
and CosmWasm pools, using the same read-only state for each visit.
The Go encoder in `scripts/quote_queries.go` supplies twelve request and
response pairs from the 79,256,000 recording. Unsupported host queries
stop execution.

At 79,292,500 a contract requested a route through pool 1212 in both
directions and then pool 1251. Replay matched the next signed header
after 178 writes. The offline test checks the reverse order of the first
two legs using recorded pool and fee proofs and simulated smart query
responses. The v33 estimate for these two legs was 926,103 units for
926,103 units out. Record the proofs with `scripts/record_pool_1212.py`.

The offline tests use the signed state at 79,256,258 for the TWAP and
quote calls. Pool 1221 followed by pool 1 returns 3,480,579 units for
the contract’s input of 3,333,333 units. The pool JSON fixtures use the
v33 Go protobuf codec.
The VM has a 32 MiB memory limit. Local resource limits are independent
of the fee a transaction would pay.

Wasm bank queries use the shared wasmd response encoder. AllBalances
visits the account in store order. Each coin consumes one host operation
and its key and value bytes. The complete response also consumes one
operation and its encoded size. A call has 32,768 host operations and
32 MiB of host traffic available, subject to the shared block limit.
An over-budget query fails as a whole. The tracking contract in block
79,259,660 read an account with 481 balances.

## Replay a finalized block

Use a database retaining H, a trusted header at H and an RPC that retains
the blocks through H + 2. The first replayed block is H + 1. The next header
commits to its results and state. Use the same build of the CLI as for restore.

```sh
osmo replay --database osmosis-state
osmo replay --database osmosis-state --commit
```

By default the command drops the candidate writes after verification.
To recheck a past block, select its parent with the original trusted
height and header hash. The command checks the retained IAVL roots at H
and leaves the latest state untouched. It fails if H is missing or pruned.

With `--commit`, H must be the latest database height. The command
persists each verified block. For multiple consecutive blocks
use `--commit --blocks N`. If a later block fails, earlier successful commits
remain. Use a checkpoint matching the resulting local height when resuming.
Add `--trace-roots` to print proposed per-store roots to stderr.

Replay counts votes in the Osmosis signing window using the previous
verified validator set. During the consensus update delay the last
commit can include a validator already in jail. The staking keeper
skips those votes. The slashing test compares the bitmaps and counters
for a new absence and an expired miss at 79,255,003 with the next
committed state.

When a validator passes both downtime thresholds, replay applies the
configured penalty to the voting power in the previous commit. It uses
the infraction height to select outstanding unbondings and redelegations
before jailing the updated validator. Replay clears its missed-vote
chunks, keeps its signing offset and computes its release time. EndBlock
updates the power index, validator set and staking pools. Replay stops
before scanning more than 1,024 chunks for one validator.

The BeginBlock evidence hook processes duplicate votes and light client
attacks reported by the finalized block. It checks the age and signing
record, charges outstanding unbondings and redelegations in keeper order,
then updates the validator, pool balances, distribution records and
tombstone. A second report in the same block sees the first result.
Historical records include the post-penalty shares and tokens even when
the destination of a redelegation stays active. The next block uses
the signed validator set to recover the earlier voting power.
Replay limits each staking index scan to 8,192 records, with at most
64 KiB and 256 entries per unbonding or redelegation.

Before transactions, replay checks the first authorization expiry and
deletes each expired queue entry and its message authorizations. Grants
expiring exactly at block time remain queued until the next block with
a later timestamp. The Osmosis SDK drains the entire expired range.
Replay stops on candidates exceeding 4,096 rows, 64 KiB per queue value
or 8 MiB of deletion keys.

At the end of each block, replay uses ordered reads to drain the staking
queues up to and including the block time. Validator unbonding runs first
and also checks the scheduled height. It retains held validators in order,
removes completed ID indexes and preserves the IDs in the saved validator
record. The validator queue accepts up to 256 addresses and 4,096 IDs
per block.

When a queued validator finishes with no shares and no tokens, replay
removes its staking indexes and runs the v33 removal hooks. For listed
operators, the recovery lock resets a third-party withdrawal address
before commission is paid. The operator and the configured recovery
account remain valid destinations. Distribution credits fractional
commission and residual rewards to the community pool, pays whole
uosmo through the bank keeper and deletes this validator's history.
Slashing drops the public-key relation and retains signing history.
Replay limits the combined historical reward and slash event deletions
to 4,096 records per block. Unsupported payouts or missing proofs stop
replay before publishing the completion.

Replay then pays unbonded funds to existing base or standard vesting
accounts and updates redelegation indexes. These two queues share a
limit of 256 records per block. All three queues have limits of 64 batches
and 64 KiB per record or batch. The signed block at 79,255,449
and its successor check a 70 OSMO unbonding against pre-state and
post-state proofs. Empty bank and staking index values are checked against
their primary records. Local replay also reproduced the signed IAVL root
including both indexes.

A continuous, delayed, periodic or permanently locked account receives
staking refunds through the shared SDK bank and vesting keepers.
Replay requires the unbonded pool account and checks token factory
hooks before debiting it. A configured hook stops replay. The refund reduces
delegated free coins before delegated vesting coins. Each payout rewrites
the account and its number index. The limit is 128 KiB per encoded vesting
account. Clawback accounts remain unsupported.

Running `go run /path/to/osmosis-rs/scripts/record_bank.go spendable`
from the Osmosis v33.0.0 checkout reproduces the bank query fixture in
`crates/osmosis-app/src/bank/spendable.json`. It covers seven account
cases, four denominations and nine block times.

To compare all 20 account encodings with Osmosis v33.0.0, run

```sh
root=$PWD
(cd ../osmosis && GOWORK=off GOEXPERIMENT=nojsonv2 go run -mod=readonly "$root/scripts/vesting_refunds.go") |
  cmp - crates/osmosis-app/tests/fixtures/vesting-refunds.tsv
```

Osmosis validator preferences use `MsgSetValidatorSetPreference` and
`MsgDelegateToValidatorSet`. Replay rounds each stored weight with the
v33 significant-digit rule. It splits native stake among bonded, unjailed
validators in keeper order and gives the last eligible validator the
remainder. Without stored preferences it derives the weights from existing
delegations at their fractional token values. Replay supports up to 256
preferences or fallback delegations and stops on unsupported inputs.

At height 79,280,846 a single transaction replaced a preference and
delegated 12,000 OSMO. The offline test verifies both signed message
responses, the new preference, the stake, the rewards and the balances.
Refresh the proofs with `python3 scripts/record_valsetpref.py "$RPC"`.
From the v33 Go checkout, run `scripts/valsetpref.go` from this repository
to regenerate the 17 keeper comparisons in `valsetpref.tsv`.

Replay handles native MsgDelegate transactions to bonded, unbonding
and unbonded validators with a positive exchange rate. It settles rewards
on the old stake, transfers the new principal and initializes the next
reward period at the updated share price. The transaction at 79,255,753
delegates 11,950 OSMO and collects 547,936 uosmo. Its updated validator
record enters staking history one height later. The voting power takes
effect two heights later. The test checks both validator hashes and the
proposed writes against signed headers and parent and successor proofs.
Each height reads the current staking record of every bonded operator.
A stake change can alter tokens and shares even when voting power stays
the same. A regression over the signed 79,260,989 parent checks both
fields at the next height after two small synthetic withdrawals.
When the parent has a validator rotation, history follows its committed
updates. A removed key must belong to the prior set and have no last-power
entry. A joining key must resolve to a bonded operator with matching power.
Replay checks both validator hashes before publishing the history.
BeginBlock uses the signed set for voting and records the last bonded
operators after penalties. An operator jailed at this height still appears
in that history with the jail flag set. At the following height replay
uses the signed voting power to check the prior set before applying the
delayed removal. A changed power in an ordinary, unjailed history record
must still agree with the signed header.

When a stake change can affect membership, EndBlock reads the last
powers and scans the updated power index in descending order. It stops
at zero power or the configured validator limit. Replay supports up to
256 validators in each set. The shared SDK selects new bonds, orders
departures by operator address and nets the pools using whole token
balances, including the remainder below one voting-power unit. The node
updates the queue, unbonding IDs and signing records in the same cache.
Any failure discards that cache. Power increases confined to existing
members use a delta against the committed total.

The seven examples in `staking/tests/rotation.json` use synthetic
validator records. They include a returning validator, two departures
at one height, a tie and a rotation with no net bank transfer. Run
`go run /path/to/osmosis-rs/scripts/record_rotation.go` in the Osmosis
v33.0.0 checkout to reproduce the staking and slashing store changes
and the staking keeper's calls to the bank. Add the argument `downtime`
to reproduce six vote-window cases and their pre-EndBlock staking history in
`staking/tests/rotation/downtime.json`. The `unjail` argument records eleven
`MsgUnjail` cases in `staking/tests/rotation/unjail.json`. These compare
the Amino message, handler gas, ABCI code, end-block writes and staking
pool balances. The `evidence` argument records 19 BeginBlock cases in
`staking/tests/rotation/evidence.json`. The comparison covers writes
before and after validator selection and the historical validator rows.
It also covers the keeper error when a full redemption removes an unbonded
destination before the penalty looks it up again. The `penalties`
argument records nine charged downtime cases in
`staking/tests/rotation/penalties.json`, including the infraction-height
boundary, reduced voting power and a fraction that rounds down to zero.

Replay verifies that the signer controls the validator and applies the
SDK self-delegation and signing rules at the block timestamp. Once an
operator withdraws its last shares, the keeper reports the missing
self-delegation before computing an exchange rate. A validator that
never bonded can lack a signing record. Failed reads stop replay.
A successful message clears the jail flag, and
EndBlock ranks the operator for the next set. Gas checks cover a
single signed unjail with a stored key and native fee.

Replay also handles a signed `MsgEditValidator` from the operator. It
applies the shared SDK description rules, checks the commission floor,
the 24-hour interval and rate limits, and validates increases in minimum
self-delegation against the operator's tokens. Both parameter reads on
a valid commission change count toward gas. The recorder's `edits`
argument regenerates 15 v33 keeper examples in
`staking/tests/rotation/edits.json`, including the Amino sign bytes, ABCI
codes, handler gas and the final staking records.

Replay supports an operator's signed `MsgCreateValidator` with an Ed25519
consensus key and a native self-bond. It initializes staking, distribution
and slashing records, then ranks the operator using the final stake at
EndBlock. A failed self-bond rolls back all three stores and retains the
gas charged before the bank rejection. Gas checks cover a single message
with an existing signer key and a native fee. The recorder's `creations`
argument rebuilds the 16 examples in `staking/tests/rotation/creations.json`.
They compare Amino sign bytes, response codes, gas and the final store
changes, including pool balances and changes in validator membership.

To refresh the extra
parent proofs, run `python3 scripts/record_validators.py HTTPS_RPC_URL`
with an archive that serves the recorded heights.

Replay checks gas for a single native MsgSend with a classic signature
and either a native fee or a registered fee quoted by a Balancer or
concentrated liquidity pool. The Balancer keeper tests for existence
before reading the GAMM record. The concentrated liquidity keeper
reads its decimal-ID record directly.
For a rejected debit it keeps the ante writes, including the fee and
sequence increment, and discards all message writes. At 79,271,163
the signed result confirms code 5 and 98,224 gas. The fixture checks
both fee balances and the unchanged native balance against the next
signed state. Other alternative fee pool types have no exact gas check.

Replay accounts for the intermediate account writes when
the sender sets a key or the transfer creates an account. The three v33
cases cover a new recipient at 79,260,317 (104,250 gas), a first signature
and an emptied balance at 79,260,332 (99,533), and an existing recipient
at 79,260,503 (90,555). The offline tests check the absent uosmo send
override against each signed bank root using a native IAVL trace.
Refresh the RPC responses with
`python3 scripts/record_send_gas.py HTTPS_RPC_URL`.

With a native fee, replay also checks gas for direct and legacy Amino
delegations and for batches of delegations and single-coin native sends.
Each message sees the previous message's bank and account changes. A
later rejection discards those changes but still charges for earlier
work. The shared SDK meter charges
for intermediate reward periods, repeated account reads and the two bank
transfers before staking writes the new shares. It charges the final
smart-account parameter read as part of the post-handler. A failed store
read or incomplete proof stops replay. A message that exhausts gas keeps
only the ante writes.

The direct delegation at 79,261,349 uses 332,674 gas.
The 17-byte memo at 79,260,112 triggers another parameter read, bringing
the total to 330,944 gas.

The signed cases at 79,262,161 and 79,262,320 cover a paid reward
(386,413 gas) and a failed delegation (300,272 gas on a 300,000 limit).
The second case also checks both fee balances, the sender account and
the unchanged staking records. In a separate test, changing the first
validator to jailed and unbonded routes the deposit to the non-bonded
pool. The keeper deletes the old power rank and skips insertion. The
same modified parent in Go and Rust uses 382,982 gas. With the jail
flag cleared, both unbonded and unbonding validators use 386,404 gas.
That includes writing the new power index entry.
Refresh the fixtures with
`python3 scripts/record_delegate_gas.py HTTPS_RPC_URL`.

One or more `MsgWithdrawDelegatorReward` messages with an existing account
key and native fee share the transaction meter. Closing one period and
initializing the next charges for the intermediate history, payout and
community pool.
At 79,277,051 the withdrawal used 274,646 gas. At 79,278,007 the community
pool write brought consumption to 254,542 on a 140,000 limit. The fee and
sequence changed, while the payout and reward records rolled back.
The three withdrawals at 79,290,706 exhausted a 750,000 limit on a
write that brought gas used to 764,725. All three payouts rolled back.
The two withdrawals at 79,290,823 used 535,586 gas. Each message reads
the balances and reward records left by the preceding message. The
post-handler runs once for the transaction. Refresh the four examples with
`python3 scripts/record_withdraw_gas.py HTTPS_RPC_URL`.

A redelegation from a jailed, unbonded validator to a bonded validator
can complete immediately. At 79,260,482 it paid 729,149 uosmo in rewards
and moved 3,354,043 uosmo between staking pools. Only the destination
changed voting power. The test checks the signed result, the reward
periods and the delegation records. Both neighboring values in the
incoming redelegation index are empty. The offline test models that
lookup and checks rejection when the delegator already has stake in
transit. Database replay reads the index and reproduced the signed
application hash including all 40 writes.

A move between two bonded validators leaves the pool balance alone.
At 79,238,156 the delegator moved 10,000,000 uosmo. The replay checks
the result code, response and requested gas against the signed result.
Post-state proofs cover both validators, the destination shares, the
redelegation record, the unbonding ID and its indexes, and the completion
queue. The test derives the two empty validator index entries from
the primary record and models the incoming lookup as above. A synthetic
second move checks that equal completion times keep separate entries.
For a jailed source already unbonding, the new entry inherits the
validator's original completion time and height. A test changes the
source status in the same parent and checks the queue and balances.
Redeeming the last shares of a jailed, unbonded validator removes its
indexes and settles its rewards immediately. When this happens during
redelegation the Osmosis keeper cannot find the source after crediting
the destination. It returns staking code 3 and rolls back both changes.
An unjailed validator outside the bonded set retains its power index
entry and can rejoin during validator selection.

Native `MsgUndelegate` can withdraw all or part of a delegator's
stake from a bonded, unbonding or unbonded validator. It settles rewards, moves any bonded payout into the
unbonded pool and schedules completion. The payout stays queued even
if the validator is removed. An unbonding validator retains its empty
record until its own completion. The same per-block limit covers
historical reward and slash records scanned during both removal paths. For self-delegation, the shared SDK evaluates the remaining
shares at the original exchange rate. An operator can withdraw down to
the minimum. Crossing below it jails the operator. Later messages see
the jail flag immediately, while the pool still follows the validator's
bond status until EndBlock. The withdrawal at
79,260,990 moved 179,796,874 uosmo and reduced the validator's power by
180. Both the result and the app hash matched the signed successor after
37 writes. Two withdrawals at the same height and completion time share
one record entry. Each still advances the ID counter and appends a
queue pair.

A cancellation can restore all or part of an unbonding delegation to
the same active validator. Replay uses the shared SDK to select the
first entry at the requested height and preserve any slash. It moves
tokens between the staking pools, settles rewards and leaves the time
queue and operation IDs intact. A synthetic case over the signed
79,260,989 parent restores 901 of 1,000 uosmo after a 99 uosmo slash.

Every 50th block distributes accumulated fees using the prior validator
set, including absent voters. Replay uses the shared SDK decimal coin
operations for power shares, commission and community pool rounding.
The recording at 79,270,450 checks the bank writes, community pool and
all three reward records for each of the 30 validators. The collector
can hold up to 32 denominations in this implementation.

A delegator can withdraw uosmo rewards. If the validator has no tokens,
the SDK credits the current period's rewards to the community pool and
reduces outstanding rewards before the withdrawal. The historical ratio
stays unchanged. The withdrawal sees both updated balances.
Replay splits the accrual at recorded slash events
(up to 128 per withdrawal), pays existing base accounts, credits fractional
change to the community pool and updates period references. The shared
keeper releases the previous reference before adding the new reward
ratio, as in the Osmosis SDK. Closing a period leaves one reference for
the validator. Reinitializing a delegation or recording a slash retains
the period separately. A full redemption deletes the starting record
without taking a new reference. Failed updates stay private. The two
withdrawals at 79,271,442 compare response order and writes with the
signed results and proven post-state.

At 79,262,034 the requested delegation was already gone. The shared
keeper returns staking code 19 after verifying the validator and proving
the delegation is absent. The fee and sequence change persist while
message writes are discarded. Missing proofs or invalid staking records
stop replay. Refresh the fixture with
`python3 scripts/record_absent_delegation.py HTTPS_RPC_URL`.

For IBC, replay verifies Tendermint headers against the selected trusted
height. At 79,256,564 the Columbus client advances from 5-31904924 to
5-31904925 using validators from 5-31904920. Replay checks the timestamp
at the tip as well as the trusted header in that case.

Client updates and packet processing read the active IBC client
parameters. They require an exact entry for 07-tendermint or the
single wildcard. An absent parameter record stops replay. For a
verified receive, the destination channel's upgrade boundary is checked
before its packet receipt. An older packet stops replay even if it
already has a receipt.

A verified update can also fill a gap below the latest height. Replay
checks both adjacent consensus states in the iteration index, including
earlier updates in the same block. The new timestamp must fall strictly
between them. The client keeps its latest height. A duplicate at any
stored height must match the complete consensus state.

At 79,256,286 two relayers present the same counterparty header
and packet. Each verified update prunes a separate expired record. The
second packet still requires a valid proof and returns a no-op receipt
without minting or calling the receiver twice. It verifies the remote signed header and
validator sets, records the new consensus state and host metadata, and
prunes at most one expired consensus state. Offline examples cover clients
for Gitopia, Lumera and XRPL EVM. The Wasm feature adds the packet paths
described below. Misbehaviour and client upgrades are outside this subset.

For the auction lane, a leading bid may bundle one or more single-signer
transactions up to the on-chain limit. Replay checks their exact bytes and
order against the block. When front-running protection is enabled, one
outside signer may precede the bidder. Once the bidder appears, every
remaining transaction must be theirs. Only the bidder's transactions must
share the bid's expiry at this height. Replay transfers the bid in ante
and runs each bundled transaction once during ordinary block execution.
Nonzero proposer fees and transfer hooks are unsupported.

The examples at 79,256,286 and 79,257,799 check the escrow transfers and
responses against signed headers. The latter includes a third-party swap
followed by three transactions from the bidder.

Replay supports empty blocks and up to 128 single-signer transactions,
with a limit of 128 KiB each and 8 MiB in total. Each transaction must
use secp256k1 signing. The replay limit is eight ordered messages, or
up to 32 if every message is a plain bank `MsgSend`. The signed batch
at 79,268,405 pays six recipients in nine sends. Its test checks the
ordered responses, two sender balances and nine recipient balances.
An explicit fee payer must decode to the signer's account. Replay uses
the SDK's address comparison for this check and retains the payer's
original spelling in sign bytes. Fees may use uosmo or a single
registered fee token. Replay verifies the registration
before paying the non-native fee collector in the original denomination.

Replay checks the day and week schedules before running the ordinary
keepers. The first block strictly past a daily deadline distributes fee
shares, swaps fee balances, updates the payout buffer, schedules TWAP
pruning, pays incentives and refreshes ProtoRev pool rankings. The first
successful transaction sees the epoch swaps in its post-handler. A late
block advances the schedule by one period.

At height 79,268,661 the daily hooks matched all 3,733 final writes of
the v33 Go epoch keeper. The block including its 61 transactions matched
the app hash in the next signed header. Epoch event parity remains
unverified. Replay stops on weekly transitions, active minting or superfluid
state, funded or expiring incentive groups,
expiring active gauges and custom lock reward receivers.

EndBlock processes an active TWAP pruning cursor after updating prices.
For each pool and asset pair it keeps the newest observation before the
cutoff and every observation at or after it. A block deletes at most 200
older entries, resuming at the same pool in the next block. Replay stops
if a contract pool has TWAP history outside the native v33 listeners.

The shared SDK checks delivery against the transaction's timeout height.
A transaction is still valid at that height. For nonempty transaction
memos the v33 adapter reads the current x/auth parameters and checks
the UTF-8 byte length. This limit is independent of the packet memo in
an ICS-20 message. The signed replay fixtures include proofs of the
parameter reads.

From height 75,640,600 replay checks both direct signers and the owners
of delegated actions against the two Osmosis v33 release lists.
The recovery lock expires at Unix second 1,806,451,200. The separate
freeze continues after that time. Recovery transactions requiring
a designated fee payer remain outside the self-paid subset.

Replay supports direct signatures and legacy Amino signatures for
native bank sends, withdrawals, exact-input and exact-output swaps
(including split routes) and ICS-20 transfers. A signed transfer of
50,000 uosmo at 79,255,633 checks the legacy bank field names, recipient and amount.
Direct signatures and size charges cover the original body bytes,
including unknown noncritical fields such as the padding in the bank
send at 79,272,323. Replay skips those fields only in the decoded
view. Legacy Amino rejects them. Both extension lists remain subject
to the existing application checks.

Direct and delegated `MsgSend` support a sorted list of positive coins.
Replay checks the default policy, each denomination override and the
absence of before-send hooks. It uses the shared Osmosis keeper order
and publishes writes only after all checks pass. At 79,259,124 a
token-factory send transfers 52,000,000 units of `t7s`. A spend-limited
grant must cover every denomination in the payment.

Both send messages check module recipients against the v33 registration
table before debiting the sender. `protorev` accepts direct payments.
Replay checks its existing account and permissions without treating it
as a signer. Regenerate the bank store comparisons by running
`go run /path/to/osmosis-rs/scripts/record_bank.go` in the Osmosis
v33.0.0 module.

`MsgCreateVestingAccount` creates a continuous or delayed account for
a new recipient. The SDK selects the v33 start time and the order of
the bank and account checks. A failed transfer discards all message
writes, including the account number allocation. Pass `vesting` to
the same Go recorder to compare 16 cases, including the legacy Amino
signing payloads. Replay does not yet calculate exact gas for creation.

The same keeper creates permanent locks and periodic grants. Each
period retains its original coin list. The account stores the sorted
total across periods and funding uses that total. The active SDK
selects when the bank checks send permissions, blocked addresses and
existing accounts. Pass `schedules` to the Go recorder for 30 cases
covering those checks, time boundaries and rollback. All three grant
messages use the shared SDK coin validation order.

`MsgMultiSend` accepts one input with multiple denominations. Each
output can have its own sorted coin list. Replay checks the totals of
every denomination, send flags and blocked addresses before the debit.
A configured tokenfactory hook still stops replay. Pass `multidenom` to
the Go recorder for 16 comparisons of Amino JSON, result codes and
account and bank changes, including repeated recipients and self-sends.

Both bank messages can credit existing continuous, delayed, periodic
and permanently locked accounts. The stored address must match the
recipient. The schedule, account number and delegation fields stay
unchanged. Pass `receivers` to the Go recorder for nine cases including
repeated recipients and a transfer to both new and existing accounts.

An ordinary secp256k1 signer with a standard vesting account can use
`MsgDelegate`, `MsgSend`, single-input `MsgMultiSend`, `MsgCreateDenom`,
`MsgChangeAdmin` and `MsgSetDenomMetadata`.
Replay checks the locked balance at block time before paying fees and
before each ordinary transfer. Self-sends must cover the full debit. A delegation
can use locked coins. The bank updates delegated vesting and free
balances, preserving the original schedule, account type and signing
records. Later sends use the updated lock. A fee shortfall stops
admission. Other messages and smart-account authenticators remain
unsupported for these signers.

Run `go run /path/to/osmosis-rs/scripts/vesting_sends.go` in the v33.0.0
checkout to reproduce `crates/osmosis-app/src/replay/send/signed-vesting.json`.
The fixture contains 32 signed transactions on an isolated Go app.
It compares bank and account changes, result codes and the gas used by
20 native transfers and batches that reached message execution.

Pass `factory` or `factory-fee` to reproduce `signed-factory.json` or
`signed-factory-fee.json`. The v33 registration keeper checks native supply
and bank metadata before charging the optional community pool fee and
creation gas. It installs the bank metadata, administrator and creator
index together. Replay uses spendable funds for the creation fee. A failed
batch discards all registrations and pool credits but keeps the transaction
fee and sequence change. Invalid denomination syntax stops replay before
ante writes. The 28 signed Go cases compare result codes, gas for the 24
admitted transactions and recorded store changes, including a successful
retry after rollback.

Pass `factory-fee-oog` for `signed-factory-fee-oog.json`. The six signed
single-create transactions cover direct signing with a fresh public key
and with a public key already on the account. The recorder probes ante and
keeper gas in disposable caches and records the final receipt from v33
SimDeliver.
When the fee's blocking hook catches its gas panic, the classic post-handler
adds the flat smart-account parameter read charge before it unwinds.
Tracking-hook exhaustion unwinds during the bank send and skips the
post-handler. Replay resolves the recovered blocking outcome only for one
metered native create from a base account.

The legacy Amino creation fixture covers the same fee and gas paths for a
signer whose public key is already on the account. It also covers an empty
subdenom, which the v33 sign document omits.

Pass `factory-authority` for `signed-factory-authority.json`. The 18 signed
cases compare current administrator checks, metadata changes, handoffs and
rollback. Replay validates every bank unit and alias before admission and
looks up authority in the current transaction cache. Only the administrator
record changes on handoff. The creator index stays with the original account.

Pass `factory-supply` for `signed-factory-supply.json`. Native mints and
burns use the shared v33 supply keeper. An administrator can mint to a
new or existing account and burn spendable coins from a different holder.
The 42 signed transactions cover direct and legacy Amino signatures, a
burn to zero supply, reissue, and rollback. They compare result codes, gas,
response bytes, supply, balances and recipient account allocation.
Configured token factory send hooks stop replay.

Pass `factory-force` for `signed-factory-force.json`. The current
administrator can move factory coins between holders. Replay checks and
loads registered module accounts in name order, then applies the bank
keeper's spendable balance checks and recipient allocation. A zero-amount
transfer can still create a recipient account. A rejected transaction
discards message writes, including any module account allocations. The 30
signed Go cases cover both signing modes, early and late module rejection,
recipient creation and gas exhaustion during the module scan.

Pass `stake` to the same recorder to reproduce `signed-delegations.json`.
It runs 24 signed transactions against a local validator. The Rust tests
compare every result code, gas total and recorded change to the bank,
account, staking and distribution stores. The cases cover all four
standard vesting schedules, including successful batches and rollback
after the bank refuses a debit.

A transfer to a new address creates
a base account using the same counter and index as an incoming voucher.
Repeated outputs reuse the account. A proven absent collections counter
starts at zero on Osmosis. Missing proofs, malformed records, counter
overflow and occupied numbers still stop replay. Signer updates replace the
old number index even if its address is unchanged. At 79,258,029 the transfer of
6,013,464,549 uosmo created account 4,735,537. The test compares its
protobuf bytes with the chain, and replay matched all 17 writes together
against the next signed header.
The seven outputs at 79,222,446
total 2,305,065 uosmo. Each recipient ends with 2,000,000 uosmo.
The fixture checks the signed result and all eight account balances.
Both this test and the single transfer at 79,255,337 model the absence
of a per-denomination override after checking that proof-only replay
stops. The recorded proofs border empty reverse-index entries that ICS-23 cannot
authenticate. Database replay reads the
actual override and rejects disabled sends.

A direct concentrated-liquidity swap can fail after the taker fee when
the sender cannot pay the pool or its spread rewards account. At
79,288,470 the last swap returned code 1. Replay discarded the swap
writes, kept the ante changes and matched the following signed app hash.
A failure at the first taker fee debit returns bank code 5. In an
exact-output swap the pool payment precedes the fee. At 79,295,029
a split route reached the fee debit with insufficient funds. Replay
returns code 5 and discards the settled paths. Smart-account confirmation
remains unsupported when the failed hop has partial writes.

With Wasm enabled, a direct swap can use a single v33 smart-account
extension. Replay checks the on-chain AllOf configuration, verifies the
delegated signature over the original sign bytes and requires an AnyOf
list of type-only message filters. It discards writes from authentication,
tracks the fee and confirms execution after protocol arbitrage. The
supported configuration uses the account's existing key, a single native
or registered fee token and a CosmWasm authenticator with no submessages.
The hook receives the original amount and denomination. At 79,269,756
the non-native fee collector received 2,240 units of the IBC token
before the split swap. Recreate the signed fixture with
`scripts/record_smart_fee.py`.

If the first taker fee debit fails, confirmation sees the ante state. If
a native GAMM hop rounds its output to zero or the final GAMM hop
rejects its minimum output, confirmation sees the earlier hops and the
last taker fee before the pool settles. The router reports code 8 for
the rounded output and code 7 for the minimum.

On a Stableswap exact input, the keeper adds the net input before
dividing each reserve by its scaling factor. It checks the integer
quotients in asset order before calculating the output. It returns
code 65 above 10^34 and code 66 below one. Read-only prices use the
original reserves. The fixture from `scripts/record_stableswap_limit.py`
checks pool 944 against the signed result and unchanged reserve proofs
at height 79,300,581. The test isolates the final hop with a competing
minimum and an unpaid fee.

If a split swap misses its combined minimum output or exceeds its
maximum input, all paths have already settled. Confirmation sees those
pending writes before the router failure rolls them back. At 79,272,617
the combined output fell below the signed minimum. Replay checked
code 1 and the resulting state. In each of these cases, only tracking
and ante writes survive. Other failed smart-account transactions and
other authenticator compositions stop replay.

An owner can also register this AllOf with a direct or legacy Amino
signature. Replay validates every child, calls the second child's
CosmWasm registration hook and writes the original configuration and
next ID only after success. At 79,257,885 the offline test checks the
owner signature, the 611200.1 hook request, the signed receipt and the
record and ID counter against proofs. It uses a recording contract to
check the request and exercise a rejected hook.

An owner can remove an AllOf using the same signing modes. The removal
hook receives the stored parameters and can reject the request. Removal
leaves the global counter unchanged. In block 79,259,562 a split swap
preceded removal of 602722 and registration of 611201. The fixture
checks the signed transaction, both authenticator responses and the
before and after records. Full replay also ran the original contracts
and matched the app hash after 114 writes across both transactions.

The swaps at heights 79,256,432 and 79,256,549 use this path. The first
charges 268,411 uosmo on a 33,551,318 uosmo input to pool 1635. The second
uses a split route. Both resulting app hashes matched the next signed header.

Direct signing borrows the original transaction body and authentication
bytes. Both direct and legacy Amino encoding use cosmos-sdk-signing.
The application uses the same `Int` and `LegacyDec` types as the bank
and reward keepers through `cosmos-sdk-math`. The SDK slashing rules use
the validator's start height to select a missed-vote bit. Unchanged votes
leave the bitmap and signing record untouched unless a jail is due.

At 79,241,363 a validator withdrew self-delegation rewards and commission
in one transaction. The offline test checks the two ordered responses and
the balances at its configured withdrawal address. Commission keeps its
fractional part in the validator record and pays out only whole uosmo.

A generic authorization for validator commission uses the operator's
account bytes as the grant owner. The grantee pays fees, and the
operator's configured withdrawal address receives the payout. At
79,271,697 these were three different accounts. The signed fixture
checks the 6,421,722 uosmo payment and the unchanged grant.

Community pool contributions use the distribution module's bank account
and credit its decimal fee pool. Direct SDK calls, authorized messages
and Wasm calls share this transition. At height 79,266,405 a contract
contributed 85,802,137 base units of boneOsmo after paying the trader.
The signed balance and fee pool proofs are reproducible with
`python3 scripts/record_community_pool.py HTTPS_RPC_URL`.

Replay supports `MsgLockTokens` when the owner adds a single denomination
to an existing non-unlocking period lock. It verifies the owner and duration
index, transfers funds into escrow, and updates the selected path in each
accumulation tree. The v33 keeper also updates the empty-denomination,
zero-duration entry when the synthetic lock lookup is empty. Creating
new locks with this message, inserting duration leaves, synthetic locks
and superfluid delegations remain outside this path.

The signed transaction at height 79,270,278 checks the legacy Amino
signature, returned lock ID, both bank balances and all five lockup writes.
Record the fixture with
`python3 scripts/record_period_lock.py HTTPS_RPC_URL`.

`MsgBeginUnlocking` starts the timer on a period lock. A partial request
leaves the balance under its original ID and assigns a new ID to the
unlocking amount. The keeper moves duration indexes and adds timestamp
indexes, leaving the escrow and accumulation tree unchanged. The signed
transaction at 79,297,075 checks the receipt and the old and new index
proofs. Regenerate it with `scripts/record_begin_unlock.py`. Run
`go run /path/to/osmosis-rs/scripts/record_begin_unlock.go` in the v33
checkout for the whole-lock, partial, multi-denomination and rejected
cases.

Every 120 blocks the end blocker removes expired synthetic locks, then
pays up to 1,000 matured period locks in timestamp and ID order. A lock
due exactly at the block time is eligible. Ordinary coins return to the
owner and concentrated liquidity shares are burned. The duration tree
uses signed totals because v33 can subtract a synthetic stake at a
different duration from its original entry. Replay stops if a payout
requires a configured tokenfactory hook or more than 65,536 synthetic
entries expire together.

Run `scripts/record_bank.go` from the v33 Go checkout with `maturity` for
the time boundaries, `batch` for two passes over 1,001 locks, or
`accumulation` for a duration tree split. The tests compare the resulting
account, bank and lockup records.

Osmosis pays validator rewards every 50 blocks. The shared
`cosmos-sdk-coins` crate handles power shares, commissions and changes
in delegation stake after slashing. The staking queues and downtime
detector use the shared UTC key encoding with nine fractional digits.
At BeginBlock, the v33 downtime detector records the new block time
for every elapsed threshold from 30 seconds through 48 hours. An
interval equal to the threshold counts. Replay stops on a missing or
invalid previous time or a nonincreasing timestamp. The [Go keeper
comparison](scripts/record_downtime.go) checks the records immediately
before and at each of the 25 thresholds.

The v1 and v1beta1 governance handlers support single and weighted votes.
The shared SDK checks the options and constructs the vote and voting-period
keys. Osmosis enforces its 10,200-byte metadata limit. Signed votes on
proposal 1074 at heights 79,021,541 and 79,039,010 check direct and Amino
signing and the resulting v1 vote records. The proof fixtures come from
`scripts/record_governance.py`. This covers voting on an active proposal.

Both versions of `MsgDeposit` update the proposal and the depositor's
record. The first transaction at 78,560,476 takes the total on proposal
1074 from 7,500 to 30,000 OSMO. Its receipt, balances, voting index and
both deadline queues are checked against signed state. Recreate those
proofs with `scripts/record_deposit.py`. Replay stops on unsupported
before-send hooks and unsupported wire amounts.

For v1 `MsgSubmitProposal` the supported actions are IBC client recovery
and proposals carrying metadata alone. The handler checks the governance
authority, stages the initial deposit, and sets the deposit or voting
deadline. At 78,450,083 the original 7,500 OSMO payment created proposal
1074. The signed Amino transaction and the resulting keeper records are
captured by `scripts/record_proposal.py`.

For a direct v1 cancellation, the shared SDK checks the proposer and
voting deadline. The v33 keeper truncates the fee separately for each
depositor and denomination, refunds the rest, then routes the total fee
to the configured destination. The refunds and proposal cleanup commit
together. Run `go run /path/to/osmosis-rs/scripts/record_rotation.go cancel`
in the v33.0.0 checkout to reproduce the twelve message server cases in
`staking/tests/rotation/cancel.json`. They cover the bank, distribution,
governance and account changes as well as the response.

At end block the v33 governance keeper settles expired deposits before
active votes, using the staking power index before validator rotation.
The shared SDK applies delegator overrides, quorum and veto rules, and
decides whether to refund, burn or retain deposits. Replay stops if a
queue has more than 64 due proposals, a vote or deposit scan exceeds
65,536 records, or validator selection needs more than 4,096 ranks.
Run `go run /path/to/osmosis-rs/scripts/record_rotation.go governance`
in the v33.0.0 checkout to reproduce the eleven tally, escrow and
expedited extension cases in `staking/tests/rotation/governance.json`.

A passed proposal can execute IBC client recovery. The v8 keeper checks
the latest Tendermint status before recovery, header updates and packets.
The proofs in `scripts/record_recovery.py` cover an expired subject and an
active substitute for proposal 1074 at 79,042,036. The test takes the
passed result from the signed state and compares all five recovery
writes. It does not reconstruct that historical vote. If an action fails,
the keeper discards all actions in that proposal. Unsupported actions and
incomplete proofs stop replay.

The shared `cosmos-sdk-signing` crate writes the outer sign document.
Osmosis supplies its registered message names and canonical JSON values. The signed
two-hop swap from block 79,255,089 checks the Amino name, memo and
timeout height. Its fee balance is modeled in the test.
The second transaction in 79,257,963 binds the minimum output of a
split route. Replay matched both receipts and 124 writes for that block.
The v33 Go transaction signing handler supplies 33 examples covering
governance votes, deposits and supported submissions, staking, proportional and single-asset joins and exits,
GAMM and poolmanager swaps, split routes, concentrated liquidity withdrawals,
opening or adding to a position and collecting spread rewards. At 79,259,145 the signed
withdrawal uses the scaled integer string for liquidity. The handler reads
that string from the protobuf field. To compare the fixtures, put an Osmosis
v33.0.0 checkout in `../osmosis` and run

```sh
root=$PWD
(cd ../osmosis && GOWORK=off GOEXPERIMENT=nojsonv2 go run -mod=readonly "$root/scripts/legacy_swaps.go") |
  cmp - crates/osmosis-app/tests/fixtures/legacy-swaps.tsv
```

Supported messages include bank sends to new, existing base and standard
vesting accounts, and exact-input and exact-output swaps. Replay accepts up to eight paths, eight
hops per path and sixteen hops total. Each visit counts. Exact-input
execution can revisit a pool in the same path. Each hop reads the
reserves left by earlier swaps. Native exact-output execution and
read-only CLI routes still require distinct pools within a path. The split at
79,255,657 starts all three paths in pool 3497 and traverses nine hops
altogether.

- Balancer pools must have fixed weights and two to eight assets. The
  four-asset pool 2477 case at 79,255,111 checks both changed reserves
  and the six updated price pairs, including pairs outside the trade.
  A proportional `MsgJoinPool` rounds each required deposit up, checks
  any supplied maxima, then derives the shares from the smallest funded
  ratio. At 79,259,904 pool 976 minted 18,065,961,821,079,114,002,754
  share units, 26,157 fewer than requested. The test checks the receipt,
  supply, reserves, balances and both price records. Recreate the signed
  fixture with `python3 scripts/record_join.py HTTPS_RPC_URL` using an
  archive that serves those heights.
  A `MsgJoinSwapExternAmountIn` uses the input's normalized pool
  weight, charges spread on the implicitly traded portion, and registers
  one ProtoRev pair for each other asset. The 66/34 pool at 79,272,272
  issued 28,551,038,794,637,262,564 share units. Recreate the signed
  receipt and store proofs with `scripts/record_single_join.py`.
  A `MsgExitPool` burns the full share input and truncates each payout
  after the exit fee. Minimums may specify a subset of the assets. At
  79,260,044 pool 1470 paid 79,633,730,187 base units of BADKID and
  520,817 uosmo. The recorder is `scripts/record_exit.py`. When every
  payout but one rounds to zero, ProtoRev records each other denomination
  as an input against the paid asset. To check both exits with Go v33,
  run `go run -mod=readonly ../osmosis-rs/scripts/exit_hooks.go ../osmosis-rs/crates/osmosis-verify/tests/fixtures/exit-79260043.json`
  from the sibling Osmosis checkout with `GOWORK=off GOEXPERIMENT=nojsonv2`.
  These joins and exits stop on unsupported token-factory hooks.
  A `MsgExitSwapShareAmountIn` first withdraws proportionally. Each other
  asset then swaps into the requested denomination against the updated
  reserves. These swaps pay the pool spread and bypass poolmanager routing.
  At 79,292,973 the signed exit from pool 679 exchanged three assets and
  returned 1,114,625,497 base units. The keeper test includes the next
  transaction's net input to compare all four reserves at the block boundary.
  Recreate the proofs with `scripts/record_single_exit.py`.
- Stableswap pools preserve the stored scaling factors and governance
  fields. At 79,256,208 the test checks all four reserves of pool 3700
  and twelve signed price records. The keeper prices each direction
  separately with a fee-free swap of one base unit.
  A proportional exit uses the same payout and share burn as Balancer.
  The remaining reserve divided by its scaling factor must be between
  1 and 10^34 inclusive after integer division. The fixtures from
  `scripts/record_stable_exit.py` check pool 3060 at heights 79,284,941
  and 79,284,957 against signed receipts and store proofs.
- Concentrated liquidity swaps accrue spread per price range and update
  the six uptime accumulators on the first crossing at a new block time.
  At 79,255,665 the split route crossed tick −41,320,000 in pool 1090.
  The test checks the pool, tick and all seven global accumulators against
  signed state. Wasm replies include each `cross_tick` event in swap order,
  with the updated spread and uptime growth before the pool transfers.
  Replay stops beyond 256 steps or 64 incentive records per pool.
- Split paths must have the same input and output denominations. A pool can
  appear once per path. Identical paths are rejected, even if their amounts
  differ. Price protection applies to the total output or total input,
  including fees.

Replay can collect spread rewards for up to 64 positions owned by the
signer. Claims run in message order. In pool 1728 at 79,256,365, each
claim redistributes fractional dust over the pool's shares before the
next one. Pool 3499 at 79,256,877 uses scaled rewards and discards the
remainder. The fixtures check the positions, global growth, transfers
and response under the following signed headers. A failed claim rolls
back the whole message.

Incentive claims settle six uptime intervals for each position. Replay
truncates each interval separately before combining the payouts. At
79,270,376 a claim in pool 2639 paid 225,482 uosmo after a spread claim.
The early withdrawal at 79,270,872 forfeited 73,477 uosmo. Other active
positions receive the forfeiture at the pool's original scale. When the
claimant keeps its position, its interval advances by the same amount
so it cannot collect its own forfeiture. The tests check both sides of
the one-hour threshold, repeat claims and rollback. Refresh the proofs
with `python3 scripts/record_incentives.py HTTPS_RPC_URL`.

Replay opens positions in initialized pools even when all existing
positions are out of range. In block 79,259,426 the owner deposited 128,392,494
uosmo and 6,950,000 units of alloyed allUSDC into pool 3499. Position
15,546,102 created two new ticks. The fixture checks the signed result,
five balances and all 23 concentrated liquidity writes, including growth
at the new boundaries.

When the tick and square root price are both zero, the first position
sets the price from the two desired amounts. Replay rounds the tick
down to spacing while preserving the square root price. The first
deposit triggers the TWAP observation and checks both directions of
the ProtoRev pair index against the new bank balances. In block
79,290,263 the owner offered 220,000 uosmo to pool 2634 and paid
219,985. The fixture checks five balances, 24 concentrated liquidity
writes, two TWAP records and the signed result. The pair already
pointed to this pool. Comparing against a contract pool stops replay.

Outside a position's range the keeper uses only one token, even if the
owner offers both. In block 79,271,691 position 15,546,120 in pool 1922
used 374,146,077,888 units of boneOsmo and no uosmo. Replay preserves
the active liquidity and initializes each tick's rewards according to
the current tick. The lower boundary counts as active, the upper does
not.

The inputs size the new position. The bank debits the amounts computed
from that liquidity after rounding up. At 79,262,575 pool 1267 received
5,402,844,348,461,420 squosmo base units, one more than the input, and
500,740,198 uosmo. Replay checks the minimums and the full debit.

For unlocked positions inside the active price range, replay supports
adding liquidity to a pool with other positions. Replay checks each
reward scale separately.
It withdraws the old amounts, claims matured incentives and spread rewards,
then opens a new position. Both boundaries can be shared with other
positions. The recorder for 79,255,798 includes the sender's Amino signature,
the two rebuilt ticks and the six uptime records. The replay test checks
the proposed writes and the response against the following header.
For full-range replacements, v33 adds the full reopened liquidity to
the pool's separate total. Block 79,258,458 exercises that write and
a payment that removes the sender's last units of a denomination.
Replay also supports a full withdrawal by the owner or an authorized
delegate. Outside the active range only one asset is returned, and
active liquidity stays unchanged. At 79,258,474 the fee payer acts
under a generic grant. The owner receives 1,005,753,739 units of the
first token plus spread rewards in two denominations. The signed
receipt and proofs cover the grant, balances, both ticks, all seven
accumulators, the position and its indexes.

A partial withdrawal keeps the position ID, owner indexes and join time.
Incentives settle on the original shares. Spread rewards stay in the
position, including fractional amounts. Block 79,290,526 returned
11,534,298,297 voucher units and 36,366,178 uosmo from pool 2781.
The withdrawal left 13,217,587.959315559943323662 shares. The v33
keeper also adds this remaining amount to the full-range total.
The fixture verifies the signed response, five balances and 21
concentrated liquidity writes.

An exit or addition can remove a retired position lock. Both links are
deleted only when the period is absent or its nonzero end time precedes
the block. The proofs at 79,266,365 and 79,266,366 cover position 214,669
and the links to its former lock 1,680,691. Refresh them with
`python3 scripts/record_position_lock.py HTTPS_RPC_URL`.
Removing the final position in a pool, active locks, contract hooks
and forfeitures that require a community pool transfer stop replay.

Every 700 blocks, local replay queries registered alloy pools for their
liquidity and normalization factors. It recomputes taker fee shares in
contract order, including liquidity without agreements in each pool's
total. The six records at height 79,255,400 kept their values, but writing
them again changed the IAVL versions and reproduced the signed root.
This requires Wasm, with a maximum of 16 pools and 256 assets per pool.
The existing block limits on VM calls and compilations still apply.
Zero liquidity skips the pool. Unsupported query errors stop replay.

The poolmanager and legacy GAMM message names work in either direction.
At 79,255,043 the exact-output replay uses the net pool input for volume
but includes the taker fee in the sender's payment and transaction result.
The implementation checks
account sequences and signatures, charges the transaction and taker fees,
updates balances, pool state, spread rewards, tracked volume and TWAP, and
applies a subset of the begin-block writes.

For an exact-input message, replay distinguishes a missed minimum
in the final concentrated pool (code 1) from the GAMM limit error in a
Balancer or Stableswap pool (code 7). A split route checks the aggregate
minimum in poolmanager (code 1). Both swap message names use these rules.
A single exact-input swap that exhausts the proven tick range also returns
code 1. Quote requests and protocol arbitrage retain their own handling
of that condition. A missing tick proof still stops replay.
For a single direct exact-input swap, insufficient funds on the first
taker-fee debit return bank code 5. This requires a known balance and an
empty message cache. An unproven balance or a later debit stops replay.
A supported generic grant can also dispatch a swap for another account.
The fee and sequence update survive a failed delivery. Replay discards all
message writes, including earlier swaps and their hook records. It checks
the code, gas wanted and empty response against
the signed results. Unknown failures still stop replay.

With the `wasm` feature, replay also recognizes the failed voucher
acknowledgement at 79,255,192. The callback address has no Wasm contract.
The [hooks module](https://github.com/osmosis-labs/osmosis/blob/x/ibc-hooks/v0.0.22/x/ibc-hooks/wasm_hook.go)
charges 5,000,000 gas when a callback fails. This exceeds the signed
transaction limit of 526,382. Replay checks the packet and acknowledgement
proofs and the refund inputs, then discards all message writes, including
the client update. Only the seven ante writes survive. This case requires
a positive gas limit below the callback charge. The code checks the
signed result and app hash without estimating exact gas consumed.

For this rollback check the shared v8 refund rule keeps every hop of the
original denomination. It restores burned vouchers by minting and credits
escrowed tokens from the source channel. The latter reduces total escrow
without changing supply. Two tests simulate refunds using the authenticated
channel balances at 79,258,156 and 79,258,667.

A single exact-output route passes the signed maximum to its first pool.
GAMM checks the net input before moving balances (code 6). Concentrated
liquidity checks the net input after the pool transfers (code 1). The router
then charges taker fees and checks the total payment (code 1). A split
checks only the combined total. Replay discards failed message writes
and preserves the ante changes.

Direct exact-output swaps can mix native and CosmWasm pools in any path.
Replay quotes a path backwards using each pool's requested input and rounded
taker fee, then settles it before quoting the next path. A single route
passes the signed maximum to its first pool. A split uses each hop's
quoted gross input, even for a one-path split, and checks the total input
against the signed maximum. Replay checks the output credit of each
contract pool and refunds unused input on success. The v33 keeper treats all
contract pools as active. Replay passes the pool's decimal spread to the contract with
18 fractional digits. Exact-output execution queries the fee again
after prior hops have settled. A quote over the maximum and an explicit rejection
by the contract together establish Wasm code 5. For exact input, replay queries
the pool on its pre-swap state after an explicit contract rejection.
The CW2 name and version select the Sumtree orderbook 2.0.0 query
spelling. A successful quote must have the expected output denomination
and fall below the signed minimum to establish code 5. At height
79,294,895, Sumtree returns an explicit liquidity error instead of an
amount. Replay accepts this error only when execution and the pre-payment
quote both return that exact contract error for the same net input.
Other failed quotes stop replay. The same typed
price errors can terminate a direct contract call or an authorized
execution, including after successful messages in the same transaction. If the parent requested an error callback,
replay stops. VM errors also stop replay.

For direct and authorized contract calls, an unhandled nonempty execution
or reply error returned by the contract becomes the shared wasmd execution
error.
Replay discards the message writes, keeps ante changes and leaves gas
usage unspecified. An empty response or a local execution error stops
replay. A failed smart-account transaction still requires a supported
confirmation path.

At 79,257,040, replay checked 12 receipts and 307 staged writes
against the signed header at 79,257,041. A late swap failure discarded
earlier messages in the batch. This block used 129 VM calls, including
48 in the first transaction, and 10 compilations. The calls consumed
59,461,513,055 VM gas in the local replay meter.

At 79,255,264 a swap through pools 3497, 3502 and 1868 exceeds its signed
maximum. Replay discards those message writes and keeps the ante charges.
All three transaction receipts and the resulting app hash matched the
commitments in the next header.
Other execution failures stop replay.

With the optional `wasm` feature, local replay can execute existing contracts
and nested bank sends, contract calls and exact-input swaps. For an SDK
`MsgSend` envelope the sender must be the emitting contract.
Both kinds of bank payments use the SDK send path, including account
creation and denomination overrides. Before debiting a contract payment,
the Osmosis bank keeper runs the tokenfactory blocking pass and then
the tracking pass. Each registered listener gets its own event manager
and at most 500,000 SDK gas. A blocking rejection rolls back the payment.
A tracking rejection stops that pass and preserves callback writes.
The shared Wasmd keeper validates private event attributes and types
before dispatching any nested messages. A rejected blocking event
returns the Wasmd invalid-event code.
Nested listener messages and incomplete listener gas accounting stop
replay. The child limit alone cannot establish total transaction gas.

The [keeper comparison](scripts/record_listeners.go) uses the Osmosis v33
bank and tokenfactory keepers and records the exact sudo messages and
resulting balances. Replay at height 79,284,405 matched the transaction
result and all 56 writes produced the next header's app hash.

Funds attached to a contract call require an existing contract.
Direct contract calls can fund a pool whose module name and unsigned
base account both match the contract address. The module must have
no permissions and the Wasm contract must have a nonzero code ID.
This exception applies only to the attached payment.

For a direct execution with one attached coin, replay checks the sender's
remaining balance after fees. At height 79,267,888 the fee left too little
for the payment. The signed result has SDK code 5 and the fee, sequence
and Wasm transaction counter writes survive. A missing balance,
policy or contract proof stops replay.
The sender and collector balances and both account writes are checked
against the next signed state.

In block 79,259,256 the hook's swap paid 819,195,715 uosmo to a new base
account numbered 4,735,540. Replay checked all 15 transaction results and
302 writes against the next signed header.
Contract messages and signed transactions can mix native pools with zero-spread
CosmWasm pools in either order. For exact input, the router sends the
directional taker fee to the collector and records the gross volume.
The contract receives the remaining amount. That payment goes
to the registered module account after matching the module name, address
and live contract code ID. The next hop uses the actual output credit.
On a single route the final hop takes the caller’s minimum. Split routes
check the sum after the last path settles.

Token factory mints and burns select the shared Osmosis v33 keeper. It checks
the source address text before decoding the bank address for a burn.
Both operations exclude every registered module, including the ordinary
bank receiver `protorev`. Pricing runs the same transfer in a private
overlay and charges for the intermediate credit before burning it.

A pool mint checks the
token factory admin, bank metadata, absence of a transfer hook and the
factory module’s mint permission. A registered pool or a Wasm contract
with a base account can burn its own tokens as the denom admin. Replay
checks the contract record, the factory's burn permission and the sender's
balance. At 79,258,587 a vault burns 2,787,161 arbOSMO shares after
querying delegations. The resulting supply is 4,101,045,365 units.
Ordinary transfers require a base account.
An isolated two-hop test checks the adapter’s
Balancer trade through pools 1339 and 2477 at height 79,255,111.

A Wasm contract can dispatch `MsgForceTransfer` through an `Any` or
`Stargate` SDK envelope when the contract is the denomination's current
administrator. This uses the native force-transfer keeper, including its
ordered module account reads. A successful SDK reply contains an empty
`MsgForceTransferResponse`. Replay stops on a gas-capped child or on an
error the contract could handle with a reply.

A Wasm SDK `MsgCreateDenom` uses the native creation keeper and returns
the full denomination in its typed response. A configured creation fee
credits the community pool and emits the bank transfer events before
`create_denom`. Rejected creation discards fee and registration writes.
The shared `cosmos-sdk-wasmd` decoder selects Osmosis v33 custom messages
using `osmosis_state::TOKEN_FACTORY_VERSION`. Contract addresses, keeper
calls, receipt codes and event ordering stay in the Osmosis adapter.

The v33 Wasm host answers `full_denom` and `denom_admin` queries. It preserves
the creator's Bech32 spelling and meters the authority lookup against the
query and transaction gas limits. Contracts receive the VM's system error
for unknown variants and a redacted contract error for rejected inputs.
The [Go recorder](crates/osmosis-app/src/replay/contracts/tests/custom_factory/README.md)
captures both result forms and the gas charged to the caller.

The v33 custom JSON `create_denom` binding uses the same keeper and emits
the same events. Its submessage reply carries no SDK response data.
Custom `mint_tokens` mints to the contract before sending to the requested
recipient. A rejected payment rolls both steps back. Custom `burn_tokens`
burns from the contract and ignores the supplied burn address.
`change_admin` requires a Bech32 recipient and canonicalizes it before handoff.

Replay handles a gas cap on a sole custom token factory child when the
parent gas meter is known and the contract requests no reply. A cap below
the parent's remaining gas uses an isolated meter. Hitting it discards the
child and bills the cap. A blocking bank hook that catches its own gas
panic returns an error and bills its raw gas. A cap at or above the
remaining gas uses the parent meter. Capped denomination creation
requires an empty creation fee.

After an ordinary return, including a recovered hook error, the classic
post-handler checks the smart-account parameter on the parent meter.
Exhausting this read rolls back the transaction's message writes and
returns SDK code 11. A panic escaping dispatch skips this read.
The receipt records raw gas, even when it exceeds the limit.

The SDK envelope also supports `MsgChangeAdmin` and
`MsgSetDenomMetadata` from the current administrator contract. Later
messages see the updated administrator and metadata. Successful replies
carry the corresponding empty typed response. The metadata event uses
the v33 keeper's compact protobuf text.

Outgoing ICS-20 transfers resolve the local bank denomination and the
packet path separately. If the path starts with the sending port and
channel, ibc-go v8 burns the coins. Otherwise they go to that channel's
escrow account. The keeper adds the local amount to the total across
all channels, leaving supply unchanged. Bank send settings apply to both
paths. A registered before-send hook stops replay. The rate limiter sees
the staged bank writes before the packet and sequence are committed.

At 79,259,236 the sender emptied a balance of 8,305,421 umilkTIA.
The balance on channel-19774 reached 3,702,099,599 units and the
module-wide total reached 15,709,211,214. Replay matched the signed
result and next header's app hash, including the acknowledgement at
79,259,244.

The remote chain defines the receiver format. Outgoing transfers use
the shared ICS-20 checks for a nonblank receiver of at most 2,048 bytes
and a memo of at most 32,768 bytes. This includes Lava destinations
whose address prefix contains an `@`. Sender and callback checks still
use the local Osmosis account.

A signed transfer can use a height or timestamp timeout.
The client must be active and both specified limits must still be in the
future. Plain packets keep ibc-go's sorted JSON
bytes and create no callback record. At 79,255,296 the return to Kava
burns 5,000,000 units and invokes the rate limiter. Replay matched the
signed result for sequence 167,904 and the next header's app hash.
The offline signature fixture also checks that changing the destination
or height invalidates the signature.

A direct ICS-20 send with classic authentication and a metered fee
can run out of gas inside the rate limiter. After ante, a return burns
vouchers through the temporary module balance. A send in the other
direction charges for both bank balances, the recipient account and
the aggregate escrow record. Sending the full balance costs an extra
bank read. Both paths charge for contract setup using the on-chain
pin index, then reads, writes and scans under the full contract storage
prefix. The Stargate supply query reads the pending total and signed
offset on a separate meter.
The parent pays for both lookups even when the offset is absent.
Each metered host operation also reports its SDK gas to the VM so
the instruction counter stops when the transaction runs out of gas.
Replay then charges internal VM execution and the raw response
bytes. External host gas stays out of that final charge. If the
transaction runs out of gas, replay keeps the ante writes and discards
the message writes. At 79,270,125 this reproduced code 11 and the
next header's app hash.

For an outgoing transfer, the bank calls each registered tokenfactory
listener with the resolved amount, local denomination and escrow or
module address. Each callback can use up to 500,000 gas or the parent
meter's remaining allowance, whichever is smaller. Both callbacks charge
the parent before the limiter runs. At 79,284,465 replay matched the
signed code 11, all 297,087 gas units and the next app hash.

The pool adapter uses the keeper’s JSON field order. When the meter
covers every operation through a rejected swap, replay checks the
computed gas against the signed result. A contract with its own limit
can exhaust that allowance while the parent still has gas left.
Replay leaves gas unchecked after an unpriced operation.

The rate limiter receives Go's field order and string escaping on
send, receive and undo. Even a different order for the same fields
changes the Wasm instruction count. On a metered send, replay charges
for raw contract events, channel and client reads, sequence and
commitment writes, and the smart-account post handler. The status and
timestamp checks read the same client and consensus state twice.

Direct transfers use the same fee routes as native bank sends. Replay
checks gas used against the signed result for a classic signer and
rate limiter without a callback when all queries were metered. Only
the Stargate supply query is covered. Other queries leave the total
unchecked. The native escrow send at 79,267,171 used 247,874 gas.
The sends at 79,268,037 and 79,274,808 paid fees quoted by concentrated
liquidity pools 3499 and 1248 and used 224,052 and 161,993 gas respectively.
At 79,270,134 the transfer used 239,076 gas. At 79,270,125 and 79,274,835 the
keeper charged 181,331 and 181,367 gas respectively, including the
final VM charge after a storage write exhausted the transaction budget.

Local replay rebuilds the transfer capability index on first use. It
visits up to 262,144 owner records and decodes up to 64 MiB in total,
with a 16 KiB limit per record. The index is discarded on capability
writes. Every transfer checks the current owner record for both the IBC
and transfer keepers. Readers with only point proofs search at most the
first 1,024 indices.

Contract transfers can return an ICS-20 voucher with a
timestamp timeout and a callback to the sender. Replay checks the channel
owners on the same capability, debits and burns the voucher,
calls the configured rate limiter, and strips the local callback before
computing the packet commitment. The shared Go JSON parser retains the
number literals in the remote instructions until the local callback has
been removed. It sorts the remaining keys and converts each number to
float64 once. This also covers the
Axelar type-2 envelopes at 79,256,181 and 79,257,821. The second follows
three swaps and carries a 7,324-byte memo. The signed contract input
supplies the destination, fee and byte array. Each fixture checks the
stored callback and remote packet commitment against the next signed
header.

The ATOM return test at 79,255,111 compares eight stored values or
deletions with the archive. It substitutes
small Wasm exports to check the authorization and reply messages. This
fixture covers one leg of the transaction. A second test uses the
shared SDK proof reader to verify 24 inputs and six resulting records against
the app hashes signed at 79,255,111 and 79,255,112. On each side it checks
the two absent bank indices against the proven balance deletions or
absences. Empty neighboring index values preclude direct ICS-23 proofs.
The contract test models the absent bank send override for ATOM because
its proof also has an empty neighboring index. Full database replay reads
the override directly.

On an open, unordered ICS-20 channel, replay can receive a voucher on
an existing denomination trace. Receipts and acknowledgements on delayed
connections use the local processing time and height for the exact client
and proof height. Both delays must have elapsed before replay checks the
proof. The block delay rounds up using the connection parameters.

For an incoming voucher, replay checks
the packet commitment against the updated Tendermint client root using
the shared SDK proof verifier. Plain text and metadata without an active
routing key, including ordinary Axelar type-2 metadata, deliver the voucher
directly. A non-null `forward` field requests forwarding. The presence of
a `wasm` field triggers Wasm hook validation even if its value is null.
Replay stops on mixed instructions. At 79,255,722 the
rate limiter saw the original recipient and the transfer credited 6,139,910,000
units with a standard success acknowledgement. At 79,257,784 the
incoming token name contained a transfer client ID. The ibc-go v8
parser preserves that part of the name in the stored base denomination.
The proof test checks all 401,589 units credited, the new supply and the
acknowledgement.

The local endpoint always belongs to the transfer module. A remote
channel may bind a contract port. For receipts and acknowledgements the
channel supplies the exact remote port and channel used in the proof
key. At 79,260,414 a Juno Wasm contract sent 5,548,998 units of a CW20
voucher from channel 47 to Osmosis channel 169. The fixture checks the
receipt, the existing denomination trace and the acknowledgement.

When a receipt mints a voucher, the v8 transfer keeper checks the trace
and bank metadata independently. It creates missing records in the same
cache as the mint and transfer, preserving any existing custom metadata.
A missing proof or a trace inconsistent with the local path stops replay.
The shared v8 keeper selects the bank calls for both receipts and
refunds. Incoming escrow releases and payouts of minted vouchers check
the bank's blocked addresses even when no recipient account is stored.
The bank allows transfers to `protorev`.

A return removes the source hop and transfers from the destination
channel's escrow account. The module-wide total decreases without
changing supply. A remaining voucher trace must already exist. A native
denomination must have no before-send hook. At 79,258,157 the return
via channel-122 retained the channel-212 voucher. At 79,258,668 the
return via channel-19774 released native factory tokens. The fixtures
check the balances, module totals, unchanged supply and acknowledgements.
The empty reverse index values are checked against the balances.

The v8 transfer and alias layers use the shared protobuf JSON decoder.
Wasm hooks read the same bytes into a Go struct. Replay stops if the
two interpretations differ, except when the alias layer has already
replaced the packet with newly encoded data. The channel still verifies
the original bytes. Callbacks require a nonempty, canonical result or
error from the shared acknowledgement codec.

On osmosis-1, returning native WBTC vouchers are paid in allBTC after the
WBTC total escrow reaches zero. The original packet still authenticates
the receipt. A non-null forward instruction instead writes the alias
keeper's code 2 acknowledgement before hooks and rate limiting. The shared
Go JSON decoder checks the last exact `forward` key after validating the
entire memo as a map. The signed state at 79,266,737 covers this path.
Refunds for older native WBTC sends
use the converted denomination when the alias is active. Native WBTC
sends are disabled on this network even before escrow conversion.

For a same-channel forward, the rate limiter sees the original packet.
Packet-forward middleware credits a deterministic intermediary and sends
the voucher back with the next memo. The local receipt precedes the
acknowledgement. At 79,257,957 replay matched 33 writes, including the
original packet saved for outgoing sequence 1,744,671. The recorded
acknowledgement at 79,257,963 removes that record and completes the
incoming packet. Replay uses the shared packet-forward v8.2.0 decoder for
duration strings and numeric timeouts within the exact integer range of
float64. It preserves the order of keys in a next-hop object and compacts
embedded JSON strings. Replay requires one unambiguous route. When
the middleware rejects a receiver, port or channel, the shared SDK
encodes the error for Osmosis's ibc-go v8.8.0 host. The rate limiter
rejects a receiver of at least 4,096 bytes first. Both failures keep the
receipt and discard application writes. An error acknowledgement for a
refundable same-channel forward restores escrow and writes the error
on the incoming packet. The regression uses a synthetic rejection with
the signed pre-state of the successful relay at 79,257,963.

Replay can settle an existing pending forward whose refund channel
differs from the outgoing one. It checks the original receipt, channel
state and capability owners before writing an acknowledgement. The
shared policy selects escrow movement, voucher minting or burning. Bank
and total escrow changes commit with the acknowledgement and removal
of the pending record. New cross-channel sends, timeout retries and
nonrefundable error recovery still stop replay.

A Wasm hook credits the sender's local intermediary before calling the
contract. A new recipient gets a base account. A successful hook must
return no data. When execution or a reply returns an explicit contract
error, replay discards the application's writes and swap activity, keeps
the packet receipt and commits the ibc-hooks error acknowledgement.
This includes a rate limiter refusing an outgoing transfer from the hook
when the parent requested no error reply. A direct transaction keeps the
rate limiter's own error code.
A missing proof, unsupported response, VM trap or replay limit still
stops execution.

Replay supports successful acknowledgements with or without a local Wasm callback.
It verifies the remote acknowledgement and local packet commitment
before deleting the commitment. A registered callback receives the original
acknowledgement. Transfer memos use the ICS-20 limit of 32,768 bytes.
A remote memo without a top-level `ibc_callback` keeps its bytes.
A local callback may accompany a forwarding instruction, an Orbiter
instruction or a Wasm call to the destination receiver. Replay removes
the callback and preserves the remote instruction in the packet commitment.
At 79,292,834 a contract transfer to Terra used both a callback and a
destination Wasm call. The offline test checks the packet commitment and
callback registration against proofs. Replay also executed the sending
contract and matched the next signed header.

For a direct error acknowledgement, replay reverses the rate limit
reservation before refunding the original sender.
At 79,267,177 the error for packet 112,264 on channel 216 released
1,000,000 uosmo from all four quotas and returned the escrowed funds.
The signed fixture checks the balances, total escrow and quota changes.
Regenerate it with `scripts/record_packet_refund.py`.

At 79,268,760 a local contract received a minted voucher refund on
channel 188. Its callback spent the refund in the same transaction.
Replay passes the original acknowledgement bytes and `success=false`
to the contract after the refund. If a live callback fails, replay stops.
The offline test verifies the callback registration and removal, the
voucher supply and both final balances. The full database replay also
ran the contract and checked its effects against the next signed header.

The transfer to Injective at 79,255,430 uses 323 units of a registered
ATOM voucher for fees. Its offline test checks all seven ante writes. At
79,255,436 a Wasm acknowledgement returns for packet 804,956. The test
checks the original remote memo and a single commitment deletion.

The packet fixtures cover a Noble receive at 79,255,119 and Injective and
Cosmos Hub acknowledgements at 79,255,124 and 79,255,125. They use the
updated client state and selected archive records. Full replay from
79,255,001 through 79,255,125 reproduced the signed results and app hashes,
including the swap and return transfer triggered by the Noble receive.

Starting from the verified state at 79,255,001, incremental replay
reached 79,311,001. The 15,030 transactions and block handlers produced
767,649 writes across 56,000 consecutive blocks. Each commit matched the
next signed header. At 79,256,000 the app hash matched the independent
fixture in `osmosis-verify`. At every thousandth block from 79,257,001
through 79,311,001 all 39 reopened store roots matched proofs from a
second archive. The last check used `--rpc-interval-ms 2600` with
`https://osmosis-rpc.polkachu.com`. The final app hash was
`052C2EAB168614055AAA6D2767A12487CC12F4A87A8AE2D5DFF443879739AC8F`.
In the last 1,000 blocks, replay independently computed and matched gas
used for 115 of 225 transactions.

The same signed parent state covers both swap directions in concentrated
pool 1464. `concentrated::max_input_for_ticks` computes the v33 ProtoRev
input and output limits from its reserve and up to ten initialized ticks.
The read-only `protorev::search` uses those bounds for circular routes. On
the parent state at 79,255,110, pools 1464, 1339 and 1460 yield 1,016
uosmo on an input of 3,000,000 uosmo. This is a protocol estimate before
the user trade. Client quotes still include the directional taker fee.

Local replay processes native swap hooks in transaction order after the
last message. It checks hot routes and liquidity pairs, charges pool points
for profitable first probes, compares profits in uosmo and checks the fee
exemption before using the protocol module account. It mints the principal,
executes the selected route and burns the principal again. User and
protocol swaps share the same settlement code. TWAP uses each pool's
final price at the end of the block. For concentrated pools the v33 keeper
checks each direction separately after truncating the price to 18 places.
At 79,269,773 pools 2229 and 2230 each had one price below the minimum.
TWAP records zero for that direction, advances the error time and retains
the reverse price. Volume tracking skips an unavailable quote.

At 79,255,169 a contract receives a voucher, swaps it in CosmWasm pool
1878 and concentrated pool 1948, then sends the result back over IBC.
The self-call reply includes the child events with stable attribute order.
A protocol route through pool 2932 has no initial price or tick. The
v33 search skips this first probe without spending pool points. The
same applies when the last initialized tick exhausts liquidity in a
direction, as in pool 1996 at 79,255,680. Missing proofs and unrecognized
pricing errors still stop replay.

At 79,255,494 a voucher receive swaps through native pool 3505 and
contract pool 3497. The latter burns 12,086,966 units of allUSDC. The
outgoing transfer carries an Orbiter instruction. Protocol pricing through
pool 2596 stops at its price limit, as in v33. The estimator records the
input actually consumed. User quotes and settlement require a complete
fill. Replay matched the receipt and the next signed app hash after 90
writes.

Block 79,255,545 includes two paths through pool 3497. The first continues
through pool 1319, the second through pool 3536. Both paths use the same
updated contract state. The combined response and all 129 writes in the
block matched the signed commitments.

With `wasm`, a signed `MsgExec` can mix up to eight messages. These can
be exact-input poolmanager swaps (single or split), single-route GAMM swaps,
full position withdrawals, Wasm contract executions, validator commission
withdrawals, community pool contributions, native bank sends to base
accounts or delegations from base accounts. Each sender must be
the signer or have a current grant to that signer for the exact message
type. Replay supports generic grants, the bank's spend-limited
`SendAuthorization` and `StakeAuthorization` for `MsgDelegate`. Other
authorizations and nested grants stop replay.

For exact-input swaps through a CosmWasm pool, the keeper debits the
taker fee and net input before calling the contract. A confirmed bank
shortfall returns SDK code 5 for a direct swap or a delegated swap.
Nested contract messages keep their own error handling. At 79,301,861
the delegated swap left the owner's balance and grant unchanged. The
grantee still paid the transaction fee and advanced its sequence.
`scripts/record_authz_pool.py` records the signed block and state proofs.

An authorized contract call can carry its SDK meter into the first
nested dispatch. Replay only reports exact gas when every operation
up to the result has a known charge. A partial trace leaves the result
and state checks in force. The pool adapter accounts for native trades in
the transaction's temporary route and concentrated swaps with positive
spread. Both GAMM and pool manager exact-input messages use the same
router. A tick crossing reloads the uptime accumulators and charges for
the tick write before advancing the cursor. Only the first crossing can
advance the pool time and update incentives. Contract bank queries
charge for stored balances and supply. All-balances queries use the same
metered cursor as contract storage. A factory self-burn and its following
payout use the intermediate balances while pricing each submessage.

Direct exact-input routes of concentrated pools share a single gas
meter and temporary trade list. Each hop sees the balances left by the
previous hop. The final hop receives the signed minimum output. Volume
pricing reads the pool after settlement, including when the pool supplies
its own reference price. Replay charges for fee sharing in path order
and the final account check. At 79,309,577 the swap reached 742,936 gas
within its 743,270 limit. The first post-handler read raised that to
743,936. Replay reproduced SDK code 11 and discarded the swap writes.

When the final concentrated pool rejects the minimum, the post-handler
sees the provisional pool transfers and both trades. The last pool skips
its aggregate liquidity and volume updates. The post-handler's account
read can still exhaust the signed budget and replace code 1 with SDK
code 11. The block pays at most the signed limit, even when the receipt
reports a larger gas charge. Both errors discard the message writes.
At height 79,310,482, replay reproduced the signed gas charge of
251,769 for the rejected swap in pool 3502.

To compare both directions of a two-pool route, run
`go run /path/to/osmosis-rs/scripts/record_native_gas.go --app-home DIR`
from Osmosis v33.0.0 with a fresh directory for each run. Add `--reverse`
for the self-priced final hop. The fixtures in
`crates/osmosis-app/src/replay/meter/pool` contain keeper state and the
meter readings before and after the classic post-handler. The recorder
also raises the minimum by one and calls BaseApp with eight budgets
around the read charges. Its synthetic ante handler installs the signed
gas limit and excludes ante fees and signature checks.

When the only outer message is a delegation-only batch, it can use
all 64 actions otherwise split across eight batches of eight. Blocks
79,271,726 and 79,271,858 include batches of 22 and 37 delegators
respectively. Replay checks each owner's permission in message order.

A staking grant selects validators by allow or deny list. Delegations
within a batch share the remaining token limit. Spending the last token
removes the grant and updates its expiry queue. An unlimited grant still
gets written back. The owner supplies stake and receives rewards, while
the grantee pays the transaction fee.

The transaction at
79,255,183 spends the granter's tokens through pools 3497 and 3539. The
outer response carries the final swap amount of 29,825,957. Full replay
matched both the signed receipt and the next header's app hash.

At 79,258,948 both paths of a delegated split swap pass through pool 3497.
The signed minimum applies to their combined output of 25,248,938 units.
The generic authorization must name `MsgSplitRouteSwapExactAmountIn`.
A single-route grant cannot authorize this trade.

At 79,255,749 a signer pays the fee for a contract call with funds from
the granter. A swap grant cannot authorize this call.

At 79,257,818 the grantee pays the fee and receives 26,259,415 uosmo.
The grant's remaining limit falls from 10,845,596,555 to 10,819,337,140
uosmo, preserving the other denomination, seven allowed addresses and
expiration. Full replay matched all 17 writes against the next signed
app hash. The offline fixture checks the signed receipt, balances and
grant. A native IAVL proof checks that the default send policy applies
at the signed parent height.

At 79,255,111, the swap in pool 1339 changes the optimum to 5,000,000
uosmo in and 5,003,144 out. The route consumes 11 points. The full
154-write transition on a local mainnet snapshot matches the app hash
in header 79,255,112. The offline route test models the preceding transfer
to the adapter, checks pool types against their GAMM records, and verifies
the protocol writes against the signed state. The recorded swap fixtures
use the same protocol search as local replay.

Replay stops beyond 128 native swap hooks or 256 route searches in a
transaction. Weighted CosmWasm arbitrage routes and profitable repeated-pool routes
are outside this subset.

Legacy Amino signing normalizes inline contract JSON with the shared SDK.
Go decodes generic numbers as `float64`, sorts object keys and keeps the
last value for a repeated key. The signed copy follows these rules while
execution keeps the original message bytes. Incoming Wasm hooks pass the
normalized `wasm.msg` object to the contract. The test at 79,255,003
checks a recorded signature and a modified payload.

Compare the complete sign documents with the v33.0.0 Go module.

```sh
root=$PWD
(cd ../osmosis && GOWORK=off GOEXPERIMENT=nojsonv2 go run -mod=readonly "$root/scripts/legacy_wasm.go") |
  cmp - crates/osmosis-app/tests/fixtures/legacy-wasm.tsv
```

Replay supports replies to
successful bank sends, ICS-20 sends, exact-input swaps and Wasm executions. SDK
replies include both the original protobuf data and its typed response. A Wasm reply
can carry up to 1,024 events, 8,192 attributes and 1 MiB of event text.
Nested calls share these limits, including calls to another contract.
The inner handler sees only its child's events. An outer handler sees them
in execution order followed by events from the inner reply. Both use the shared wasmd event filter and
stable attribute ordering.
Follow-up messages from a reply run before the next sibling. The last
reply with data replaces the earlier result. A dispatch can schedule up
to 64 messages in total and nest contract calls eight levels deep.

For Wasm execution submessages with an error reply, a failed child loses
its writes, swap records and events. The parent receives the deterministic
execution error with the original ID and payload. A failed reply wrapped
by the dispatcher exposes only its codespace and code. The message budget
still counts the failed calls. At 79,265,504 the incoming hook's swap
missed its minimum. Its reply sent the funds to the recovery address.
Replay matched the successful receipt and the application hash after 33
writes. Unsupported errors and host failures still stop replay.

The three swaps and Axelar transfer at 79,257,821 use successive
self-calls and replies. Replay executed the stored contract and matched
the receipt and all 70 writes against the next signed header.
At 79,257,953 a multicall swaps twice and sends the proceeds to its caller.
The bank reply carries an empty typed response and the enclosing call keeps
the transfer events. Replay matched the receipt and 46 writes.

Contracts can read up to 256 staking delegations with `AllDelegations`.
Replay proves the end of the delegator's range, reads staking parameters
and converts shares using each validator's exchange rate. An incomplete
range or missing validator stops replay. The fixture at 79,258,586 checks
six positions against the response bytes from wasmd v0.54.12.

A single delegation query reads the incoming redelegation index and
calculates unclaimed rewards in a temporary state branch. The proof
fixture at 79,258,586 includes a missing delegation, two unbonded
validators and a bonded validator with 4,348 whole uosmo in rewards.
The Wasm response truncates each reward independently. The fixture
verifies the primary staking and distribution reads. ICS-23 rejects
the empty neighboring index values, so the test checks that proof-only
replay stops and models both incoming index outcomes. Database replay
reads the actual index from the restored tree.

Per-message gas limits, new contracts and account creation outside the
intermediary path are unsupported. A transaction can
make up to 64 VM calls. EndBlock queries share a separate 32-call limit.
Smart queries can nest four levels below a root call. Each query
loads the target's checksum-verified code into a separate read-only VM.
It sees the caller's pending writes and shares the transaction and block
limits.

A contract iterator keeps the view of pending writes at open, including
deletions. It reads one database row ahead in either direction. Pending
snapshots and buffered rows count against local host limits. Metered scans
charge the full prefixed key when opening the iterator and before leaving
each row, matching the Osmosis Go store.

The local query command uses the same runtime. Unsupported queries and
child errors stop execution.
A block can make up to 256 calls. The runtime keeps eight compiled
modules resident and evicts an idle module before loading a new one.
Each block can compile up to 32 modules and 64 MiB of source bytecode,
including reloads after eviction. A single binary is limited to 8 MiB.
Calls share a block budget of 4.48 trillion VM gas. An ordinary call
reserves up to 140 billion units. A call that reports SDK host charges
to the VM can reserve another 140 billion from that same budget.
Replay rejects a call whose internal usage exceeds 140 billion units
and returns unused gas after each completed call.
Replay also caps host traffic at 64 MiB
per block. These local limits do not determine the on-chain gas charge.

Replay uses evidence from signed finalized blocks. Independent consensus
validation of proposed evidence remains outside this subset. An unsupported block
may fail during execution or at the final root check. Replay compares codes,
response bytes and gas wanted with authenticated transaction results.
Each replay JSON line includes `metered_txs`, the number of transactions
whose gas used was independently computed and matched. Compare it with
`txs` to see coverage for that block. A metered failure counts too.
Other gas charges and full transaction admission rules remain outside
this replay subset.
Only use it to reproduce blocks already finalized by the chain.

## Crates and reference data

| Crate | Responsibility |
| --- | --- |
| `osmosis-rs` | Command line and JSON output |
| `osmosis-verify` | Osmosis block follower, store inventory and authenticated reads |
| `osmosis-state` | Store names, point and neighboring reads, snapshot import and guarded local commits |
| `osmosis-app` | Pool math, fee logic and finalized block execution |

The verifier uses [cosmos-sdk-rs](https://github.com/iqlusioninc/cosmos-sdk-rs)
for RPC decoding, adjacent header and block verification, result checks and
authenticated state reads. The query adapter returns the checked operation
so an ordered tick query uses neighbors from that same proof. When a
pending insert or deletion changes those neighbors, local replay seeks
in both directions across the pending writes and the IAVL tree. An
archive proof alone cannot establish the new boundaries, so proof-only
replay stops there. Osmosis supplies
its chain ID and trust settings. [celestia-rs](https://github.com/celestiaorg/celestia-rs) supplies
CometBFT types, light verification and the IAVL database. The shared SDK
supplies integer and decimal arithmetic, snapshot framing and the
importer. The classic IBC adapter converts the
application's heights and packet fields to `cosmos-sdk-ibc` values. This
crate computes store keys, timeouts, packet commitments and ICS-20
denomination hashes. It chooses escrow or burn using the v8 packet path.
Its v8 encoder sorts plain transfer data and uses
Go struct order when the callback hook rewrites a memo. Osmosis verifies
proofs and handles the packets.

The offline checkpoints matched both `rpc.osmosis.zone` and
`osmosis-rpc.publicnode.com` at capture.

| Height | Header hash |
| --- | --- |
| 79,255,001 | `F4E4400B99D87B4A9B3821EDDEB27558AAADCBA48A5C55EFC1300B204FAB229A` |
| 79,255,004 | `C1C2E21915DA6464ABA3BBB88949C0E7528E33DB68EA48DC2926024E2EBF2A53` |
| 79,255,006 | `388109C544A0727ACF4E42CA082789A41060D4D8A318372057E47878FF82B53F` |
| 79,255,025 | `9E37CEF07B6FFE3D739E42BF936A15DCAE62EA7AF9E4434BC4CD4FF05C228B9F` |
| 79,255,042 | `46453CC34C5C37719C87F441D60FA27425BC9647AB048B91256BB723EC0D036F` |
| 79,255,336 | `51F2AB8F1BA13CB83925EF8E3B2D07FCE0928AC6DBC159A949AC9395F5C5B9E3` |
| 79,255,657 | `4CAEABC6E3A4FF611C8BAFB8370DEA2C51383311A203B63B76BF0E3E91409944` |
| 79,256,000 | `D49153E2734C40806855958E4AD94D1D2E9863355794B268CBF12BF42BA3E8EA` |
| 79,270,449 | `FAC64C97AEC5F74E3D45693F2F289E210291ECDC4D61D8F64082A314227B11DC` |
| 79,271,441 | `0C9E7F7F4D267916BE04EA0C4FDA96CD2DF61A9702605FB0C661E94B51F2863C` |

Only the offline tests use a fixed clock. The Go JSON responses are comparison
data and never supply inputs to the verifier.

To re-record, use Python 3 and curl 7.84 or newer with providers that retain
the historical blocks, proofs and Go queries.

```sh
python3 scripts/record.py https://rpc.osmosis.zone https://lcd.osmosis.zone
python3 scripts/record.py https://rpc.osmosis.zone https://lcd.osmosis.zone --swaps
python3 scripts/record_gamm.py https://rpc.osmosis.zone https://lcd.osmosis.zone
python3 scripts/record_routes.py https://rpc.osmosis.zone
python3 scripts/record_bank.py https://rpc.osmosis.zone
python3 scripts/record_balancer.py https://rpc.osmosis.zone
python3 scripts/record_stableswap.py https://rpc.osmosis.zone
python3 scripts/record_contract_pool.py https://osmosis-rpc.polkachu.com
python3 scripts/record_contract_route.py https://rpc.osmosis.zone
python3 scripts/record_return.py https://rpc.osmosis.zone
python3 scripts/record_limits.py https://rpc.osmosis.zone
python3 scripts/record_protocol.py https://rpc.osmosis.zone
python3 scripts/record_crossing.py https://osmosis-rpc.polkachu.com
python3 scripts/record_exhausted.py https://osmosis-rpc.polkachu.com
python3 scripts/record_native.py https://rpc.osmosis.zone
python3 scripts/record_unbonding.py https://osmosis-rpc.polkachu.com
python3 scripts/record_slashing.py https://rpc.osmosis.zone
python3 scripts/record_ibc.py https://rpc.osmosis.zone
python3 scripts/record_packets.py https://rpc.osmosis.zone
python3 scripts/record_forward.py https://osmosis-rpc.polkachu.com
python3 scripts/record_denom_alias.py https://rpc.lavenderfive.com/osmosis
python3 scripts/record_voucher.py https://osmosis-rpc.polkachu.com
python3 scripts/record_unescrow.py https://osmosis-rpc.polkachu.com
python3 scripts/record_axelar.py https://osmosis-rpc.polkachu.com
python3 scripts/record_failed_ack.py https://osmosis-rpc.polkachu.com
python3 scripts/record_factory.py https://osmosis-rpc.polkachu.com
python3 scripts/record_authz.py https://osmosis-rpc.polkachu.com
python3 scripts/record_authz_send.py https://osmosis-rpc.polkachu.com
python3 scripts/record_authz_commission.py https://rpc.lavenderfive.com/osmosis
python3 scripts/record_exact_out.py https://rpc.osmosis.zone
python3 scripts/record_rewards.py https://rpc.osmosis.zone
python3 scripts/record_withdraw.py https://rpc.osmosis.zone
python3 scripts/record_position.py https://osmosis-rpc.polkachu.com
python3 scripts/record_position_exit.py https://osmosis-rpc.polkachu.com
python3 scripts/record_delegate.py https://rpc.osmosis.zone
python3 scripts/record_redelegate.py https://osmosis-rpc.polkachu.com
python3 scripts/record_redelegate.py https://rpc.lavenderfive.com/osmosis --scheduled
python3 scripts/record_undelegate.py https://osmosis-rpc.polkachu.com
python3 scripts/record_delegations.py https://rpc.osmosis.zone
python3 scripts/record_delegation_rewards.py https://rpc.osmosis.zone
python3 scripts/record_multisend.py https://osmosis-rpc.polkachu.com
python3 scripts/record_twap.py https://osmosis-rpc.polkachu.com
python3 scripts/record_auction.py https://osmosis-rpc.polkachu.com
python3 scripts/record_bundle.py https://osmosis-rpc.polkachu.com
python3 scripts/record_smart.py https://osmosis-rpc.polkachu.com
python3 scripts/record_registration.py https://osmosis-rpc.polkachu.com
python3 scripts/record_spread.py https://osmosis-rpc.polkachu.com
```

To regenerate the small local database fixture from a freshly restored
RocksDB database at height 79,255,001, run the following from the repository
root. The example reads the database and the recorded blocks. It emits
only the parent records accessed during successful replay. These are
trusted test inputs tied to the pinned IAVL storage format, insufficient
for general queries or for continuing along the chain.

```sh
cargo run --release --locked -p osmosis-verify --features osmosis-state/rocksdb \
  --example record_parent -- osmosis-state > parent.json
cmp parent.json crates/osmosis-verify/tests/fixtures/parent-79255001.json
```

The delegated send at 79,257,818, the three gas cases and the payments at
79,267,888, 79,268,405, 79,268,760 and 79,271,163 use the default bank
send policy. The missing denomination overrides have a neighbor with an
empty value. These tests use native IAVL traces bound to signed bank
roots. At 79,268,405 the `uosmo` trace covers the same gap
as the factory denomination. Each key is verified separately. A local
membership proof also authenticates the empty Balancer route for pool
1700 against the signed poolmanager root at 79,271,162. Refresh
the recordings using the historical RPC and a trusted local database
retaining the parent heights.

```sh
python3 scripts/record_attached_funds.py HTTPS_RPC_URL
python3 scripts/record_bank_batch.py HTTPS_RPC_URL
python3 scripts/record_refund_callback.py HTTPS_RPC_URL
python3 scripts/record_wasm_callback.py HTTPS_RPC_URL
python3 scripts/record_failed_send.py HTTPS_RPC_URL
cargo run --release --locked -p osmosis-verify --features osmosis-state/rocksdb \
  --example record_parent -- osmosis-state --balancer 79271162 1700 > balancer-79271162.json
cmp balancer-79271162.json crates/osmosis-verify/tests/fixtures/balancer-79271162.json
for h in 79257817 79260316 79260331 79260502 79267887 79268404 79268759 79271162; do
  cargo run --release --locked -p osmosis-verify --features osmosis-state/rocksdb \
    --example record_parent -- osmosis-state --uosmo-send "$h" > "bank-$h.json"
  cmp "bank-$h.json" "crates/osmosis-verify/tests/fixtures/bank-$h.json"
done
```

At two other parents, the first queued authorization has an empty
protobuf value. The RPC verifier cannot establish membership for those
empty values. The offline tests use a small native IAVL trace for that
lookup and bind its store root to the app hash in the signed header.
All remaining reads use the recorded RPC proofs. To regenerate these
traces, use a trusted local database retaining the two heights.

```sh
for h in 79270449 79271441; do
  cargo run --release --locked -p osmosis-verify --features osmosis-state/rocksdb \
    --example record_parent -- osmosis-state --authz "$h" > "authz-$h.json"
  cmp "authz-$h.json" "crates/osmosis-verify/tests/fixtures/authz-$h.json"
done
```

## License

Apache-2.0 OR MIT. See [NOTICE](NOTICE) for attribution.
