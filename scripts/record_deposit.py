"""Record proposal 1074 as a second deposit opens voting on Osmosis."""

import hashlib
import json
import sys

import record


def main():
    height = 78_560_475
    record.HEIGHT = height
    record.HASH = "01457E08E074528D9ECED6F8B8D04F5455790A314C25262223D602E87B4CAFA0"
    record.record_chain()
    owner = bytes.fromhex("f32040a9b0b8e6e17a394ed60fd93411c0e7206b")
    collector = hashlib.sha256(b"fee_collector").digest()[:20]
    module = hashlib.sha256(b"gov").digest()[:20]
    proposal = (1074).to_bytes(8, "big")
    inactive = b"\x022027-01-02T06:51:06.797952611" + proposal
    active = b"\x012026-12-25T10:43:33.218390997" + proposal
    record.query("gov", b"\x30")
    record.query("params", b"smartaccount/IsSmartAccountActive")
    record.query("txfees", b"base_denom")
    record.query("tokenfactory", b"denoms|uosmo|beforesendhook")
    record.query("acc", b"\x01" + collector)
    record.query("acc", b"\x01" + module)
    record.query("bank", b"\x02\x14" + collector + b"uosmo")
    for h in (height, height + 1):
        record.query("gov", b"\x00" + proposal, h)
        record.query("gov", b"\x04" + proposal, h)
        record.query("gov", b"\x10" + proposal + b"\x14" + owner, h)
        record.query("gov", inactive, h)
        record.query("gov", active, h)
        record.query("acc", b"\x01" + owner, h)
        for account in (owner, module):
            record.query("bank", b"\x02\x14" + account + b"uosmo", h)
    record.account_index(4_712_812, height + 1)
    dest = record.CRATE / f"tests/fixtures/deposit-{height}.json"
    dest.write_text(json.dumps(record.RESULTS, sort_keys=True, separators=(",", ":")) + "\n")


if __name__ == "__main__":
    if len(sys.argv) != 2 or not sys.argv[1].startswith("https://"):
        sys.exit("Usage: python3 scripts/record_deposit.py HTTPS_RPC_URL")
    main()
