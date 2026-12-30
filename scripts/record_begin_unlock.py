"""Record a signed Osmosis period unlock and the changed index entries."""

import hashlib
import json
import sys

import record

OWNER = bytes.fromhex("b9a710920dc0ca8036279d07dc225632b5a0ba97")
DENOM = b"ibc/2FFE07C4B4EFC0DDA099A16C6AF3C9CCA653CC56077E87217A585D48794B0BC7"
LOCK = (1_765_137).to_bytes(8, "big")
DURATION = (86_400 * 10**9).to_bytes(8, "big")
END = b"2026-12-29T00:01:44.384153386"


def references(unlocking):
    prefix = b"\x04" if unlocking else b"\x03"
    for i, parts in enumerate([[], [OWNER], [DENOM], [OWNER, DENOM]]):
        yield b"\xff".join([prefix, bytes([7 + i]), *parts, b"\x06", DURATION, LOCK])
        # The keeper deletes both kinds of reference, including stale
        # time indexes for locks whose end time is still Go's zero.
        end = END if unlocking else b"0001-01-01T00:00:00.000000000"
        stamp = b"\x05" + len(end).to_bytes(8, "big") + end
        yield b"\xff".join([prefix, bytes([11 + i]), *parts, stamp, LOCK])


def main():
    record.HEIGHT = 79_297_074
    record.HASH = "22C9FF994718DF7CE45ABC8CBAB92C23A1F9800D4BA24681CEA7EEE5B576861A"
    record.record_chain()
    record.memo_params()
    record.query("acc", b"\x01" + OWNER)
    collector = hashlib.sha256(b"fee_collector").digest()[:20]
    for address in (OWNER, collector):
        record.query("bank", b"\x02\x14" + address + b"uosmo")
    record.query("lockup", b"\x0f\xff" + LOCK)
    for height in (record.HEIGHT, record.HEIGHT + 1):
        record.query("lockup", b"\x02\xff" + LOCK, height)
        for unlocking in (False, True):
            for key in references(unlocking):
                record.query("lockup", key, height)
    dest = record.CRATE / "tests/fixtures/unlock-79297074.json"
    dest.write_text(json.dumps(record.RESULTS, sort_keys=True, separators=(",", ":")) + "\n")


if __name__ == "__main__":
    if len(sys.argv) != 2 or not sys.argv[1].startswith("https://"):
        sys.exit("Usage: python3 scripts/record_begin_unlock.py HTTPS_RPC_URL")
    main()
