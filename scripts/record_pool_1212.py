"""Record both directions of the v33 contract pool used at 79,292,500."""

import json
import sys

import record


def main():
    record.HEIGHT = 79_292_499
    record.HASH = "47447EB27F3A06831B84D31BD26C9D27B71973DD3C65DF0AF26C312914837D08"
    record.record_chain(count=1)
    pool = (1212).to_bytes(8, "big")
    record.query("gamm", b"\x02" + pool)
    record.query("poolmanager", b"\x021212")
    record.query("cosmwasmpool", b"\x01" + pool)
    usdc = b"ibc/498A0751C798A0D9A389AA3691123DADA57DAA4FE165D5C75894505B876BA6E4"
    other = b"ibc/D189335C6E4A68B513C10AB227BF1C1D38C746766278BA3EEB4FB14124F1D858"
    for first, second in ((usdc, other), (other, usdc)):
        record.query("poolmanager", b"\x04|" + first + b"|" + second)
    dest = record.CRATE / f"tests/fixtures/pool-1212-{record.HEIGHT}.json"
    dest.write_text(json.dumps(record.RESULTS, sort_keys=True, separators=(",", ":")) + "\n")


if __name__ == "__main__":
    if len(sys.argv) != 2 or not sys.argv[1].startswith("https://"):
        sys.exit("Usage: python3 scripts/record_pool_1212.py HTTPS_RPC_URL")
    main()
