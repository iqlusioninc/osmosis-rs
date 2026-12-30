"""Record the client recovery executed by governance proposal 1074."""

import json
import sys

import record


def main():
    height = 79_042_035
    record.HEIGHT = height
    record.HASH = "7639371DA1EDCF52C14538D4C3B33224D0EC4784C2B601FBB9961968C8807CC6"
    record.record_chain()
    subject = b"clients/07-tendermint-3681/"
    substitute = b"clients/07-tendermint-3782/"
    state = b"consensusStates/1-12827134"
    index = b"iterateConsensusStates" + (1).to_bytes(8, "big") + (12_827_134).to_bytes(8, "big")
    record.query("ibc", b"clientParams")
    record.query("ibc", subject + b"consensusStates/1-12090071")
    for h in (height, height + 1):
        record.query("gov", b"\x00" + (1074).to_bytes(8, "big"), h)
        record.query("ibc", subject + b"clientState", h)
        record.query("ibc", substitute + b"clientState", h)
    for key in (state, state + b"/processedHeight", state + b"/processedTime", index):
        record.query("ibc", substitute + key)
        record.query("ibc", subject + key)
        record.query("ibc", subject + key, height + 1)
    dest = record.CRATE / f"tests/fixtures/recovery-{height}.json"
    dest.write_text(json.dumps(record.RESULTS, sort_keys=True, separators=(",", ":")) + "\n")


if __name__ == "__main__":
    if len(sys.argv) != 2 or not sys.argv[1].startswith("https://"):
        sys.exit("Usage: python3 scripts/record_recovery.py HTTPS_RPC_URL")
    main()
