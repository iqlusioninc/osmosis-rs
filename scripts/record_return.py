"""Capture the returning ATOM voucher and callback from osmosis-1."""

import hashlib
import json
import sys

import record
from record_balancer import DENOMS, HASH, HEIGHT

NEXT_HASH = "DD2CB8CD2CABB2667A9D1C88B47FC3D407C8DFC75B77F22373A8DA2AF8265C05"
ATOM = DENOMS[1].encode()
SENDER = bytes.fromhex("d9dc8ab0d6ca6f08faa036f6009390409472bb7cfe4d4035c149bd298cc2c8e9")
LIMITER = bytes.fromhex("f0fc06b942b6a447695863b7a4ff775c8a0f09aad0ce2c6a00225e19f415d613")
MODULE = hashlib.sha256(b"transfer").digest()[:20]


def inputs():
    yield "bank", b"\x05"
    yield "tokenfactory", b"denoms|" + ATOM + b"|beforesendhook"
    yield "ibc", b"channelEnds/ports/transfer/channels/channel-0"
    yield "ibc", b"connections/connection-1"
    yield "ibc", b"clientParams"
    yield "ibc", b"clients/07-tendermint-1/clientState"
    yield "ibc", b"clients/07-tendermint-1/consensusStates/4-34526408"
    yield "capability", b"index"
    for number in (1, 2):
        yield "capability", b"capability_index" + number.to_bytes(8, "big")
    yield "transfer", b"\x01"
    yield "transfer", b"params"
    yield "transfer", b"\x02" + bytes.fromhex(DENOMS[1][4:])
    yield "params", b"rate-limited-ibc/contract"
    for addr in (SENDER, LIMITER):
        yield "wasm", b"\x02" + addr
    for code in (1239, 1905):
        yield "wasm", b"\x01" + code.to_bytes(8, "big")


def writes():
    yield "ibc", b"nextSequenceSend/ports/transfer/channels/channel-0"
    yield "ibc", b"commitments/ports/transfer/channels/channel-0/sequences/4667860"
    yield "hooks-for-ibc", b"channel-0::4667860"
    yield "bank", b"\x00" + ATOM
    for addr in (SENDER, MODULE):
        part = bytes([len(addr)]) + addr
        yield "bank", b"\x02" + part + ATOM
        yield "bank", b"\x03" + ATOM + b"\x00" + part


def capture():
    for height, expected in ((HEIGHT, HASH), (HEIGHT + 1, NEXT_HASH)):
        if record.fetch(f"/block?height={height}")["block_id"]["hash"] != expected:
            raise ValueError(f"wrong block at height {height}")
    return {
        "parent": record.state_entries([*inputs(), *writes()], HEIGHT),
        "expected": record.state_entries(writes(), HEIGHT + 1),
    }


if __name__ == "__main__":
    if len(sys.argv) != 2 or not sys.argv[1].startswith("https://"):
        sys.exit("Usage: python3 scripts/record_return.py HTTPS_RPC_URL")
    dest = record.ROOT / "crates/osmosis-app/tests/fixtures/return-79255111.json"
    dest.write_text(json.dumps(capture(), indent=2) + "\n")
