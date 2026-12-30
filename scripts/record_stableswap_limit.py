"""Record the signed v33 pool and failed multi-hop swap at height 79,300,581."""

import json
import sys

import record

HEIGHT = 79_300_580
HASH = "73F83DA0CEA060784C41C1D54FD9DBD665C1DD5F296D5E731B96235EEDD89001"
INPUT = "ibc/27394FB092D2ECCD56123C74F36E4C1F926001CEADA9CA97EA622B25F41E5EB2"
OUTPUT = "ibc/FA602364BEC305A696CBDF987058E99D8B479F0318E47314C49173E8838C5BAC"


def main():
    record.HEIGHT, record.HASH = HEIGHT, HASH
    record.record_chain()
    pair = f"\x04|{INPUT}|{OUTPUT}"
    if record.query("poolmanager", pair.encode())["value"] is None:
        record.query("params", b"poolmanager/DefaultTakerFee")
    for height in (HEIGHT, HEIGHT + 1):
        record.query("gamm", b"\x02" + (944).to_bytes(8, "big"), height)
    dest = record.CRATE / f"tests/fixtures/stableswap-limit-{HEIGHT}.json"
    dest.write_text(json.dumps(record.RESULTS, sort_keys=True, separators=(",", ":")) + "\n")


if __name__ == "__main__":
    if len(sys.argv) != 2 or not sys.argv[1].startswith("https://"):
        sys.exit("Usage: python3 scripts/record_stableswap_limit.py HTTPS_RPC_URL")
    main()
