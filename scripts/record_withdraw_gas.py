"""Record v33 reward withdrawals with successful and exhausted gas meters."""

import hashlib
import json
import sys

import record


def capture(height, block_id, account, operator, start, previous, closing):
    record.HEIGHT, record.HASH = height, block_id
    record.RESULTS.clear()
    record.record_chain()
    record.memo_params()
    owner = bytes.fromhex(account)
    op = b"\x14" + bytes.fromhex(operator)
    delegator = b"\x14" + owner
    for store, key in [
        ("params", b"smartaccount/IsSmartAccountActive"),
        ("txfees", b"base_denom"),
        ("tokenfactory", b"denoms|uosmo|beforesendhook"),
        ("wasm", b"\x08"),
        ("staking", b"\x21" + op),
        ("staking", b"\x31" + delegator + op),
        ("distribution", b"\x03" + delegator),
        ("distribution", b"\x08" + op + start.to_bytes(8, "big")),
    ]:
        record.query(store, key)
    accounts = [owner, hashlib.sha256(b"fee_collector").digest()[:20],
                hashlib.sha256(b"distribution").digest()[:20]]
    for address in accounts:
        record.query("acc", b"\x01" + address)
    record.query("acc", b"\x01" + owner, height + 1)
    for h in (height, height + 1):
        for address in accounts:
            record.query("bank", b"\x02\x14" + address + b"uosmo", h)
        for key in (b"\x00", b"\x02" + op, b"\x04" + op + delegator, b"\x06" + op):
            record.query("distribution", key, h)
        for period in (previous, closing, closing + 1):
            record.query("distribution", b"\x05" + op + period.to_bytes(8, "little"), h)
    path = record.CRATE / f"tests/fixtures/withdraw-gas-{height}.json"
    path.write_text(json.dumps(record.RESULTS, sort_keys=True, separators=(",", ":")) + "\n")


def main():
    operator = "fecc3c9ba6e63d9efc15701a810f02ecaf71e663"
    capture(
        79_278_006, "E7B182CB8934687BA13CFC8E1A9A7FD1436BEBAB2DA84891F3855DD0ADCCCB51",
        "3d99230c612c688842a530780b4d47a6f55140ac", operator, 79_132_899, 18_127, 18_182,
    )
    capture(
        79_277_050, "45C56BA32C4C8579C5AD7B0DECB00CCAD6293DC85DA890D9EBFBFB0960F00BE0",
        "3b7258785063b0204dae5cd7ab7e4ee96a6ce035", operator, 78_397_921, 17_805, 18_177,
    )


if __name__ == "__main__":
    if len(sys.argv) != 2 or not sys.argv[1].startswith("https://"):
        sys.exit("Usage: python3 scripts/record_withdraw_gas.py HTTPS_RPC_URL")
    main()
