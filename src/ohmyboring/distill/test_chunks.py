#!/usr/bin/env python3
"""Chunk split, pick and merge — pure functions, no model.

Run: python3 src/ohmyboring/distill/test_chunks.py
"""

import sys
import unittest
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parents[2]))

from ohmyboring.distill import chunks  # noqa: E402
from ohmyboring.distill.resolution import _strip_trailing_empty_headings  # noqa: E402


def note(title, claims, tags=()):
    return {
        "title": title,
        "body": f"{title} 본문",
        "tags": list(tags),
        "tools": [],
        "concepts": [],
        "claims": [{"subject": s, "predicate": p, "value": v} for s, p, v in claims],
    }


class SplitTest(unittest.TestCase):
    def test_cuts_between_turns_and_loses_nothing(self):
        text = "".join(f"[user] 턴 {n}\n둘째 줄 {'a' * 30}\n" for n in range(10))
        pieces = chunks.split(text, 120)
        self.assertEqual("".join(pieces), text)
        self.assertTrue(all(len(p) <= 120 and p.startswith("[user] ") for p in pieces))

    def test_a_turn_longer_than_the_limit_is_cut_not_dropped(self):
        text = "[user] 짧다\n[assistant] " + "x" * 500
        pieces = chunks.split(text, 100)
        self.assertEqual("".join(pieces), text)
        self.assertTrue(all(0 < len(p) <= 100 for p in pieces))


class PickTest(unittest.TestCase):
    def test_over_the_cap_keeps_first_and_last(self):
        self.assertEqual(chunks.pick(3, 16), [0, 1, 2])
        self.assertEqual(chunks.pick(10, 4), [0, 3, 6, 9])
        self.assertEqual(chunks.pick(10, 1), [9])


class MergeTest(unittest.TestCase):
    def test_bodies_in_order_and_the_later_claim_wins(self):
        merged = chunks.merge(
            [
                (0, note("첫", [("omb", "port", "7700"), ("omb", "db", "pg")], tags=["a"])),
                (2, note("셋째", [("omb", "port", "7710")], tags=["a", "b"])),
            ],
            3,
        )
        self.assertEqual(merged["title"], "첫")
        self.assertEqual(merged["body"], "**[조각 1/3] 첫**\n\n첫 본문\n\n**[조각 3/3] 셋째**\n\n셋째 본문")
        self.assertEqual([c["value"] for c in merged["claims"]], ["7710", "pg"])
        self.assertEqual(merged["tags"], ["a", "b"])

    def test_a_one_line_last_body_survives_storage_normalize(self):
        # Shape seen live: the whole body on one line, "## 배경 … ## 결과 …".
        last = {**note("끝", []), "body": "## 배경 / 문제 PR #12 를 봤다. ## 결과 끝에서 정했다."}
        merged = chunks.merge([(0, note("첫", [])), (1, last)], 2)
        stored = _strip_trailing_empty_headings(merged["body"])
        self.assertIn("끝에서 정했다.", stored)
        self.assertIn("PR #12 를 봤다.", stored)


if __name__ == "__main__":
    unittest.main()
