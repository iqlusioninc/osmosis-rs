"""Record delegated swaps and contract calls with their authz entries on osmosis-1."""

import base64
import json
import sys

import record

HEIGHT = 79_255_183
BLOCK = "060836FDD2804CEE4FF6B3C5CD59F0214DD3C60AD452130B26E42987CB546B73"
SWAP = b"/osmosis.poolmanager.v1beta1.MsgSwapExactAmountIn"
GRANTER = bytes.fromhex("57526f577923e8d0fff6343a0c9ae4cfe505cf8c")
GRANTEE = bytes.fromhex("10842108425bbc4d1dd1529682507e1c8838e5cc")


EXECUTE = b"/cosmwasm.wasm.v1.MsgExecuteContract"
CONTRACT_BLOCK = "8272B4106CA8EE06631177BDF3750B0A20D911EEAE80E584398428D0D7E5251F"
CONTRACT_GRANTER = bytes.fromhex("108421084210f53ac850f6148489c119c13dc29b")
CONTRACT_GRANTEE = bytes.fromhex("22f3cb19397e723db2eca959c0ca1a0b0c22a798")


def entries(height, expected, index, code, granter, grantee, url):
    block = record.fetch(f"/block?height={height}")
    if block["block_id"]["hash"] != expected:
        raise ValueError("wrong block")
    tx = block["block"]["data"]["txs"][index]
    result = record.fetch(f"/block_results?height={height}")["txs_results"][index]
    if result["code"] != code:
        raise ValueError("wrong MsgExec result")
    grant = b"\x01\x14" + granter + b"\x14" + grantee + url
    keys = [("authz", grant)]
    before = record.state_entries(keys, height - 1)
    if before[0][2] is None or before != record.state_entries(keys, height):
        raise ValueError("missing or changed generic grant")
    return {
        "tx": base64.b64decode(tx, validate=True).hex(),
        "data": base64.b64decode(result["data"] or "", validate=True).hex(),
        "before": before,
    }


if __name__ == "__main__":
    if len(sys.argv) != 2 or not sys.argv[1].startswith("https://"):
        sys.exit("Usage: python3 scripts/record_authz.py HTTPS_RPC_URL")
    fixtures = record.ROOT / "crates/osmosis-app/tests/fixtures"
    for name, params in [
        ("authz-v33", (HEIGHT, BLOCK, 0, 0, GRANTER, GRANTEE, SWAP)),
        ("authz-split-v33", (
            79_258_948, "8CBB841C092CE3E6CAD28463CD53EE657F11954CB10CB2E4A5695EB64352493E", 0, 0,
            bytes.fromhex("f2afb1052fc50ab1520966ddc2a1d025cec03439"),
            bytes.fromhex("11beb32a91e5fea6b871b8067b5690c43a327404"),
            b"/osmosis.poolmanager.v1beta1.MsgSplitRouteSwapExactAmountIn",
        )),
        ("authz-contract-v33", (
            79_255_749, CONTRACT_BLOCK, 3, 1, CONTRACT_GRANTER, CONTRACT_GRANTEE, EXECUTE,
        )),
    ]:
        (fixtures / f"{name}.json").write_text(json.dumps(entries(*params), indent=2) + "\n")
