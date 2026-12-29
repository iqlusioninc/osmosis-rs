"""Record a signed Wasm payment after deduction of the transaction fee."""

import hashlib
import json
import sys

import record

OWNER = bytes.fromhex("156415d3479860c0f6102a4b1dbd91cb6654eae7")
CONTRACT = bytes.fromhex("7f636add968fb18ade66c2dd509689bc30d50b5750f667f796c687b3f0a0018b")


def main():
    record.HEIGHT = 79_267_887
    record.HASH = "D56298EC1B073D1B40EF9A86682631F900A84766B1D370E4BE0D51CC6CD0ACB3"
    record.record_chain()
    record.memo_params()
    record.query("acc", b"\x01" + CONTRACT)
    record.query("wasm", b"\x02" + CONTRACT)
    record.query("bank", b"\x05")
    # Bind the native send-override lookup to the signed bank root.
    record.query("bank", b"\x00")
    record.query("tokenfactory", b"denoms|uosmo|beforesendhook")
    collector = hashlib.sha256(b"fee_collector").digest()[:20]
    for height in (record.HEIGHT, record.HEIGHT + 1):
        record.query("acc", b"\x01" + OWNER, height)
        for address in (OWNER, collector):
            record.query("bank", b"\x02\x14" + address + b"uosmo", height)
    record.query("wasm", b"\x08", record.HEIGHT + 1)
    record.account_index(4_709_249, record.HEIGHT + 1)
    dest = record.CRATE / "tests/fixtures/attached-funds-79267887.json"
    dest.write_text(json.dumps(record.RESULTS, sort_keys=True, separators=(",", ":")) + "\n")


if __name__ == "__main__":
    if len(sys.argv) != 2 or not sys.argv[1].startswith("https://"):
        sys.exit("Usage: python3 scripts/record_attached_funds.py HTTPS_RPC_URL")
    main()
