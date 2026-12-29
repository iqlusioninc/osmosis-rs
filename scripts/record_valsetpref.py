"""Capture the signed v33 preference replacement and delegation in one transaction."""

import hashlib
import json
import sys

import record


def main():
    record.HEIGHT = 79_280_845
    record.HASH = "0EC7F89C2BE96DD0B3C9E43FC29C9C7CA2E0F1810889BE1FABAAEB93480A428A"
    record.record_chain()
    record.memo_params()
    sender = b"osmo1qpvxzvzdxx75nlj6kxljdwsuptdudnays4drp0"
    owner = bytes.fromhex("005861304d31bd49fe5ab1bf26ba1c0adbc6cfa4")
    delegator = b"\x14" + owner
    op = b"\x14" + bytes.fromhex("8bc7ef356d40a2491090b5c638c9582bfa0c8b88")
    for store, key in [
        ("params", b"smartaccount/IsSmartAccountActive"),
        ("txfees", b"base_denom"),
        ("tokenfactory", b"denoms|uosmo|beforesendhook"),
        ("wasm", b"\x08"),
        ("staking", b"\x51"),
        ("distribution", b"\x03" + delegator),
        ("distribution", b"\x08" + op + (79_278_988).to_bytes(8, "big")),
    ]:
        record.query(store, key)

    modules = [b"fee_collector", b"distribution", b"bonded_tokens_pool"]
    accounts = [owner] + [hashlib.sha256(m).digest()[:20] for m in modules]
    for account in accounts:
        record.query("acc", b"\x01" + account)

    for height in (record.HEIGHT, record.HEIGHT + 1):
        record.query("valsetpref", sender, height)
        for key in (b"\x21" + op, b"\x31" + delegator + op):
            record.query("staking", key, height)
        for key in (b"\x00", b"\x02" + op, b"\x04" + op + delegator, b"\x06" + op):
            record.query("distribution", key, height)
        for period in (82_279, 82_280, 82_281):
            record.query("distribution", b"\x05" + op + period.to_bytes(8, "little"), height)
        for account in accounts:
            record.query("bank", b"\x02\x14" + account + b"uosmo", height)
    dest = record.CRATE / f"tests/fixtures/valsetpref-{record.HEIGHT}.json"
    dest.write_text(json.dumps(record.RESULTS, sort_keys=True, separators=(",", ":")) + "\n")


if __name__ == "__main__":
    if len(sys.argv) != 2 or not sys.argv[1].startswith("https://"):
        sys.exit("Usage: python3 scripts/record_valsetpref.py HTTPS_RPC_URL")
    main()
