#!/usr/bin/env python3
"""Run two native Rust and two Go Osmosis v33 validators on loopback."""

import argparse
import base64
import hashlib
import http.client
import json
import os
from pathlib import Path
import socket
import subprocess
import tempfile
import time

NODES = range(4)
CHAIN = "osmosis-rs-local-1"
FIRST = 2


def require(predicate, message):
    if not predicate:
        raise RuntimeError(message)


def tx_hash(tx):
    return hashlib.sha256(tx).hexdigest().upper()


def receipt(result):
    """Only fields covered by the CometBFT results commitment."""
    return (int(result["code"]), result.get("data") or "",
            int(result["gas_wanted"]), int(result["gas_used"]))


def read_block(rpc, index, height):
    reply = rpc(index, f"block?height={height}")
    block = reply["block"]
    header = block["header"]
    require(header["chain_id"] == CHAIN and int(header["height"]) == height,
            f"node {index} returned another chain or height")
    results = rpc(index, f"block_results?height={height}")
    require(int(results["height"]) == height, f"wrong results height at node {index}")
    txs = [tx_hash(base64.b64decode(tx, validate=True)) for tx in block["data"]["txs"] or []]
    receipts = [receipt(r) for r in results["txs_results"] or []]
    require(len(txs) == len(receipts), f"missing results at node {index}, height {height}")
    require(all(r[0] == 0 for r in receipts), f"failed transaction in block {height}")
    votes = block["last_commit"]["signatures"] or []
    signers = {v["validator_address"] for v in votes if v["block_id_flag"] == 2}
    if height > FIRST:
        require(len(signers) >= 3, f"insufficient commit at height {height - 1}")
    return {
        "signers": signers,
        "block": reply["block_id"]["hash"],
        "app": header["app_hash"],
        "results": header["last_results_hash"],
        "proposer": header["proposer_address"],
        "txs": txs,
        "receipts": receipts,
    }


def compare(rpc, last, expected, addresses, observed):
    require(all(FIRST <= height + 1 <= last for height in observed),
            "missing header for a sampled application root")
    seen = set()
    proposers = set()
    signers = set()
    for height in range(FIRST, last + 1):
        first = read_block(rpc, 0, height)
        for i in (1, 2, 3):
            other = read_block(rpc, i, height)
            for key, value in first.items():
                require(other[key] == value,
                        f"node {i} differs at height {height} in {key}: {other[key]} vs {value}")
        for i, digest in observed.get(height - 1, []):
            require(digest == first["app"],
                    f"node {i} committed a different root before height {height}")
        require(first["proposer"] in addresses, f"unknown proposer at height {height}")
        require(first["signers"] <= addresses, f"unknown signer before height {height}")
        proposers.add(first["proposer"])
        signers.update(first["signers"])
        for key in first["txs"]:
            require(key not in seen, f"duplicate transaction {key}")
            seen.add(key)
    require(seen == expected, f"unexpected or missing transactions: {seen ^ expected}")
    require(signers == addresses, f"missing validator signatures: {addresses - signers}")
    require(proposers == addresses, f"missing proposers: {addresses - proposers}")
    print(f"Verified heights {FIRST} through {last} on all four nodes, "
          f"{len(seen)} successful transactions, {len(proposers)} proposers and quorum recovery.")


def ports():
    sockets = [socket.socket() for _ in range(8)]
    try:
        for s in sockets:
            s.bind(("127.0.0.1", 0))
        return [s.getsockname()[1] for s in sockets]
    finally:
        for s in sockets:
            s.close()


class Network:
    def __init__(self, directory, rust, go, swaps):
        require(not directory.exists(), f"expected a new directory: {directory}")
        self.dir = directory
        self.rust = rust
        self.go = go
        self.swaps = swaps
        self.processes = {}
        self.ports = ports()
        self.observed = {}
        init = [go, "init", "-dir", directory]
        if swaps:
            init += ["-pools"]
        subprocess.run(init, check=True, timeout=90)
        fixture = json.loads((directory / "nodes.json").read_text())
        require(fixture["chain_id"] == CHAIN and fixture["initial_height"] == FIRST,
                "unexpected fixture")
        self.ids = [node["id"] for node in fixture["nodes"]]
        require(len(set(self.ids)) == len(self.ids) == 4, "need four distinct node IDs")
        genesis = json.loads((directory / "genesis.json").read_text())
        self.addresses = {v["address"] for v in genesis["validators"]}
        require(len(self.addresses) == 4, "need four distinct validators")
        self.observed[1] = [("seed", genesis["app_hash"])]

    def start(self, i, restart=False):
        home = self.dir / str(i)
        peers = [f"{self.ids[j]}@127.0.0.1:{self.ports[j]}" for j in NODES if j != i]
        listen = f"127.0.0.1:{self.ports[i]}"
        rpc = f"127.0.0.1:{self.ports[i + 4]}"
        if i < 2:
            cmd = [self.rust, "--home", home, "--listen", listen, "--rpc", rpc]
            if not restart:
                cmd += ["--snapshot", self.dir / "seed/snapshot"]
            for peer in peers:
                cmd += ["--peer", peer]
        else:
            cmd = [self.go, "start", "-home", home, "-listen", "tcp://" + listen,
                   "-rpc", "tcp://" + rpc, "-peers", ",".join(peers)]
        with (self.dir / f"{i}.log").open("ab") as log:
            self.processes[i] = subprocess.Popen(cmd, stdout=log, stderr=subprocess.STDOUT)

    def stop(self, i, crash=False):
        proc = self.processes.pop(i)
        if proc.poll() is None:
            if crash:
                proc.kill()
            else:
                proc.terminate()
        try:
            proc.wait(timeout=8)
        except subprocess.TimeoutExpired:
            proc.kill()
            proc.wait(timeout=5)

    def rpc(self, i, path):
        conn = http.client.HTTPConnection("127.0.0.1", self.ports[i + 4], timeout=5)
        try:
            conn.request("GET", "/" + path)
            response = conn.getresponse()
            payload = json.loads(response.read())
        finally:
            conn.close()
        if "error" in payload:
            raise RuntimeError(f"node {i} {path.split('?')[0]}: {payload['error']}")
        return payload["result"]

    def wait(self, description, predicate, *, sample=True):
        deadline = time.monotonic() + 60
        while time.monotonic() < deadline:
            for i, proc in self.processes.items():
                if proc.poll() is not None:
                    tail = (self.dir / f"{i}.log").read_text(errors="replace")[-2400:]
                    raise RuntimeError(f"node {i} exited with {proc.returncode}\n{tail}")
            try:
                if predicate():
                    return
                if sample:
                    self.observe()
            except (OSError, http.client.HTTPException):
                pass  # The RPC listener may still be starting.
            time.sleep(0.2)
        raise TimeoutError(f"timed out waiting for {description}")

    def height(self, i):
        status = self.rpc(i, "status")
        require(status["node_info"]["network"] == CHAIN, f"wrong chain at {i}")
        require(status["node_info"]["id"] == self.ids[i], f"wrong peer at {i}")
        if i < 2:
            require(status["node_info"]["version"].startswith("osmosis-rs-"),
                    f"wrong Rust node identity at {i}")
        return int(status["sync_info"]["latest_block_height"])

    def reach(self, height, *, sample=True):
        self.wait(f"height {height} on nodes {list(self.processes)}",
                  lambda: all(self.height(i) >= height for i in self.processes), sample=sample)

    def observe(self):
        for i in self.processes:
            response = self.rpc(i, "abci_info")["response"]
            height = int(response["last_block_height"])
            digest = base64.b64decode(response["last_block_app_hash"], validate=True)
            require(len(digest) == 32, "expected a 32-byte app hash")
            value = digest.hex().upper()
            previous = self.observed.setdefault(height, [])
            if previous:
                node, root = previous[0]
                require(root == value, f"app hash mismatch at {height}: node {node} {root}, node {i} {value}")
            if (i, value) not in previous:
                previous.append((i, value))

    def restart(self, i):
        height = max(self.height(j) for j in NODES)
        self.stop(i, crash=True)
        self.reach(height + 2)
        self.start(i, restart=True)
        self.reach(max(self.height(j) for j in NODES if j != i) + 2)
        self.observe()
        print(f"Node {i} restarted and caught up after height {height}", flush=True)

    def lose_quorum(self):
        # One validator of each implementation remains. Let any commit
        # that was already signed finish before checking the stalled height.
        self.stop(1, crash=True)
        self.stop(3, crash=True)
        time.sleep(2)
        tip = max(self.height(i) for i in self.processes)
        self.reach(tip)
        time.sleep(3)
        for i in self.processes:
            require(self.height(i) == tip, f"node {i} advanced without quorum")
        self.start(1, restart=True)
        self.start(3, restart=True)
        self.reach(tip + 3)
        self.observe()
        print(f"Quorum lost at height {tip} and restored", flush=True)

    def sign(self, kind, sender, sequence, amount):
        output = self.dir / f"tx-{kind}-{sequence}-{sender}-{amount}"
        command = [self.go, "send", "-dir", self.dir, "-kind", kind,
                   "-from", str(sender), "-to", str((sender + 1) % 4),
                   "-sequence", str(sequence), "-amount", str(amount), "-out", output]
        subprocess.run(command, check=True, stdout=subprocess.DEVNULL, timeout=15)
        return output.read_bytes()

    def reject(self, node, raw, description):
        response = self.rpc(node, f"broadcast_tx_sync?tx=0x{raw.hex()}")
        require(int(response["code"]) != 0, f"node {node} accepted {description}")

    def reject_invalid(self):
        # The first transaction from each account is committed. Change the
        # amount so this signed transaction misses the duplicate hash cache.
        stale = self.sign("send", 0, 0, 1001)
        for i in NODES:
            self.reject(i, stale, "a stale sequence")
        # Rust deliberately permits only delegations that leave voting
        # power unchanged. Do not send this valid Go transaction to Go.
        change = self.sign("delegate", 0, 1, 1_000_000)
        for i in (0, 1):
            self.reject(i, change, "a voting power change")

    def batch(self, sequence, kind="send", amount=1000):
        start = min(self.height(i) for i in NODES)
        pending = set()
        # Bank sends exercise all four accounts. Later messages use the
        # same factory admin and advance its sequence once per block.
        senders = NODES if kind == "send" else [0]
        for sender in senders:
            node = (sender + sequence) % 4
            raw = self.sign(kind, sender, sequence, amount)
            if sequence == 0:
                wrong = raw[:-1] + bytes([raw[-1] ^ 1])
                self.reject(node, wrong, "a corrupted signature")
            response = self.rpc(node, f"broadcast_tx_sync?tx=0x{raw.hex()}")
            require(int(response["code"]) == 0 and response["hash"] == tx_hash(raw),
                    f"node {node} rejected {kind}: {response}")
            pending.add(tx_hash(raw))
        expected = pending.copy()
        seen = start

        def included():
            nonlocal seen
            tip = min(self.height(i) for i in NODES)
            for height in range(seen + 1, tip + 1):
                block = self.rpc(0, f"block?height={height}")["block"]
                for tx in block["data"]["txs"] or []:
                    pending.discard(tx_hash(base64.b64decode(tx, validate=True)))
                seen = height
            return not pending

        self.wait(f"{kind} in batch {sequence}", included)
        self.reach(seen + 1)
        self.observe()
        print(f"Batch {sequence} ({kind}) included by height {seen}", flush=True)
        return expected

    def run(self, batches):
        try:
            for i in NODES:
                self.start(i)
            self.reach(FIRST + 2)
            self.observe()
            print("All four nodes started", flush=True)
            expected = set()
            for seq in range(batches):
                expected.update(self.batch(seq))
                if seq == 0:
                    self.reject_invalid()
                    self.restart(0)
                if seq == 1:
                    self.restart(2)
                    self.lose_quorum()
            steps = [("create", 1), ("mint", 10_000), ("burn", 1_000),
                     ("metadata", 1), ("admin", 1), ("delegate", 1_000)]
            if self.swaps:
                steps += [("swap", 1_000_000), ("reverse", 500_000)]
            for seq, (kind, amount) in enumerate(steps, start=batches):
                expected.update(self.batch(seq, kind, amount))
            # The next header after the v33 block-50 allocation must commit
            # the same post-distribution app hash on all four validators.
            self.reach(50)
            self.observe()
            # Stop sampling before waiting for the headers that commit the
            # last observations. Otherwise each new sample needs another block.
            last = max(self.observed) + 1
            self.reach(last + 1, sample=False)
            compare(self.rpc, last, expected, self.addresses, self.observed)
        finally:
            for i in list(self.processes):
                self.stop(i)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--go", type=Path, required=True, help="Go fixture binary")
    parser.add_argument("--rust", type=Path, required=True, help="mixed-validator test binary")
    parser.add_argument("--batches", type=int, default=4, help="number of four-sender bank batches")
    parser.add_argument("--swaps", action="store_true", help="include concentrated swaps (requires wasm)")
    parser.add_argument("--dir", type=Path, help="keep a fresh run, including throwaway keys, here")
    args = parser.parse_args()
    if not 2 <= args.batches <= 128:
        parser.error("expected 2 to 128 batches")
    os.environ.setdefault("GOMAXPROCS", "2")

    def run(path):
        Network(path, args.rust.resolve(), args.go.resolve(), args.swaps).run(args.batches)

    if args.dir:
        run(args.dir.resolve())
    else:
        target = Path(__file__).resolve().parents[1] / "target"
        target.mkdir(exist_ok=True)
        with tempfile.TemporaryDirectory(dir=target) as tmp:
            run(Path(tmp) / "fixture")


if __name__ == "__main__":
    main()
