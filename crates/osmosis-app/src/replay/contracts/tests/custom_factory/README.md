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

Run the same Go command with `--caps` after `"$recorder"` and compare
all 16 columns with `go-capped-receipts.tsv`. These 14 cases use a
32-byte contract and the v33 wasmd dispatcher. They record raw and
limit-clamped gas, ABCI status, event order and the resulting balances
before the application post-handler. A hook that recovers its own gas
panic returns a keeper error. The dispatcher charges its raw usage to
the parent, which can itself run out of gas during settlement.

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
