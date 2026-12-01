#!/usr/bin/env python3
"""Tests for publish_anchors.check (run: python3 scripts/test_publish_anchors.py)."""
import unittest
from publish_anchors import check


def a(i, block, h):
    return {"id": i, "head_index": block, "head_hash": h, "created_at": i}


class CheckTests(unittest.TestCase):
    def test_a_consistent_history_has_no_problems(self):
        saved = [a(1, 0, "h0"), a(2, 5, "h5")]
        self.assertEqual(check(saved, saved + [a(3, 9, "h9")]), [])

    def test_a_changed_hash_is_caught(self):
        problems = check([a(1, 0, "h0"), a(2, 5, "h5")], [a(1, 0, "h0"), a(2, 5, "FORGED")])
        self.assertEqual(len(problems), 1)
        self.assertIn("CHANGED", problems[0])

    def test_a_deleted_anchor_is_caught(self):
        problems = check([a(1, 0, "h0"), a(2, 5, "h5"), a(3, 9, "h9")], [a(1, 0, "h0"), a(3, 9, "h9")])
        self.assertEqual(len(problems), 1)
        self.assertIn("deleted", problems[0])

    def test_anchors_older_than_the_window_are_not_blamed(self):
        # The bank only returned the newest anchors: saved ones before that window cannot be compared.
        self.assertEqual(check([a(1, 0, "h0"), a(50, 9, "h9")], [a(50, 9, "h9"), a(51, 12, "h12")]), [])

    def test_the_ledger_going_backwards_is_caught(self):
        problems = check([a(1, 0, "h0"), a(2, 10, "h10")], [a(1, 0, "h0"), a(2, 10, "h10"), a(3, 4, "h4")])
        self.assertTrue(any("BACKWARDS" in p for p in problems))


if __name__ == "__main__":
    unittest.main()
