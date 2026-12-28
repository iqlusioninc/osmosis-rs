"""Capture an unlocked in-range liquidity addition and the next commitment."""

import hashlib
import json
import sys

import record

HEIGHT = 79_255_797
HASH = "5462FC97E37A27DB70D2C75F2D354ADD548BEB15A09B5178B6BAD1C123150412"
CL = "concentratedliquidity"
OWNER = bytes.fromhex("2497bcaa2e16a1fde4c77a10f94a0dd5ef546446")
POOL = bytes.fromhex("e44ea4abacd5a668dfaf6c2b9e63cf238880fba71a459480218fd548b14e74f3")
INCENTIVES = bytes.fromhex("283b3696c0caf2b29766c532460c5f23a1e46f87a9ee5c39aa892e801c380f9b")
SPREAD = bytes.fromhex("7310f6bd6de9f91390b9adf62f9df678b90cfe3008592b14ef2ad3c86bbdf411")
DENOMS = (
    b"ibc/BC26A7A805ECD6822719472BCB7842A48EF09DF206182F8F259B2593EB5D23FB",
    b"ibc/27394FB092D2ECCD56123C74F36E4C1F926001CEADA9CA97EA622B25F41E5EB2",
)


def keys():
    yield b"\x032639"
    yield b"\x07"
    yield b"\x04|2639|2|34703|"
    for denom in DENOMS:
        yield b"\x13" + denom
    pool = (2639).to_bytes(8, "big")
    for tick in (-13_385_500, -12_379_300):
        yield b"\x01" + pool + b"\x05" + tick.to_bytes(8, "big", signed=True)
    for number in (15_545_998, 15_546_099):
        yield f"\x08{number}".encode()
        yield f"\x02|{OWNER.hex()}|2639|{number}".encode()
        yield b"\x09" + pool + b"|" + number.to_bytes(8, "big")
    for name in [f"\x0c/2639/{i}" for i in range(6)] + ["\x0b/2639"]:
        yield f"accum||acc||{name}".encode()
        for number in (15_545_998, 15_546_099):
            suffix = f"\x0a|{number}" if name.startswith("\x0b") else f"\x08{number}"
            yield f"accum||pos||{name}||{suffix}".encode()


def main():
    record.HEIGHT, record.HASH = HEIGHT, HASH
    record.record_chain()
    record.memo_params()
    # Absence proofs also give the immediate neighbors of the index
    # prefixes and the key just beyond the first incentive record.
    for probe in [
        b"\x15", b"\x16", b"\x0d15545998", b"\x0d15546099",
        b"\x09" + (2639).to_bytes(8, "big"), b"\x142639|",
        b"\x04|2639|", b"\x04|2639|2|34703|\x00",
    ]:
        record.query(CL, probe)
    fee_collector = hashlib.sha256(b"fee_collector").digest()[:20]
    for h in (HEIGHT, HEIGHT + 1):
        for key in keys():
            record.query(CL, key, h)
        record.query("acc", b"\x01" + OWNER, h)
        record.account_index(4_715_657, h)
        record.query("wasm", b"\x08", h)
        for account, denoms in [
            (OWNER, (*DENOMS, b"uosmo")), (POOL, DENOMS), (SPREAD, DENOMS),
            (INCENTIVES, [b"uosmo"]), (fee_collector, [b"uosmo"]),
        ]:
            for denom in denoms:
                record.query("bank", bytes([2, len(account)]) + account + denom, h)
    dest = record.CRATE / f"tests/fixtures/position-{HEIGHT}.json"
    dest.write_text(json.dumps(record.RESULTS, sort_keys=True, separators=(",", ":")) + "\n")


if __name__ == "__main__":
    if len(sys.argv) != 2 or not sys.argv[1].startswith("https://"):
        sys.exit("Usage: python3 scripts/record_position.py HTTPS_RPC_URL")
    main()
