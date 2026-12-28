"""Record one ordinary block where a signer first publishes its public key."""

import json
import sys

import record

HEIGHT = 79_255_336
HASH = "51F2AB8F1BA13CB83925EF8E3B2D07FCE0928AC6DBC159A949AC9395F5C5B9E3"


def main():
    record.HEIGHT, record.HASH = HEIGHT, HASH
    record.record_chain()

    sender = bytes.fromhex("356415b489447d891852c156807be982b5388452")
    recipient = bytes.fromhex("2584d335c1e3504aff2ef6c3dc9709e92d5d97e3")
    collector = bytes.fromhex("f1829676db577682e944fc3493d451b67ff3e29f")
    record.query("wasm", b"\x08")
    record.query("acc", b"\x00")
    record.query("acc", b"\x01" + collector)
    record.query("params", b"smartaccount/IsSmartAccountActive")
    record.query("txfees", b"base_denom")
    record.query("acc", b"\x01" + recipient)
    record.query("bank", b"\x05")
    record.query("bank", b"\x04uosmo")
    record.query("tokenfactory", b"denoms|uosmo|beforesendhook")
    record.query("staking", b"\x51")
    for h in (HEIGHT, HEIGHT + 1):
        record.query("acc", b"\x01" + sender, h)
        for owner in (sender, recipient, collector):
            record.query("bank", b"\x02\x14" + owner + b"uosmo", h)
        record.query("staking", b"\x50" + h.to_bytes(8, "big"), h)
        record.query("staking", b"\x50" + (HEIGHT + 1 - 10_000).to_bytes(8, "big"), h)
        record.query("downtimedetector", b"last_block_timestamp", h)
    record.query("distribution", b"\x01", HEIGHT + 1)
    record.query("wasm", b"\x08", HEIGHT + 1)
    record.account_index(4_712_997, HEIGHT + 1)
    dest = record.CRATE / f"tests/fixtures/bank-{HEIGHT}.json"
    dest.write_text(json.dumps(record.RESULTS, sort_keys=True, separators=(",", ":")) + "\n")


if __name__ == "__main__":
    if len(sys.argv) != 2 or not sys.argv[1].startswith("https://"):
        sys.exit("Usage: python3 scripts/record_bank.py HTTPS_RPC_URL")
    main()
