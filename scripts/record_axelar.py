"""Record two signed Wasm callbacks and the resulting Axelar packet commitments."""

import hashlib
import json
import sys

import record


def capture(height, block_hash, payer, sequence):
    record.RESULTS.clear()
    record.HEIGHT, record.HASH = height, block_hash
    record.record_chain()
    owner = bytes.fromhex(payer)
    record.query("acc", b"\x01" + owner)
    collector = hashlib.sha256(b"fee_collector").digest()[:20]
    for account in (owner, collector):
        record.query("bank", b"\x02\x14" + account + b"uosmo")
    record.query("hooks-for-ibc", f"channel-208::{sequence}".encode(), height + 1)
    record.query(
        "ibc",
        f"commitments/ports/transfer/channels/channel-208/sequences/{sequence}".encode(),
        height + 1,
    )
    dest = record.CRATE / f"tests/fixtures/axelar-{height}.json"
    dest.write_text(json.dumps(record.RESULTS, sort_keys=True, separators=(",", ":")) + "\n")


if __name__ == "__main__":
    if len(sys.argv) != 2 or not sys.argv[1].startswith("https://"):
        sys.exit("Usage: python3 scripts/record_axelar.py HTTPS_RPC_URL")
    capture(
        79_256_180,
        "5A7A0F61185723C9A965323E734C26BC36BD225AC3009DE62263E12980F9ED6F",
        "451ca735abf74deca5cc558f43ecc7b7c948cc36",
        1_744_668,
    )
    capture(
        79_257_820,
        "761C5D62CB167FC98AE681655CD5FBD188E56025C928581DBD2520431BD1953A",
        "e701cf2f790e4d1d5180507fc4aa920338bb1c63",
        1_744_669,
    )
