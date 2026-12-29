"""Capture an authenticated v33 voucher refund with a live local callback."""
import hashlib
import json
import sys

import record

CONTRACT = bytes.fromhex("d9dc8ab0d6ca6f08faa036f6009390409472bb7cfe4d4035c149bd298cc2c8e9")
RECIPIENT = bytes.fromhex("342cd7b3c02a75c16fd648c7fe8489293ad9563b")
MODULE = hashlib.sha256(b"transfer").digest()[:20]
TRACE = hashlib.sha256(b"transfer/channel-188/swth").digest()
DENOM = b"ibc/" + TRACE.hex().upper().encode()


def main():
    record.HEIGHT = 79_268_759
    record.HASH = "C9F327651FA062BB61E9A2B38B9BE44CE80B63F7655D5E00ED9BD6FC020CF0B3"
    record.record_chain()
    record.query("wasm", b"\x02" + CONTRACT)
    record.query("transfer", b"\x02" + TRACE)
    record.query("acc", b"\x01" + CONTRACT)
    record.query("acc", b"\x01" + RECIPIENT)
    record.query("bank", b"\x05")
    record.query("bank", b"\x00")
    record.query("tokenfactory", b"denoms|" + DENOM + b"|beforesendhook")
    for height in (record.HEIGHT, record.HEIGHT + 1):
        record.query("hooks-for-ibc", b"channel-188::195741", height)
        record.query("bank", b"\x00" + DENOM, height)
        for owner in (CONTRACT, MODULE, RECIPIENT):
            record.query("bank", bytes([2, len(owner)]) + owner + DENOM, height)
    dest = record.CRATE / "tests/fixtures/refund-callback-79268759.json"
    dest.write_text(json.dumps(record.RESULTS, sort_keys=True, separators=(",", ":")) + "\n")


if __name__ == "__main__":
    if len(sys.argv) != 2 or not sys.argv[1].startswith("https://"):
        sys.exit("Usage: python3 scripts/record_refund_callback.py HTTPS_RPC_URL")
    main()
