"""Capture v33 Balancer reserves and TWAP writes around two mainnet swaps."""

import base64
import itertools
import json
import sys

import record

HEIGHT = 79_255_110
HASH = "95EE6B28C8EE82D05E12DEB5B5709AA43F7ACF140BA0BC8D63FA6FDEAE80CF83"
DENOMS = [
    "ibc/1CDF9C7D073DD59ED06F15DB08CC0901F2A24759BE70463570E8896F9A444ADF",
    "ibc/27394FB092D2ECCD56123C74F36E4C1F926001CEADA9CA97EA622B25F41E5EB2",
    "ibc/498A0751C798A0D9A389AA3691123DADA57DAA4FE165D5C75894505B876BA6E4",
    "uosmo",
]


def read(store, key, height):
    record.query(store, key, height)
    response = record.RESULTS[next(reversed(record.RESULTS))]["response"]
    if int(response["height"]) != height or base64.b64decode(response["key"]) != key:
        raise ValueError("wrong state key or height")
    return base64.b64decode(response["value"], validate=True).hex()


def capture_pool(pool_id, height, expected_hash, time, denoms):
    if record.fetch(f"/block?height={height}")["block_id"]["hash"] != expected_hash:
        raise ValueError("wrong parent block")
    key = b"\x02" + pool_id.to_bytes(8, "big")
    before = {"gamm": read("gamm", key, height)}
    after = {"gamm": read("gamm", key, height + 1)}
    for a, b in itertools.combinations(sorted(denoms), 2):
        key = f"recent_twap|{pool_id:020}|{a}|{b}"
        history = f"historical_pool_index|{pool_id}|{a}|{b}|{time}"
        before[key] = read("twap", key.encode(), height)
        after[key] = read("twap", key.encode(), height + 1)
        after[history] = read("twap", history.encode(), height + 1)
    return {"before": before, "after": after}


def capture():
    data = capture_pool(2477, HEIGHT, HASH, "2026-12-27T14:01:36.035861320", DENOMS)
    fee = f"\x04|{DENOMS[2]}|{DENOMS[1]}"
    data["before"]["poolmanager"] = read("poolmanager", fee.encode(), HEIGHT)
    return data


def capture_zero_price():
    return capture_pool(
        3320, 79_258_803,
        "B59E6C78A3D3078E5F137C96B0641D5A42C886D81ADECCB5CD1682EFD3EE2607",
        "2026-12-27T14:54:32.718067408",
        [
            "ibc/776917313EC3252954ED622945D4979651ACD909A18E528283F46D7B166F20BF",
            "factory/osmo1z6r6qdknhgsc0zeracktgpcxf43j6sekq07nw8sxduc9lg0qjjlqfu25e3/alloyed/allBTC",
        ],
    )


if __name__ == "__main__":
    if len(sys.argv) != 2 or not sys.argv[1].startswith("https://"):
        sys.exit("Usage: python3 scripts/record_balancer.py HTTPS_RPC_URL")
    for height, fn in [(HEIGHT + 1, capture), (79_258_804, capture_zero_price)]:
        dest = record.ROOT / f"crates/osmosis-app/tests/fixtures/balancer-{height}.json"
        dest.write_text(json.dumps(fn(), indent=2, sort_keys=True) + "\n")
