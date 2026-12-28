"""Record the v33 delegated swap and its on-chain authenticator."""

import hashlib
import json
import sys

import record


def main():
    record.HEIGHT = 79_256_431
    record.HASH = "55DCD12083A31A84DDCD0C792331DA47F9040FD61DAB83BA51A7C8110E53C3F1"
    record.record_chain(count=2)
    record.memo_params()
    address = bytes.fromhex("fc9ba69c1c12675165852f26698a8639523cb22c")
    owner = b"osmo1ljd6d8quzfn4zev99unxnz5x89frev3vh0qecm"
    record.query("params", b"smartaccount/IsSmartAccountActive")
    record.query("smartaccount", b"[2]|" + owner + b"|610924|")
    collector = hashlib.sha256(b"fee_collector").digest()[:20]
    for height in (record.HEIGHT, record.HEIGHT + 1):
        record.query("acc", b"\x01" + address, height)
        for account in (address, collector):
            record.query("bank", b"\x02\x14" + account + b"uosmo", height)
        record.query("wasm", b"\x08", height)
    dest = record.CRATE / f"tests/fixtures/smart-{record.HEIGHT}.json"
    dest.write_text(json.dumps(record.RESULTS, sort_keys=True, separators=(",", ":")) + "\n")


if __name__ == "__main__":
    if len(sys.argv) != 2 or not sys.argv[1].startswith("https://"):
        sys.exit("Usage: python3 scripts/record_smart.py HTTPS_RPC_URL")
    main()
