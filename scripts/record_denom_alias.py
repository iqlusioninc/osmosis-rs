"""Record transfer escrow and packet proofs for the v33 denomination alias."""

import json
import sys

import record

WBTC = b"factory/osmo1z0qrq605sjgcqpylfl4aa6s90x738j7m58wyatt0tdzflg2ha26q67k743/wbtc"
PACKET = b"/ports/transfer/channels/channel-251/sequences/186624"


def main():
    record.HEIGHT = 79_266_736
    record.HASH = "B1277EE6DD68ECFC9815A648E37118DE24C3EC9AC36B9B5B192205FB46B25817"
    record.record_chain()
    record.query("transfer", b"params")
    for height in (record.HEIGHT, record.HEIGHT + 1):
        record.query("transfer", b"totalEscrowForDenom/" + WBTC, height)
        for prefix in (b"receipts", b"acks"):
            record.query("ibc", prefix + PACKET, height)
    dest = record.CRATE / "tests/fixtures/denom-alias-79266736.json"
    dest.write_text(json.dumps(record.RESULTS, sort_keys=True, separators=(",", ":")) + "\n")


if __name__ == "__main__":
    if len(sys.argv) != 2 or not sys.argv[1].startswith("https://"):
        sys.exit("Usage: python3 scripts/record_denom_alias.py HTTPS_RPC_URL")
    main()
