"""Record v33 v1 and legacy governance votes and their store proofs."""

import hashlib
import json
import sys

import record


def record_vote(height, block_hash, payer, number):
    record.RESULTS.clear()
    record.HEIGHT = height
    record.HASH = block_hash
    record.record_chain()
    owner = bytes.fromhex(payer)
    collector = hashlib.sha256(b"fee_collector").digest()[:20]
    proposal = (1074).to_bytes(8, "big")
    record.query("gov", b"\x04" + proposal)
    record.query("params", b"smartaccount/IsSmartAccountActive")
    record.query("txfees", b"base_denom")
    record.query("acc", b"\x01" + collector)
    for h in (height, height + 1):
        record.query("gov", b"\x20" + proposal + b"\x14" + owner, h)
        record.query("acc", b"\x01" + owner, h)
        for account in (owner, collector):
            record.query("bank", b"\x02\x14" + account + b"uosmo", h)
    record.query("wasm", b"\x08", height + 1)
    record.account_index(number, height + 1)
    dest = record.CRATE / f"tests/fixtures/votes-{height}.json"
    dest.write_text(json.dumps(record.RESULTS, sort_keys=True, separators=(",", ":")) + "\n")


if __name__ == "__main__":
    if len(sys.argv) != 2 or not sys.argv[1].startswith("https://"):
        sys.exit("Usage: python3 scripts/record_governance.py HTTPS_RPC_URL")
    record_vote(
        79_021_540,
        "E9F7230B66F8F617F6EF4761A5D350236C5159602B308D9BC63444611148778E",
        "dae31879b1db617e4ecb8f976e239b047864b94e",
        735_496,
    )
    record_vote(
        79_039_009,
        "E79A993CA933599D71A8F794DBADC378B1D16B0E67897D32D48E89903AD8F7E3",
        "cc57cddb293b36daf6ae3557fe87ba114deb69e1",
        2_541_260,
    )
