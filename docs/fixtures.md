# Osmosis v33 fixtures and checkpoints

The [recorded tests](../crates/osmosis-verify/tests) use captured responses
and a fixed clock. Run the [offline tests](../README.md#try-the-recorded-blocks)
from the repository root. The heights below describe historical data.
For a live query, choose a [recent checkpoint](../README.md#read-live-data)
from an independent source.

## Recorded blocks, proofs and quotes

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

## Snapshot verification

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

## Cross-check the exported state

At osmosis-1 height 79,255,600, a Rust export produced 584 format-3
chunks. We stored those chunks through the Osmosis SDK
v0.50.14-v30-osmo snapshot store and repackaged them with its Go
`DumpArchiveCmd`. Rust imported 411,319,126 IAVL nodes from that archive.
The signed header at 79,255,601 committed to the restored application root
`0CF7EC0C7758585A0F6B5ED8139674E6020C4D64BDC4F8A857AE837F7280F3A0`.

To repeat the comparison, keep the source database at the exported
height. Run [restore](../README.md#restore-a-snapshot-and-query-it-offline)
on the archive with a fresh destination and a trusted header.
Compare `--state DIR stores` for both databases, including the state height, app hash and individual roots. For each
code directory, compare the filenames and verify that every filename is the
SHA-256 digest of its contents.
The recorded run matched all 39 roots and 1,759 Wasm binaries
(895,784,539 bytes). Both `08-wasm` directories were empty.

## Header hashes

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

## Record responses from an archive

Run these commands from the repository root. They refresh files in the working tree.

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

## Rebuild local database fixtures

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
