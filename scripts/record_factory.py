"""Record the transmuter mint in the 79,255,169 Axelar receive."""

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


if __name__ == "__main__":
    if len(sys.argv) != 2 or not sys.argv[1].startswith("https://"):
        sys.exit("Usage: python3 scripts/record_factory.py HTTPS_RPC_URL")
    path = record.ROOT / "crates/osmosis-app/tests/fixtures/mint-v33.json"
    path.write_text(json.dumps(entries(), indent=2) + "\n")
