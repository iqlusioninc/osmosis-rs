"""Record a signed addition to an existing Osmosis period lock."""

import hashlib
import json
import sys

import record

OWNER = bytes.fromhex("68f7e31af1feb5deaa996b8b937036bd52cf8262")
DENOM = b"gamm/pool/662"
LOCK = (1_662_250).to_bytes(8, "big")
DURATION = (1_209_600 * 10**9).to_bytes(8, "big")


def main():
    record.HEIGHT = 79_270_277
    record.HASH = "27F56D1CA9580D1E0C32D4384C6F9287318C32469F7095F52533CF41F73A9BF7"
    record.record_chain()
    record.memo_params()
    record.query("acc", b"\x01" + OWNER)
    collector = hashlib.sha256(b"fee_collector").digest()[:20]
    for address in (OWNER, collector):
        record.query("bank", b"\x02\x14" + address + b"uosmo")
    record.query("tokenfactory", b"denoms|" + DENOM + b"|beforesendhook")
    record.query("lockup", b"\xff".join(
        [b"\x03", b"\x0a", OWNER, DENOM, b"\x06", DURATION, b""]))
    record.query("lockup", b"\x0f\xff" + LOCK)
    record.query("superfluid", b"\x05" + LOCK)

    escrow = hashlib.sha256(b"lockup").digest()[:20]
    for height in (record.HEIGHT, record.HEIGHT + 1):
        for address in (OWNER, escrow):
            record.query("bank", b"\x02\x14" + address + DENOM, height)
        record.query("lockup", b"\x02\xff" + LOCK, height)
        for denom, stamp in [(DENOM, DURATION), (b"", bytes(8))]:
            tree = b"\x20" + denom + b"/node/"
            record.query("lockup", tree + b"\x00\x00" + stamp, height)
            record.query("lockup", tree + b"\x00\x01", height)
            if height == record.HEIGHT:
                record.query("lockup", tree + b"\x00\x00")
                record.query("lockup", tree + b"\x00\x01" + stamp)
                record.query("lockup", tree + b"\x00\x02")

    dest = record.CRATE / "tests/fixtures/period-lock-79270277.json"
    dest.write_text(json.dumps(record.RESULTS, sort_keys=True, separators=(",", ":")) + "\n")


if __name__ == "__main__":
    if len(sys.argv) != 2 or not sys.argv[1].startswith("https://"):
        sys.exit("Usage: python3 scripts/record_period_lock.py HTTPS_RPC_URL")
    main()
