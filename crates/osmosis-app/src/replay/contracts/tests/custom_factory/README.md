# Osmosis v33 custom JSON recorder

`scripts/custom_factory_receipts.go` is a standalone keeper-level recorder for the v33 Wasm custom
message dispatcher. It constructs real SDK auth and bank keepers and the real
Osmosis tokenfactory keeper on a small in-memory multistore. It installs the
same `banktypes.NewMultiBankHooks(tf.Hooks())` hook used by the Osmosis app.
Each message runs in a fresh cache. Only successful calls commit state and events.
This measures keeper dispatch and excludes VM execution and transaction ante fees.

## Reproduce

Use the Osmosis Go repository at tag `v33.0.0` for `OSMOSIS_DIR`.
Run these commands from the Rust repository.

```bash
set -euo pipefail
test "$(git -C "$OSMOSIS_DIR" rev-parse HEAD)" = da679e44f2442a5e34a07687f96c4e3369fb2347
recorder="$PWD/scripts/custom_factory_receipts.go"
(
    cd "$OSMOSIS_DIR"
    GOWORK=off GOEXPERIMENT=nojsonv2 GOTOOLCHAIN=go1.26.10 go run -mod=readonly "$recorder"
) | cut -f1-9 | cmp - crates/osmosis-app/src/replay/contracts/tests/custom_factory/go-receipts.tsv
```

The nine stable columns contain the case, result, ABCI code, codespace, gas,
events, final state, input JSON and fallback call count. The tenth diagnostic
column can include local paths and is omitted from the fixture. Rust compares
numeric codes, gas, committed state and event order. It filters message events
and stable-sorts attributes by key as wasmd does for nested Wasm replies.

## Query replies

Run the recorder with `--queries` in the same Go checkout and compare
the full output to `crates/osmosis-app/src/wasm/tests/go-factory-queries.tsv`.
Each row records the name, existing authority bytes, parent SDK gas, raw
query and serialized wasmvm result. The lookup key uses the 32-byte
contract and subdenomination `querycoin`. Query execution starts after
state setup and uses a fresh gas meter.

`wasmvmtypes.RustQuery` calls the wasmd query handler and Osmosis plugin.
The Rust comparison checks the outer system result, inner contract result,
encoded response bytes and exact gas. Cases cover duplicate members, nulls,
dispatch order, address casing, validation, and missing or malformed records.

## Cases and limits

The records cover create, 20-byte and 32-byte contract addresses, dispatch
precedence, malformed numeric amount decoding, duplicate case-insensitive JSON
members and null reset, mint self/other/module recipients, mint address/amount
validation order, create and change-admin denom validation, existing denom,
uppercase and empty admin, ignored malformed `burn_from_address`, and stale
admin burn.

The fixture includes three module accounts. The bank blocks transfers to
`distribution` and `tokenfactory`, but permits `protorev`. Both tested module
recipients still fail with tokenfactory code 13 because `PerformMint` checks
`IsModuleAcc` before calling `SendCoins`. The fixture omits the rest of the
application's module map, address blocklist and unrelated bank middleware.

The default tokenfactory `DenomCreationFee` param store bytes are `5b5d` (`[]`).
The getter formats the decoded value as a nil `types.Coins` slice. With the
bank hook installed, mint self and other each consume 55,802 gas from a
20-byte sender. A 32-byte sender's mint to another account consumes 61,970
gas. The module recipient failures consume 37,817 gas and roll back
supply and events.

## Capped submessages

Run the same recorder with `--caps --post-home "$work/app-home"` with
`work` set to a fresh scratch directory for the application. Compare all 23 columns
with `go-capped-receipts.tsv`. The 22 cases use a 32-byte contract.
The first 16 columns capture the v33 wasmd dispatcher, including raw
and limit-clamped gas, event order and the resulting balances.
Running with just `--caps` reproduces those columns for the first 14 cases.

The final seven columns exercise the application's post-handler on the
same meter. Its module stores come from an initialized v33 application.
The recorder mirrors BaseApp's ordinary return, panic recovery and
message cache commit for a synthetic transaction without swaps or an
authenticator. This comparison starts at dispatch and ends before
block gas exhaustion. It covers the smart-account parameter's flat, key
and value charges, and compares final supply and balances after rollback.

## Configured creation fees

Use `--fees` in place of `--caps` and compare all six columns with
`go-fee-receipts.tsv`. The real distribution keeper receives two
fee denominations. The recorder derives the blocking and tracking
limits from the order and cost of the observed reads. It also checks
creator and pool balances, the community fee pool and registration
when payment succeeds or the second denomination is short.

These receipts end at the keeper. The native transaction post-handler
is a separate step. Replay stops on recovered blocking errors at this
boundary. Configured creation fees still require an uncapped child.
