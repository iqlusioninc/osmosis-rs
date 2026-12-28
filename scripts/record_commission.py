"""Record Osmosis self-delegation rewards followed by validator commission."""

import hashlib
import json
import sys

import record

HEIGHT = 79_241_362
HASH = "75BFCCF20C07E7FD13235E786182DFC514D90875C3D07AD10EA6F7073C73591D"
VALIDATOR = bytes.fromhex("fecc3c9ba6e63d9efc15701a810f02ecaf71e663")
RECIPIENT = bytes.fromhex("1cfed4b16d04f1049b43c8d4715f60f1c5b61e0e")


def main():
    record.HEIGHT, record.HASH = HEIGHT, HASH
    record.record_chain()
    operator = b"\x14" + VALIDATOR
    record.query("staking", b"\x21" + operator)
    record.query("staking", b"\x31" + operator + operator)
    record.query("distribution", b"\x03" + operator)
    record.query("distribution", b"\x08" + operator + (76_549_690).to_bytes(8, "big"))
    record.query("acc", b"\x01" + RECIPIENT)
    collector = hashlib.sha256(b"fee_collector").digest()[:20]
    module = hashlib.sha256(b"distribution").digest()[:20]
    record.query("bank", b"\x02\x14" + collector + b"uosmo")
    for height in (HEIGHT, HEIGHT + 1):
        record.query("acc", b"\x01" + VALIDATOR, height)
        for account in (VALIDATOR, RECIPIENT, module):
            record.query("bank", b"\x02\x14" + account + b"uosmo", height)
        record.query("distribution", b"\x00", height)
        for prefix in (b"\x02", b"\x06", b"\x07"):
            record.query("distribution", prefix + operator, height)
        record.query("distribution", b"\x04" + operator + operator, height)
        for period in (16_997, 18_166, 18_167):
            record.query("distribution", b"\x05" + operator + period.to_bytes(8, "little"), height)
    dest = record.CRATE / f"tests/fixtures/commission-{HEIGHT}.json"
    dest.write_text(json.dumps(record.RESULTS, sort_keys=True, separators=(",", ":")) + "\n")


if __name__ == "__main__":
    if len(sys.argv) != 2 or not sys.argv[1].startswith("https://"):
        sys.exit("Usage: python3 scripts/record_commission.py HTTPS_RPC_URL")
    main()
