"""Record the Terra transfer from a v33 contract and its local callback."""

import hashlib
import json
import sys

import record


def main():
    record.HEIGHT = 79_292_833
    record.HASH = "DC5D1D567E8B1B6CB2D454758B5A3E7DD50C8AB368B9FE547BA1792CF4EE25DE"
    record.record_chain()
    owner = bytes.fromhex("10a1064b17badef07511314a7f6603770cf2ad94")
    record.query("acc", b"\x01" + owner)
    record.memo_params()
    collector = hashlib.sha256(b"fee_collector").digest()[:20]
    for account in (owner, collector):
        record.query("bank", b"\x02\x14" + account + b"uosmo")
    height = record.HEIGHT + 1
    record.query("hooks-for-ibc", b"channel-251::140318", height)
    record.query("ibc", b"commitments/ports/transfer/channels/channel-251/sequences/140318", height)
    dest = record.CRATE / f"tests/fixtures/wasm-callback-{record.HEIGHT}.json"
    dest.write_text(json.dumps(record.RESULTS, sort_keys=True, separators=(",", ":")) + "\n")


if __name__ == "__main__":
    if len(sys.argv) != 2 or not sys.argv[1].startswith("https://"):
        sys.exit("Usage: python3 scripts/record_wasm_callback.py HTTPS_RPC_URL")
    main()
