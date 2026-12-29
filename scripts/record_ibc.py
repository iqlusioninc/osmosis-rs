"""Record v33 Tendermint client updates and the corresponding state proofs."""

import base64
import json
import sys

import record
import record_slashing

CASES = [
    (79_255_004, "C1C2E21915DA6464ABA3BBB88949C0E7528E33DB68EA48DC2926024E2EBF2A53",
     2787, "0-68407586", "0-68411633", "0-62747018", "a025587eaaabe0758dd1ab8f738d47fadd5e8914", 1_116_525),
    (79_255_006, "388109C544A0727ACF4E42CA082789A41060D4D8A318372057E47878FF82B53F",
     3589, "1-8487148", "1-8488706", "1-8045640", "4a20504c61d2b3f63af264925259c67ecab5f7ef", 3_599_953),
    (79_255_025, "9E37CEF07B6FFE3D739E42BF936A15DCAE62EA7AF9E4434BC4CD4FF05C228B9F",
     3499, "1-9248586", "1-9249210", "1-9218505", "26cb565b424f1849387f8eb8e94b21a21ff1d727", 3_530_798),
]


def history(h):
    return b"\x50" + h.to_bytes(8, "big")


def consensus(height):
    return f"consensusStates/{height}".encode()


def update_keys(height):
    revision, block = map(int, height.split("-"))
    suffix = consensus(height)
    return [
        suffix, suffix + b"/processedTime", suffix + b"/processedHeight",
        b"iterateConsensusStates" + revision.to_bytes(8, "big") + block.to_bytes(8, "big"),
    ]


def capture(parent, anchor, client, trusted, new, oldest, signer_hex, number):
    record.HEIGHT, record.HASH = parent, anchor
    record.RESULTS.clear()
    record.record_chain()
    record.memo_params()
    height = parent + 1
    vals = record.validators_at(parent)

    def read(key, h):
        record.query("slashing", key, h)
        path = next(reversed(record.RESULTS))
        return base64.b64decode(record.RESULTS[path]["response"]["value"] or "")

    record_slashing.collect(parent, 1, read, vals)
    if client == 2787:
        addr = bytes.fromhex(vals[6]["address"])
        read(b"\x01\x14" + addr, height)
        read(b"\x10\x14" + addr + (58).to_bytes(8, "little"), height)

    signer = bytes.fromhex(signer_hex)
    collector = bytes.fromhex("f1829676db577682e944fc3493d451b67ff3e29f")
    shared = {
        ("acc", b"\x01" + signer),
        ("bank", b"\x02\x14" + signer + b"uosmo"),
        ("bank", b"\x02\x14" + collector + b"uosmo"),
        ("downtimedetector", b"last_block_timestamp"),
        ("staking", history(height - 10_000)),
    }
    inputs = {("staking", history(parent)), ("staking", b"\x51")}
    inputs.add(("ibc", b"clientParams"))
    outputs = {("staking", history(height)), ("distribution", b"\x01"), ("wasm", b"\x08")}
    prefix = f"clients/07-tendermint-{client}/".encode()
    for suffix in (b"clientState", consensus(new), consensus(oldest)):
        shared.add(("ibc", prefix + suffix))
    for suffix in (b"iterateConsensusStates", consensus(trusted)):
        inputs.add(("ibc", prefix + suffix))
    for suffix in update_keys(new)[1:] + update_keys(oldest)[1:]:
        outputs.add(("ibc", prefix + suffix))
    for block, keys in [(parent, inputs), (height, outputs)]:
        for store, key in sorted(shared | keys):
            record.query(store, key, block)

    record.account_index(number, height)
    path = record.CRATE / f"tests/fixtures/ibc-{parent}.json"
    path.write_text(json.dumps(record.RESULTS, sort_keys=True, separators=(",", ":")) + "\n")


if __name__ == "__main__":
    if len(sys.argv) != 2 or not sys.argv[1].startswith("https://"):
        sys.exit("Usage: python3 scripts/record_ibc.py HTTPS_RPC_URL")
    for case in CASES:
        capture(*case)
