"""Record a signed ICS-20 error acknowledgement and its refund."""

import json
import sys

import record

SENDER = bytes.fromhex("f4c64311b7a34b66a7be0b1d11da3b773b99ef70")
ESCROW = bytes.fromhex("5908035fe85d8bdc62b5b1897b2e026864ce4592")
LIMITER = bytes.fromhex("03f0fc06b942b6a447695863b7a4ff775c8a0f09aad0ce2c6a00225e19f415d613")


def main():
    record.HEIGHT = 79_267_176
    record.HASH = "6EB5FF6C3DEBC4BB0B0E38C8F3A9ADF7E6787D4D787D4D82F51B21B4A9B96744"
    record.record_chain()
    record.query("acc", b"\x01" + SENDER)
    record.query("params", b"rate-limited-ibc/contract")
    record.query("tokenfactory", b"denoms|uosmo|beforesendhook")
    for height in (record.HEIGHT, record.HEIGHT + 1):
        record.query("transfer", b"totalEscrowForDenom/uosmo", height)
        record.query("wasm", LIMITER + b"\x00\x04flow\x00\x03anyuosmo", height)
        for owner in (SENDER, ESCROW):
            record.query("bank", b"\x02\x14" + owner + b"uosmo", height)
    dest = record.CRATE / "tests/fixtures/packet-refund-79267176.json"
    dest.write_text(json.dumps(record.RESULTS, sort_keys=True, separators=(",", ":")) + "\n")


if __name__ == "__main__":
    if len(sys.argv) != 2 or not sys.argv[1].startswith("https://"):
        sys.exit("Usage: python3 scripts/record_packet_refund.py HTTPS_RPC_URL")
    main()
