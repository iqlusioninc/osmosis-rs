"""Record the staking queries and contract burn at Osmosis block 79,258,587."""

import hashlib
import json
import sys

import record

HEIGHT = 79_258_586
CHECKPOINT = "AF0EF1F8908B8A3B484ADC58B4822092B87C8C49993C7C6EEF6331DBF713F20C"
# Account, validator, first and last historical periods, and start height.
POSITIONS = (
    ("847effe018f2f8f6065a736422b801330f3b6b23ee592cd53c758929bb843a81",
     "e29d0e9cf9bfa27dda34ec713c239efe358027d5", 26_575, 26_575, 79_034_464),
    ("6b0ee13cabc5a1f1a9c4a08fa1d74d3332827ee1597c3291ba062362634b6554",
     "098375a6e0998b322bcda44557d15988fdacf800", 5_865_701, 5_865_729, 78_010_772),
    ("cff2ffa44f4fc27d1a5c03d66e3d38651fd020d5",
     "bab15f31a5ac61897d3cde898a246ce2beaf17ee", 218_027, 218_027, 79_255_753),
)


def main():
    record.HEIGHT, record.HASH = HEIGHT, CHECKPOINT
    record.record_chain(count=2)
    # A contract with a BaseAccount burns its own token factory shares.
    contract = bytes.fromhex("f80e83cba6d3aef6a5c994c80de8a0d0b8c79db608739dffe0fb9a4ba58fd4e4")
    denom = b"factory/osmo1lq8g8jax6wh0dfwfjnyqm69q6zuv08dkppeemllqlwdyhfv06njquhcejr/arbOSMO"
    module = hashlib.sha256(b"tokenfactory").digest()[:20]
    record.query("acc", b"\x01" + module)
    record.query("acc", b"\x01" + contract)
    # The burn precheck uses the contract's address text as an account key.
    record.query("acc", b"\x01" + denom.split(b"/", 2)[1])
    record.query("wasm", b"\x02" + contract)
    prefix = b"denoms|" + denom + b"|"
    record.query("tokenfactory", prefix + b"authoritymetadata")
    record.query("tokenfactory", prefix + b"beforesendhook")
    for height in (HEIGHT, HEIGHT + 1):
        record.query("bank", b"\x00" + denom, height)
        record.query("bank", b"\x02\x14" + module + denom, height)
        record.query("bank", b"\x02\x20" + contract + denom, height)
    record.query("staking", b"\x51")
    for owner, validator, first, last, start_height in POSITIONS:
        account = bytes([len(owner) // 2]) + bytes.fromhex(owner)
        operator = b"\x14" + bytes.fromhex(validator)
        record.query("staking", b"\x31" + account + operator)
        record.query("staking", b"\x21" + operator)
        record.query("staking", b"\x36" + operator + account)
        record.query("distribution", b"\x04" + operator + account)
        record.query("distribution", b"\x06" + operator)
        for period in sorted({first, last}):
            record.query("distribution", b"\x05" + operator + period.to_bytes(8, "little"))
        record.query("distribution", b"\x08" + operator + start_height.to_bytes(8, "big"))
    # This cross-pair has no delegation.
    account = b"\x20" + bytes.fromhex(POSITIONS[0][0])
    operator = b"\x14" + bytes.fromhex(POSITIONS[1][1])
    record.query("staking", b"\x31" + account + operator)
    # This Go answer serves only as a test expectation. Replay reads proofs.
    owner = b"osmo1ele0lfz0flp86xjuq0txu0fcv50aqgx4j23fcp"
    validator = b"osmovaloper1h2c47vd943scjlfum6yc5frvu2l279lwjep5d6"
    args = b"\x0a" + bytes([len(owner)]) + owner + b"\x12" + bytes([len(validator)]) + validator
    path = "/cosmos.distribution.v1beta1.Query/DelegationRewards"
    reply = record.fetch(f"/abci_query?path=%22{path}%22&data=0x{args.hex()}&height={HEIGHT}&prove=false")
    response = reply["response"]
    if int(response["height"]) != HEIGHT or int(response["code"]) != 0:
        raise ValueError("missing Go reward expectation")
    dest = record.CRATE / f"tests/fixtures/position-{HEIGHT}.json"
    dest.write_text(json.dumps(record.RESULTS, sort_keys=True, separators=(",", ":")) + "\n")


if __name__ == "__main__":
    if len(sys.argv) != 2 or not sys.argv[1].startswith("https://"):
        sys.exit("Usage: python3 scripts/record_delegation_rewards.py HTTPS_RPC_URL")
    main()
