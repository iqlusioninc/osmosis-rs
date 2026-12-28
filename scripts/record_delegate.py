"""Record a bonded delegation, the following power change and staking history."""

import hashlib
import json
import sys

import record

HEIGHT = 79_255_752
HASH = "25FC1457A5FA640CFF7F2ED15A6600E14B1322DE4C33F47EF45FAC833C3178A9"
DELEGATOR = bytes.fromhex("cff2ffa44f4fc27d1a5c03d66e3d38651fd020d5")
OPERATOR = bytes.fromhex("bab15f31a5ac61897d3cde898a246ce2beaf17ee")
CONSENSUS = bytes.fromhex("72b1489efb57a680577a838a5baaebe162a7c802")


def main():
    record.HEIGHT, record.HASH = HEIGHT, HASH
    record.record_chain(count=3)
    record.memo_params()
    record.query("params", b"smartaccount/IsSmartAccountActive")
    record.query("txfees", b"base_denom")
    record.query("tokenfactory", b"denoms|uosmo|beforesendhook")
    record.query("wasm", b"\x08")
    operator = b"\x14" + OPERATOR
    delegator = b"\x14" + DELEGATOR
    record.query("distribution", b"\x03" + delegator)
    record.query("distribution", b"\x08" + operator + (79_155_352).to_bytes(8, "big"))
    modules = [hashlib.sha256(name).digest()[:20] for name in (
        b"distribution", b"bonded_tokens_pool",
    )]
    for address in [hashlib.sha256(b"fee_collector").digest()[:20], *modules]:
        record.query("acc", b"\x01" + address)
    record.query("acc", b"\x01" + DELEGATOR)
    record.query("bank", b"\x02\x14" + hashlib.sha256(b"fee_collector").digest()[:20] + b"uosmo")
    ranks = [b"\x23" + power.to_bytes(8, "big") + b"\x14"
             + bytes(255 - v for v in OPERATOR) for power in (1_280_102, 1_292_052)]
    for h in (HEIGHT, HEIGHT + 1):
        for owner in [DELEGATOR, *modules]:
            record.query("bank", b"\x02\x14" + owner + b"uosmo", h)
        for key in (b"\x21" + operator, b"\x31" + delegator + operator,
                    b"\x11" + operator, b"\x12", b"\x61",
                    b"\x51", b"\x22\x14" + CONSENSUS, *ranks):
            record.query("staking", key, h)
        for key in (b"\x00", b"\x02" + operator, b"\x06" + operator,
                    b"\x04" + operator + delegator):
            record.query("distribution", key, h)
        for period in (218_016, 218_026, 218_027):
            record.query("distribution", b"\x05" + operator + period.to_bytes(8, "little"), h)
        prune = b"\x50" + (h + 1 - 10_000).to_bytes(8, "big")
        record.query("staking", prune, h)
        record.query("staking", prune, h + 1)
    for h in (HEIGHT, HEIGHT + 1, HEIGHT + 2):
        record.query("staking", b"\x50" + h.to_bytes(8, "big"), h)
    dest = record.CRATE / f"tests/fixtures/delegate-{HEIGHT}.json"
    dest.write_text(json.dumps(record.RESULTS, sort_keys=True, separators=(",", ":")) + "\n")


if __name__ == "__main__":
    if len(sys.argv) != 2 or not sys.argv[1].startswith("https://"):
        sys.exit("Usage: python3 scripts/record_delegate.py HTTPS_RPC_URL")
    main()
