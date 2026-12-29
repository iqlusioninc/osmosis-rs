"""Record a withdrawal after the delegation no longer exists."""

import hashlib
import json
import sys
import time

import record

HEIGHT = 79_262_033
HASH = "B4BDC4160D5B460EDCB0C6A9CFB7012DE10CEA0A5CCAD531530656E136EAE7E3"
OWNER = bytes.fromhex("ce797e80e945c4692c589d81565ac9533152eb35")
OPERATOR = bytes.fromhex("50c4da006a76c30c902cb4bef807905c1f91f1ca")


def main(interval):
    record.HEIGHT, record.HASH = HEIGHT, HASH
    fetch = record.fetch

    def paced(path):
        time.sleep(interval)
        return fetch(path)

    record.fetch = paced
    record.record_chain()
    record.query("staking", b"\x21\x14" + OPERATOR)
    missing = record.query("staking", b"\x31\x14" + OWNER + b"\x14" + OPERATOR)
    if missing["value"] is not None:
        raise ValueError("expected proof of absent delegation")
    collector = hashlib.sha256(b"fee_collector").digest()[:20]
    record.memo_params()
    for store, key in [
        ("params", b"smartaccount/IsSmartAccountActive"),
        ("txfees", b"base_denom"),
        ("tokenfactory", b"denoms|uosmo|beforesendhook"),
        ("wasm", b"\x08"),
        ("acc", b"\x01" + collector),
    ]:
        record.query(store, key)
    for height in (HEIGHT, HEIGHT + 1):
        record.query("acc", b"\x01" + OWNER, height)
        for owner in (OWNER, collector):
            record.query("bank", b"\x02\x14" + owner + b"uosmo", height)
    dest = record.CRATE / f"tests/fixtures/absent-delegation-{HEIGHT}.json"
    dest.write_text(json.dumps(record.RESULTS, sort_keys=True, separators=(",", ":")) + "\n")


if __name__ == "__main__":
    if len(sys.argv) != 2 or not sys.argv[1].startswith("https://"):
        sys.exit("Usage: python3 scripts/record_absent_delegation.py HTTPS_RPC_URL")
    main(2.3)
