"""Record an empty direction in concentrated pool 1996 at osmosis-1 height 79,255,679."""

import json
import sys

import record

HEIGHT = 79_255_679
HASH = "D21DC5096C3118F47B6097C8F1978C7C2509C4910A0DE42C2B94E23F773D22B3"


def main():
    record.HEIGHT, record.HASH = HEIGHT, HASH
    record.record_chain(count=1)
    pool = (1996).to_bytes(8, "big")
    record.query("gamm", b"\x02" + pool)
    record.query("poolmanager", b"\x021996")
    record.query("concentratedliquidity", b"\x031996")
    for index in (68_570_400, 68_570_399):
        key = b"\x01" + pool + b"\x06" + index.to_bytes(8, "big") + b"\x00"
        record.query("concentratedliquidity", key)
    dest = record.CRATE / f"tests/fixtures/exhausted-{HEIGHT}.json"
    dest.write_text(json.dumps(record.RESULTS, sort_keys=True, separators=(",", ":")) + "\n")


if __name__ == "__main__":
    if len(sys.argv) != 2 or not sys.argv[1].startswith("https://"):
        sys.exit("Usage: python3 scripts/record_exhausted.py HTTPS_RPC_URL")
    main()
