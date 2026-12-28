"""Record a four-transaction bundle with a third-party lead swap on osmosis-1."""

import hashlib
import json
import sys

import record
from record_auction import DENOM, ESCROW


def main():
    record.HEIGHT = 79_257_798
    record.HASH = "4FFB307426BDE2B70D6A52ED63BB434F945FA4C46869A6DAB5E6C6AE3E4826B1"
    record.record_chain(count=2)
    record.memo_params()
    bidder = bytes.fromhex("10c756acf61e26d9843b272ee04afaabd4df1d2c")
    record.query("auction", b"\x01")
    record.query("tokenfactory", b"denoms|" + DENOM + b"|beforesendhook")
    for owner in (bidder, hashlib.sha256(b"fee_collector").digest()[:20]):
        record.query("bank", b"\x02\x14" + owner + b"uosmo")
    for owner in (bidder, ESCROW):
        record.query("acc", b"\x01" + owner)
        for height in (record.HEIGHT, record.HEIGHT + 1):
            record.query("bank", bytes((2, len(owner))) + owner + DENOM, height)
    dest = record.CRATE / f"tests/fixtures/bundle-{record.HEIGHT}.json"
    dest.write_text(json.dumps(record.RESULTS, sort_keys=True, separators=(",", ":")) + "\n")


if __name__ == "__main__":
    if len(sys.argv) != 2 or not sys.argv[1].startswith("https://"):
        sys.exit("Usage: python3 scripts/record_bundle.py HTTPS_RPC_URL")
    main()
