"""Record a signed native bank multi-send and its seven recipients."""

import hashlib
import json
import sys

import record

HEIGHT = 79_222_445
HASH = "5C2AF5BE53947A37FA1741E8D6B30DCC3196BE19CCB135FCCFB7276F5E435D4E"
ACCOUNTS = (
    "f2afb1052fc50ab1520966ddc2a1d025cec03439",
    "79b0aa2023c807ebb12654879d1e895e3c26f4c9",
    "9dc0b23f495a51ae596f37b7b61266c8758316fc",
    "1039d164d049f12d193c3f94bba3363bb899749b",
    "429056fb6ee6e5e9196e6d779007900a25220f6d",
    "5c62568f6c376a4e734094d938066bae1049f998",
    "755cd3d1ee477b106f17e7987c490258e41b42f8",
    "2d4e8770bf92937f58ff888fc40fa9d26b3d815e",
)


def main():
    record.HEIGHT, record.HASH = HEIGHT, HASH
    record.record_chain(count=2)
    record.memo_params()
    fee_account = hashlib.sha256(b"fee_collector").digest()[:20]
    record.query("bank", b"\x02\x14" + fee_account + b"uosmo")
    record.query("bank", b"\x05")
    record.query("bank", b"\x04uosmo")
    record.query("tokenfactory", b"denoms|uosmo|beforesendhook")
    for owner in ACCOUNTS:
        address = bytes.fromhex(owner)
        record.query("acc", b"\x01" + address)
        for h in (HEIGHT, HEIGHT + 1):
            record.query("bank", b"\x02\x14" + address + b"uosmo", h)
    dest = record.CRATE / f"tests/fixtures/multisend-{HEIGHT}.json"
    dest.write_text(json.dumps(record.RESULTS, sort_keys=True, separators=(",", ":")) + "\n")


if __name__ == "__main__":
    if len(sys.argv) != 2 or not sys.argv[1].startswith("https://"):
        sys.exit("Usage: python3 scripts/record_multisend.py HTTPS_RPC_URL")
    main()
