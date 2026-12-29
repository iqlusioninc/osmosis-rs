"""Record vested claims and an early exit with authenticated pool 2639 state."""

import hashlib
import json
import sys

import record
from record_position import CL, keys

POOL = 2639
ADDRESS = bytes.fromhex("e44ea4abacd5a668dfaf6c2b9e63cf238880fba71a459480218fd548b14e74f3")
SPREAD = bytes.fromhex("7310f6bd6de9f91390b9adf62f9df678b90cfe3008592b14ef2ad3c86bbdf411")
INCENTIVES = bytes.fromhex("283b3696c0caf2b29766c532460c5f23a1e46f87a9ee5c39aa892e801c380f9b")
PROGRAM = b"\x04|2639|2|34705|"
ATOM = b"ibc/27394FB092D2ECCD56123C74F36E4C1F926001CEADA9CA97EA622B25F41E5EB2"
OTHER = b"ibc/BC26A7A805ECD6822719472BCB7842A48EF09DF206182F8F259B2593EB5D23FB"


def capture(height, checkpoint, owner, position, ticks, *, withdraw):
    record.RESULTS.clear()
    record.HEIGHT, record.HASH = height, checkpoint
    record.record_chain()
    record.memo_params()
    record.query("acc", b"\x01" + owner)
    collector = hashlib.sha256(b"fee_collector").digest()[:20]
    record.query("bank", b"\x02\x14" + collector + b"uosmo")
    record.query("poolmanager", b"\x022639")
    for probe in (b"\x15", b"\x16", b"\x04|2639|", PROGRAM + b"\x00"):
        record.query(CL, probe)
    if withdraw:
        for probe in (f"\x0d{position}".encode(), b"\x09" + POOL.to_bytes(8, "big"), b"\x142639|"):
            record.query(CL, probe)
    tokens = [ATOM] if withdraw else [ATOM, OTHER]
    balances = [(owner, [*tokens, b"uosmo"]), (SPREAD, tokens)]
    balances.append((ADDRESS, [ATOM]) if withdraw else (INCENTIVES, [b"uosmo"]))
    for h in (height, height + 1):
        record.query(CL, PROGRAM, h)
        for key in keys(POOL, owner, (), ticks, (position,)):
            if key == b"\x07":
                continue
            if not withdraw and not (key.startswith(b"accum||") or key[0] == 3):
                if h != height or key[0] not in (1, 8):
                    continue
            record.query(CL, key, h)
        for account, assets in balances:
            for denom in assets:
                record.query("bank", bytes([2, len(account)]) + account + denom, h)
    dest = record.CRATE / f"tests/fixtures/incentives-{height}.json"
    dest.write_text(json.dumps(record.RESULTS, sort_keys=True, separators=(",", ":")) + "\n")


def main():
    capture(
        79_270_375, "F2B9BA34086E846DC24A761A8D184F0165C5DE380B96C3F05AB6349905D60838",
        bytes.fromhex("debe222e8eafade19e761b12e52b16506252eea4"), 15_545_573,
        (-14_000_000, -12_000_000), withdraw=False,
    )
    capture(
        79_270_871, "7DAB56DBB4ABA6C4780FC9598B08D42519D3E22E77A3BFC81BB0AD06C6F04C08",
        bytes.fromhex("565110f6f16114eb9a632de6505a5b785ff57f10"), 15_546_113,
        (-12_501_900, -12_500_900), withdraw=True,
    )


if __name__ == "__main__":
    if len(sys.argv) != 2 or not sys.argv[1].startswith("https://"):
        sys.exit("Usage: python3 scripts/record_incentives.py HTTPS_RPC_URL")
    main()
