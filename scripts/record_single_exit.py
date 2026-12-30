"""Record the join and single-token exit from the four-asset pool 679."""

import hashlib
import json
import sys

import record


def main():
    record.HEIGHT = 79_292_972
    record.HASH = "9A6BECCBA16364601ED464351915EA368E525D82F137A5549859CBC07DEAFB93"
    record.record_chain()
    owner = bytes.fromhex("4daa51aed18e538cb163d1e1a4eb19c2112b21cc")
    pool = bytes.fromhex("ff07eecdee429c9a3984116fa48fbb8395f5cdb32aacc899e1d1edd465f6bfaa")
    issuer = hashlib.sha256(b"gamm").digest()[:20]
    collector = hashlib.sha256(b"fee_collector").digest()[:20]
    record.query("acc", b"\x01" + owner)
    for account in (owner, collector):
        record.query("bank", b"\x02\x14" + account + b"uosmo")
    shares = b"gamm/pool/679"
    record.query("bank", b"\x02\x14" + issuer + shares)
    for height in (record.HEIGHT, record.HEIGHT + 1):
        record.query("gamm", b"\x02" + (679).to_bytes(8, "big"), height)
        record.query("bank", b"\x00" + shares, height)
        record.query("bank", b"\x02\x14" + owner + shares, height)
        for denom in (
            b"ibc/0E43EDE2E2A3AFA36D0CD38BDDC0B49FECA64FA426A82E102F304E430ECF46EE",
            b"ibc/8242AD24008032E457D2E12D46588FD39FB54FB29680C6C7663D296B383C37C4",
            b"ibc/BE1BB42D4BE3C30D50B68D7C41DB4DFCE9678E8EF8C539F6E6A9345048894FCC",
            b"ibc/D189335C6E4A68B513C10AB227BF1C1D38C746766278BA3EEB4FB14124F1D858",
        ):
            record.query("bank", b"\x02\x20" + pool + denom, height)
            if height == record.HEIGHT:
                record.query("gamm", b"\x03" + denom)
                record.query("bank", b"\x02\x14" + owner + denom)
    dest = record.CRATE / f"tests/fixtures/single-exit-{record.HEIGHT}.json"
    dest.write_text(json.dumps(record.RESULTS, sort_keys=True, separators=(",", ":")) + "\n")


if __name__ == "__main__":
    if len(sys.argv) != 2 or not sys.argv[1].startswith("https://"):
        sys.exit("Usage: python3 scripts/record_single_exit.py HTTPS_RPC_URL")
    main()
