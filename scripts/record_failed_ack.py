"""Record the failed acknowledgement and the writes that survived on osmosis-1."""

import base64
import hashlib
import json
import sys

import record
from record_ibc import consensus, update_keys
from record_packets import packet_keys

HEIGHT = 79_255_192
BLOCK = "A906764D906ADF3325176F79B205E3AA0134A26D8BA01FF66C86E015EABE4261"
CLIENT = b"clients/07-tendermint-1862/"
OWNER = bytes.fromhex("f7ca6c68fbd4178c0672f34ed410f8b695704c4c")
RELAYER = bytes.fromhex("b03b3d4e44dc2e9cecb019b3d7959170aff21e2e")
OLDEST = "1-32634310"


def module(name):
    return hashlib.sha256(name).digest()[:20]


def capture():
    block = record.fetch(f"/block?height={HEIGHT}")
    if block["block_id"]["hash"] != BLOCK:
        raise ValueError("wrong block")
    tx, = block["block"]["data"]["txs"]
    result, = record.fetch(f"/block_results?height={HEIGHT}")["txs_results"]
    if result["code"] != 11 or result["data"]:
        raise ValueError("expected out of gas with no message data")
    ante = [
        ("acc", b"\x01" + RELAYER),
        ("acc", b"accountNumber" + (516690).to_bytes(8, "big")),
        ("wasm", b"\x08"),
    ]
    for address in (RELAYER, module(b"fee_collector")):
        ante.append(("bank", b"\x02\x14" + address + b"uosmo"))
        ante.append(("bank", b"\x03uosmo\x00\x14" + address))
    trace = hashlib.sha256(b"transfer/channel-208/weth-wei").digest()
    denom = b"ibc/" + trace.hex().upper().encode()
    # Even the earlier successful client update disappears on rollback.
    unchanged = list(packet_keys(208, 1700666, False)) + [
        ("packetfowardmiddleware", b"channel-208/transfer/1700666"),
        ("ibc", CLIENT + b"clientState"),
        ("ibc", CLIENT + consensus("1-39874600")),
        ("ibc", CLIENT + consensus(OLDEST)),
        ("bank", b"\x00" + denom),
        ("bank", b"\x02\x14" + OWNER + denom),
        ("bank", b"\x02\x14" + module(b"transfer") + denom),
    ]
    inputs = [
        ("acc", b"\x00"),
        ("transfer", b"\x01"), ("transfer", b"\x02" + trace),
        ("acc", b"\x01" + OWNER), ("wasm", b"\x02" + OWNER),
        ("ibc", b"clientParams"),
        ("ibc", b"channelEnds/ports/transfer/channels/channel-208"),
        ("ibc", b"connections/connection-1453"),
        ("capability", b"index"),
        ("capability", b"capability_index" + (210).to_bytes(8, "big")),
        ("ibc", CLIENT + consensus("1-39874590")),
        ("ibc", CLIENT + update_keys(OLDEST)[3]),
    ]
    before = record.state_entries(unchanged, HEIGHT - 1)
    if before != record.state_entries(unchanged, HEIGHT):
        raise ValueError("rolled back keys changed")
    return {
        "height": HEIGHT,
        "time": [1798380166, 665274017],
        "transaction": base64.b64decode(tx, validate=True).hex(),
        "before": before + record.state_entries(inputs + ante, HEIGHT - 1),
        "expected": record.state_entries(ante, HEIGHT),
    }


if __name__ == "__main__":
    if len(sys.argv) != 2 or not sys.argv[1].startswith("https://"):
        sys.exit("Usage: python3 scripts/record_failed_ack.py HTTPS_RPC_URL")
    dest = record.ROOT / "crates/osmosis-app/tests/fixtures/failed-ack-v33.json"
    dest.write_text(json.dumps(capture(), indent=2) + "\n")
