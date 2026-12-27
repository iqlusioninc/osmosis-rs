"""Record v33 transfer packets, Tendermint client roots and expected writes."""

import base64
import datetime
import hashlib
import json
import sys

import record


def packet_keys(channel, sequence, receive):
    suffix = f"ports/transfer/channels/channel-{channel}/sequences/{sequence}".encode()
    if not receive:
        yield "ibc", b"commitments/" + suffix
        yield "hooks-for-ibc", f"channel-{channel}::{sequence}".encode()
        return
    yield "ibc", b"receipts/" + suffix
    yield "ibc", b"acks/" + suffix
    sender = b"channel-750/noble1duux6n4zwhuk6wcg6n3vjva2tcyv95mwwkkemn"
    prefix = hashlib.sha256(b"ibc-wasm-hook-intermediary").digest()
    addr = hashlib.sha256(prefix + sender).digest()
    yield "acc", b"\x01" + addr
    yield "acc", b"\x02"
    yield "acc", b"accountNumber" + (4_735_531).to_bytes(8, "big")


def capture(height, block_hash, owner, channel, conn, client, proof_height, sequence, index):
    block = record.fetch(f"/block?height={height}")
    if block["block_id"]["hash"] != block_hash:
        raise ValueError(f"wrong block at height {height}")
    tx = block["block"]["data"]["txs"][index]
    stamp = block["block"]["header"]["time"]
    iso, fraction = stamp.removesuffix("Z").split(".")
    seconds = datetime.datetime.fromisoformat(iso + "+00:00").timestamp()
    client_key = f"clients/07-tendermint-{client}/".encode()
    # The first message updates this client. The second delivers the packet.
    updates = [
        ("ibc", client_key + b"clientState"),
        ("ibc", client_key + f"consensusStates/{proof_height}".encode()),
    ]
    inputs = [
        ("transfer", b"\x01"),
        ("ibc", f"channelEnds/ports/transfer/channels/channel-{channel}".encode()),
        ("ibc", f"connections/connection-{conn}".encode()),
        ("capability", b"index"),
        ("capability", b"capability_index" + owner.to_bytes(8, "big")),
    ]
    receive = height == 79_255_119
    if receive:
        inputs.append(("transfer", b"params"))
        inputs.append(("transfer", b"\x02" + hashlib.sha256(b"transfer/channel-750/uusdc").digest()))
    writes = list(packet_keys(channel, sequence, receive))
    return {
        "height": height,
        "time": [int(seconds), int(fraction.ljust(9, "0"))],
        "transaction": base64.b64decode(tx, validate=True).hex(),
        "before": record.state_entries(inputs + writes, height - 1) + record.state_entries(updates, height),
        "expected": record.state_entries(writes, height),
    }


def cases():
    return [
        capture(79_255_119, "FD456622CAEAA520B38AA84FF036F02987602E9D4802400E696734205FC08EF1",
                754, 750, 2241, 2704, "1-67274347", 1_046_510, 1),
        capture(79_255_124, "87BF883114A86237B5BE00745D13829C0111EF6F03FB8EFEDA3EE1AE85373DF4",
                124, 122, 1298, 1703, "1-197849583", 804_955, 0),
        capture(79_255_125, "B9E236816632662D67A73FB72415B7EA295655676A6CF618892AEC6DC3D98FA7",
                2, 0, 1, 1, "4-34526494", 4_667_860, 0),
    ]


if __name__ == "__main__":
    if len(sys.argv) != 2 or not sys.argv[1].startswith("https://"):
        sys.exit("Usage: python3 scripts/record_packets.py HTTPS_RPC_URL")
    dest = record.ROOT / "crates/osmosis-app/tests/fixtures/packets-v33.json"
    dest.write_text(json.dumps(cases(), indent=2) + "\n")
