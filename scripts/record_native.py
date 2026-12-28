"""Four consecutive v33 blocks, with all execution inputs at one parent height."""

import json
import sys

import record

HEIGHT = 79_255_657
HASH = "4CAEABC6E3A4FF611C8BAFB8370DEA2C51383311A203B63B76BF0E3E91409944"

FEE = bytes.fromhex("f1829676db577682e944fc3493d451b67ff3e29f")
TAKER = bytes.fromhex("1965852a354fe442c4477e32c049719ee44c6707")
REWARDS = bytes.fromhex("de99452e9c3f2061c33a7658a7e66dd3113ac3f52037a0dc3ec8b477e81679d9")
POOLS = {
    3: bytes.fromhex("c1512a4dc6bf2ea40bce722a33e4eb71d9e42085fdd57e7ad66a2ef5d68ff52a"),
    9: bytes.fromhex("2a76792c4471f9284e00dd0629f1b33a6f7b12d2bd47d38d862fe0987dca0e15"),
    1093: bytes.fromhex("1bf8b3a44776a7ccd6637e2b93c89642f96c07182366a8c1207a67d83e8f7fa7"),
}
TOKEN_A = b"ibc/E6931F78057F7CC5DA0FD6CEF82FF39373A6E0452BF1FD76910B93292CF356C1"
TOKEN_B = b"ibc/1480B8FD20AD5FCAE81EA87584D269547DD4D436843C1D20F15E00EB64743EF4"
BLOCKS = [
    (9, TOKEN_A, "5e461c8c103d0d5d74c426636a46272d767e2f34"),
    (1093, TOKEN_B, "783258a995244d85e0cb616131ab624e597aa50f"),
    (9, TOKEN_A, "5e461c8c103d0d5d74c426636a46272d767e2f34"),
    (3, TOKEN_B, "d0355516dfd51815ba08917a40eae5e856089ce0"),
]


def history(height):
    return b"\x50" + height.to_bytes(8, "big")


def main():
    record.HEIGHT, record.HASH = HEIGHT, HASH
    record.record_chain(len(BLOCKS) + 1)
    record.memo_params()
    parent = {
        ("downtimedetector", b"last_block_timestamp"),
        ("staking", history(HEIGHT)),
        ("staking", b"\x51"),
        ("protorev", b"\x0e\x0e"),
        ("params", b"protorev/EnableProtoRevModule"),
        ("params", b"poolmanager/ReducedTakerFeeByWhitelist"),
        ("params", b"poolmanager/DefaultTakerFee"),
        ("poolmanager", b"\x021093"),
        ("concentratedliquidity", b"\x16"),
        ("concentratedliquidity", b"\x01" + (1093).to_bytes(8, "big")
         + b"\x06" + (9_553_496).to_bytes(8, "big") + b"\x00"),
    }
    numbers = (3_762_650, 3_101_999, 3_762_650, 4_706_386)
    for height, (pool, token, sender_hex) in enumerate(BLOCKS, HEIGHT + 1):
        sender = bytes.fromhex(sender_hex)
        record.account_index(numbers[height - HEIGHT - 1], height)
        header = record.RESULTS[f"/block?height={height}"]["block"]["header"]
        timestamp = header["time"].removesuffix("Z").encode()
        pair = token + b"|uosmo"
        parent.add(("protorev", b"\x02\x02uosmo|" + token))
        parent.add(("poolmanager", b"\x04|" + pair))
        parent.add(("staking", history(height - 10_000)))
        both = {
            ("acc", b"\x01" + sender),
            ("poolmanager", f"\x03|{pool}|".encode()),
            ("twap", f"recent_twap|{pool:020}|".encode() + pair),
        }
        only_after = {
            ("distribution", b"\x01"),
            ("downtimedetector", b"last_block_timestamp"),
            ("protorev", b"\x0d\x0d"),
            ("protorev", b"\x0e\x0e"),
            ("staking", history(height)),
            ("staking", history(height - 10_000)),
            ("twap", f"historical_pool_index|{pool}|".encode() + pair + b"|" + timestamp),
            ("wasm", b"\x08"),
        }
        bank = [(sender, token), (sender, b"uosmo"), (FEE, b"uosmo"), (TAKER, token),
                (POOLS[pool], token), (POOLS[pool], b"uosmo")]
        gamm = ("gamm", b"\x02" + pool.to_bytes(8, "big"))
        if pool == 1093:
            parent.add(gamm)
            bank.append((REWARDS, token))
            both.update({
                ("concentratedliquidity", b"\x031093"),
                ("concentratedliquidity", b"accum||acc||\x0b/1093"),
                ("concentratedliquidity", b"\x13" + token),
                ("concentratedliquidity", b"\x13uosmo"),
            })
        else:
            both.update({gamm, ("gamm", b"\x03" + token), ("gamm", b"\x03uosmo")})
        for owner, denom in bank:
            both.add(("bank", bytes([2, len(owner)]) + owner + denom))
        parent.update(both)
        for store, key in sorted(both | only_after):
            record.query(store, key, height)
    for store, key in sorted(parent):
        record.query(store, key, HEIGHT)
    dest = record.CRATE / f"tests/fixtures/native-{HEIGHT}.json"
    dest.write_text(json.dumps(record.RESULTS, sort_keys=True, separators=(",", ":")) + "\n")


if __name__ == "__main__":
    if len(sys.argv) != 2 or not sys.argv[1].startswith("https://"):
        sys.exit("Usage: python3 scripts/record_native.py HTTPS_RPC_URL")
    main()
