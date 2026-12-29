"""Record the retired underlying lock of a full-range position at its exit."""

import json
import sys

import record

CL = "concentratedliquidity"
POSITION = 214_669
LOCK = 1_680_691


def main():
    record.HEIGHT = 79_266_365
    record.HASH = "400894A59BBC60625B24E2075D460FCF8E134CE53DB3CC4DEAEA807A86989F6D"
    record.record_chain()
    record.query("lockup", b"\x02\xff" + LOCK.to_bytes(8, "big"))
    for height in (record.HEIGHT, record.HEIGHT + 1):
        for key in (f"\x0d{POSITION}", f"\x10{LOCK}", f"\x08{POSITION}"):
            record.query(CL, key.encode(), height)
    dest = record.CRATE / "tests/fixtures/position-lock-79266365.json"
    dest.write_text(json.dumps(record.RESULTS, sort_keys=True, separators=(",", ":")) + "\n")


if __name__ == "__main__":
    if len(sys.argv) != 2 or not sys.argv[1].startswith("https://"):
        sys.exit("Usage: python3 scripts/record_position_lock.py HTTPS_RPC_URL")
    main()
