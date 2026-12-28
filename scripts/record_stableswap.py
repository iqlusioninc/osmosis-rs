"""Record the signed Stableswap pool and six price pairs at 79,256,208."""

import itertools
import json
import sys

import record

HEIGHT = 79_256_207
HASH = "F1A60F781F714C4A72DE68B8D37E5283DD5F3048A608C254DCB4979BABA74A43"
ID = 3700
DENOMS = (
    "factory/osmo1z6r6qdknhgsc0zeracktgpcxf43j6sekq07nw8sxduc9lg0qjjlqfu25e3/alloyed/allBTC",
    "ibc/0EF15DF2F02480ADE0BB6E85D9EBB5DAEA2836D3860E9F97F9AADE4F57A31AA0",
    "ibc/785AFEC6B3741100D15E7AF01374E3C4C36F24888E96479B1C33F5C71F364EF9",
    "ibc/BE1BB42D4BE3C30D50B68D7C41DB4DFCE9678E8EF8C539F6E6A9345048894FCC",
)


def main():
    record.HEIGHT, record.HASH = HEIGHT, HASH
    record.record_chain()
    pair = f"\x04|{DENOMS[2]}|{DENOMS[1]}"
    if record.query("poolmanager", pair.encode())["value"] is None:
        record.query("params", b"poolmanager/DefaultTakerFee")
    for h in (HEIGHT, HEIGHT + 1):
        record.query("gamm", b"\x02" + ID.to_bytes(8, "big"), h)
        for a, b in itertools.combinations(DENOMS, 2):
            record.query("twap", f"recent_twap|{ID:020}|{a}|{b}".encode(), h)
            if h == HEIGHT + 1:
                history = f"historical_pool_index|{ID}|{a}|{b}|2026-12-27T14:17:26.425529161"
                record.query("twap", history.encode(), h)
    dest = record.CRATE / f"tests/fixtures/stableswap-{HEIGHT}.json"
    dest.write_text(json.dumps(record.RESULTS, sort_keys=True, separators=(",", ":")) + "\n")


if __name__ == "__main__":
    if len(sys.argv) != 2 or not sys.argv[1].startswith("https://"):
        sys.exit("Usage: python3 scripts/record_stableswap.py HTTPS_RPC_URL")
    main()
