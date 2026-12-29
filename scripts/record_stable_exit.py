"""Record two Stableswap exits from pool 3060 at Osmosis v33."""

import json
import sys

import record

CHECKPOINTS = (
    (79_284_940, "643BDE78F77485CF62EECFCCFCA2983E9A328A72669FBDB5717E3FE46B50A854",
     b"2026-12-27T21:09:13.188086109"),
    (79_284_956, "3289773FFBDA0D4B825B870143293FE2E71192CB11D59BC8F80EBC18B087B40E",
     b"2026-12-27T21:09:27.051634236"),
)


def capture(height, block_id, timestamp):
    record.HEIGHT, record.HASH = height, block_id
    record.RESULTS.clear()
    signer = bytes.fromhex("c3e1c28178d01e0a7aa65319902abc83b12d0cfa")
    pool = bytes.fromhex("41ec9f20007dc359813612b76502736173b34a244f70181498a2ab60f57ce453")
    assets = (
        b"ibc/498A0751C798A0D9A389AA3691123DADA57DAA4FE165D5C75894505B876BA6E4",
        b"ibc/C360EF34A86D334F625E4CBB7DA3223AEA97174B61F35BB3758081A8160F7D9B",
    )
    record.pool_change(3060, 795_145, signer, pool, assets, timestamp)


def main():
    for args in CHECKPOINTS:
        capture(*args)
        out = record.CRATE / f"tests/fixtures/stable-exit-{record.HEIGHT}.json"
        out.write_text(json.dumps(record.RESULTS, sort_keys=True, separators=(",", ":")) + "\n")


if __name__ == "__main__":
    if len(sys.argv) != 2 or not sys.argv[1].startswith("https://"):
        sys.exit("Usage: python3 scripts/record_stable_exit.py HTTPS_RPC_URL")
    main()
