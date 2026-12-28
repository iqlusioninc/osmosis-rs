"""Record the public osmosis-1 RPC responses used in the offline tests."""

import base64
import hashlib
import json
from pathlib import Path
import re
import subprocess
import sys
from urllib.parse import urlencode

ROOT = Path(__file__).resolve().parents[1]
HEIGHT = 79_256_000
HASH = "D49153E2734C40806855958E4AD94D1D2E9863355794B268CBF12BF42BA3E8EA"
CRATE = ROOT / "crates/osmosis-verify"
RESULTS = {}


def fetch(path):
    raw = subprocess.check_output([
        "curl", "--fail", "--silent", "--show-error", "--max-time", "30",
        "--retry", "2", "--globoff", sys.argv[1].rstrip("/") + path,
    ])
    reply = json.loads(raw)
    if "error" in reply:
        raise ValueError((path, reply["error"]))
    result = reply["result"]
    RESULTS[path] = result
    print(path, flush=True)
    return result


def query(store, key, height=None):
    if height is None:
        height = HEIGHT
    path = (f"/abci_query?path=%22/store/{store}/key%22&data=0x{key.hex()}"
            f"&height={height}&prove=true")
    response = fetch(path)["response"]
    if response["code"] or not response["proofOps"]:
        raise ValueError((path, response["log"]))
    return response


def memo_params():
    """The v33 ante handler reads x/auth parameters for a nonempty memo."""
    query("acc", b"\x00")


def account_index(number, height):
    """Record the unique index rewritten by x/auth on every sequence change."""
    query("acc", b"accountNumber" + number.to_bytes(8, "big"), height)


def pool_change(pool_id, account_number, signer, pool, assets, timestamp):
    """Record every changed account, reserve, LP coin and two-asset price."""
    record_chain(count=2)
    memo_params()
    issuer = hashlib.sha256(b"gamm").digest()[:20]
    collector = hashlib.sha256(b"fee_collector").digest()[:20]
    shares = f"gamm/pool/{pool_id}".encode()
    pair = b"|".join(assets)
    for denom in assets:
        if denom.startswith(b"factory/"):
            query("tokenfactory", b"denoms|" + denom + b"|beforesendhook")
    for height in (HEIGHT, HEIGHT + 1):
        query("acc", b"\x01" + signer, height)
        account_index(account_number, height)
        query("wasm", b"\x08", height)
        query("gamm", b"\x02" + pool_id.to_bytes(8, "big"), height)
        for denom in assets:
            query("gamm", b"\x03" + denom, height)
        query("twap", f"recent_twap|{pool_id:020}|".encode() + pair, height)
        query("bank", b"\x00" + shares, height)
        for owner, denoms in [
            (signer, (*assets, shares, b"uosmo")),
            (pool, assets),
            (issuer, (shares,)),
            (collector, (b"uosmo",)),
        ]:
            prefix = bytes([2, len(owner)]) + owner
            for denom in dict.fromkeys(denoms):
                query("bank", prefix + denom, height)
    query(
        "twap", f"historical_pool_index|{pool_id}|".encode() + pair + b"|" + timestamp,
        HEIGHT + 1,
    )


def state_entries(keys, height):
    """Read a compact set of store records, keeping absent keys distinct from empty bytes."""
    entries = []
    for store, key in keys:
        response = query(store, key, height)
        if int(response["height"]) != height or base64.b64decode(response["key"]) != key:
            raise ValueError("wrong state key or height")
        raw = response["value"]
        value = None if raw is None else base64.b64decode(raw, validate=True).hex()
        entries.append([store, key.hex(), value])
    return entries


def go_query(query_path):
    url = sys.argv[2].rstrip("/") + "/osmosis/poolmanager/v1beta1/" + query_path
    raw = subprocess.check_output([
        "curl", "--fail", "--silent", "--show-error", "--max-time", "30",
        "--retry", "2", "--globoff", "-H", f"x-cosmos-block-height: {HEIGHT}",
        "-w", "%header{grpc-metadata-x-cosmos-block-height}", url,
    ]).decode()
    body, end = json.JSONDecoder().raw_decode(raw)
    if raw[end:].strip() != str(HEIGHT):
        raise ValueError(f"wrong Go response height for {query_path}")
    return body


def record_go_queries():
    # These unproved answers are test expectations only. Never use them as
    # the data source for the Rust implementation.
    results = {}
    for query_path in (
        "num_pools", "pools/1", "pools/833", "pools/1136",
        "trading_pair_takerfee?denom_0=uosmo&denom_1=uion",
        "trading_pair_takerfee?denom_0=uosmo&denom_1=unknown",
    ):
        results[query_path] = go_query(query_path)
    dest = CRATE / f"tests/fixtures/go-{HEIGHT}.json"
    dest.write_text(json.dumps(results, indent=2) + "\n")


def validators_at(height):
    """Keep raw RPC pages in RESULTS and use the whole set for proof recording."""
    validators = []
    total = None
    for page in range(1, 101):
        path = f"/validators?height={height}&page={page}&per_page=100"
        data = RESULTS[path] if path in RESULTS else fetch(path)
        if int(data["block_height"]) != height:
            raise ValueError(f"wrong validator height on page {page}")
        if total is None:
            total = int(data["total"])
        if not 1 <= total <= 10_000 or int(data["total"]) != total:
            raise ValueError(f"invalid validator total on page {page}")
        entries = data["validators"]
        count = int(data["count"])
        if (not isinstance(entries, list) or count != len(entries)
                or not 1 <= count <= min(100, total - len(validators))):
            raise ValueError(f"invalid validator count on page {page}")
        validators.extend(entries)
        if len(validators) == total:
            return validators
    raise ValueError("incomplete validator set")


def record_params(height):
    if int(fetch(f"/consensus_params?height={height}")["block_height"]) != height:
        raise ValueError("wrong consensus params height")


def record_chain(count=2):
    for h in range(HEIGHT, HEIGHT + count + 1):
        signed = fetch(f"/commit?height={h}")["signed_header"]
        if h == HEIGHT and signed["commit"]["block_id"]["hash"] != HASH:
            raise ValueError("unexpected checkpoint")
        validators_at(h)
        if h > HEIGHT:
            fetch(f"/block?height={h}")
            record_params(h)
            path = f"/block_results?height={h - 1}"
            answer = fetch(path)
            if int(answer["height"]) != h - 1:
                raise ValueError("wrong block results height")
            txs = answer["txs_results"] or []
            fields = ("code", "data", "gas_used", "gas_wanted")
            RESULTS[path] = {"height": answer["height"], "txs_results": [{k: tx.get(k) for k in fields} for tx in txs]}


def record_pools():
    query("poolmanager", b"\x01")
    for pool in (1, 833, 1136):
        query("gamm", b"\x02" + pool.to_bytes(8, "big"))
    query("poolmanager", b"\x021136")
    query("concentratedliquidity", b"\x031136")
    query("poolmanager", b"\x04|uosmo|uion")
    query("poolmanager", b"\x04|uosmo|unknown")
    query("params", b"poolmanager/DefaultTakerFee")

    stores = re.findall(r'^    "([^"]+)",$', (ROOT / "crates/osmosis-state/src/lib.rs").read_text(), re.M)
    if len(stores) != 39:
        raise ValueError("expected the 39 v33 stores")
    for store in stores:
        query(store, b"\0")


def record_swaps():
    token0 = "ibc/E6931F78057F7CC5DA0FD6CEF82FF39373A6E0452BF1FD76910B93292CF356C1"
    token1 = "uosmo"
    query("gamm", b"\x02" + (1092).to_bytes(8, "big"))
    query("poolmanager", b"\x021092")
    query("concentratedliquidity", b"\x031092")
    for current in (-17576419, -17619501, -17424200):
        key = b"\x01" + (1092).to_bytes(8, "big") + b"\x05"
        query("concentratedliquidity", key + current.to_bytes(8, "big", signed=True) + b"\x00")

    cases = []
    for a, b, inputs, outputs in [
        (token0, token1, [17841464150, 300000000000, 1500000000],
         [252609623, 4100000000, 1500000]),
        (token1, token0, [123456789, 12500000000, 900000000],
         [8834250102, 810000000000, 1500000000]),
    ]:
        query("poolmanager", f"\x04|{a}|{b}".encode())
        for exact_in, amounts in [(True, inputs), (False, outputs)]:
            for amount in amounts:
                if exact_in:
                    route = "estimate/single_pool_swap_exact_amount_in"
                    params = {"token_in": str(amount) + a, "token_out_denom": b}
                else:
                    route = "estimate_out/single_pool_swap_exact_amount_out"
                    params = {"token_in_denom": a, "token_out": str(amount) + b}
                reply = go_query(f"1092/{route}?" + urlencode(params))
                cases.append(dict(token_in=a, token_out=b, amount=str(amount),
                                  exact_in=exact_in, expected=reply))

    dest = CRATE / f"tests/fixtures/go-{HEIGHT}.json"
    dest.write_text(json.dumps(cases, indent=2) + "\n")
    # The next block contains a single successful swap. Record the new
    # pool state for a separate comparison against the resulting price.
    fetch("/abci_query?path=%22/store/concentratedliquidity/key%22"
          f"&data=0x0331303932&height={HEIGHT + 1}&prove=true")


def record_replay():
    memo_params()
    # Additional input and comparison proofs for the swap in 79,255,002.
    # Keep them separate from the smaller single-pool recording.
    token = b"ibc/E6931F78057F7CC5DA0FD6CEF82FF39373A6E0452BF1FD76910B93292CF356C1"
    pair = token + b"|uosmo"

    def history(n):
        return b"\x50" + n.to_bytes(8, "big")

    sender = bytes.fromhex("5e461c8c103d0d5d74c426636a46272d767e2f34")
    fee = bytes.fromhex("f1829676db577682e944fc3493d451b67ff3e29f")
    taker = bytes.fromhex("1965852a354fe442c4477e32c049719ee44c6707")
    pool = bytes.fromhex("76fbc2de634583c935b1f68e96e03e34437331e88829fcf103e3e1377d67b126")
    rewards = bytes.fromhex("501a05f71dff5ba70f498b8ed0425693436fd31eec9cb8f6f08e6b818c9f60a8")
    inputs = [
        ("staking", b"\x51"), ("staking", history(HEIGHT)),
        ("params", b"poolmanager/ReducedTakerFeeByWhitelist"),
        ("params", b"protorev/EnableProtoRevModule"),
        ("protorev", b"\x02\x02uosmo|" + token),
        ("gamm", b"\x02" + (9).to_bytes(8, "big")),
        ("concentratedliquidity", b"\x16"),
    ]
    outputs = [
        ("distribution", b"\x01"),
        ("staking", history(HEIGHT + 1)),
        ("wasm", b"\x08"),
        ("protorev", b"\x0d\x0d"),
        ("twap", b"historical_pool_index|1092|" + pair + b"|2026-12-27T14:00:01.739967360"),
    ]
    both = [
        ("downtimedetector", b"last_block_timestamp"),
        ("staking", history(HEIGHT + 1 - 10_000)),
        ("protorev", b"\x0e\x0e"),
        ("poolmanager", b"\x03|1092|"),
        ("concentratedliquidity", b"\x13" + token),
        ("concentratedliquidity", b"\x13uosmo"),
        ("concentratedliquidity", b"accum||acc||\x0b/1092"),
        ("twap", b"recent_twap|00000000000000001092|" + pair),
        ("acc", b"\x01" + sender),
    ]
    for owner, denom in [
        (sender, b"uosmo"), (sender, token), (fee, b"uosmo"),
        (taker, token), (pool, token), (pool, b"uosmo"), (rewards, token),
    ]:
        both.append(("bank", bytes([2, len(owner)]) + owner + denom))
    for name, key in inputs + both:
        query(name, key)
    for name, key in outputs + both:
        query(name, key, HEIGHT + 1)
    account_index(3_762_650, HEIGHT + 1)
    dest = CRATE / f"tests/fixtures/replay-{HEIGHT}.json"
    dest.write_text(json.dumps(RESULTS, sort_keys=True, separators=(",", ":")) + "\n")


def record_two_swaps():
    account_index(4_734_971, HEIGHT + 1)
    # Legacy MsgSwapExactAmountIn routes with the same sender and pool.
    record_pool_3502("954c9f953ad86db9af59bad3c4e8cee597059955", (21_977_623, 21_977_711),
                     "2026-12-27T14:14:27.150655356")


def record_pool_3502(signer, ticks, timestamp):
    a = b"factory/osmo147h5x9pcj7lm0cttlaefx6sqq5vdfnmwfcqxkmjd7exqm9gc7grqhr75m0/alloyed/allUSDC"
    b = b"factory/osmo1z6r6qdknhgsc0zeracktgpcxf43j6sekq07nw8sxduc9lg0qjjlqfu25e3/alloyed/allBTC"
    sender = bytes.fromhex(signer)
    fee = bytes.fromhex("f1829676db577682e944fc3493d451b67ff3e29f")
    taker = bytes.fromhex("1965852a354fe442c4477e32c049719ee44c6707")
    pool = bytes.fromhex("e01923249eee764f33880eb443e772d7d585256207f6319914e4f54bea7b87ec")
    rewards = bytes.fromhex("d85df0dc8bffd6dfd76a25f8dc65a113dceb91e5bd3be8ab3c5fe91fa102f179")
    cl = "concentratedliquidity"

    def history(n):
        return b"\x50" + n.to_bytes(8, "big")

    inputs = [
        ("gamm", b"\x02" + (3502).to_bytes(8, "big")),
        ("staking", b"\x51"), ("staking", history(HEIGHT)),
        ("params", b"poolmanager/ReducedTakerFeeByWhitelist"),
        ("params", b"protorev/EnableProtoRevModule"),
        ("protorev", b"\x02\x02uosmo|" + a),
        ("poolmanager", b"\x023502"),
        ("poolmanager", b"\x04|" + a + b"|" + b),
        ("gamm", b"\x02" + (3499).to_bytes(8, "big")),
        ("poolmanager", b"\x023499"),
        (cl, b"\x033499"), (cl, b"\x16"),
    ]
    for tick in ticks:
        key = b"\x01" + (3502).to_bytes(8, "big") + b"\x06"
        inputs.append((cl, key + tick.to_bytes(8, "big") + b"\x00"))

    outputs = [
        ("distribution", b"\x01"),
        ("staking", history(HEIGHT + 1)),
        ("wasm", b"\x08"),
        ("protorev", b"\x0d\x0d"),
        ("twap", b"historical_pool_index|3502|" + a + b"|" + b + b"|" + timestamp.encode()),
    ]
    both = [
        ("downtimedetector", b"last_block_timestamp"),
        ("staking", history(HEIGHT + 1 - 10_000)),
        ("protorev", b"\x0e\x0e"),
        ("poolmanager", b"\x03|3502|"),
        (cl, b"\x033502"), (cl, b"\x13" + a), (cl, b"\x13" + b),
        (cl, b"accum||acc||\x0b/3502"),
        ("twap", b"recent_twap|00000000000000003502|" + a + b"|" + b),
        ("acc", b"\x01" + sender),
    ]
    for owner, denom in [
        (sender, b"uosmo"), (sender, a), (sender, b), (fee, b"uosmo"),
        (taker, a), (pool, a), (pool, b), (rewards, a),
    ]:
        both.append(("bank", bytes([2, len(owner)]) + owner + denom))
    for name, key in inputs + both:
        query(name, key)
    for name, key in outputs + both:
        query(name, key, HEIGHT + 1)


def record_following_empty_block():
    height = HEIGHT + 2
    fetch(f"/commit?height={height + 1}")
    validators_at(height + 1)
    fetch(f"/block?height={height + 1}")
    record_params(height + 1)
    path = f"/block_results?height={height}"
    answer = fetch(path)
    if int(answer["height"]) != height:
        raise ValueError("wrong block results height")
    if answer["txs_results"]:
        raise ValueError("expected an empty block")
    RESULTS[path] = {"height": answer["height"], "txs_results": []}
    query("staking", b"\x51", height - 1)
    query("staking", b"\x50" + (height - 1).to_bytes(8, "big"), height - 1)
    query("staking", b"\x50" + height.to_bytes(8, "big"), height)
    query("distribution", b"\x01", height)
    for h in (height - 1, height):
        query("staking", b"\x50" + (height - 10_000).to_bytes(8, "big"), h)
        query("downtimedetector", b"last_block_timestamp", h)
    dest = CRATE / f"tests/fixtures/replay-{HEIGHT}.json"
    dest.write_text(json.dumps(RESULTS, sort_keys=True, separators=(",", ":")) + "\n")


def main():
    global HEIGHT, HASH
    swaps = sys.argv[3:] == ["--swaps"]
    if swaps:
        HEIGHT = 79_255_001
        HASH = "F4E4400B99D87B4A9B3821EDDEB27558AAADCBA48A5C55EFC1300B204FAB229A"
    record_chain(count=3 if swaps else 2)
    if swaps:
        record_swaps()
    else:
        record_pools()
        record_go_queries()
    dest = CRATE / f"tests/fixtures/osmosis-{HEIGHT}.json"
    dest.parent.mkdir(parents=True, exist_ok=True)
    dest.write_text(json.dumps(RESULTS, sort_keys=True, separators=(",", ":")) + "\n")

    RESULTS.clear()
    if swaps:
        record_replay()
    else:
        record_two_swaps()
        record_following_empty_block()
        RESULTS.clear()
        record_supply()


def record_supply():
    for denom in (b"uosmo", b"unknown", b"ibc/27394FB092D2ECCD56123C74F36E4C1F926001CEADA9CA97EA622B25F41E5EB2"):
        query("bank", b"\0" + denom)
    dest = CRATE / f"tests/fixtures/supply-{HEIGHT}.json"
    dest.write_text(json.dumps(RESULTS, sort_keys=True, separators=(",", ":")) + "\n")


if __name__ == "__main__":
    if (len(sys.argv) < 3 or sys.argv[3:] not in ([], ["--swaps"])
            or any(not url.startswith("https://") for url in sys.argv[1:3])):
        sys.exit("Usage: python3 scripts/record.py HTTPS_RPC_URL HTTPS_LCD_URL [--swaps]")
    main()
