"""Record a proportional Balancer exit, its receipt and both keeper states."""

import json
import sys

import record


def capture():
    record.HEIGHT = 79_260_043
    record.HASH = "8113E9260207FBDCC42F45BD213237047789B6F9DB4AAE442912997816122906"
    signer = bytes.fromhex("4a9bcd6edb9094bc995d2eaa40d3871497e77572")
    pool = bytes.fromhex("4ff7ed570c4717fdff4ed256386a7abcc8fc2747c6b51887b7cade79047775e0")
    assets = (b"factory/osmo10n8rv8npx870l69248hnp6djy6pll2yuzzn9x8/BADKID", b"uosmo")
    record.pool_change(1470, 1_138_233, signer, pool, assets, b"2026-12-27T15:12:13.577286553")


def main():
    capture()
    out = record.CRATE / f"tests/fixtures/exit-{record.HEIGHT}.json"
    out.write_text(json.dumps(record.RESULTS, sort_keys=True, separators=(",", ":")) + "\n")


if __name__ == "__main__":
    if len(sys.argv) != 2 or not sys.argv[1].startswith("https://"):
        sys.exit("Usage: python3 scripts/record_exit.py HTTPS_RPC_URL")
    main()
