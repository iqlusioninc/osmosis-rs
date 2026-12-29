"""The proportional liquidity recorders cover each signed fixture exactly."""

import json
import unittest
from functools import partial
from unittest.mock import patch

import record
import record_exit
import record_join
import record_stable_exit


class LiquidityFixtures(unittest.TestCase):
    def test_rebuild_from_recorded_responses(self):
        for capture, fixture in [
            (record_join.capture, "join-79259903.json"),
            (record_exit.capture, "exit-79260043.json"),
            *((partial(record_stable_exit.capture, *args), f"stable-exit-{args[0]}.json")
              for args in record_stable_exit.CHECKPOINTS),
        ]:
            with self.subTest(fixture=fixture):
                saved = json.loads((record.CRATE / "tests/fixtures" / fixture).read_text())

                def fetch(path):
                    self.assertNotIn(path, record.RESULTS)
                    record.RESULTS[path] = saved[path]
                    return saved[path]

                with patch.multiple(record, HEIGHT=None, HASH=None, RESULTS={}, fetch=fetch):
                    capture()
                    self.assertEqual(record.RESULTS, saved)
