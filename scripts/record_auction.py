"""Record the first osmosis-1 transaction at 79,256,286 and its escrow transfer."""

import hashlib
import json
import sys

import record
from record_ibc import consensus, update_keys

HEIGHT = 79_256_285
HASH = "BF5293A4440C27F97FDEC291D45BC8B1AD53B610108BC0B18CB685A287DB57AF"
BIDDER = bytes.fromhex("7046c25cab8e9c4354d95dcb7328394db510fad1")
ESCROW = bytes.fromhex("7e3c5deeabef0616ed86638b320015dc2ccb16f494e2724824caba2cf2651a15")
DENOM = b"factory/osmo147h5x9pcj7lm0cttlaefx6sqq5vdfnmwfcqxkmjd7exqm9gc7grqhr75m0/alloyed/allUSDC"


def main():
    record.HEIGHT, record.HASH = HEIGHT, HASH
    record.record_chain(count=2)
    record.query("auction", b"\x01")
    record.query("tokenfactory", b"denoms|" + DENOM + b"|beforesendhook")
    fee = hashlib.sha256(b"fee_collector").digest()[:20]
    for owner in (BIDDER, fee):
        record.query("bank", b"\x02\x14" + owner + b"uosmo")
    for owner in (BIDDER, ESCROW):
        record.query("acc", b"\x01" + owner)
        for height in (HEIGHT, HEIGHT + 1):
            record.query("bank", bytes((2, len(owner))) + owner + DENOM, height)
    # Two different relayers deliver the same header. Each delivery
    # prunes one expired consensus state, including the duplicate.
    record.query("ibc", b"clientParams")
    prefix = b"clients/07-tendermint-3/"
    old = ("1-29335659", "1-29335661")
    latest = "1-30821356"
    for suffix in (b"iterateConsensusStates", update_keys(old[0])[-1] + b"\x00",
                   consensus("1-30821147"), consensus(latest), *(consensus(s) for s in old)):
        record.query("ibc", prefix + suffix)
    record.query("ibc", prefix + b"clientState")
    for suffix in [b"clientState", *(key for h in (*old, latest) for key in update_keys(h))]:
        record.query("ibc", prefix + suffix, HEIGHT + 1)
    dest = record.CRATE / f"tests/fixtures/auction-{HEIGHT}.json"
    dest.write_text(json.dumps(record.RESULTS, sort_keys=True, separators=(",", ":")) + "\n")


if __name__ == "__main__":
    if len(sys.argv) != 2 or not sys.argv[1].startswith("https://"):
        sys.exit("Usage: python3 scripts/record_auction.py HTTPS_RPC_URL")
    main()
