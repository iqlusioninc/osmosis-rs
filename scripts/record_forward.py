"""Record a v33 packet forward and the matching successful acknowledgement."""

import base64
import datetime
import hashlib
import json
import sys

import record

RECEIVED = 79_257_957
ACKED = 79_257_963


def transaction(height, expected):
    block = record.fetch(f"/block?height={height}")["block"]
    raw = base64.b64decode(block["data"]["txs"][0], validate=True)
    if int(block["header"]["height"]) != height or hashlib.sha256(raw).hexdigest() != expected:
        raise ValueError("unexpected packet relay transaction")
    iso, fraction = block["header"]["time"].removesuffix("Z").split(".")
    seconds = datetime.datetime.fromisoformat(iso + "+00:00").timestamp()
    return raw.hex(), int(seconds) * 10**9 + int(fraction.ljust(9, "0"))


def capture():
    incoming, timestamp = transaction(
        RECEIVED, "5941b518c7f1e82b9cb05b9490b05a74af691081a299ea35616b4306da7c74b1"
    )
    ack, _ = transaction(
        ACKED, "976c0620ba94753a7ee8f0c9af95d0ee5804e7150255cb299241f0a9f4ae21c8"
    )
    path = b"/ports/transfer/channels/channel-208/sequences/"
    keys = [
        ("packetfowardmiddleware", b"channel-208/transfer/1744671"),
        ("ibc", b"receipts" + path + b"2502698"),
        ("ibc", b"acks" + path + b"2502698"),
        ("ibc", b"commitments" + path + b"1744671"),
    ]
    return {
        "time_ns": timestamp,
        "incoming": incoming,
        "ack": ack,
        "before": record.state_entries(keys, RECEIVED - 1),
        "pending": record.state_entries(keys, RECEIVED),
        "after": record.state_entries(keys, ACKED),
    }


if __name__ == "__main__":
    if len(sys.argv) != 2:
        raise SystemExit(f"usage: {sys.argv[0]} ARCHIVE_RPC")
    dest = record.ROOT / "crates/osmosis-app/tests/fixtures/forward-79257957.json"
    dest.write_text(json.dumps(capture(), indent=2) + "\n")
