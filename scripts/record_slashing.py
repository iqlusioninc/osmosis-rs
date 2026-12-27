"""Record the slashing bitmap and signing-info proofs for replay fixtures."""

import base64
import json
from pathlib import Path
import sys

import record

# Height of the committed parent, number of following votes to check.
PARENTS = [(79_255_001, 3), (79_255_336, 1), (79_255_657, 4), (79_256_000, 1), (79_256_001, 1)]


def varint(raw, offset=0):
    value = 0
    for shift in range(0, 70, 7):
        byte = raw[offset]
        offset += 1
        value |= (byte & 127) << shift
        if byte < 128:
            return value, offset
    raise ValueError("invalid varint")


def collect(height, count, read, validators):
    # These specific historical fixtures all have a single page.
    if len(validators["validators"]) != int(validators["total"]):
        raise ValueError("incomplete validator set")
    params = read(b"\0", height)
    if params[0] != 8:
        raise ValueError("expected signed blocks window")
    window, _ = varint(params, 1)
    for validator in validators["validators"]:
        raw = bytes.fromhex(validator["address"])
        address = bytes([len(raw)]) + raw
        info = read(b"\x01" + address, height)
        if info[0] != 10:
            raise ValueError("expected consensus address")
        size, pos = varint(info, 1)
        pos += size
        start = varint(info, pos + 1)[0] if info[pos] == 16 else 0
        keys = set()
        for h in range(height + 1, height + count + 1):
            chunk = ((h - start) % window) // 1024
            keys.add(b"\x10" + address + chunk.to_bytes(8, "little"))
        for key in sorted(keys):
            read(key, height)


def changed(read, validators):
    # One older miss expires as validator 6 misses this vote.
    for index, chunk in [(1, 47), (6, 58)]:
        addr = bytes.fromhex(validators["validators"][index]["address"])
        read(b"\x01\x14" + addr, 79_255_003)
        read(b"\x10\x14" + addr + chunk.to_bytes(8, "little"), 79_255_003)


def main():
    if len(sys.argv) != 2 or not sys.argv[1].startswith("https://"):
        raise SystemExit("usage: python3 scripts/record_slashing.py ARCHIVE_RPC")

    def read(key, height):
        record.query("slashing", key, height)
        path = next(reversed(record.RESULTS))
        return base64.b64decode(record.RESULTS[path]["response"]["value"] or "")

    for height, count in PARENTS:
        path = f"/validators?height={height}&page=1&per_page=100"
        validators = record.fetch(path)
        del record.RESULTS[path]
        collect(height, count, read, validators)
        if height == 79_255_001:
            changed(read, validators)
        dest = Path(record.CRATE) / f"tests/fixtures/slashing-{height}.json"
        dest.write_text(json.dumps(record.RESULTS, sort_keys=True, separators=(",", ":")) + "\n")
        record.RESULTS.clear()


if __name__ == "__main__":
    main()
