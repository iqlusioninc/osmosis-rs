"""Record immediate and scheduled redelegations into a bonded validator."""

import hashlib
import json
import sys

import record


def capture(scheduled):
    if scheduled:
        record.HEIGHT = 79_238_155
        record.HASH = "0DDB4E1AE759758B0C24F25C06C39A7022ACE84B9526BAB125E4E59B90E83779"
        owner = bytes.fromhex("4997b6c3a5820124f7114262f792f25f9a90e223")
        source = bytes.fromhex("404b4f604322504619d38ad33211497aca8506a1")
        account_number, start_height = 701_697, 78_499_179
        source_periods, target_periods = (358_293, 358_616, 358_617), (82_197, 82_198)
        ranks = [(4_463_771, source), (4_463_761, source)]
        target_powers = (23_365_524, 23_365_534)
    else:
        record.HEIGHT = 79_260_481
        record.HASH = "05732E81D11E5190991F4126AA28354E2CA586A2BB340E36A213992225CB06A8"
        owner = bytes.fromhex("c128c8d9c57239ff5a517bceb4c7ddeace0f423b")
        source = bytes.fromhex("c7c201d663b56d7458d2f1d3873afa6fe3c75721")
        account_number, start_height = 545_575, 14_086_404
        source_periods, target_periods = (2_876_709, 3_506_671, 3_506_672), (82_236, 82_237)
        ranks = [(9_733_123, source)]
        target_powers = (23_365_388, 23_365_391)
    target = bytes.fromhex("8bc7ef356d40a2491090b5c638c9582bfa0c8b88")
    ranks.extend((power, target) for power in target_powers)
    record.record_chain(count=3)
    record.memo_params()
    src, dst, delegator = (b"\x14" + a for a in (source, target, owner))
    record.query("staking", b"\x51")
    record.query("staking", b"\x36" + src + delegator)
    record.query("distribution", b"\x03" + delegator)
    record.query("distribution", b"\x08" + src + start_height.to_bytes(8, "big"))
    modules = [hashlib.sha256(n).digest()[:20] for n in (
        b"fee_collector", b"distribution", b"bonded_tokens_pool", b"not_bonded_tokens_pool",
    )]
    for h in (record.HEIGHT, record.HEIGHT + 1):
        if scheduled or h == record.HEIGHT:
            record.query("staking", b"\x34" + delegator + src + dst, h)
        if scheduled:
            for key in (
                b"\x37",
                b"\x38" + (586_670).to_bytes(8, "big"),
                b"\x39" + (586_670).to_bytes(8, "big"),
                b"\x42" + b"2027-01-10T10:00:16.293749955",
            ):
                record.query("staking", key, h)
        record.query("acc", b"\x01" + owner, h)
        record.account_index(account_number, h)
        record.query("wasm", b"\x08", h)
        for account in [owner, *modules]:
            record.query("bank", b"\x02\x14" + account + b"uosmo", h)
        for op, periods in ((src, source_periods), (dst, target_periods)):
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
        for power, op in ranks:
            rank = b"\x23" + power.to_bytes(8, "big") + b"\x14" + bytes(255 - v for v in op)
            record.query("staking", rank, h)


if __name__ == "__main__":
    if len(sys.argv) < 2 or not sys.argv[1].startswith("https://") or sys.argv[2:] not in ([], ["--scheduled"]):
        sys.exit("Usage: python3 scripts/record_redelegate.py HTTPS_RPC_URL [--scheduled]")
    capture(sys.argv[2:] == ["--scheduled"])
    out = record.CRATE / f"tests/fixtures/redelegate-{record.HEIGHT}.json"
    out.write_text(json.dumps(record.RESULTS, sort_keys=True, separators=(",", ":")) + "\n")
