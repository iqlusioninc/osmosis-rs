"""Capture a historical GAMM exact-output swap on concentrated pool 3502."""

import base64
import json
import sys

import record
import record_slashing

HEIGHT = 79_255_042
HASH = "46453CC34C5C37719C87F441D60FA27425BC9647AB048B91256BB723EC0D036F"


def main():
    record.HEIGHT, record.HASH = HEIGHT, HASH
    record.record_chain()
    record.record_pool_3502("1f36b7d5de742bc01e18b95e1ad2febc4f313644", (21_955_461,),
                            "2026-12-27T14:00:37.539538349")

    def read(key, h):
        record.query("slashing", key, h)
        path = next(reversed(record.RESULTS))
        return base64.b64decode(record.RESULTS[path]["response"]["value"] or "")

    validators = record.validators_at(HEIGHT)
    record_slashing.collect(HEIGHT, 1, read, validators)
    record.account_index(4_731_546, HEIGHT + 1)
    dest = record.CRATE / f"tests/fixtures/exact-out-{HEIGHT}.json"
    dest.write_text(json.dumps(record.RESULTS, sort_keys=True, separators=(",", ":")) + "\n")


if __name__ == "__main__":
    if len(sys.argv) != 2 or not sys.argv[1].startswith("https://"):
        sys.exit("Usage: python3 scripts/record_exact_out.py HTTPS_RPC_URL")
    main()
