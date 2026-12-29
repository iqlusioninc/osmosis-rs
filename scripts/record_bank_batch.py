"""Record the signed nine-send bank transaction and all changed balances."""

import hashlib
import json
import sys

import record

OWNER = bytes.fromhex("f3c2fc3884c593d99d637555bdd337cf1aa810fa")
USDC = b"factory/osmo147h5x9pcj7lm0cttlaefx6sqq5vdfnmwfcqxkmjd7exqm9gc7grqhr75m0/alloyed/allUSDC"
OSMO = b"uosmo"
RECIPIENTS = [
    "530955e13c69715edf8e3a0024c7b994264e65d4",
    "d635a6d19296b610d907c7a7dfd8f4e8de92e9ff",
    "817085d589ed3ca0f07de68c4cd0461022e2ead4",
    "0d79925b08d9499e6899af5092a8eb7c502a8253",
    "04170f9f2dc4cfbfc6ce530ca0ef5d4de01cd786",
    "31602098abe30a92d9ae054f5f7e7948eb6539c8",
]


def main():
    record.HEIGHT = 79_268_404
    record.HASH = "5E821271920086CD9015503BD21057F200639407241D0AAE029F6336FEA6A51D"
    record.record_chain()
    record.query("acc", b"\x01" + OWNER)
    record.query("bank", b"\x00")
    record.query("bank", b"\x05")
    collector = hashlib.sha256(b"fee_collector").digest()[:20]
    record.query("bank", b"\x02\x14" + collector + OSMO)
    for denom in (OSMO, USDC):
        record.query("tokenfactory", b"denoms|" + denom + b"|beforesendhook")
    balances = [(OWNER, OSMO), (OWNER, USDC)]
    for i, addr in enumerate(RECIPIENTS):
        recipient = bytes.fromhex(addr)
        record.query("acc", b"\x01" + recipient)
        balances.append((recipient, OSMO))
        if i >= 3:
            balances.append((recipient, USDC))
    for address, denom in balances:
        for height in (record.HEIGHT, record.HEIGHT + 1):
            record.query("bank", b"\x02\x14" + address + denom, height)
    dest = record.CRATE / "tests/fixtures/bank-batch-79268404.json"
    dest.write_text(json.dumps(record.RESULTS, sort_keys=True, separators=(",", ":")) + "\n")


if __name__ == "__main__":
    if len(sys.argv) != 2 or not sys.argv[1].startswith("https://"):
        sys.exit("Usage: python3 scripts/record_bank_batch.py HTTPS_RPC_URL")
    main()
