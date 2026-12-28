"""Record the taker fee agreement and resulting accruals at 79,261,677."""

import json
import sys
import time

import record

HEIGHT = 79_261_676
HASH = "20C903EEC12BC51F0F560360498A691F82A5D07157195D0DBBEC68F79AAA78B6"
FEES = (
    b"uosmo",
    b"ibc/498A0751C798A0D9A389AA3691123DADA57DAA4FE165D5C75894505B876BA6E4",
    b"ibc/75345531D87BD90BF108BE7240BD721CB2CB0A1F16D4EBA71B09EC3C43E15C8F",
    b"ibc/297C64CC42B5A8D8F82FE2EBE208A6FE8F94B86037FA28C4529A23701C228F7A",
)


# These earlier signed transitions reuse the router's input and output
# denominations from the corresponding directional taker fee keys.
PARENTS = (
    "osmosis-79255001", "exact-out-79255042", "protocol-79255110",
    "native-79255657", "replay-79256000",
)
# Registered pool keys in both alloyed-asset parents. The prefix and each
# key plus NUL prove the next entry or the end of the range.
ALLOYS = (
    b"1868|factory/osmo1z6r6qdknhgsc0zeracktgpcxf43j6sekq07nw8sxduc9lg0qjjlqfu25e3/alloyed/allBTC",
    b"1925|factory/osmo1n3n75av8awcnw4jl62n3l48e6e4sxqmaf97w5ua6ddu4s475q5qq9udvx4/alloyed/allSOL",
    b"2242|factory/osmo10pk4crey8fpdyqd62rsau0y02e3rk055w5u005ah6ly7k849k5tsf72x40/alloyed/allDOGE",
    b"2243|factory/osmo1cranx3twqxfrgeqvgsu262gy54vafpc9xap6scye99v244zl970s7kw2sz/alloyed/allBCH",
    b"2244|factory/osmo1csp8fk353hnq2tmulklecxpex43qmjvrkxjcsh4c3eqcw2vjcslq5jls9v/alloyed/allLTC",
    b"2434|factory/osmo1qnglc04tmhg32uc4kxlxh55a5cmhj88cpa3rmtly484xqu82t79sfv94w0/alloyed/allXRP",
)


def route_inputs():
    base = record.CRATE / "tests/fixtures"
    for name in PARENTS:
        height = int(name.split("-")[-1])
        denoms = set()
        for path in json.loads((base / (name + ".json")).read_bytes()):
            if not path.startswith("/abci_query?path=%22/store/poolmanager/key%22&data=0x047c"):
                continue
            if not path.endswith(f"&height={height}&prove=true"):
                continue
            key = bytes.fromhex(path.split("=0x")[1].split("&")[0])
            _, token_in, token_out = key.split(b"|")
            denoms.update((token_in, token_out))
        if not denoms:
            raise ValueError(f"missing directional fees in {name}")
        for token in sorted(denoms):
            record.query("poolmanager", b"\x0b|" + token, height)
        if any(b"/alloyed/" in token for token in denoms):
            record.query("poolmanager", b"\x0c", height)
            for key in ALLOYS:
                record.query("poolmanager", b"\x0c|" + key + b"\0", height)


def main(interval):
    record.HEIGHT = HEIGHT
    record.HASH = HASH
    fetch = record.fetch

    def paced(path):
        time.sleep(interval)
        return fetch(path)

    record.fetch = paced
    record.record_chain()
    for denom in FEES:
        record.query("poolmanager", b"\x0b|" + denom, HEIGHT)
        key = b"\x0a|" + FEES[2] + b"|" + denom
        for h in (HEIGHT, HEIGHT + 1):
            record.query("poolmanager", key, h)
    dest = record.CRATE / f"tests/fixtures/fee-shares-{HEIGHT}.json"
    dest.write_text(json.dumps(record.RESULTS, sort_keys=True, separators=(",", ":")) + "\n")
    record.RESULTS.clear()
    route_inputs()
    dest = record.CRATE / "tests/fixtures/fee-share-inputs.json"
    dest.write_text(json.dumps(record.RESULTS, sort_keys=True, separators=(",", ":")) + "\n")


if __name__ == "__main__":
    if len(sys.argv) != 2 or not sys.argv[1].startswith("https://"):
        sys.exit("Usage: python3 scripts/record_fee_shares.py HTTPS_RPC_URL")
    main(2.3)
