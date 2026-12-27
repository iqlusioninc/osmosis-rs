"""Extract pool 2477 and its six Go TWAP records around the second swap route."""

import base64
import itertools
import json
import sys

import record

HEIGHT = 79_255_110
HASH = "95EE6B28C8EE82D05E12DEB5B5709AA43F7ACF140BA0BC8D63FA6FDEAE80CF83"
POOL = b"\x02" + (2477).to_bytes(8, "big")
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


def capture():
    if record.fetch(f"/block?height={HEIGHT}")["block_id"]["hash"] != HASH:
        raise ValueError("wrong parent block")
    before = {"gamm": read("gamm", POOL, HEIGHT)}
    after = {"gamm": read("gamm", POOL, HEIGHT + 1)}
    fee = f"\x04|{DENOMS[2]}|{DENOMS[1]}"
    before["poolmanager"] = read("poolmanager", fee.encode(), HEIGHT)
    for a, b in itertools.combinations(DENOMS, 2):
        key = f"recent_twap|{2477:020}|{a}|{b}"
        history = f"historical_pool_index|2477|{a}|{b}|2026-12-27T14:01:36.035861320"
        before[key] = read("twap", key.encode(), HEIGHT)
        after[key] = read("twap", key.encode(), HEIGHT + 1)
        after[history] = read("twap", history.encode(), HEIGHT + 1)
    return {"before": before, "after": after}


if __name__ == "__main__":
    if len(sys.argv) != 2 or not sys.argv[1].startswith("https://"):
        sys.exit("Usage: python3 scripts/record_balancer.py HTTPS_RPC_URL")
    dest = record.ROOT / "crates/osmosis-app/tests/fixtures/balancer-79255111.json"
    dest.write_text(json.dumps(capture(), indent=2, sort_keys=True) + "\n")
