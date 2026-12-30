"""Record the signed state before the pool liquidity query at 79,291,532."""

import json
import sys

import record


def main():
    record.HEIGHT = 79_291_531
    record.HASH = "A31AFDF77EE9290CCDCC53BAC024B81DABC25C75C8686ECB45B07F91C6B8C2EB"
    record.record_chain(count=1)
    pool_id = 1922
    record.query("gamm", b"\x02" + pool_id.to_bytes(8, "big"))
    record.query("poolmanager", b"\x02" + str(pool_id).encode())
    record.query("concentratedliquidity", b"\x03" + str(pool_id).encode())
    pool = bytes.fromhex("082e4f7350ae08c7111dc4eea67f3c1f9075a6b8429d877e7dea901d2c6ddf4c")
    bone = b"factory/osmo1s3l0lcqc7tu0vpj6wdjz9wqpxv8nk6eraevje4fuwkyjnwuy82qsx3lduv/boneOsmo"
    for denom in (bone, b"uosmo"):
        record.query("bank", bytes([2, len(pool)]) + pool + denom)
    dest = record.CRATE / f"tests/fixtures/pool-liquidity-{record.HEIGHT}.json"
    dest.write_text(json.dumps(record.RESULTS, sort_keys=True, separators=(",", ":")) + "\n")


if __name__ == "__main__":
    if len(sys.argv) != 2 or not sys.argv[1].startswith("https://"):
        sys.exit("Usage: python3 scripts/record_pool_liquidity.py HTTPS_RPC_URL")
    main()
