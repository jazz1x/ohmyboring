#!/usr/bin/env python3
"""Tests for recall-ranking.py.

Run: python3 scripts/test_recall_ranking.py   (no pytest dependency)
"""

import importlib.util
import sys
import unittest
from pathlib import Path

HERE = Path(__file__).resolve().parent
sys.path.insert(0, str(HERE))
spec = importlib.util.spec_from_file_location("recall_ranking", HERE / "recall-ranking.py")
recall_ranking = importlib.util.module_from_spec(spec)
spec.loader.exec_module(recall_ranking)


def row(event, **attributes):
    base = {"mode": "record", "served": "now", "repo": "r", "query": "q"}
    return {"id": 1, "observed_at": "t", "event": event, "attributes": base | attributes}


def compared(now, candidate):
    return row("compared", now=now, candidate=candidate, candidate_ms=4)


class RenderTest(unittest.TestCase):
    def test_only_the_handed_notes_are_compared_and_shown(self):
        now = ["/v/a.md", "/v/b.md", "/v/c.md", "/v/d.md", "/v/e.md"]
        control_only = ["/v/a.md", "/v/b.md", "/v/c.md", "/v/x.md", "/v/y.md"]
        text = recall_ranking.render([compared(now, control_only)], 3)
        self.assertTrue(text.startswith("1개 중 목록이 다른 것 0개"), text)
        self.assertNotIn("d.md", text)
        self.assertNotIn("x.md", text)
        third = ["/v/a.md", "/v/b.md", "/v/z.md"]
        text = recall_ranking.render([compared(now, third)], 3)
        self.assertTrue(text.startswith("1개 중 목록이 다른 것 1개"), text)

    def test_failed_skipped_and_unreadable_rows_are_counted(self):
        missing = row("compared", now=["/v/a.md"])
        no_attributes = {"id": 2, "event": "compared"}
        found = [row("failed", error="boom"), row("skipped"), row("skipped"), missing, no_attributes]
        text = recall_ranking.render(found, 3)
        self.assertEqual(text.splitlines()[0], "0개 중 목록이 다른 것 0개, 후보 시간 중앙값 못 잼")
        self.assertEqual(text.splitlines()[1], "실패 1건, 건너뜀 2건, 읽지 못한 줄 2개")

    def test_no_rows(self):
        self.assertEqual(recall_ranking.render([], 3), "아직 기록 없음")


if __name__ == "__main__":
    unittest.main()
