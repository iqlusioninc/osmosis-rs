"""Rebuild both staking fixtures from the saved RPC results."""

import json
import unittest
from unittest.mock import patch

import record
import record_redelegate


class RedelegationFixtures(unittest.TestCase):
    def test_rebuild_from_recorded_responses(self):
        for scheduled, height in ((False, 79_260_481), (True, 79_238_155)):
            with self.subTest(height=height):
                fixture = record.CRATE / "tests/fixtures" / f"redelegate-{height}.json"
                saved = json.loads(fixture.read_text())

                def fetch(path):
                    self.assertNotIn(path, record.RESULTS)
                    record.RESULTS[path] = saved[path]
                    return saved[path]

                with patch.multiple(record, HEIGHT=None, HASH=None, RESULTS={}, fetch=fetch):
                    record_redelegate.capture(scheduled)
                    self.assertEqual(record.HEIGHT, height)
                    self.assertEqual(record.RESULTS, saved)
