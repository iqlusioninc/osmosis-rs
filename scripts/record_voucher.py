"""Capture two direct voucher receipts and their signed commitments."""

import hashlib
import json
import sys

import record


def capture(height, checkpoint, receiver, channel, sequence, base):
    record.RESULTS.clear()
    record.HEIGHT, record.HASH = height, checkpoint
    record.record_chain()
    receiver = bytes.fromhex(receiver)
    module = hashlib.sha256(b"transfer").digest()[:20]
    trace = hashlib.sha256(f"transfer/{channel}/{base}".encode()).digest()
    denom = b"ibc/" + trace.hex().upper().encode()
    ack = f"acks/ports/transfer/channels/{channel}/sequences/{sequence}".encode()
    record.query("transfer", b"\x02" + trace)
    record.query("bank", b"\x01" + denom)
    record.query("acc", b"\x01" + receiver)
    record.query("params", b"rate-limited-ibc/contract")
    for h in (height, height + 1):
        record.query("bank", b"\x00" + denom, h)
        for owner in (module, receiver):
            record.query("bank", b"\x02\x14" + owner + denom, h)
        record.query("ibc", ack, h)
    dest = record.CRATE / f"tests/fixtures/direct-voucher-{height}.json"
    dest.write_text(json.dumps(record.RESULTS, sort_keys=True, separators=(",", ":")) + "\n")


def main():
    capture(
        79_255_721,
        "17F1BC9A0B2C98329E8D83A1943FCC3E7DB7D95519F224D438065BA55228A6AB",
        "29769442e5eba32c03c832951cff9e0bd2d83680",
        "channel-208", 2_502_693, "uaxl",
    )
    capture(
        79_257_783,
        "3D4FD882A04760E9BAC1C5DB4F97EAAF3A37703B7FD04EA65C8B037E7C03E65E",
        "0c3397f0267428543d785bfa7f5bbe207554acb2",
        "channel-0", 5_050_417,
        "transfer/08-wasm-1369/0x2260fac5e5542a773aa44fbcfedf7c193bc2c599",
    )


if __name__ == "__main__":
    if len(sys.argv) != 2 or not sys.argv[1].startswith("https://"):
        sys.exit("Usage: python3 scripts/record_voucher.py HTTPS_RPC_URL")
    main()
