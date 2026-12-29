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
    if channel != 750:
        return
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
        ("ibc", b"clientParams"),
        ("ibc", f"channelEnds/ports/transfer/channels/channel-{channel}".encode()),
        ("ibc", f"connections/connection-{conn}".encode()),
        ("capability", b"index"),
        ("capability", b"capability_index" + owner.to_bytes(8, "big")),
    ]
    receive = channel in (750, 169)
    if receive:
        start = f"recvStartSequence/ports/transfer/channels/channel-{channel}".encode()
        inputs.append(("ibc", start))
    if channel == 750:
        inputs.append(("transfer", b"params"))
        inputs.append(("transfer", b"\x02" + hashlib.sha256(b"transfer/channel-750/uusdc").digest()))
    if channel == 169:
        trace = (b"transfer/channel-169/cw20:"
                 b"juno168ctmpyppk90d34p3jjy658zf5a5l3w8wk35wht6ccqj4mr0yv8s4j5awr")
        inputs.append(("transfer", b"\x02" + hashlib.sha256(trace).digest()))
    writes = list(packet_keys(channel, sequence, receive))
    before = record.state_entries(inputs + writes, height - 1)
    if not receive and any(store == "hooks-for-ibc" and raw is None for store, _, raw in before):
        # No ibc_callback was registered. The hook key remains absent.
        writes = [item for item in writes if item[0] != "hooks-for-ibc"]
    return {
        "height": height,
        "time": [int(seconds), int(fraction.ljust(9, "0"))],
        "transaction": base64.b64decode(tx, validate=True).hex(),
        "before": before + record.state_entries(updates, height),
        "expected": record.state_entries(writes, height),
    }


def fee_case():
    """Ante state for the public transfer acknowledged at 79,255,436."""
    height = 79_255_430
    block = record.fetch(f"/block?height={height}")
    if block["block_id"]["hash"] != "3FD60280EDC1A102C14945F15AB07647C9F76E69DBC2EF39E62D5DD9680523C8":
        raise ValueError(f"wrong block at height {height}")
    tx, = block["block"]["data"]["txs"]
    iso, fraction = block["block"]["header"]["time"].removesuffix("Z").split(".")
    seconds = datetime.datetime.fromisoformat(iso + "+00:00").timestamp()
    payer = bytes.fromhex("dd1fc035a3bced262913ed2fa219d79c0f8bf063")
    collector = hashlib.sha256(b"non_native_fee_collector").digest()[:20]
    denom = b"ibc/27394FB092D2ECCD56123C74F36E4C1F926001CEADA9CA97EA622B25F41E5EB2"
    inputs = [("txfees", b"base_denom"), ("txfees", b"fee_tokens" + denom)]
    # The Balancer route has a present, empty protobuf value. Fee
    # metering also needs the GAMM pool, parameters and collector.
    inputs += [
        ("poolmanager", b"\x021"),
        ("gamm", b"\x02" + (1).to_bytes(8, "big")),
        ("acc", b"\x00"),
        ("params", b"smartaccount/IsSmartAccountActive"),
        ("acc", b"\x01" + collector),
        ("tokenfactory", b"denoms|" + denom + b"|beforesendhook"),
    ]
    writes = [
        ("acc", b"\x01" + payer),
        ("acc", b"accountNumber" + (1_321_549).to_bytes(8, "big")),
        ("wasm", b"\x08"),
    ]
    for address in (payer, collector):
        writes.append(("bank", b"\x02\x14" + address + denom))
        writes.append(("bank", b"\x03" + denom + b"\x00\x14" + address))
    return {
        "height": height,
        "time": [int(seconds), int(fraction.ljust(9, "0"))],
        "transaction": base64.b64decode(tx, validate=True).hex(),
        "before": record.state_entries(inputs + writes, height - 1),
        "expected": record.state_entries(writes, height),
    }


def juno():
    """An ICS-20 voucher arriving from the counterparty contract on Juno."""
    return capture(79_260_414, "5A202D6D9D6285404F9FBFCF77FBD19279E74DAF6D0A635823E5E9279BCA7B41",
                   171, 169, 1142, 1457, "1-45124202", 136_283, 0)


def cases():
    return [
        capture(79_255_119, "FD456622CAEAA520B38AA84FF036F02987602E9D4802400E696734205FC08EF1",
                754, 750, 2241, 2704, "1-67274347", 1_046_510, 1),
        capture(79_255_124, "87BF883114A86237B5BE00745D13829C0111EF6F03FB8EFEDA3EE1AE85373DF4",
                124, 122, 1298, 1703, "1-197849583", 804_955, 0),
        capture(79_255_125, "B9E236816632662D67A73FB72415B7EA295655676A6CF618892AEC6DC3D98FA7",
                2, 0, 1, 1, "4-34526494", 4_667_860, 0),
        capture(79_255_436, "24732823D7F9E1026AA914958A354456434A5952C89FAEAC83C0B3A3338DDD35",
                124, 122, 1298, 1703, "1-197850035", 804_956, 0),
    ]


if __name__ == "__main__":
    if len(sys.argv) != 2 or not sys.argv[1].startswith("https://"):
        sys.exit("Usage: python3 scripts/record_packets.py HTTPS_RPC_URL")
    dest = record.ROOT / "crates/osmosis-app/tests/fixtures/packets-v33.json"
    dest.write_text(json.dumps(cases(), indent=2) + "\n")
    dest.with_name("fee-79255430.json").write_text(json.dumps(fee_case(), indent=2) + "\n")
    dest.with_name("juno-79260414.json").write_text(json.dumps(juno(), indent=2) + "\n")
