"""Record transmuter mints and burns in two mainnet IBC receives."""

import hashlib
import json
import sys

import record
from record_contract_route import ADAPTER

DENOM = b"factory/osmo1k6c8jln7ejuqwtqmay3yvzrg3kueaczl96pk067ldg8u835w0yhsw27twm/alloyed/allETH"
HEIGHT = 79_255_169
BLOCK = "570C4A997296862DA18C0AC87EB89DCF277BFCD7D43672B56377A52AB345C41E"


def entries():
    if record.fetch(f"/block?height={HEIGHT}")["block_id"]["hash"] != BLOCK:
        raise ValueError("wrong block")
    module = hashlib.sha256(b"tokenfactory").digest()[:20]
    adapter = bytes.fromhex(ADAPTER)
    prefix = b"denoms|" + DENOM + b"|"
    keys = [
        ("tokenfactory", prefix + b"authoritymetadata"),
        ("tokenfactory", prefix + b"beforesendhook"),
        ("acc", b"\x01" + module),
        ("acc", b"\x01" + adapter),
        ("bank", b"\x01" + DENOM),
        ("bank", b"\x00" + DENOM),
        ("bank", b"\x02\x14" + module + DENOM),
        ("bank", b"\x02\x20" + adapter + DENOM),
    ]
    return {
        "before": record.state_entries(keys, HEIGHT - 1),
        "supply": record.state_entries([("bank", b"\x00" + DENOM)], HEIGHT),
    }


def burn():
    height = 79_255_494
    block = record.fetch(f"/block?height={height}")
    if block["block_id"]["hash"] != "40010A8298816146F9BBD9BFE792A2805808B4935BA9360A80695A1D5C748CC8":
        raise ValueError("wrong block")
    module = hashlib.sha256(b"tokenfactory").digest()[:20]
    pool = bytes.fromhex("afaf43143897bfb7e16bff72936a000518d4cf6e4e006b6e4df64c0d9518f206")
    denom = b"factory/osmo147h5x9pcj7lm0cttlaefx6sqq5vdfnmwfcqxkmjd7exqm9gc7grqhr75m0/alloyed/allUSDC"
    prefix = b"denoms|" + denom + b"|"
    keys = [
        ("tokenfactory", prefix + b"authoritymetadata"),
        ("tokenfactory", prefix + b"beforesendhook"),
        ("acc", b"\x01" + module),
        ("acc", b"\x01" + pool),
        ("acc", b"\x01" + denom.split(b"/", 2)[1]),
        ("wasm", b"\x02" + pool),
        ("bank", b"\x00" + denom),
        ("bank", b"\x02\x14" + module + denom),
        ("bank", b"\x02\x20" + pool + denom),
    ]
    return {
        "before": record.state_entries(keys, height - 1),
        "supply": record.state_entries([("bank", b"\x00" + denom)], height),
    }


if __name__ == "__main__":
    if len(sys.argv) != 2 or not sys.argv[1].startswith("https://"):
        sys.exit("Usage: python3 scripts/record_factory.py HTTPS_RPC_URL")
    path = record.ROOT / "crates/osmosis-app/tests/fixtures/mint-v33.json"
    path.write_text(json.dumps(entries(), indent=2) + "\n")
    path.with_name("burn-v33.json").write_text(json.dumps(burn(), indent=2) + "\n")
