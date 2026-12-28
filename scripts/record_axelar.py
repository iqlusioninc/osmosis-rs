"""Record a signed Wasm callback and the resulting Axelar packet commitment."""

import hashlib
import json
import sys

import record

HEIGHT = 79_256_180
HASH = "5A7A0F61185723C9A965323E734C26BC36BD225AC3009DE62263E12980F9ED6F"


def main():
    record.HEIGHT, record.HASH = HEIGHT, HASH
    record.record_chain()
    owner = bytes.fromhex("451ca735abf74deca5cc558f43ecc7b7c948cc36")
    record.query("acc", b"\x01" + owner)
    collector = hashlib.sha256(b"fee_collector").digest()[:20]
    for account in (owner, collector):
        record.query("bank", b"\x02\x14" + account + b"uosmo")
    record.query("hooks-for-ibc", b"channel-208::1744668", HEIGHT + 1)
    record.query(
        "ibc", b"commitments/ports/transfer/channels/channel-208/sequences/1744668",
        HEIGHT + 1,
    )
    dest = record.CRATE / f"tests/fixtures/axelar-{HEIGHT}.json"
    dest.write_text(json.dumps(record.RESULTS, sort_keys=True, separators=(",", ":")) + "\n")


if __name__ == "__main__":
    if len(sys.argv) != 2 or not sys.argv[1].startswith("https://"):
        sys.exit("Usage: python3 scripts/record_axelar.py HTTPS_RPC_URL")
    main()
