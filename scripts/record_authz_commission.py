"""Record a delegated validator commission with a separate withdrawal account."""

import hashlib
import json
import sys

import record


def main():
    record.HEIGHT = 79_271_696
    record.HASH = "3AA8BBCD62484517822174A8B21EEC133F424F48DC6E8918EB0EF37495BD45DF"
    record.record_chain(count=2)
    record.memo_params()
    delegate = bytes.fromhex("7b959e6170b5c56eaf9fc3a5612774f59d787507")
    operator = bytes.fromhex("9cfbeb53e474ca5c3751cff0906f413e298a831c")
    recipient = bytes.fromhex("0f9a7dce4b5e202646a1b2bb4213888d7d5ddd29")
    url = b"/cosmos.distribution.v1beta1.MsgWithdrawValidatorCommission"
    grant = b"\x01\x14" + operator + b"\x14" + delegate + url
    module = hashlib.sha256(b"distribution").digest()[:20]
    collector = hashlib.sha256(b"fee_collector").digest()[:20]
    record.query("bank", b"\x02\x14" + collector + b"uosmo")
    record.query("acc", b"\x01" + recipient)
    record.query("distribution", b"\x03\x14" + operator)
    for height in (record.HEIGHT, record.HEIGHT + 1):
        record.query("authz", grant, height)
        record.query("acc", b"\x01" + delegate, height)
        record.account_index(3_150_503, height)
        record.query("wasm", b"\x08", height)
        for account in (delegate, operator, recipient, module):
            record.query("bank", b"\x02\x14" + account + b"uosmo", height)
        for prefix in (b"\x02", b"\x07"):
            record.query("distribution", prefix + b"\x14" + operator, height)
    dest = record.CRATE / f"tests/fixtures/authz-commission-{record.HEIGHT}.json"
    dest.write_text(json.dumps(record.RESULTS, sort_keys=True, separators=(",", ":")) + "\n")


if __name__ == "__main__":
    if len(sys.argv) != 2 or not sys.argv[1].startswith("https://"):
        sys.exit("Usage: python3 scripts/record_authz_commission.py HTTPS_RPC_URL")
    main()
