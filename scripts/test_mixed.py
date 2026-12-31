"""Check the four-node comparison even when no Go binary is installed."""

from contextlib import redirect_stdout
import base64
import io
import unittest

import mixed


class MixedNetwork(unittest.TestCase):
    def setUp(self):
        self.tx = mixed.tx_hash(b"send")
        self.addresses = {f"v{i}" for i in mixed.NODES}
        self.damage = lambda node, height, block, result: None

    def rpc(self, node, path):
        method, raw = path.split("?height=")
        h = int(raw)
        header = {"height": raw, "chain_id": mixed.CHAIN, "proposer_address": f"v{h % 4}",
                  "app_hash": f"app{h - 1}", "last_results_hash": f"results{h - 1}"}
        votes = [{"validator_address": v, "block_id_flag": 2} for v in self.addresses]
        data = {"txs": ["c2VuZA=="] if h == 3 else []}
        block = {"block_id": {"hash": f"id{h}"},
                 "block": {"header": header, "data": data, "last_commit": {"signatures": votes}}}
        result = {"code": 0, "data": "", "gas_wanted": "20", "gas_used": "19"}
        self.damage(node, h, block, result)
        if method == "block_results":
            return {"height": raw, "txs_results": [result] * len(data["txs"])}
        return block

    def compare(self):
        with redirect_stdout(io.StringIO()):
            mixed.compare(self.rpc, 5, {self.tx}, self.addresses, {2: [(0, "app2")]})

    def test_all_four_agree(self):
        self.compare()

    def test_go_gas_must_agree_with_rust(self):
        def skew(i, height, block, result):
            if i == 3 and height == 3:
                result["gas_used"] = "20"

        self.damage = skew
        with self.assertRaisesRegex(RuntimeError, "receipts"):
            self.compare()

    def test_same_transaction_cannot_count_twice(self):
        def duplicate(i, height, block, result):
            if height == 3:
                block["block"]["data"]["txs"] *= 2

        self.damage = duplicate
        with self.assertRaisesRegex(RuntimeError, "duplicate transaction"):
            self.compare()

    def test_every_sample_needs_a_following_header(self):
        with self.assertRaisesRegex(RuntimeError, "missing header"):
            mixed.compare(self.rpc, 5, {self.tx}, self.addresses, {5: [(0, "app5")]})

    def test_committed_root_must_match_next_header(self):
        def mismatch(i, height, block, result):
            if height == 3:
                block["block"]["header"]["app_hash"] = "other"

        self.damage = mismatch
        with self.assertRaisesRegex(RuntimeError, "different root"):
            self.compare()

    def test_divergence_stops_without_waiting_for_next_block(self):
        network = object.__new__(mixed.Network)
        network.processes = {0: None, 2: None}
        network.observed = {}

        def info(node, path):
            root = base64.b64encode(bytes([node]) * 32)
            return {"response": {"last_block_height": "2", "last_block_app_hash": root}}

        network.rpc = info
        with self.assertRaisesRegex(RuntimeError, "app hash mismatch at 2"):
            network.observe()

    def test_non_quorate_commit_is_rejected_even_if_all_nodes_agree(self):
        def minority(i, height, block, result):
            if height == 4:
                del block["block"]["last_commit"]["signatures"][2:]

        self.damage = minority
        with self.assertRaisesRegex(RuntimeError, "insufficient commit"):
            self.compare()

    def test_all_four_must_propose(self):
        def only_three(i, height, block, result):
            block["block"]["header"]["proposer_address"] = f"v{height % 3}"

        self.damage = only_three
        with self.assertRaisesRegex(RuntimeError, "missing proposers"):
            self.compare()

    def test_all_four_must_sign(self):
        def only_three(i, height, block, result):
            votes = block["block"]["last_commit"]["signatures"]
            votes[:] = [vote for vote in votes if vote["validator_address"] != "v2"]

        self.damage = only_three
        with self.assertRaisesRegex(RuntimeError, "missing validator signatures"):
            self.compare()
