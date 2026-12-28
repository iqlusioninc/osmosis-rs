"""Record osmosis-1 arithmetic TWAP and quote proofs for the swap route at 79,256,259."""

import json
import sys

import record

HEIGHT = 79_256_258
HASH = "0DDF47B528D47F82E9BA103A8C201423238BE8443A52438CE6EFEBD0230B2CB1"
PAIRS = (
    (1, "ibc/27394FB092D2ECCD56123C74F36E4C1F926001CEADA9CA97EA622B25F41E5EB2"),
    (1221, "ibc/498A0751C798A0D9A389AA3691123DADA57DAA4FE165D5C75894505B876BA6E4"),
)
STARTS = ("2026-12-27T14:10:00.123456789", "2026-12-27T14:17:10.000000000")


def main():
    record.HEIGHT, record.HASH = HEIGHT, HASH
    record.record_chain(count=1)
    for pool, denom in PAIRS:
        record.query("twap", f"recent_twap|{pool:020}|{denom}|uosmo".encode())
        for start in STARTS:
            # Go's exclusive time suffix sorts immediately after start.
            key = f"historical_pool_index|{pool}|{denom}|uosmo|{start}."
            if record.query("twap", key.encode())["value"] is not None:
                raise ValueError("expected an absent timestamp suffix")
    for pool, _ in PAIRS:
        record.query("gamm", b"\x02" + pool.to_bytes(8, "big"))
    record.query("poolmanager", b"\x021221")
    record.query("concentratedliquidity", b"\x031221")
    record.query("params", b"poolmanager/DefaultTakerFee")
    for source, target in ((PAIRS[1][1], "uosmo"), ("uosmo", PAIRS[0][1])):
        record.query("poolmanager", f"\x04|{source}|{target}".encode())
    # Start just above the current tick of pool 1221.
    prefix = b"\x01" + (1221).to_bytes(8, "big")
    for tick in (-16_668_818,):
        key = prefix + b"\x05" + tick.to_bytes(8, "big", signed=True) + b"\x00"
        if record.query("concentratedliquidity", key)["value"] is not None:
            raise ValueError("expected a gap between ticks")
    dest = record.CRATE / f"tests/fixtures/twap-{HEIGHT}.json"
    dest.write_text(json.dumps(record.RESULTS, sort_keys=True, separators=(",", ":")) + "\n")


if __name__ == "__main__":
    if len(sys.argv) != 2 or not sys.argv[1].startswith("https://"):
        sys.exit("Usage: python3 scripts/record_twap.py HTTPS_RPC_URL")
    main()
