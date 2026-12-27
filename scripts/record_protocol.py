"""Collect the parent and post-state proofs for the 1339 protocol trade.

Use with record_limits.py, which already captures the header chain and
pool 1464's tick gaps. No RPC events are read to select a trade.
"""

import hashlib
import json
import re
import sys

import record
import record_contract_route as user
from record_balancer import HASH, HEIGHT
from record_limits import OWNER


OSMO = "uosmo"
POOL_1460 = bytes.fromhex("9aa92f24cd10b2ba297600164c3ea3e634948f77a91767ce8308b377d9fde8df")
SPREAD = bytes.fromhex("134592fd9dfa0a6d0a45e55821c092fca7b406bab3b19f8855c81ad802c7e671")
MODULE = hashlib.sha256(b"protorev").digest()[:20]
BASES = [
    OSMO,
    "factory/osmo1z6r6qdknhgsc0zeracktgpcxf43j6sekq07nw8sxduc9lg0qjjlqfu25e3/alloyed/allBTC",
    "factory/osmo147h5x9pcj7lm0cttlaefx6sqq5vdfnmwfcqxkmjd7exqm9gc7grqhr75m0/alloyed/allUSDC",
    user.OUTPUT,
    "ibc/D189335C6E4A68B513C10AB227BF1C1D38C746766278BA3EEB4FB14124F1D858",
]


def inputs():
    yield from user.keys()
    for code in (11, 12, 15):
        yield "protorev", bytes([code, code])
    yield "protorev", b"\x13"
    yield "protorev", f"\x01\x01{user.TOKEN}|{user.HOP}".encode()
    for base in BASES:
        for token in (user.TOKEN, user.HOP):
            yield "protorev", f"\x02\x02{base}|{token}".encode()
    yield "concentratedliquidity", b"\x16"


def writes():
    for code in (4, 13, 14):
        yield "protorev", bytes([code, code])
    yield "protorev", b"\x05\x05uosmo"
    yield "protorev", b"\x06\x061464|1339|1460"
    yield "protorev", b"\x07\x071464|1339|1460uosmo"
    yield "bank", b"\x00uosmo"
    for addr, denoms in [
        (MODULE, (OSMO, user.TOKEN, user.HOP)),
        (OWNER, (OSMO, user.HOP)),
        (SPREAD, (OSMO,)),
        (bytes.fromhex(user.POOL_1339), (user.TOKEN, user.HOP)),
        (POOL_1460, (user.TOKEN, OSMO)),
    ]:
        for denom in denoms:
            yield "bank", bytes([2, len(addr)]) + addr + denom.encode()
    for pool in (1339, 1460):
        yield "gamm", b"\x02" + pool.to_bytes(8, "big")
    for pool in (1339, 1460, 1464):
        yield "poolmanager", f"\x03|{pool}|".encode()
    for denom in (user.TOKEN, user.HOP, OSMO):
        yield "gamm", b"\x03" + denom.encode()
    for denom in (user.HOP, OSMO):
        yield "concentratedliquidity", b"\x13" + denom.encode()
    yield "concentratedliquidity", b"\x031464"
    yield "concentratedliquidity", b"accum||acc||\x0b/1464"


def refresh_pricing(target, height):
    """Use the recorded parent reads as the key list for each swap fixture."""
    dest = target / f"pricing-{height}.json"
    paths = json.loads(dest.read_text())
    record.RESULTS.clear()
    for path in sorted(paths):
        match = re.fullmatch(
            r"/abci_query\?path=%22/store/([a-z]+)/key%22&data=0x([0-9a-f]+)"
            rf"&height={height}&prove=true", path,
        )
        if not match:
            raise ValueError(f"unexpected pricing path {path}")
        record.query(match[1], bytes.fromhex(match[2]), height)
    if record.RESULTS.keys() != paths.keys():
        raise ValueError(f"pricing key mismatch at {height}")
    dest.write_text(json.dumps(record.RESULTS, sort_keys=True, separators=(",", ":")) + "\n")


def capture():
    if record.fetch(f"/block?height={HEIGHT}")["block_id"]["hash"] != HASH:
        raise ValueError("wrong parent block")
    target = record.CRATE / "tests/fixtures"
    existing = json.loads((target / f"limits-{HEIGHT}.json").read_text())
    record.RESULTS.clear()
    for height, keys in [(HEIGHT, set(inputs()) | set(writes())), (HEIGHT + 1, set(writes()))]:
        for store, key in sorted(keys):
            record.query(store, key, height)
    extra = {path: data for path, data in record.RESULTS.items() if path not in existing}
    dest = target / f"protocol-{HEIGHT}.json"
    dest.write_text(json.dumps(extra, sort_keys=True, separators=(",", ":")) + "\n")
    for height in (79_255_001, 79_255_042, 79_255_657, 79_256_000):
        refresh_pricing(target, height)


if __name__ == "__main__":
    if len(sys.argv) != 2 or not sys.argv[1].startswith("https://"):
        sys.exit("Usage: python3 scripts/record_protocol.py HTTPS_RPC_URL")
    capture()
