"""Record an Osmosis reward allocation, including all validator updates."""

import base64
import hashlib
import json
import sys

import record
import record_slashing

HEIGHT = 79_270_449
HASH = "FAC64C97AEC5F74E3D45693F2F289E210291ECDC4D61D8F64082A314227B11DC"


def balance_prefix(module):
    return b"\x02\x14" + hashlib.sha256(module).digest()[:20]


def main():
    record.HEIGHT, record.HASH = HEIGHT, HASH
    record.record_chain()

    def read(store, key, height=HEIGHT):
        record.query(store, key, height)
        path = next(reversed(record.RESULTS))
        return base64.b64decode(record.RESULTS[path]["response"]["value"] or "")

    validators = record.validators_at(HEIGHT)
    record_slashing.collect(HEIGHT, 1, lambda k, h: read("slashing", k, h), validators)
    read("staking", b"\x51")
    read("staking", b"\x50" + (HEIGHT - 10_000).to_bytes(8, "big"))
    read("distribution", b"\x09")
    read("distribution", b"\x01", HEIGHT + 1)

    # Both boundaries of the only collector balance at this height.
    collector = balance_prefix(b"fee_collector")
    read("bank", collector)
    read("bank", collector + b"uosmo\0")
    for h in (HEIGHT, HEIGHT + 1):
        read("downtimedetector", b"last_block_timestamp", h)
        read("staking", b"\x50" + h.to_bytes(8, "big"), h)
        read("staking", b"\x50" + (HEIGHT + 1 - 10_000).to_bytes(8, "big"), h)
        read("distribution", b"\0", h)
        for module in (b"fee_collector", b"distribution"):
            read("bank", balance_prefix(module) + b"uosmo", h)

    for validator in validators:
        consensus = bytes.fromhex(validator["address"])
        operator = read("staking", b"\x22\x14" + consensus)
        read("staking", b"\x21\x14" + operator)
        for key in (b"\x02\x14", b"\x06\x14", b"\x07\x14"):
            read("distribution", key + operator)
            read("distribution", key + operator, HEIGHT + 1)

    dest = record.CRATE / f"tests/fixtures/rewards-{HEIGHT}.json"
    dest.write_text(json.dumps(record.RESULTS, sort_keys=True, separators=(",", ":")) + "\n")


if __name__ == "__main__":
    if len(sys.argv) != 2 or not sys.argv[1].startswith("https://"):
        sys.exit("Usage: python3 scripts/record_rewards.py HTTPS_RPC_URL")
    main()
