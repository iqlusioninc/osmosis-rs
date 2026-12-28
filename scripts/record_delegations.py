"""Record the six delegations read by a contract at block 79,258,587."""

import json
import sys

import record

HEIGHT = 79_258_586
CHECKPOINT = "AF0EF1F8908B8A3B484ADC58B4822092B87C8C49993C7C6EEF6331DBF713F20C"
CONTRACT = bytes.fromhex("6b0ee13cabc5a1f1a9c4a08fa1d74d3332827ee1597c3291ba062362634b6554")
OPERATORS = (
    "098375a6e0998b322bcda44557d15988fdacf800",
    "35951eaa9406eb69e90dc887a96fc2df03354571",
    "47f6439d0fe274cdb945090dc8900f0983202c40",
    "50c4da006a76c30c902cb4bef807905c1f91f1ca",
    "d4debf7f64aba7791162b4f126d8c3870a44cb71",
    "e518fdfabb07e93124ca25eb182976cd76c122e3",
)


def main():
    record.HEIGHT, record.HASH = HEIGHT, CHECKPOINT
    record.record_chain(count=1)
    record.query("staking", b"\x51")
    prefix = b"\x31\x20" + CONTRACT
    seek = prefix
    # Absence proofs give the next delegation and the final successor.
    for operator in OPERATORS:
        field = b"\x14" + bytes.fromhex(operator)
        record.query("staking", seek)
        record.query("staking", b"\x21" + field)
        seek = prefix + field + b"\x00"
    record.query("staking", seek)
    dest = record.CRATE / f"tests/fixtures/delegations-{HEIGHT}.json"
    dest.write_text(json.dumps(record.RESULTS, sort_keys=True, separators=(",", ":")) + "\n")


if __name__ == "__main__":
    if len(sys.argv) != 2 or not sys.argv[1].startswith("https://"):
        sys.exit("Usage: python3 scripts/record_delegations.py HTTPS_RPC_URL")
    main()
