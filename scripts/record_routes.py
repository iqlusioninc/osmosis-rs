"""Capture v33 multi-hop reference estimates at the same height as the pool proofs."""

import base64
import json
import sys
import time

import record

ATOM = "ibc/27394FB092D2ECCD56123C74F36E4C1F926001CEADA9CA97EA622B25F41E5EB2"
POOL_833_TOKEN0 = "ibc/D176154B0C63D1F9C6DCFB4F70349EBF2E2B5A87A05902F57A6AE92B863E9AEC"
POOL_1136_TOKEN0 = "ibc/C140AFD542AE77BD7DCC83F13FDD8C5E5BB8C4929785E6EC2F4C636F98F17901"


def varint(n):
    data = bytearray()
    while n >= 128:
        data.append(n & 127 | 128)
        n >>= 7
    return bytes(data + bytes([n]))


def field(tag, data):
    return varint(tag * 8 + 2) + varint(len(data)) + data


def quote(ids, tokens, amount, exact_in):
    # Use the native messages over ABCI. The primitive exact-output REST
    # adapter in v33 drops the route instead of passing it to the keeper.
    labels = tokens[1:] if exact_in else tokens[:-1]
    direction = "In" if exact_in else "Out"
    trade = str(amount) + (tokens[0] if exact_in else tokens[-1])
    routes = b"".join(
        field(4 if exact_in else 3, b"\x08" + varint(i) + field(2, denom.encode()))
        for i, denom in zip(ids, labels, strict=True)
    )
    payload = field(3, trade.encode()) + routes if exact_in else routes + field(4, trade.encode())
    path = ("/abci_query?path=%22/osmosis.poolmanager.v1beta1.Query/"
            f"EstimateSwapExactAmount{direction}%22&data=0x{payload.hex()}"
            f"&height={record.HEIGHT}&prove=false")
    response = record.fetch(path)["response"]
    # These are test expectations. Keep them separate from authenticated inputs.
    del record.RESULTS[path]
    if response["code"] or int(response["height"]) != record.HEIGHT:
        raise ValueError(response.get("log", "wrong response height"))
    raw = base64.b64decode(response["value"], validate=True)
    if raw != field(1, raw[2:]) or not raw[2:].isdigit():
        raise ValueError("expected one SDK integer")
    return dict(pools=ids, tokens=tokens, amount=str(amount), exact_in=exact_in,
                expected=raw[2:].decode())


def main():
    path = record.CRATE / "tests/fixtures"
    cases = []
    for ids, tokens, left, right in [
        ([2, 1], ["uion", "uosmo", ATOM], 1_000_000, 1_000_000),
        ([833, 2], [POOL_833_TOKEN0, "uosmo", "uion"], 500_000_000, 9_000_000),
        ([1136, 1, 833], [POOL_1136_TOKEN0, ATOM, "uosmo", POOL_833_TOKEN0], 20_000, 1_000_000),
    ]:
        for forward in [True, False]:
            pools = ids if forward else ids[::-1]
            denoms = tokens if forward else tokens[::-1]
            for exact_in in [True, False]:
                specified = left if forward == exact_in else right
                time.sleep(.3)
                case = quote(pools, denoms, specified, exact_in)
                cases.append(case)
                print(pools, exact_in, case["expected"], flush=True)

    record.query("concentratedliquidity",
                 b"\x01" + (1136).to_bytes(8, "big") + b"\x06"
                 + (1_009_425).to_bytes(8, "big") + b"\x00")
    for a, b in [(ATOM, POOL_1136_TOKEN0), (POOL_1136_TOKEN0, ATOM)]:
        record.query("poolmanager", f"\x04|{a}|{b}".encode())
    (path / f"routes-{record.HEIGHT}.json").write_text(
        json.dumps(record.RESULTS, sort_keys=True, separators=(",", ":")) + "\n")
    (path / f"go-routes-{record.HEIGHT}.json").write_text(json.dumps(cases, indent=2) + "\n")


if __name__ == "__main__":
    if len(sys.argv) != 2 or not sys.argv[1].startswith("https://"):
        sys.exit("Usage: python3 scripts/record_routes.py HTTPS_RPC_URL")
    main()
