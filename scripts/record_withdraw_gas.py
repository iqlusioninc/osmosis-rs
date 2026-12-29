"""Record v33 reward withdrawals with successful and exhausted gas meters."""

import hashlib
import json
import sys

import record


def capture(height, block_id, account, start, positions):
    record.HEIGHT, record.HASH = height, block_id
    record.RESULTS.clear()
    record.record_chain()
    record.memo_params()
    owner = bytes.fromhex(account)
    delegator = b"\x14" + owner
    for store, key in [
        ("params", b"smartaccount/IsSmartAccountActive"),
        ("txfees", b"base_denom"),
        ("tokenfactory", b"denoms|uosmo|beforesendhook"),
        ("wasm", b"\x08"),
        ("distribution", b"\x03" + delegator),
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
        record.query("distribution", b"\x00", h)
    for operator, previous, closing in positions:
        op = b"\x14" + bytes.fromhex(operator)
        record.query("staking", b"\x21" + op)
        record.query("staking", b"\x31" + delegator + op)
        record.query("distribution", b"\x08" + op + start.to_bytes(8, "big"))
        for h in (height, height + 1):
            for key in (b"\x02" + op, b"\x04" + op + delegator, b"\x06" + op):
                record.query("distribution", key, h)
            for period in (previous, closing, closing + 1):
                record.query("distribution", b"\x05" + op + period.to_bytes(8, "little"), h)
    path = record.CRATE / f"tests/fixtures/withdraw-gas-{height}.json"
    path.write_text(json.dumps(record.RESULTS, sort_keys=True, separators=(",", ":")) + "\n")


def main():
    operator = "fecc3c9ba6e63d9efc15701a810f02ecaf71e663"
    capture(
        79_278_006, "E7B182CB8934687BA13CFC8E1A9A7FD1436BEBAB2DA84891F3855DD0ADCCCB51",
        "3d99230c612c688842a530780b4d47a6f55140ac", 79_132_899, [(operator, 18_127, 18_182)],
    )
    capture(
        79_277_050, "45C56BA32C4C8579C5AD7B0DECB00CCAD6293DC85DA890D9EBFBFB0960F00BE0",
        "3b7258785063b0204dae5cd7ab7e4ee96a6ce035", 78_397_921, [(operator, 17_805, 18_177)],
    )

    batches()


def batches():
    capture(
        79_290_705, "F7BFA093AC73C60CEDAA67995BA3647CF6634533E8CB2818241734C5EF7C520A",
        "92b4f557a4a0300e28231bac1dc02bad8c1792b9", 78_395_441, [
            ("150c424c45cbb897d6bcebb3077dbc5c6a28d451", 424_081, 424_944),
            ("404b4f604322504619d38ad33211497aca8506a1", 358_243, 358_651),
            ("411f324d57860c6e924a0b49c3f4db4b19ea4e6c", 670_183, 670_451),
        ],
    )
    capture(
        79_290_822, "4056DAAB3D9E17653393829C0D8427BB69E8435D1191F5806681AC6358E9287A",
        "e625536f60892c8b3957efc29556f49abae8714b", 79_184_659, [
            ("333f560ff78e43ff37304cc046aeab664df89dfc", 58_783, 58_806),
            ("c9d513b1550631759760c29cf1d7fc0574a2196b", 1_860_144, 1_860_197),
        ],
    )


if __name__ == "__main__":
    if len(sys.argv) != 2 or not sys.argv[1].startswith("https://"):
        sys.exit("Usage: python3 scripts/record_withdraw_gas.py HTTPS_RPC_URL")
    main()
