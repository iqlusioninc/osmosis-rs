"""Record the bank and grant proofs around a v33 delegated swap."""

import hashlib
import json
import sys

import record
from record_authz import GRANTEE, GRANTER, SWAP

HEIGHT = 79_301_860
HASH = "10DE2581749235E84983334396FAF29B3B1676527895F8D0D205613A38F5E1AD"
INPUT = "ibc/498A0751C798A0D9A389AA3691123DADA57DAA4FE165D5C75894505B876BA6E4"
OUTPUT = "ibc/794C7D7F3B857713878A3A1927251FA6AC1EEE520424C1F6FAFE9BA26D476138"


def main():
    record.HEIGHT, record.HASH = HEIGHT, HASH
    record.record_chain()
    record.memo_params()
    collector = hashlib.sha256(b"fee_collector").digest()[:20]
    record.query("bank", b"\x02\x14" + collector + b"uosmo")
    grant = b"\x01\x14" + GRANTER + b"\x14" + GRANTEE + SWAP
    for height in (HEIGHT, HEIGHT + 1):
        record.query("authz", grant, height)
        record.query("bank", b"\x02\x14" + GRANTER + INPUT.encode(), height)
        record.query("acc", b"\x01" + GRANTER, height)
        record.query("acc", b"\x01" + GRANTEE, height)
        record.query("bank", b"\x02\x14" + GRANTEE + b"uosmo", height)
    record.query("gamm", b"\x02" + (3497).to_bytes(8, "big"))
    record.query("poolmanager", b"\x023497")
    record.query("cosmwasmpool", b"\x01" + (3497).to_bytes(8, "big"))
    record.query("params", b"poolmanager/ReducedTakerFeeByWhitelist")
    pair = f"\x04|{INPUT}|{OUTPUT}"
    if record.query("poolmanager", pair.encode())["value"] is None:
        record.query("params", b"poolmanager/DefaultTakerFee")
    dest = record.CRATE / f"tests/fixtures/authz-pool-{HEIGHT}.json"
    dest.write_text(json.dumps(record.RESULTS, sort_keys=True, separators=(",", ":")) + "\n")


if __name__ == "__main__":
    if len(sys.argv) != 2 or not sys.argv[1].startswith("https://"):
        sys.exit("Usage: python3 scripts/record_authz_pool.py HTTPS_RPC_URL")
    main()
