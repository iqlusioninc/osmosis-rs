"""Capture a generic authorization for an out-of-range full withdrawal."""

import hashlib
import json
import sys

import record
from record_position import CL, keys

HEIGHT = 79_258_473
CHECKPOINT = "2A5CB138C3E3CD0DA5803EA9072848E56146C92FA9509D152A39B53249C6979A"
OWNER = bytes.fromhex("228da078ded2b2ad8417cab5819ce5ddbfa8c777")
DELEGATE = bytes.fromhex("88b638c5699014255e4692a211f24acc0f45e094")
POOL = bytes.fromhex("4accf4eab33cf8a455424ba799d89d83333b5784b8825dda22c9f722dc6b4f5c")
SPREAD = bytes.fromhex("19b13acd32b18af4faed0164bc6be74018eb75edc05e5931385047676d29a980")
DENOMS = (
    b"ibc/33D4B53FA90D0CCC2E13EBB44BBAF0F174797713F47258BC1315936C4AA49591",
    b"ibc/27394FB092D2ECCD56123C74F36E4C1F926001CEADA9CA97EA622B25F41E5EB2",
)


def main():
    record.HEIGHT, record.HASH = HEIGHT, CHECKPOINT
    record.record_chain()
    record.memo_params()
    # Bound the owner, lock, hook and incentive lookups. A neighboring
    # position proves the pool stays initialized after the withdrawal.
    for probe in [
        b"\x15", b"\x16", b"\x0d15545153", b"\x09" + (3735).to_bytes(8, "big"),
        b"\x143735|", b"\x04|3735|",
    ]:
        record.query(CL, probe)
    collector = hashlib.sha256(b"fee_collector").digest()[:20]
    grant = b"\x01\x14" + OWNER + b"\x14" + DELEGATE
    grant += b"/osmosis.concentratedliquidity.v1beta1.MsgWithdrawPosition"
    for height in (HEIGHT, HEIGHT + 1):
        for key in keys(3735, OWNER, (), (-50_000, -49_900), (15_545_153,)):
            if key != b"\x07":
                record.query(CL, key, height)
        record.query("authz", grant, height)
        record.query("acc", b"\x01" + DELEGATE, height)
        record.account_index(3_523_167, height)
        record.query("wasm", b"\x08", height)
        for address, assets in [
            (OWNER, DENOMS), (POOL, DENOMS[:1]), (SPREAD, DENOMS),
            (collector, [b"uosmo"]), (DELEGATE, [b"uosmo"]),
        ]:
            for denom in assets:
                record.query("bank", bytes([2, len(address)]) + address + denom, height)
    dest = record.CRATE / f"tests/fixtures/position-exit-{HEIGHT}.json"
    dest.write_text(json.dumps(record.RESULTS, sort_keys=True, separators=(",", ":")) + "\n")


if __name__ == "__main__":
    if len(sys.argv) != 2 or not sys.argv[1].startswith("https://"):
        sys.exit("Usage: python3 scripts/record_position_exit.py HTTPS_RPC_URL")
    main()
