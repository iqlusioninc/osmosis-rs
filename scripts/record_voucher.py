"""Capture a direct Axelar voucher transfer and the following commitment."""

import hashlib
import json
import sys

import record

HEIGHT = 79_255_721
HASH = "17F1BC9A0B2C98329E8D83A1943FCC3E7DB7D95519F224D438065BA55228A6AB"
RECEIVER = bytes.fromhex("29769442e5eba32c03c832951cff9e0bd2d83680")
MODULE = hashlib.sha256(b"transfer").digest()[:20]
TRACE = hashlib.sha256(b"transfer/channel-208/uaxl").digest()
DENOM = b"ibc/" + TRACE.hex().upper().encode()
ACK = b"acks/ports/transfer/channels/channel-208/sequences/2502693"


def main():
    record.HEIGHT, record.HASH = HEIGHT, HASH
    record.record_chain()
    record.query("transfer", b"\x02" + TRACE)
    record.query("acc", b"\x01" + RECEIVER)
    record.query("params", b"rate-limited-ibc/contract")
    for h in (HEIGHT, HEIGHT + 1):
        record.query("bank", b"\x00" + DENOM, h)
        for owner in (MODULE, RECEIVER):
            record.query("bank", b"\x02\x14" + owner + DENOM, h)
        record.query("ibc", ACK, h)
    dest = record.CRATE / f"tests/fixtures/direct-voucher-{HEIGHT}.json"
    dest.write_text(json.dumps(record.RESULTS, sort_keys=True, separators=(",", ":")) + "\n")


if __name__ == "__main__":
    if len(sys.argv) != 2 or not sys.argv[1].startswith("https://"):
        sys.exit("Usage: python3 scripts/record_voucher.py HTTPS_RPC_URL")
    main()
