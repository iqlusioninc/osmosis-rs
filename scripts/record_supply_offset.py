"""Record bank supply and rate limiter commitments for a quota reset."""

import json
import sys

import record

# Wasm contract storage prefix and the limiter's wildcard uosmo flow.
LIMITER = bytes.fromhex("03f0fc06b942b6a447695863b7a4ff775c8a0f09aad0ce2c6a00225e19f415d613")
FLOW = LIMITER + b"\x00\x04flow\x00\x03anyuosmo"


def main():
    record.HEIGHT = 79_267_170
    record.HASH = "7CD5233A3BE21BACA57ED23D7784E0A086A7798E549D6AA67669C8C4BA179167"
    record.record_chain()
    record.query("bank", b"\x00uosmo")
    record.query("bank", b"\x58uosmo")
    record.query("wasm", FLOW)
    record.query("wasm", FLOW, record.HEIGHT + 1)
    dest = record.CRATE / "tests/fixtures/supply-offset-79267170.json"
    dest.write_text(json.dumps(record.RESULTS, sort_keys=True, separators=(",", ":")) + "\n")


if __name__ == "__main__":
    if len(sys.argv) != 2 or not sys.argv[1].startswith("https://"):
        sys.exit("Usage: python3 scripts/record_supply_offset.py HTTPS_RPC_URL")
    main()
