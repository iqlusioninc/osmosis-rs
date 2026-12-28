"""Capture a v33 tick crossing and the next signed commitment."""

import json
import sys

import record

HEIGHT = 79_255_664
HASH = "B74D79B984CE7310C27DDF2EF7BD1FBA162899D70027034396F1E686B04C97D6"
CL = "concentratedliquidity"
TOKEN = "ibc/D1542AA8762DB13087D8364F3EA6509FD6F009A34F00426AF9E4F9FA85CBBF1F"


def tick(index):
    return b"\x01" + (1090).to_bytes(8, "big") + b"\x05" + index.to_bytes(8, "big", signed=True)


def main():
    record.HEIGHT, record.HASH = HEIGHT, HASH
    record.record_chain()
    record.query("poolmanager", b"\x021090")
    record.query("poolmanager", f"\x04|{TOKEN}|uosmo".encode())
    record.query("params", b"poolmanager/DefaultTakerFee")
    # Prove both successive ticks in the direction of the trade,
    # the incentive range and the two migration cutoffs.
    for key in [tick(-41_321_569) + b"\0", tick(-41_320_000) + b"\0",
                b"\x04|1090|", b"\x15", b"\x16"]:
        record.query(CL, key)
    for h in (HEIGHT, HEIGHT + 1):
        for key in [b"\x031090", tick(-41_320_000), b"accum||acc||\x0b/1090"]:
            record.query(CL, key, h)
        for i in range(6):
            record.query(CL, f"accum||acc||\x0c/1090/{i}".encode(), h)
    dest = record.CRATE / f"tests/fixtures/crossing-{HEIGHT}.json"
    dest.write_text(json.dumps(record.RESULTS, sort_keys=True, separators=(",", ":")) + "\n")


if __name__ == "__main__":
    if len(sys.argv) != 2 or not sys.argv[1].startswith("https://"):
        sys.exit("Usage: python3 scripts/record_crossing.py HTTPS_RPC_URL")
    main()
