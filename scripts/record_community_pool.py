"""Record the community pool and module balances around a contract donation."""

import hashlib
import json
import sys

import record

CONTRACT = bytes.fromhex("d68836fbb392237f643284917fa55ce55f10de49fdaa82237fcfc9677f905b89")
MODULE = hashlib.sha256(b"distribution").digest()[:20]
DENOM = b"factory/osmo1s3l0lcqc7tu0vpj6wdjz9wqpxv8nk6eraevje4fuwkyjnwuy82qsx3lduv/boneOsmo"


def main():
    record.HEIGHT = 79_266_404
    record.HASH = "88551FE708DC20B7762166EB84C7852C02C7D60B2E3DBD7BC047FD82D8EB9B57"
    record.record_chain()
    record.query("tokenfactory", b"denoms|" + DENOM + b"|beforesendhook")
    for height in (record.HEIGHT, record.HEIGHT + 1):
        record.query("distribution", b"\x00", height)
        for account in (CONTRACT, MODULE):
            record.query("bank", bytes([2, len(account)]) + account + DENOM, height)
    dest = record.CRATE / "tests/fixtures/community-pool-79266404.json"
    dest.write_text(json.dumps(record.RESULTS, sort_keys=True, separators=(",", ":")) + "\n")


if __name__ == "__main__":
    if len(sys.argv) != 2 or not sys.argv[1].startswith("https://"):
        sys.exit("Usage: python3 scripts/record_community_pool.py HTTPS_RPC_URL")
    main()
