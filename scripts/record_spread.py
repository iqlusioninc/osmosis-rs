"""Record ordinary and scaled Osmosis v33 spread claims with store proofs."""

import hashlib
import json
import sys

import record

CL = "concentratedliquidity"


def capture(height, root, pool, ids, ticks, owner, rewards, denom):
    record.HEIGHT, record.HASH = height, root
    record.RESULTS.clear()
    record.record_chain(count=2)
    record.memo_params()
    owner, rewards = bytes.fromhex(owner), bytes.fromhex(rewards)
    record.query("acc", b"\x01" + owner)
    fee_collector = hashlib.sha256(b"fee_collector").digest()[:20]
    record.query("bank", b"\x02\x14" + fee_collector + b"uosmo")
    record.query("poolmanager", f"\x02{pool}".encode())
    record.query(CL, f"\x03{pool}".encode())
    record.query(CL, b"\x16")
    if denom.startswith("factory/"):
        record.query("tokenfactory", f"denoms|{denom}|beforesendhook".encode())
    for tick in ticks:
        sign = b"\x05" if tick < 0 else b"\x06"
        record.query(CL, b"\x01" + pool.to_bytes(8, "big") + sign
                     + tick.to_bytes(8, "big", signed=True))
    for pos in ids:
        record.query(CL, f"\x08{pos}".encode())
    for h in (height, height + 1):
        record.query(CL, f"accum||acc||\x0b/{pool}".encode(), h)
        for pos in ids:
            record.query(CL, f"accum||pos||\x0b/{pool}||\x0a|{pos}".encode(), h)
        for account in (owner, rewards):
            prefix = bytes([2, len(account)]) + account
            for token in ("uosmo", denom):
                record.query("bank", prefix + token.encode(), h)
    dest = record.CRATE / f"tests/fixtures/spread-{height}.json"
    dest.write_text(json.dumps(record.RESULTS, sort_keys=True, separators=(",", ":")) + "\n")


def main():
    capture(
        79_256_364,
        "E508DA9B75CFB32EC95D48B1C755788D1B88520197A9614DF478D610C2C1276F",
        1728,
        (15_444_050, 15_491_942, 15_475_603, 15_188_428, 15_192_388),
        (-108_000_000, -2_000_000, 100_000, 150_000, 500_000, 1_800_000, 342_000_000),
        "e8cd55ff107c0a4507bf19f5f7fc9c703167bbc7",
        "6558985085b0c39a7ea11b285090eb55ee8347f114a9e77d6e78de6171483055",
        "ibc/785AFEC6B3741100D15E7AF01374E3C4C36F24888E96479B1C33F5C71F364EF9",
    )
    capture(
        79_256_876,
        "AD22ACEDA8BBB6F629B0795B03571A1887AC622CAD9DE4765F908EA342D66076",
        3499,
        (15_545_700,),
        (-16_845_000, -8_650_000),
        "1c5aac276eb21cb2d17bd96529e6db87ba52f532",
        "ae7829b31e14894ce1718572df5e31e51772fad4cdd8714388209f4119ff036f",
        "factory/osmo147h5x9pcj7lm0cttlaefx6sqq5vdfnmwfcqxkmjd7exqm9gc7grqhr75m0/alloyed/allUSDC",
    )


if __name__ == "__main__":
    if len(sys.argv) != 2 or not sys.argv[1].startswith("https://"):
        sys.exit("Usage: python3 scripts/record_spread.py HTTPS_RPC_URL")
    main()
