"""Inputs for the Osmosis adapter's second route in block 79,255,111."""

import base64
import hashlib
import json
import sys

import record
from record_balancer import DENOMS, HASH, HEIGHT

TOKEN = "factory/osmo1f5vfcph2dvfeqcqkhetwv75fda69z7e5c2dldm3kvgj23crkv6wqcn47a0/umilkTIA"
OUTPUT, HOP = DENOMS[1:3]
ADAPTER = "3083770f05ef6fb07a1b77508e59c6a394e3ef6b0269bb3ec47b357bfa81e9a1"
POOL_1339 = "c0d9ea0810e678d95c6afa41881505c7aa3fcbf00c69edaee963663bdc15cc2f"
POOL_2477 = "448b4d311a8c178949eb394037ad944eed098d23dd0f8fe8fc5ada63568f5a9f"


def keys():
    for pool in (1339, 2477, 1460, 1464):
        yield "gamm", b"\x02" + pool.to_bytes(8, "big")
    for denom in (TOKEN, HOP, OUTPUT):
        yield "gamm", b"\x03" + denom.encode()
    for token_in, token_out in ((TOKEN, HOP), (HOP, OUTPUT)):
        yield "poolmanager", f"\x04|{token_in}|{token_out}".encode()
        yield "protorev", b"\x02\x02uosmo|" + token_in.encode()
    for key in ("poolmanager/DefaultTakerFee", "poolmanager/ReducedTakerFeeByWhitelist",
                "protorev/EnableProtoRevModule"):
        yield "params", key.encode()
    yield "protorev", b"\x0e\x0e"
    for pool in (1339, 2477):
        yield "poolmanager", f"\x03|{pool}|".encode()
    yield "concentratedliquidity", b"\x031464"
    yield "poolmanager", b"\x021464"
    collector = hashlib.sha256(b"taker_fee_collector").hexdigest()[:40]
    for owner, denoms in [
        (ADAPTER, [TOKEN, HOP, OUTPUT]),
        (collector, [TOKEN, HOP]),
        (POOL_1339, [TOKEN, HOP]),
        (POOL_2477, [HOP, OUTPUT]),
    ]:
        addr = bytes.fromhex(owner)
        for denom in denoms:
            yield "bank", bytes([2, len(addr)]) + addr + denom.encode()


def capture():
    if record.fetch(f"/block?height={HEIGHT}")["block_id"]["hash"] != HASH:
        raise ValueError("wrong parent block")
    entries = []
    for store, key in keys():
        record.query(store, key, HEIGHT)
        response = record.RESULTS[next(reversed(record.RESULTS))]["response"]
        if int(response["height"]) != HEIGHT or base64.b64decode(response["key"]) != key:
            raise ValueError("wrong state key or height")
        raw = response["value"]
        value = None if raw is None else base64.b64decode(raw, validate=True).hex()
        entries.append([store, key.hex(), value])
    return entries


if __name__ == "__main__":
    if len(sys.argv) != 2 or not sys.argv[1].startswith("https://"):
        sys.exit("Usage: python3 scripts/record_contract_route.py HTTPS_RPC_URL")
    dest = record.ROOT / "crates/osmosis-app/tests/fixtures/contract-route-79255110.json"
    dest.write_text(json.dumps(capture(), indent=2) + "\n")
