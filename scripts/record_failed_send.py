"""Record a rejected native send paid with an alternative fee token."""

import hashlib
import json
import sys

import record

HEIGHT = 79_271_162
HASH = "BDAB4F50C0C9F997F485D2C5C45E76AF257780F362B0EB6D3FD406E0701F13E7"
OWNER = bytes.fromhex("3e250a03e656268fa7117c02d5e29e5c8149acae")
FEE = b"factory/osmo1s6ht8qrm8x0eg8xag5x3ckx9mse9g4se248yss/BERNESE"


def main():
    record.HEIGHT, record.HASH = HEIGHT, HASH
    record.record_chain()
    record.memo_params()
    collector = hashlib.sha256(b"non_native_fee_collector").digest()[:20]
    for store, key in [
        ("txfees", b"base_denom"),
        ("txfees", b"fee_tokens" + FEE),
        ("poolmanager", b"\x00"),
        ("gamm", b"\x02" + (1700).to_bytes(8, "big")),
        ("acc", b"\x01" + collector),
        ("bank", b"\x00"),
        ("bank", b"\x05"),
        ("bank", b"\x04uosmo"),
        ("tokenfactory", b"denoms|uosmo|beforesendhook"),
        ("tokenfactory", b"denoms|" + FEE + b"|beforesendhook"),
        ("params", b"smartaccount/IsSmartAccountActive"),
        ("wasm", b"\x08"),
    ]:
        record.query(store, key)
    for h in (HEIGHT, HEIGHT + 1):
        record.query("acc", b"\x01" + OWNER, h)
        record.query("bank", b"\x02\x14" + OWNER + b"uosmo", h)
        for address in (OWNER, collector):
            record.query("bank", b"\x02\x14" + address + FEE, h)
    dest = record.CRATE / f"tests/fixtures/failed-send-{HEIGHT}.json"
    dest.write_text(json.dumps(record.RESULTS, sort_keys=True, separators=(",", ":")) + "\n")


if __name__ == "__main__":
    if len(sys.argv) != 2 or not sys.argv[1].startswith("https://"):
        sys.exit("Usage: python3 scripts/record_failed_send.py HTTPS_RPC_URL")
    main()
