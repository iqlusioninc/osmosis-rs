"""Record staking queue proofs and one complete osmosis-1 unbonding."""

import base64
import hashlib
import json
import sys

import record
import record_slashing

HEIGHT = 79_255_448
HASH = "664953C7DAD92907F87585252C449AE05764F5997EBBD270A3F77E3D8188D61D"
# Earlier replay cases use these distinct pre-state heights. The two
# absent prefixes prove the first unbonding and redelegation queue keys.
PARENTS = [
    79_255_001, 79_255_004, 79_255_006, 79_255_025, 79_255_042,
    79_255_336, 79_255_657, 79_256_000, 79_256_001, 79_270_449, 79_271_441,
]


def save(name):
    dest = record.CRATE / "tests/fixtures" / name
    dest.write_text(json.dumps(record.RESULTS, sort_keys=True, separators=(",", ":")) + "\n")
    record.RESULTS.clear()


def queues(height):
    for prefix in (b"\x41", b"\x42"):
        if record.query("staking", prefix, height)["value"] is not None:
            raise ValueError("unexpected queue prefix value")


def main():
    for height in PARENTS:
        queues(height)
    save("staking-queues.json")

    for height in [*PARENTS, HEIGHT]:
        if record.query("staking", b"\x43", height)["value"] is not None:
            raise ValueError("unexpected validator queue prefix value")
    save("validator-queues.json")

    for height in [*PARENTS, HEIGHT]:
        # Two queue successors are present with empty values. Fetch a
        # store commitment for record_parent's native IAVL reads instead.
        key = b"\x00" if height in (79_270_449, 79_271_441) else b"\x02"
        if record.query("authz", key, height)["value"] is not None:
            raise ValueError("unexpected authz queue prefix value")
    save("authz-queues.json")

    # Each gap proves the next epoch record, including the end of the index.
    for height in [*PARENTS, HEIGHT]:
        for start in (b"\x01", b"\x01day\x00", b"\x01week\x00"):
            if record.query("epochs", start, height)["value"] is not None:
                raise ValueError("unexpected epoch probe value")
    save("epoch-queues.json")
    # A missing queue prefix proves the first deadline. Check both queues.
    for height in [*PARENTS, HEIGHT]:
        for prefix in (b"\x02", b"\x01"):
            if record.query("gov", prefix, height)["value"] is not None:
                raise ValueError("unexpected governance queue prefix value")
    save("governance-queues.json")
    for height in [*PARENTS, HEIGHT]:
        record.query("twap", b"\x01", height)
    save("twap-prune.json")

    record.HEIGHT, record.HASH = HEIGHT, HASH
    record.record_chain()

    def read(key, height):
        response = record.query("slashing", key, height)
        return base64.b64decode(response["value"] or "", validate=True)

    record_slashing.collect(HEIGHT, 1, read, record.validators_at(HEIGHT))
    record.query("staking", b"\x51")
    record.query("distribution", b"\x01", HEIGHT + 1)
    for h in (HEIGHT, HEIGHT + 1):
        record.query("downtimedetector", b"last_block_timestamp", h)
        record.query("staking", b"\x50" + h.to_bytes(8, "big"), h)
        record.query("staking", b"\x50" + (HEIGHT + 1 - 10_000).to_bytes(8, "big"), h)

    queues(HEIGHT)
    key = b"\x412026-12-27T14:06:28.339769588"
    record.query("staking", key + b"\0")
    record.query("staking", key, HEIGHT + 1)
    delegator = bytes.fromhex("4455f01d3972b45a04d12abe9da85ed3786f2d44")
    validator = bytes.fromhex("c979894e8996f2bb128ec885886301f5c1870863")
    record.query("acc", b"\x01" + delegator)
    record.query("staking", b"\x38" + (585_304).to_bytes(8, "big"), HEIGHT + 1)
    pool = hashlib.sha256(b"not_bonded_tokens_pool").digest()[:20]
    record.query("acc", b"\x01" + pool)
    record.query("tokenfactory", b"denoms|uosmo|beforesendhook")
    for h in (HEIGHT, HEIGHT + 1):
        record.query("staking", b"\x32\x14" + delegator + b"\x14" + validator, h)
        for address in (pool, delegator):
            record.query("bank", b"\x02\x14" + address + b"uosmo", h)
    save(f"unbonding-{HEIGHT}.json")


if __name__ == "__main__":
    if len(sys.argv) != 2 or not sys.argv[1].startswith("https://"):
        sys.exit("Usage: python3 scripts/record_unbonding.py HTTPS_RPC_URL")
    main()
