"""Record the signed delegated swap and its authz entry on osmosis-1."""

import base64
import json
import sys

import record

HEIGHT = 79_255_183
BLOCK = "060836FDD2804CEE4FF6B3C5CD59F0214DD3C60AD452130B26E42987CB546B73"
SWAP = b"/osmosis.poolmanager.v1beta1.MsgSwapExactAmountIn"
GRANTER = bytes.fromhex("57526f577923e8d0fff6343a0c9ae4cfe505cf8c")
GRANTEE = bytes.fromhex("10842108425bbc4d1dd1529682507e1c8838e5cc")


def entries():
    block = record.fetch(f"/block?height={HEIGHT}")
    if block["block_id"]["hash"] != BLOCK:
        raise ValueError("wrong block")
    tx, = block["block"]["data"]["txs"]
    result, = record.fetch(f"/block_results?height={HEIGHT}")["txs_results"]
    if result["code"] != 0:
        raise ValueError("expected a successful MsgExec")
    grant = b"\x01\x14" + GRANTER + b"\x14" + GRANTEE + SWAP
    keys = [("authz", grant)]
    before = record.state_entries(keys, HEIGHT - 1)
    if before != record.state_entries(keys, HEIGHT):
        raise ValueError("generic grant changed")
    return {
        "tx": base64.b64decode(tx, validate=True).hex(),
        "data": base64.b64decode(result["data"], validate=True).hex(),
        "before": before,
    }


if __name__ == "__main__":
    if len(sys.argv) != 2 or not sys.argv[1].startswith("https://"):
        sys.exit("Usage: python3 scripts/record_authz.py HTTPS_RPC_URL")
    path = record.ROOT / "crates/osmosis-app/tests/fixtures/authz-v33.json"
    path.write_text(json.dumps(entries(), indent=2) + "\n")
