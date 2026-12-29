"""Capture an allowance-limited delegated uosmo transfer and its grant update."""

import hashlib
import json
import sys

import record


def main():
    record.HEIGHT = 79_257_817
    record.HASH = "48C716BB792E72F57CBB132C4234E0582D820B6610B959FCEE52843A70276953"
    record.record_chain(count=2)
    record.memo_params()
    owner = bytes.fromhex("262f1b5b74c3a9e752dbfd18c1ec5cce44c20fe1")
    delegate = bytes.fromhex("d110f95ac9d3a9641ad6179f6491a7134853eb27")
    grant = b"\x01\x14" + owner + b"\x14" + delegate + b"/cosmos.bank.v1beta1.MsgSend"
    collector = hashlib.sha256(b"fee_collector").digest()[:20]
    record.query("bank", b"\x00")
    record.query("bank", b"\x05")
    record.query("bank", b"\x04uosmo")
    record.query("tokenfactory", b"denoms|uosmo|beforesendhook")
    for height in (record.HEIGHT, record.HEIGHT + 1):
        record.query("authz", grant, height)
        for address in (owner, delegate):
            record.query("acc", b"\x01" + address, height)
        for address in (owner, delegate, collector):
            record.query("bank", b"\x02\x14" + address + b"uosmo", height)
        record.account_index(4_692_522, height)
        record.query("wasm", b"\x08", height)
    dest = record.CRATE / f"tests/fixtures/authz-send-{record.HEIGHT}.json"
    dest.write_text(json.dumps(record.RESULTS, sort_keys=True, separators=(",", ":")) + "\n")


if __name__ == "__main__":
    if len(sys.argv) != 2 or not sys.argv[1].startswith("https://"):
        sys.exit("Usage: python3 scripts/record_authz_send.py HTTPS_RPC_URL")
    main()
