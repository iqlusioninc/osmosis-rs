"""Record the public osmosis-1 RPC responses used in the offline tests."""

import json
from pathlib import Path
import re
import subprocess
import sys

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


def query(store, key):
    path = (f"/abci_query?path=%22/store/{store}/key%22&data=0x{key.hex()}"
            f"&height={HEIGHT}&prove=true")
    response = fetch(path)["response"]
    if response["code"] or not response["proofOps"]:
        raise ValueError((path, response["log"]))


def record_go_queries():
    # These unproved answers are test expectations only. Never use them as
    # the data source for the Rust implementation.
    results = {}
    for query_path in (
        "num_pools", "pools/1", "pools/833", "pools/1136",
        "trading_pair_takerfee?denom_0=uosmo&denom_1=uion",
        "trading_pair_takerfee?denom_0=uosmo&denom_1=unknown",
    ):
        url = sys.argv[2].rstrip("/") + "/osmosis/poolmanager/v1beta1/" + query_path
        raw = subprocess.check_output([
            "curl", "--fail", "--silent", "--show-error", "--max-time", "30",
            "--retry", "2", "--globoff", "-H", f"x-cosmos-block-height: {HEIGHT}",
            "-w", "%header{grpc-metadata-x-cosmos-block-height}", url,
        ]).decode()
        body, end = json.JSONDecoder().raw_decode(raw)
        if raw[end:].strip() != str(HEIGHT):
            raise ValueError(f"wrong Go response height for {query_path}")
        results[query_path] = body
    dest = CRATE / f"tests/fixtures/go-{HEIGHT}.json"
    dest.write_text(json.dumps(results, indent=2) + "\n")


def main():
    for h in range(HEIGHT, HEIGHT + 3):
        signed = fetch(f"/commit?height={h}")["signed_header"]
        if h == HEIGHT and signed["commit"]["block_id"]["hash"] != HASH:
            raise ValueError("unexpected checkpoint")
        for page in range(1, 101):
            data = fetch(f"/validators?height={h}&page={page}&per_page=100")
            if page * 100 >= int(data["total"]):
                break
        if h > HEIGHT:
            fetch(f"/block?height={h}")
            fetch(f"/consensus_params?height={h}")
            path = f"/block_results?height={h - 1}"
            txs = fetch(path)["txs_results"] or []
            fields = ("code", "data", "gas_used", "gas_wanted")
            RESULTS[path] = {"txs_results": [{k: tx.get(k) for k in fields} for tx in txs]}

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

    dest = CRATE / f"tests/fixtures/osmosis-{HEIGHT}.json"
    dest.parent.mkdir(parents=True, exist_ok=True)
    dest.write_text(json.dumps(RESULTS, sort_keys=True, separators=(",", ":")) + "\n")
    record_go_queries()


if __name__ == "__main__":
    if len(sys.argv) != 3 or any(not url.startswith("https://") for url in sys.argv[1:]):
        sys.exit("Usage: python3 scripts/record.py HTTPS_RPC_URL HTTPS_LCD_URL")
    main()
