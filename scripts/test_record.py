"""Offline checks for the same validator pages used by the Rust follower."""

import copy
import json
import unittest
from unittest.mock import patch

import record


class ValidatorPages(unittest.TestCase):
    height = 79_256_001

    def setUp(self):
        data = json.loads((record.CRATE / "tests/fixtures/osmosis-79256000.json").read_text())
        path = f"/validators?height={self.height}&page={{}}&per_page=100"
        self.first = path.format(1)
        self.second = path.format(2)
        full = data[self.first]
        self.validators = full["validators"]
        self.pages = {
            self.first: dict(full, count="15", validators=self.validators[:15]),
            self.second: dict(full, count="15", validators=self.validators[15:]),
        }

    def test_record_then_reuse_all_pages(self):
        def fetch(path):
            record.RESULTS[path] = self.pages[path]
            return record.RESULTS[path]

        with patch.object(record, "RESULTS", {}), patch.object(record, "fetch", side_effect=fetch) as get:
            self.assertEqual(record.validators_at(self.height), self.validators)
            self.assertEqual(record.validators_at(self.height), self.validators)
            self.assertEqual(get.call_count, 2)
            self.assertEqual(record.RESULTS, self.pages)

    def test_mixed_or_inconsistent_pages(self):
        for field, value in [("block_height", self.height - 1), ("total", "31"), ("count", "14")]:
            pages = copy.deepcopy(self.pages)
            pages[self.second][field] = value
            with self.subTest(field=field), patch.object(record, "RESULTS", pages):
                with self.assertRaises(ValueError):
                    record.validators_at(self.height)

    def test_wrong_parameter_height(self):
        with patch.object(record, "fetch", return_value={"block_height": self.height - 1}):
            with self.assertRaises(ValueError):
                record.record_params(self.height)
