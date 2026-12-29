"""Record an IBC update that starts behind the current client tip."""

import json
import sys

import record
from record_ibc import consensus, update_keys

HEIGHT = 79_256_563
HASH = "9937ADFF62B12BE64636D1BBD5695B0B4DFE7F05C70CBD932450D8CFA8C1A087"


def main():
    record.HEIGHT, record.HASH = HEIGHT, HASH
    record.record_chain(count=2)
    record.query("ibc", b"clientParams")
    prefix = b"clients/07-tendermint-1549/"
    trusted = "5-31904920"
    latest = "5-31904924"
    new = "5-31904925"
    oldest = "5-28409952"
    for suffix in (b"clientState", b"iterateConsensusStates", consensus(oldest),
                   consensus(trusted), consensus(latest), consensus(new)):
        record.query("ibc", prefix + suffix)
    for suffix in (b"clientState", *update_keys(oldest), *update_keys(new)):
        record.query("ibc", prefix + suffix, HEIGHT + 1)
    dest = record.CRATE / f"tests/fixtures/advance-{HEIGHT}.json"
    dest.write_text(json.dumps(record.RESULTS, sort_keys=True, separators=(",", ":")) + "\n")


if __name__ == "__main__":
    if len(sys.argv) != 2 or not sys.argv[1].startswith("https://"):
        sys.exit("Usage: python3 scripts/record_advance.py HTTPS_RPC_URL")
    main()
