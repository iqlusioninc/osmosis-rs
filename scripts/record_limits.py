"""Record signed headers and proofs around the osmosis-1 return packet."""

import json
import sys

import record
import record_return
from record_balancer import DENOMS, HASH, HEIGHT

POOL = 1464
OWNER = bytes.fromhex("8b2f86c4dff85823ac1fab44139202367b0388c1105646496b693dbd56dc20a9")
# The initial tick and probes after crossing each of the first four
# initialized ticks in both directions. The Rust tests verify the gaps.
TICKS = (-16677272, -16900001, -17494001, -17603501, -17721801,
         -16525000, -16484700, -16150000, -16000000)


def capture():
    record.HEIGHT, record.HASH = HEIGHT, HASH
    record.record_chain()
    for store, key in record_return.inputs():
        record.query(store, key)
    for store, key in record_return.writes():
        if store == "bank" and key.startswith(b"\x03"):
            # Empty neighboring index values cannot be proven by ICS-23.
            continue
        record.query(store, key)
        record.query(store, key, HEIGHT + 1)
    for pool in (1339, 1460, 1464):
        record.query("gamm", b"\x02" + pool.to_bytes(8, "big"))
    record.query("poolmanager", b"\x021464")
    record.query("concentratedliquidity", b"\x031464")
    for denom in ("uosmo", DENOMS[2]):
        record.query("bank", b"\x02\x20" + OWNER + denom.encode())
    for tick in TICKS:
        gap = b"\x01" + POOL.to_bytes(8, "big") + b"\x05"
        record.query("concentratedliquidity", gap + tick.to_bytes(8, "big", signed=True) + b"\0")
    dest = record.CRATE / f"tests/fixtures/limits-{HEIGHT}.json"
    dest.write_text(json.dumps(record.RESULTS, sort_keys=True, separators=(",", ":")) + "\n")


if __name__ == "__main__":
    if len(sys.argv) != 2 or not sys.argv[1].startswith("https://"):
        sys.exit("Usage: python3 scripts/record_limits.py HTTPS_RPC_URL")
    capture()
