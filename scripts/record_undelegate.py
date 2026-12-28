"""Record the v33 unbonding of a delegator's full stake at 79,260,990."""

import hashlib
import json
import sys

import record


def main():
    record.HEIGHT = 79_260_989
    record.HASH = "F50CB9A5E0843BB8CDEFDEDF1E69D2C9233CD6580F1B582BB9D59B42133D910B"
    owner = bytes.fromhex("e02b9dae34a0fd6dd5e0394d11de09bc45a463ec")
    validator = bytes.fromhex("50c4da006a76c30c902cb4bef807905c1f91f1ca")
    record.record_chain(count=3)
    record.memo_params()
    delegator, op = b"\x14" + owner, b"\x14" + validator
    record.query("staking", b"\x51")
    record.query("distribution", b"\x03" + delegator)
    record.query("distribution", b"\x08" + op + (79_260_776).to_bytes(8, "big"))
    modules = [hashlib.sha256(name).digest()[:20] for name in (
        b"fee_collector", b"distribution", b"bonded_tokens_pool", b"not_bonded_tokens_pool",
    )]
    unbonding = (586_694).to_bytes(8, "big")
    queue = b"\x412027-01-10T15:25:48.554729818"
    for h in (record.HEIGHT, record.HEIGHT + 1):
        record.query("acc", b"\x01" + owner, h)
        record.account_index(1_758_275, h)
        record.query("wasm", b"\x08", h)
        for account in [owner, *modules]:
            record.query("bank", b"\x02\x14" + account + b"uosmo", h)
        for key in [
            b"\x12", b"\x61", b"\x11" + op, b"\x21" + op, b"\x31" + delegator + op,
            b"\x32" + delegator + op, b"\x37", b"\x38" + unbonding, b"\x39" + unbonding, queue,
        ]:
            record.query("staking", key, h)
        for power in (3_096_974, 3_096_794):
            rank = b"\x23" + power.to_bytes(8, "big") + b"\x14" + bytes(255 - v for v in validator)
            record.query("staking", rank, h)
        for key in (b"\x00", b"\x02" + op, b"\x04" + op + delegator, b"\x06" + op):
            record.query("distribution", key, h)
        for period in (1_260_544, 1_260_545):
            record.query("distribution", b"\x05" + op + period.to_bytes(8, "little"), h)
    out = record.CRATE / f"tests/fixtures/undelegate-{record.HEIGHT}.json"
    out.write_text(json.dumps(record.RESULTS, sort_keys=True, separators=(",", ":")) + "\n")


if __name__ == "__main__":
    if len(sys.argv) != 2 or not sys.argv[1].startswith("https://"):
        sys.exit("Usage: python3 scripts/record_undelegate.py HTTPS_RPC_URL")
    main()
