"""Record native bank sends with independently signed gas results."""

import hashlib
import json
import sys
import time

import record

FUNDER = bytes.fromhex("3ad30e85b2894615ce66e7c5090ff1491de3b734")
USER = bytes.fromhex("5c4edb793d95efb92c76afa7b2b8033fe76d31bb")
TARGET = bytes.fromhex("c2c3ca421f7dc90d3f9647d850b85b02c90898a8")
CASES = [
    (79_260_316, "7411BF61B800EC88BFE3C2CC936B63A5E78F5E104E15A6C333DC1241673229E5",
     FUNDER, USER, True),
    (79_260_331, "19B895D288746409868A0C3C40DF3E9975CC33EF5D282B46C263723ABE9B1D8F",
     USER, TARGET, False),
    (79_260_502, "0C9E51E21548FE9DC373ABE7C27A1D241F7C873814DA3EB2E416ECAABD483E6E",
     FUNDER, USER, False),
]


def capture(height, anchor, owner, recipient, new):
    record.HEIGHT, record.HASH = height, anchor
    record.RESULTS.clear()
    record.record_chain()
    for store, key in [
        ("acc", b"\x00"),
        ("params", b"smartaccount/IsSmartAccountActive"),
        ("txfees", b"base_denom"),
        ("tokenfactory", b"denoms|uosmo|beforesendhook"),
        ("wasm", b"\x08"),
        ("bank", b"\x00"),
        ("bank", b"\x05"),
        ("bank", b"\x04uosmo"),
    ]:
        record.query(store, key)
    if new:
        record.query("acc", b"\x02")
        record.account_index(0x484235, height)
    for address in [owner, recipient, hashlib.sha256(b"fee_collector").digest()[:20]]:
        record.query("acc", b"\x01" + address)
        record.query("bank", b"\x02\x14" + address + b"uosmo")
    dest = record.CRATE / f"tests/fixtures/send-gas-{height}.json"
    dest.write_text(json.dumps(record.RESULTS, sort_keys=True, separators=(",", ":")) + "\n")


def main():
    fetch = record.fetch

    def paced(path):
        time.sleep(2.4)
        return fetch(path)

    record.fetch = paced
    for case in CASES:
        capture(*case)


if __name__ == "__main__":
    if len(sys.argv) != 2 or not sys.argv[1].startswith("https://"):
        sys.exit("Usage: python3 scripts/record_send_gas.py HTTPS_RPC_URL")
    main()
