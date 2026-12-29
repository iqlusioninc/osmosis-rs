"""Capture two reward withdrawals by one signer and their ordered responses."""

import base64
import hashlib
import json
import sys

import record
import record_slashing

HEIGHT = 79_271_441
HASH = "0C9E7F7F4D267916BE04EA0C4FDA96CD2DF61A9702605FB0C661E94B51F2863C"
DELEGATOR = bytes.fromhex("44cd3903ba8edcc041021beabfc8a8f61f871eb6")
# Operator, first reward period in the record, period being closed.
VALIDATORS = [
    (bytes.fromhex("150c424c45cbb897d6bcebb3077dbc5c6a28d451"), 424_853, 424_899),
    (bytes.fromhex("50c4da006a76c30c902cb4bef807905c1f91f1ca"), 1_260_501, 1_260_554),
]


def main():
    record.HEIGHT, record.HASH = HEIGHT, HASH
    record.record_chain()
    record.memo_params()

    def read(store, key, height=HEIGHT):
        record.query(store, key, height)
        result = record.RESULTS[next(reversed(record.RESULTS))]
        return base64.b64decode(result["response"]["value"] or "")

    validators = record.validators_at(HEIGHT)
    record_slashing.collect(HEIGHT, 1, lambda k, h: read("slashing", k, h), validators)
    read("staking", b"\x51")
    read("distribution", b"\x01", HEIGHT + 1)
    read("wasm", b"\x08", HEIGHT + 1)
    read("distribution", b"\x03\x14" + DELEGATOR)
    modules = [hashlib.sha256(s).digest()[:20] for s in (b"distribution", b"fee_collector")]
    for store, key in [
        ("params", b"smartaccount/IsSmartAccountActive"),
        ("txfees", b"base_denom"),
        ("tokenfactory", b"denoms|uosmo|beforesendhook"),
        ("wasm", b"\x08"),
    ]:
        read(store, key)
    for owner in modules:
        read("acc", b"\x01" + owner)
    for h in (HEIGHT, HEIGHT + 1):
        read("acc", b"\x01" + DELEGATOR, h)
        read("downtimedetector", b"last_block_timestamp", h)
        read("staking", b"\x50" + h.to_bytes(8, "big"), h)
        prune = HEIGHT + 1 - 10_000
        read("staking", b"\x50" + prune.to_bytes(8, "big"), h)
        read("distribution", b"\x00", h)
        for owner in [DELEGATOR, *modules]:
            read("bank", b"\x02\x14" + owner + b"uosmo", h)

    for operator, start, end in VALIDATORS:
        read("staking", b"\x21\x14" + operator)
        read("staking", b"\x31\x14" + DELEGATOR + b"\x14" + operator)
        read("distribution", b"\x08\x14" + operator + (79_173_215).to_bytes(8, "big"))
        for h in (HEIGHT, HEIGHT + 1):
            for prefix in (b"\x02\x14", b"\x06\x14"):
                read("distribution", prefix + operator, h)
            read("distribution", b"\x04\x14" + operator + b"\x14" + DELEGATOR, h)
            for period in (start, end - 1, end):
                read("distribution", b"\x05\x14" + operator + period.to_bytes(8, "little"), h)

    record.account_index(4_703_598, HEIGHT + 1)
    dest = record.CRATE / f"tests/fixtures/withdraw-{HEIGHT}.json"
    dest.write_text(json.dumps(record.RESULTS, sort_keys=True, separators=(",", ":")) + "\n")


if __name__ == "__main__":
    if len(sys.argv) != 2 or not sys.argv[1].startswith("https://"):
        sys.exit("Usage: python3 scripts/record_withdraw.py HTTPS_RPC_URL")
    main()
