"""Record an immediate redelegation from a jailed, unbonded validator."""

import hashlib
import json
import sys

import record


def main():
    record.HEIGHT = 79_260_481
    record.HASH = "05732E81D11E5190991F4126AA28354E2CA586A2BB340E36A213992225CB06A8"
    owner = bytes.fromhex("c128c8d9c57239ff5a517bceb4c7ddeace0f423b")
    source = bytes.fromhex("c7c201d663b56d7458d2f1d3873afa6fe3c75721")
    target = bytes.fromhex("8bc7ef356d40a2491090b5c638c9582bfa0c8b88")
    record.record_chain(count=3)
    record.memo_params()
    src, dst, delegator = (b"\x14" + a for a in (source, target, owner))
    record.query("staking", b"\x51")
    record.query("staking", b"\x34" + delegator + src + dst)
    record.query("staking", b"\x36" + src + delegator)
    record.query("distribution", b"\x03" + delegator)
    record.query("distribution", b"\x08" + src + (14_086_404).to_bytes(8, "big"))
    modules = [hashlib.sha256(n).digest()[:20] for n in (
        b"fee_collector", b"distribution", b"bonded_tokens_pool", b"not_bonded_tokens_pool",
    )]
    for h in (record.HEIGHT, record.HEIGHT + 1):
        record.query("acc", b"\x01" + owner, h)
        record.account_index(545_575, h)
        record.query("wasm", b"\x08", h)
        for account in [owner, *modules]:
            record.query("bank", b"\x02\x14" + account + b"uosmo", h)
        for op, periods in [
            (src, (2_876_709, 3_506_671, 3_506_672)),
            (dst, (82_236, 82_237)),
        ]:
            for key in (b"\x21" + op, b"\x31" + delegator + op, b"\x11" + op):
                record.query("staking", key, h)
            record.query("distribution", b"\x04" + op + delegator, h)
            record.query("distribution", b"\x06" + op, h)
            for period in periods:
                record.query("distribution", b"\x05" + op + period.to_bytes(8, "little"), h)
        for key in (b"\x00", b"\x02" + src):
            record.query("distribution", key, h)
        for key in (b"\x12", b"\x61"):
            record.query("staking", key, h)
        for power, op in [(9_733_123, source), (23_365_388, target), (23_365_391, target)]:
            rank = b"\x23" + power.to_bytes(8, "big") + b"\x14" + bytes(255 - v for v in op)
            record.query("staking", rank, h)
    out = record.CRATE / f"tests/fixtures/redelegate-{record.HEIGHT}.json"
    out.write_text(json.dumps(record.RESULTS, sort_keys=True, separators=(",", ":")) + "\n")


if __name__ == "__main__":
    if len(sys.argv) != 2 or not sys.argv[1].startswith("https://"):
        sys.exit("Usage: python3 scripts/record_redelegate.py HTTPS_RPC_URL")
    main()
