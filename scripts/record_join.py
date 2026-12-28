"""Record a proportional Balancer join, its receipt and both keeper states."""

import json
import sys

import record


def capture():
    record.HEIGHT = 79_259_903
    record.HASH = "61777C215A5E5C97072DA032A2705C0EA6BD3AFFAE42E039E8F8B3FC7811F18A"
    signer = bytes.fromhex("c3ab5e6218666713da78f159240ef253c9b058d3")
    pool = bytes.fromhex("1f4ace3c32fb195a9948769d1f6574e303f929838db7ed18f159dcbe1d704d04")
    assets = (
        b"ibc/447A0DCE83691056289503DDAB8EB08E52E167A73629F2ACC59F056B92F51CE8",
        b"ibc/D189335C6E4A68B513C10AB227BF1C1D38C746766278BA3EEB4FB14124F1D858",
    )
    record.pool_change(976, 4_714_560, signer, pool, assets, b"2026-12-27T15:10:13.768455750")


def main():
    capture()
    out = record.CRATE / f"tests/fixtures/join-{record.HEIGHT}.json"
    out.write_text(json.dumps(record.RESULTS, sort_keys=True, separators=(",", ":")) + "\n")


if __name__ == "__main__":
    if len(sys.argv) != 2 or not sys.argv[1].startswith("https://"):
        sys.exit("Usage: python3 scripts/record_join.py HTTPS_RPC_URL")
    main()
