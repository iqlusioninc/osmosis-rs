"""Record single-signer MsgDelegate gas cases against a verified archive."""

import hashlib
import json
import sys
import time

import record

# The parent height and block hash bind every proof in a recording.
# Each delegation needs the prior historical rewards and the first slash
# index lookup at the height of its starting info.
CASES = [
    (79_262_160, "639C4FA3BD4F124851A57254EF767CBEE72BAFCC2E172DBB5F3725A07D1F5E69",
     "0a7c9929aa55603a79309aae18c379f80b9b884f",
     "c9d513b1550631759760c29cf1d7fc0574a2196b", [1_860_175], 79_261_816),
    (79_262_319, "D9F6F38CEE8B697BA44110029235042421742BF1D95E6C69BE289D7665032746",
     "e2faad9bd269b0f591a298c8d3f4eece83134d70",
     "8bc7ef356d40a2491090b5c638c9582bfa0c8b88", [82_240], 79_262_291),
]


def capture(height, anchor, owner, validator, periods, start):
    record.HEIGHT, record.HASH = height, anchor
    record.RESULTS.clear()
    record.record_chain()
    owner = bytes.fromhex(owner)
    delegator = b"\x14" + owner
    op = b"\x14" + bytes.fromhex(validator)
    for store, key in [
        ("acc", b"\x00"),
        ("params", b"smartaccount/IsSmartAccountActive"),
        ("txfees", b"base_denom"),
        ("tokenfactory", b"denoms|uosmo|beforesendhook"),
        ("wasm", b"\x08"),
        ("staking", b"\x51"),
        ("staking", b"\x21" + op),
        ("staking", b"\x31" + delegator + op),
        ("distribution", b"\x00"),
        ("distribution", b"\x02" + op),
        ("distribution", b"\x03" + delegator),
        ("distribution", b"\x04" + op + delegator),
        ("distribution", b"\x06" + op),
        ("distribution", b"\x08" + op + start.to_bytes(8, "big")),
    ]:
        record.query(store, key)
    for period in periods:
        record.query("distribution", b"\x05" + op + period.to_bytes(8, "little"))
    modules = [b"fee_collector", b"distribution", b"bonded_tokens_pool"]
    for address in [owner] + [hashlib.sha256(m).digest()[:20] for m in modules]:
        record.query("acc", b"\x01" + address)
        record.query("bank", b"\x02\x14" + address + b"uosmo")
    if height == 79_262_319:
        record.query("acc", b"\x01" + owner, height + 1)
        collector = hashlib.sha256(b"fee_collector").digest()[:20]
        for address in (owner, collector):
            record.query("bank", b"\x02\x14" + address + b"uosmo", height + 1)
        for key in (b"\x21" + op, b"\x31" + delegator + op):
            record.query("staking", key, height + 1)
    dest = record.CRATE / f"tests/fixtures/delegate-gas-{height}.json"
    dest.write_text(json.dumps(record.RESULTS, sort_keys=True, separators=(",", ":")) + "\n")


def main():
    fetch = record.fetch

    def paced(path):
        time.sleep(2.3)
        return fetch(path)

    record.fetch = paced
    for case in CASES:
        capture(*case)


if __name__ == "__main__":
    if len(sys.argv) != 2 or not sys.argv[1].startswith("https://"):
        sys.exit("Usage: python3 scripts/record_delegate_gas.py HTTPS_RPC_URL")
    main()
