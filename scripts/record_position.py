"""Record concentrated position changes and their next commitments."""

import hashlib
import json
import sys

import record

CL = "concentratedliquidity"


def keys(pool_id, owner, denoms, ticks, positions):
    yield f"\x03{pool_id}".encode()
    yield b"\x07"
    for denom in denoms:
        yield b"\x13" + denom
    pool = pool_id.to_bytes(8, "big")
    for tick in ticks:
        sign = b"\x05" if tick < 0 else b"\x06"
        yield b"\x01" + pool + sign + tick.to_bytes(8, "big", signed=True)
    for number in positions:
        yield f"\x08{number}".encode()
        yield f"\x02|{owner.hex()}|{pool_id}|{number}".encode()
        yield b"\x09" + pool + b"|" + number.to_bytes(8, "big")
    for name in [f"\x0c/{pool_id}/{i}" for i in range(6)] + [f"\x0b/{pool_id}"]:
        yield f"accum||acc||{name}".encode()
        for number in positions:
            suffix = f"\x0a|{number}" if name.startswith("\x0b") else f"\x08{number}"
            yield f"accum||pos||{name}||{suffix}".encode()


def capture(height, checkpoint, *, pool_id, owner, account_number, pool, spread,
            denoms, ticks, positions, incentives=None, initial_time=None):
    record.RESULTS.clear()
    record.HEIGHT, record.HASH = height, checkpoint
    record.record_chain()
    record.memo_params()
    # Absence proofs give the immediate neighbors of the index prefixes.
    probes = [
        b"\x15", b"\x16", *(f"\x0d{n}".encode() for n in positions),
        b"\x09" + pool_id.to_bytes(8, "big"), f"\x14{pool_id}|".encode(),
        f"\x04|{pool_id}|".encode(),
    ]
    stores = list(keys(pool_id, owner, denoms, ticks, positions))
    fee_collector = hashlib.sha256(b"fee_collector").digest()[:20]
    balances = [
        (owner, (*denoms, b"uosmo")), (pool, denoms), (spread, denoms),
        (fee_collector, [b"uosmo"]),
    ]
    if incentives:
        address, key = incentives
        probes.append(key + b"\x00")
        stores.append(key)
        balances.append((address, [b"uosmo"]))
    if ticks == (-108_000_000, 342_000_000):
        stores.append(f"\x0e{pool_id}".encode())
    for probe in probes:
        record.query(CL, probe)
    for denom in denoms:
        if denom.startswith(b"factory/"):
            record.query("tokenfactory", b"denoms|" + denom + b"|beforesendhook")
    for h in (height, height + 1):
        for key in stores:
            record.query(CL, key, h)
        record.query("acc", b"\x01" + owner, h)
        record.account_index(account_number, h)
        record.query("wasm", b"\x08", h)
        for account, assets in balances:
            for denom in assets:
                record.query("bank", bytes([2, len(account)]) + account + denom, h)
    if initial_time:
        # Initial positions also trigger ProtoRev's pair listener and an
        # end-block observation, even if the pool previously held liquidity.
        record.query("protorev", b"\x13")
        pair = b"|".join(denoms)
        for h in (height, height + 1):
            record.query("protorev", b"\x02\x02" + denoms[1] + b"|" + denoms[0], h)
            record.query("twap", f"recent_twap|{pool_id:020}|".encode() + pair, h)
        record.query(
            "twap", f"historical_pool_index|{pool_id}|".encode() + pair + b"|" + initial_time,
            height + 1,
        )
    dest = record.CRATE / f"tests/fixtures/position-{height}.json"
    dest.write_text(json.dumps(record.RESULTS, sort_keys=True, separators=(",", ":")) + "\n")


def active():
    capture(
        79_255_797, "5462FC97E37A27DB70D2C75F2D354ADD548BEB15A09B5178B6BAD1C123150412",
        pool_id=2639,
        owner=bytes.fromhex("2497bcaa2e16a1fde4c77a10f94a0dd5ef546446"),
        account_number=4_715_657,
        pool=bytes.fromhex("e44ea4abacd5a668dfaf6c2b9e63cf238880fba71a459480218fd548b14e74f3"),
        spread=bytes.fromhex("7310f6bd6de9f91390b9adf62f9df678b90cfe3008592b14ef2ad3c86bbdf411"),
        denoms=(
            b"ibc/BC26A7A805ECD6822719472BCB7842A48EF09DF206182F8F259B2593EB5D23FB",
            b"ibc/27394FB092D2ECCD56123C74F36E4C1F926001CEADA9CA97EA622B25F41E5EB2",
        ),
        ticks=(-13_385_500, -12_379_300),
        positions=(15_545_998, 15_546_099),
        incentives=(
            bytes.fromhex("283b3696c0caf2b29766c532460c5f23a1e46f87a9ee5c39aa892e801c380f9b"),
            b"\x04|2639|2|34703|",
        ),
    )


def full_range():
    capture(
        79_258_457, "E0A5CECA7271BE4FA55E714E5713CD09E28B6079BB4C55831523DD418D4C80EC",
        pool_id=3502,
        owner=bytes.fromhex("ffea27b6e5ac32df7f500bf7baf8f11684fe7184"),
        account_number=4_713_946,
        pool=bytes.fromhex("e01923249eee764f33880eb443e772d7d585256207f6319914e4f54bea7b87ec"),
        spread=bytes.fromhex("d85df0dc8bffd6dfd76a25f8dc65a113dceb91e5bd3be8ab3c5fe91fa102f179"),
        denoms=(
            b"factory/osmo1z6r6qdknhgsc0zeracktgpcxf43j6sekq07nw8sxduc9lg0qjjlqfu25e3/alloyed/allBTC",
            b"factory/osmo147h5x9pcj7lm0cttlaefx6sqq5vdfnmwfcqxkmjd7exqm9gc7grqhr75m0/alloyed/allUSDC",
        ),
        ticks=(-108_000_000, 342_000_000),
        positions=(15_546_098, 15_546_100),
    )


def opening():
    capture(
        79_259_425, "919BC1CC0FE1C80C00F3D8E711D870B695458D2DB72D72DC8B7249F6FF7A14B5",
        pool_id=3499,
        owner=bytes.fromhex("8257dfc0ca94e619eba250b65394da3dfb99f2a5"),
        account_number=700_605,
        pool=bytes.fromhex("19d2df518a86f19b702485096a306e02ae45a050d89ae562d61f17c16f0b8caa"),
        spread=bytes.fromhex("ae7829b31e14894ce1718572df5e31e51772fad4cdd8714388209f4119ff036f"),
        denoms=(
            b"uosmo",
            b"factory/osmo147h5x9pcj7lm0cttlaefx6sqq5vdfnmwfcqxkmjd7exqm9gc7grqhr75m0/alloyed/allUSDC",
        ),
        ticks=(-16_796_000, -16_607_000),
        positions=(15_546_102,),
    )


def initial():
    capture(
        79_290_262, "81DA3AE6DFB7D7C68477DE254361C0A58D79D8465D3D43164F108CF0061A471F",
        pool_id=2634,
        owner=bytes.fromhex("c3ab5e6218666713da78f159240ef253c9b058d3"),
        account_number=4_714_560,
        pool=bytes.fromhex("d65b83c2d09598ebc1fe28b0c9105a661fcbafb5a6552b23ae8920ef20e0ad7c"),
        spread=bytes.fromhex("f83ac3de0d42dcb461714b7febd9ac54a37be9cd023d2c27fd1f1ad058f8c25e"),
        denoms=(
            b"ibc/C12C353A83CD1005FC38943410B894DBEC5F2ABC97FC12908F0FB03B970E8E1B",
            b"uosmo",
        ),
        ticks=(-108_000_000, 342_000_000),
        positions=(15_546_149,),
        initial_time=b"2026-12-27T22:24:56.345358975",
    )


def partial_exit():
    capture(
        79_290_525, "E88D5B3F3B6BD376F23C858A8EE84C58102CD8280A87803D8E3895C434DC98C4",
        pool_id=2781,
        owner=bytes.fromhex("7d64b1bb1f94cc9fcafbf9f661bbc0caf106ec0c"),
        account_number=670_333,
        pool=bytes.fromhex("17faffe9a14aaa4d55c385061123a4399d57ea8a391998890b4e49daf3e35f11"),
        spread=bytes.fromhex("b4f4439a0c227c9c56788ed5b09008707c29e2e37c2520142eb5fde73be67ae9"),
        denoms=(
            b"ibc/4925733868E7999F5822C961ADE9470A7FC5FA4A560BAE1DE102783C3F64C201",
            b"uosmo",
        ),
        ticks=(-108_000_000, 342_000_000),
        positions=(15_053_679,),
    )


if __name__ == "__main__":
    if len(sys.argv) != 2 or not sys.argv[1].startswith("https://"):
        sys.exit("Usage: python3 scripts/record_position.py HTTPS_RPC_URL")
    active()
    full_range()
    opening()
    initial()
    partial_exit()
