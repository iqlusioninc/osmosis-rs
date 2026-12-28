"""Record the staking inputs for the historical validator set tests."""

import json
import re
import sys
import time

import record

# These recorded transitions share a bonded operator set. Each operator's
# staking record needs its own proof at the parent of the transition.
BEGIN = (79_255_752, 79_255_753, 79_260_989)
REPLAY = (
    79_255_001, 79_255_004, 79_255_006, 79_255_025, 79_255_042, 79_255_336,
    79_255_448, 79_255_657, 79_256_000, 79_256_001, 79_271_441,
)


def collect(fixtures, name, parents, keys, interval):
    record.RESULTS.clear()

    def query(key, height):
        time.sleep(interval)
        record.query("staking", key, height)

    for height in parents:
        for key in keys:
            query(key, height)
        # The historical keeper stops at the first absent record below
        # the expired tail. Prove the gap in the 10,000-block window.
        query(b"\x50" + (height - 10_000).to_bytes(8, "big"), height)
        if height == 79_260_989:
            # Execute two small synthetic requests over this parent and
            # check the history and pruning inputs for the next two blocks.
            for index in (height, height + 1 - 10_000, height + 2 - 10_000):
                query(b"\x50" + index.to_bytes(8, "big"), height)
    path = fixtures / f"validators-{name}.json"
    path.write_text(json.dumps(record.RESULTS, sort_keys=True, separators=(",", ":")) + "\n")


def main(fixtures, interval):
    # Only reuse keys. The offline verifier authenticates each value against
    # its own signed parent, independently of this later rewards recording.
    rewards = json.loads((fixtures / "rewards-79270449.json").read_text())
    keys = sorted({
        bytes.fromhex(match[1]) for path in rewards
        if (match := re.search(r"/staking/key%22&data=0x(2114[0-9a-f]{40})&", path))
    })
    if len(keys) != 30:
        raise ValueError("expected 30 bonded operators")
    collect(fixtures, "begin", BEGIN, keys, interval)
    collect(fixtures, "replay", REPLAY, keys, interval)


if __name__ == "__main__":
    if len(sys.argv) != 2 or not sys.argv[1].startswith("https://"):
        sys.exit("Usage: python3 scripts/record_validators.py HTTPS_RPC_URL")
    main(record.CRATE / "tests/fixtures", 2.2)
